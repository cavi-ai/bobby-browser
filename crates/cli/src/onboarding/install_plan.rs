use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use anyhow::Result;

use super::{
    agents_skill_item_enabled, bootstrap_item_enabled, directory_on_path, file_present,
    firefox_present, hermes_skills_dir, install_cli_into, install_firefox_companion, install_skill,
    mlx_supported_host, openclaw_skills_dir, path_cli, remember_installed_cli, resolve_cli_bin_dir,
    same_cli, use_install_defaults, write_host_config, CliInstall, HostKind, InstallItem,
    InstallOptions, SkillKind, VisionInstallState,
};
use crate::vision_readiness::{cached_hugging_face_model, download_and_verify_mlx_model};

pub(super) struct InstallPlan {
    pub(super) readiness_requested: bool,
    pub(super) project_root: PathBuf,
    pub(super) config_path: PathBuf,
    pub(super) configure_vision: bool,
    pub(super) interactive: bool,
    pub(super) pick_model: bool,
    pub(super) vision_state: VisionInstallState,
    pub(super) previous_vision: Option<VisionInstallState>,
    pub(super) model_selected: bool,
    pub(super) success_shots: bool,
    pub(super) previous_success_shots: bool,
    pub(super) success_screenshots_flag: Option<bool>,
    pub(super) vision_model: Option<String>,
    pub(super) extension: Option<PathBuf>,
    pub(super) restart_runtime: bool,
    pub(super) disconnect_agents: bool,
    pub(super) items: Vec<InstallItem>,
    pub(super) bobby_changed: Rc<Cell<bool>>,
}

struct VisionResolution {
    config_path: PathBuf,
    configure_vision: bool,
    vision_state: VisionInstallState,
    previous_vision: Option<VisionInstallState>,
    model_selected: bool,
    success_shots: bool,
    previous_success_shots: bool,
    pick_model: bool,
}

pub(super) fn resolve_install_plan(
    bootstrap_path: &Path,
    options: &InstallOptions,
) -> Result<InstallPlan> {
    let InstallOptions {
        hosts,
        skill,
        project_skill,
        skill_claude,
        skill_openclaw,
        skill_hermes,
        companion,
        extension,
        cli,
        vision,
        no_vision,
        vision_provider,
        vision_model,
        vision_model_server,
        download_vision_model,
        collect_training_data,
        no_collect_training_data,
        training_data_dir,
        success_screenshots,
        config,
        force,
        yes,
        restart_runtime,
        disconnect_agents,
    } = options;
    let success_screenshots_flag = *success_screenshots;
    let hosts = hosts.as_slice();
    let extension = extension.as_deref();
    let skill = *skill;
    let project_skill = *project_skill;
    let skill_claude = *skill_claude;
    let skill_openclaw = *skill_openclaw;
    let skill_hermes = *skill_hermes;
    let companion = *companion;
    let cli = *cli;
    let vision = *vision;
    let no_vision = *no_vision;
    let download_vision_model = *download_vision_model;
    let collect_training_data = *collect_training_data;
    let no_collect_training_data = *no_collect_training_data;
    let force = *force;
    let yes = *yes;
    let restart_runtime = *restart_runtime;
    let disconnect_agents = *disconnect_agents;
    let readiness_requested = vision_provider.is_some()
        || vision_model.is_some()
        || vision_model_server.is_some()
        || download_vision_model;
    let project_root = std::env::current_dir()?;
    let use_defaults = use_install_defaults(options);
    let vision_named = vision
        || no_vision
        || vision_provider.is_some()
        || vision_model.is_some()
        || vision_model_server.is_some()
        || download_vision_model
        || collect_training_data
        || no_collect_training_data
        || training_data_dir.is_some();
    let interactive = !yes
        && hosts.is_empty()
        && !skill
        && !project_skill
        && !skill_claude
        && !skill_openclaw
        && !skill_hermes
        && !companion
        && !cli
        && !vision_named
        && success_screenshots_flag.is_none()
        && !force;

    let resolved = resolve_vision_plan(
        config.clone(),
        use_defaults,
        vision_named,
        interactive,
        yes,
        no_vision,
        vision_provider.as_deref(),
        vision_model.as_deref(),
        vision_model_server.as_deref(),
        download_vision_model,
        collect_training_data,
        no_collect_training_data,
        training_data_dir,
        success_screenshots_flag,
    )?;

    let (items, bobby_changed) = build_install_items(
        bootstrap_path,
        &project_root,
        hosts,
        skill,
        project_skill,
        skill_claude,
        skill_openclaw,
        skill_hermes,
        companion,
        extension,
        cli,
        force,
        use_defaults,
    )?;

    Ok(InstallPlan {
        readiness_requested,
        project_root,
        config_path: resolved.config_path,
        configure_vision: resolved.configure_vision,
        interactive,
        pick_model: resolved.pick_model,
        vision_state: resolved.vision_state,
        previous_vision: resolved.previous_vision,
        model_selected: resolved.model_selected,
        success_shots: resolved.success_shots,
        previous_success_shots: resolved.previous_success_shots,
        success_screenshots_flag,
        vision_model: vision_model.clone(),
        extension: extension.map(Path::to_path_buf),
        restart_runtime,
        disconnect_agents,
        items,
        bobby_changed,
    })
}

