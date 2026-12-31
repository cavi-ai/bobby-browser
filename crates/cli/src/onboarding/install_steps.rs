use std::path::Path;

use anyhow::{anyhow, Result};
use dialoguer::{theme::ColorfulTheme, Confirm, MultiSelect};

use super::{
    apply_vision_install, choose_vision_interactive, configure_mlx_model_interactive,
    configure_model_server_interactive, install_plan::InstallPlan, runtime_follow_up,
    stale_runtime_notice, stopped_runtime_line, InstallItem, RuntimeFollowUp, VisionInstallState,
};

pub(super) fn run_interactive_checklist(
    items: &mut [InstallItem],
    vision_state: &mut VisionInstallState,
    success_shots: &mut bool,
) -> Result<bool> {
    if !std::io::IsTerminal::is_terminal(&std::io::stdin())
        || !std::io::IsTerminal::is_terminal(&std::io::stdout())
    {
        anyhow::bail!(
            "bobby install needs a terminal for its checklist, or explicit flags: --host <claude|zed|vscode|acp|openshell> --skill [--skill-claude] [--skill-openclaw] [--skill-hermes] --cli --yes"
        );
    }
    loop {
        let mut labels: Vec<String> = items.iter().map(|item| item.label.clone()).collect();
        labels.push(format!(
            "Vision: {}{}",
            if vision_state.enabled {
                vision_state.summary()
            } else {
                "off".to_owned()
            },
            if vision_state.collect_training_data {
                " (training collection on)"
            } else {
                ""
            }
        ));
        labels.push(
            "Success screenshots: attach a 1280 px screenshot to completed form and submit intents"
                .to_owned(),
        );
        let mut defaults: Vec<bool> = items.iter().map(|item| item.enabled).collect();
        defaults.push(vision_state.enabled);
        defaults.push(*success_shots);
        let Some(selected) = MultiSelect::with_theme(&ColorfulTheme::default())
            .with_prompt("bobby install — ↑/↓ move, space toggles, enter continues (esc quits)")
            .items(&labels)
            .defaults(&defaults)
            .interact_opt()?
        else {
            println!("nothing changed");
            return Ok(false);
        };
        for (index, item) in items.iter_mut().enumerate() {
            item.enabled = selected.contains(&index);
        }
        let vision_index = items.len();
        *success_shots = selected.contains(&(vision_index + 1));
        if !selected.contains(&vision_index) {
            vision_state.enabled = false;
            break;
        }
        if choose_vision_interactive(vision_state)? {
            break;
        }
        // Provider-menu Back returns here with every checklist toggle and
        // pending vision/training choice preserved.
    }
    if !Confirm::with_theme(&ColorfulTheme::default())
        .with_prompt("Apply this installation?")
        .default(true)
        .interact()?
    {
        println!("nothing changed");
        return Ok(false);
    }
    Ok(true)
}

pub(super) fn pick_vision_model(vision_state: &mut VisionInstallState) -> Result<bool> {
    if vision_state.model_server.is_some() {
        configure_model_server_interactive(vision_state)?;
    } else if vision_state.provider == "mlx" {
        if !configure_mlx_model_interactive(vision_state)? {
            println!("nothing changed");
            return Ok(false);
        }
    } else {
        let Some(model) =
            crate::vision_models::pick(&vision_state.provider, &vision_state.profile)?
        else {
            println!("nothing changed");
            return Ok(false);
        };
        vision_state.profile.model = model;
    }
    Ok(true)
}

pub(super) fn apply_vision_and_screenshot_config(
    bootstrap_path: &Path,
    plan: &mut InstallPlan,
    write_vision: bool,
) -> Result<usize> {
    let config_path = &plan.config_path;
    let mut ran = 0;
    if write_vision {
        if plan.vision_state.enabled
            && plan.vision_state.provider == "ollama"
            && !plan.interactive
            && plan.vision_model.is_none()
        {
            if plan.model_selected {
                if let Some(tag) =
                    crate::vision_readiness::installed_ollama_tag(&plan.vision_state.profile)
                {
                    plan.vision_state.profile.model = tag;
                }
            } else {
                plan.vision_state.profile.model =
                    crate::vision_models::default_ollama_model(&plan.vision_state.profile)?;
            }
        }
        drop(crate::vision_token::ensure_managed_vision_token(
            bootstrap_path,
        )?);
        println!(
            "applied: {}",
            apply_vision_install(config_path, &plan.vision_state)?
        );
        ran += 1;
    }
    if (plan.interactive && plan.success_shots != plan.previous_success_shots)
        || plan.success_screenshots_flag.is_some()
    {
        config::set_success_screenshots(config_path, plan.success_shots)
            .map_err(|error| anyhow!("{error}"))?;
        println!(
            "applied: success screenshots {} in {}",
            if plan.success_shots { "on" } else { "off" },
            config_path.display()
        );
        ran += 1;
    }
    Ok(ran)
}

pub(super) fn run_selected_items(items: &[InstallItem]) -> Result<usize> {
    let mut ran = 0;
    let mut selected = items.iter().filter(|item| item.enabled).peekable();
    while let Some(item) = selected.next() {
        match (item.run)() {
            Ok(outcome) => {
                println!("applied: {outcome}");
                ran += 1;
            }
            Err(error) => {
                eprintln!("failed: {}: {error:#}", item.label);
                for pending in selected {
                    eprintln!("not run: {}", pending.label);
                }
                anyhow::bail!(
                    "installation incomplete; resolve the failed item and re-run the same `bobby install` command"
                );
            }
        }
    }
    Ok(ran)
}

pub(super) fn check_vision_readiness(
    config_path: &Path,
    vision_state: &VisionInstallState,
    model_server: Option<&str>,
) -> Result<()> {
    let profile = &vision_state.profile;
    let outcome = match model_server {
        Some(url) => crate::vision_readiness::check_model_server_readiness(
            url,
            &profile.model,
            std::time::Duration::from_secs(5),
        ),
        None => crate::vision_readiness::check_provider_readiness(
            &vision_state.provider,
            profile,
            &crate::vision_readiness::ReadinessOptions {
                timeout: std::time::Duration::from_secs(45),
                allow_download: false,
                allow_start: true,
                python: config::AppConfig::load(config_path)
                    .ok()
                    .and_then(|loaded| loaded.vision.python),
            },
        )?,
    };
    match outcome {
        crate::vision_readiness::ReadinessOutcome::Ready { provider, model } => {
            println!("ok: configured and readiness-tested {provider} / {model}");
        }
        outcome @ crate::vision_readiness::ReadinessOutcome::NeedsAction { .. } => {
            eprintln!(
                "next: vision not ready — {}. Config is written; re-check with `bobby doctor`.",
                outcome.detail()
            );
        }
    }
    Ok(())
}

pub(super) fn handle_runtime_follow_up(
    bobby_changed: bool,
    restart_runtime: bool,
    disconnect_agents: bool,
) -> Result<()> {
    let owner_pid = if restart_runtime || bobby_changed {
        crate::runtime_scopes::running_owner_pid()?
    } else {
        None
    };
    match runtime_follow_up(bobby_changed, owner_pid, restart_runtime) {
        RuntimeFollowUp::Nothing => {}
        RuntimeFollowUp::Notice(pid) => println!("{}", stale_runtime_notice(pid)),
        RuntimeFollowUp::Stop(owner) => {
            match crate::runtime_scopes::guarded_stop_running_owner(disconnect_agents)? {
                crate::runtime_scopes::GuardedStop::Stopped(Some(pid)) => {
                    println!("{}", stopped_runtime_line(pid))
                }
                crate::runtime_scopes::GuardedStop::Stopped(None) => {}
                crate::runtime_scopes::GuardedStop::Refused(message) => {
                    println!("{message}");
                    println!("{}", stale_runtime_notice(owner));
                }
            }
        }
    }
    Ok(())
}