#[allow(clippy::too_many_arguments)]
fn resolve_vision_plan(
    config: Option<PathBuf>,
    use_defaults: bool,
    vision_named: bool,
    interactive: bool,
    yes: bool,
    no_vision: bool,
    vision_provider: Option<&str>,
    vision_model: Option<&str>,
    vision_model_server: Option<&str>,
    download_vision_model: bool,
    collect_training_data: bool,
    no_collect_training_data: bool,
    training_data_dir: &Option<PathBuf>,
    success_screenshots_flag: Option<bool>,
) -> Result<VisionResolution> {
    if no_vision
        && (vision_provider.is_some()
            || vision_model.is_some()
            || vision_model_server.is_some()
            || download_vision_model)
    {
        anyhow::bail!(
            "--no-vision cannot be combined with provider, model, model server, or download flags"
        );
    }
    if vision_model_server.is_some_and(|url| !url.trim().is_empty())
        && vision_provider.is_some_and(|provider| !provider.trim().eq_ignore_ascii_case("mlx"))
    {
        anyhow::bail!(
            "--vision-model-server serves the mlx provider; drop --vision-provider or pass mlx"
        );
    }
    let mut vision_state = VisionInstallState {
        enabled: !no_vision,
        ..VisionInstallState::default()
    };
    let config_path = crate::resolve_config_path(config);
    let config_exists =
        (use_defaults || vision_named || interactive) && file_present(&config_path)?;
    let configure_vision = vision_named || (use_defaults && !config_exists);
    let mut model_selected = vision_model.is_some();
    let mut success_shots = success_screenshots_flag.unwrap_or(false);
    if (vision_named || interactive) && config_exists {
        let existing = config::AppConfig::load(&config_path)?;
        if interactive {
            success_shots = existing.mcp.success_screenshots;
            vision_state.enabled = existing.nodes.contains_key("vision");
        }
        vision_state.collect_training_data = existing.vision.collect_training_data;
        vision_state.training_data_dir = existing.vision.training_data_dir.clone();
        if let Some((provider, profile)) = existing.vision.selected_provider() {
            vision_state.provider = provider.to_owned();
            vision_state.profile = profile.clone();
            if provider.eq_ignore_ascii_case("mlx") {
                vision_state.model_server = existing.vision.model_server.clone();
            }
            model_selected = vision_model.is_some()
                || vision_provider
                    .is_none_or(|requested| requested.trim().eq_ignore_ascii_case(provider));
        }
    }
    let previous_vision = (interactive && config_exists).then(|| vision_state.clone());
    let previous_success_shots = success_shots;
    if let Some(dir) = training_data_dir {
        vision_state.training_data_dir = dir.clone();
    }
    if let Some(provider) = vision_provider {
        vision_state.select_provider(provider)?;
    }
    match vision_model_server.map(str::trim) {
        Some("") => vision_state.model_server = None,
        Some(url) => {
            vision_state.select_provider("mlx")?;
            vision_state.model_server = Some(url.to_owned());
        }
        None => {}
    }
    if let Some(model) = vision_model {
        if model.trim().is_empty() {
            anyhow::bail!("--vision-model must not be empty");
        }
        vision_state.profile.model = model.trim().to_owned();
    }
    if collect_training_data {
        vision_state.collect_training_data = true;
    } else if no_collect_training_data {
        vision_state.collect_training_data = false;
    }
    let pick_model = !yes
        && !interactive
        && configure_vision
        && vision_state.enabled
        && vision_model.is_none()
        && std::io::IsTerminal::is_terminal(&std::io::stdin())
        && std::io::IsTerminal::is_terminal(&std::io::stdout());
    if vision_state.model_server.is_some() && download_vision_model {
        anyhow::bail!(
            "--download-vision-model does not apply to a model server, which holds its model"
        );
    }
    if configure_vision
        && vision_state.enabled
        && vision_state.provider == "mlx"
        && vision_state.model_server.is_none()
        && !interactive
        && !pick_model
    {
        if !mlx_supported_host() {
            anyhow::bail!("MLX vision requires Apple Silicon macOS; choose Ollama on this host");
        }
        if !cached_hugging_face_model(&vision_state.profile.model)? {
            if !download_vision_model {
                anyhow::bail!(
                    "MLX model {} is not cached; pass --download-vision-model or run interactively",
                    vision_state.profile.model
                );
            }
            download_and_verify_mlx_model(&vision_state.profile.model)?;
        }
    } else if download_vision_model {
        anyhow::bail!("--download-vision-model requires --vision-provider mlx");
    }

    Ok(VisionResolution {
        config_path,
        configure_vision,
        vision_state,
        previous_vision,
        model_selected,
        success_shots,
        previous_success_shots,
        pick_model,
    })
}

#[allow(clippy::too_many_arguments)]
fn build_install_items(
    bootstrap_path: &Path,
    project_root: &Path,
    hosts: &[HostKind],
    skill: bool,
    project_skill: bool,
    skill_claude: bool,
    skill_openclaw: bool,
    skill_hermes: bool,
    companion: bool,
    extension: Option<&Path>,
    cli: bool,
    force: bool,
    use_defaults: bool,
) -> Result<(Vec<InstallItem>, Rc<Cell<bool>>)> {
    let mut items: Vec<InstallItem> = Vec::new();
    let credential_exists =
        (use_defaults || !hosts.is_empty() || force) && file_present(bootstrap_path)?;
    let credential_label = if credential_exists && !force {
        format!(
            "Bootstrap credential: keep the existing one at {}",
            bootstrap_path.display()
        )
    } else {
        format!(
            "Bootstrap credential: generate a 30-day credential at {}",
            bootstrap_path.display()
        )
    };
    // Named flags (--host/--skill/--companion/--cli/--force) select only that
    // work. No named flags (interactive checklist, or --yes alone) uses defaults.

    items.push(InstallItem {
        label: credential_label,
        enabled: bootstrap_item_enabled(credential_exists, force, use_defaults, hosts),
        run: Box::new({
            let path = bootstrap_path.to_path_buf();
            move || {
                let material = crate::bootstrap_local::generate_bootstrap(
                    jiff::SignedDuration::from_hours(crate::bootstrap_local::DEFAULT_TTL_DAYS * 24),
                )?;
                crate::bootstrap_local::write_bootstrap_env(&path, &material, force)?;
                Ok(format!("wrote {}", path.display()))
            }
        }),
    });

    let cli_enabled = cli || use_defaults;
    let cli_label = match resolve_cli_bin_dir() {
        Ok(bin_dir) if directory_on_path(&bin_dir) => format!(
            "CLI on PATH: install bobby (+ mcp-gateway, acp-gateway) to {}",
            bin_dir.display()
        ),
        Ok(bin_dir) => format!(
            "CLI on PATH: install bobby (+ mcp-gateway, acp-gateway) to {} (add this dir to PATH)",
            bin_dir.display()
        ),
        Err(_) => {
            "CLI on PATH: install bobby (+ mcp-gateway, acp-gateway) to ~/.cargo/bin or ~/.local/bin"
                .to_owned()
        }
    };
    let bobby_changed = Rc::new(Cell::new(false));
    items.push(InstallItem {
        label: cli_label,
        enabled: cli_enabled,
        run: Box::new({
            let bobby_changed = Rc::clone(&bobby_changed);
            move || {
                let dest = resolve_cli_bin_dir()?;
                let CliInstall {
                    bobby,
                    on_path,
                    bobby_changed: changed,
                } = install_cli_into(&dest)?;
                bobby_changed.set(changed);
                remember_installed_cli(&bobby);
                if let Some(path_bobby) = path_cli() {
                    if !same_cli(&path_bobby, &bobby) {
                        return Ok(format!(
                            "installed {} — PATH `bobby` is {}. Hosts launch the installed binary; put {} first on PATH",
                            bobby.display(),
                            path_bobby.display(),
                            dest.display()
                        ));
                    }
                }
                if on_path {
                    Ok(format!("installed {}", bobby.display()))
                } else {
                    Ok(format!(
                        "installed {} — add {} to PATH to run `bobby`",
                        bobby.display(),
                        dest.display()
                    ))
                }
            }
        }),
    });

    for host in [
        HostKind::Claude,
        HostKind::Zed,
        HostKind::Vscode,
        HostKind::Acp,
        HostKind::Openshell,
    ] {
        let selected = hosts.contains(&host);
        let default_on = matches!(host, HostKind::Claude);
        let root = project_root.to_path_buf();
        let label = match host {
            HostKind::Acp => {
                "Acp: merge bobby acp-stdio into .acp.json (no bootstrap env in the file)"
                    .to_owned()
            }
            HostKind::Openshell => {
                "Openshell: write openshell/ pack (policy.yaml, mcp.json, skill, README)".to_owned()
            }
            _ => format!("{host:?}: merge the MCP server entry into its config"),
        };
        items.push(InstallItem {
            label,
            enabled: selected || (use_defaults && default_on),
            run: Box::new(move || {
                let (path, changed) = write_host_config(host, &root, selected)?;
                if changed {
                    Ok(format!("merged into {}", path.display()))
                } else {
                    Ok(format!(
                        "kept the existing Bobby entry in {}",
                        path.display()
                    ))
                }
            }),
        });
    }

    let extension_path = extension.map(Path::to_path_buf);
    items.push(InstallItem {
        label: "Firefox companion: install extension and native host (pair at first use)".to_owned(),
        enabled: companion || (use_defaults && firefox_present()),
        run: Box::new(move || {
            let install = install_firefox_companion(extension_path.as_deref())?;
            let build = if install.signed {
                "signed extension (any Firefox 128+)"
            } else {
                "unpacked extension (Firefox Developer Edition, Nightly, or ESR)"
            };
            Ok(format!(
                "{build} installed at {}; config copy at {}; native host at {}. Next: `bobby firefox-start` with the same team/project flags (profile at {}), then Pair from the toolbar popup. Local agents use `bobby mcp-stdio` — no `bobby serve` required",
                install.sideload_path.display(),
                install.extension_dir.display(),
                install.manifest_path.display(),
                install.profile_dir.display()
            ))
        }),
    });

    items.push(InstallItem {
        label: if project_skill {
            "Agent skill (agents): install into this project's .agents/skills/".to_owned()
        } else {
            "Agent skill (agents): install into ~/.agents/skills/".to_owned()
        },
        // `--project-skill` alone means "install agents skill into the project".
        enabled: agents_skill_item_enabled(skill, project_skill, use_defaults),
        run: Box::new({
            let root = project_root.to_path_buf();
            move || {
                let path = install_skill(SkillKind::Agents, project_skill, &root)?;
                Ok(format!("installed to {}", path.display()))
            }
        }),
    });

    items.push(InstallItem {
        label: if project_skill {
            "Agent skill (claude): install into this project's .claude/skills/".to_owned()
        } else {
            "Agent skill (claude): install into ~/.claude/skills/".to_owned()
        },
        enabled: skill_claude,
        run: Box::new({
            let root = project_root.to_path_buf();
            move || {
                let path = install_skill(SkillKind::Claude, project_skill, &root)?;
                Ok(format!("installed to {}", path.display()))
            }
        }),
    });

    items.push(InstallItem {
        label: format!(
            "Agent skill (openclaw): install into {}/",
            openclaw_skills_dir()?.display()
        ),
        enabled: skill_openclaw,
        run: Box::new(|| {
            let path = install_skill(SkillKind::OpenClaw, false, Path::new("."))?;
            Ok(format!("installed to {}", path.display()))
        }),
    });

    items.push(InstallItem {
        label: format!(
            "Agent skill (hermes): install Python SDK skill into {}/",
            hermes_skills_dir()?.display()
        ),
        enabled: skill_hermes,
        run: Box::new(|| {
            let path = install_skill(SkillKind::Hermes, false, Path::new("."))?;
            Ok(format!("installed to {}", path.display()))
        }),
    });

    Ok((items, bobby_changed))
}
