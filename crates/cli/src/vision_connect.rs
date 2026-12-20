//! `bobby vision connect` — configure a named vision provider profile in config.toml.

use std::io::{BufRead, Write};
use std::net::{SocketAddr, ToSocketAddrs};
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use config::{
    upsert_vision_acp_profile, upsert_vision_detector_model, upsert_vision_platform,
    upsert_vision_python, upsert_vision_text_tier, VisionAcpProfile, VisionAuthKind,
    VisionProviderConfig, VisionTextTierConfig,
};

pub const LOOPBACK_ENDPOINT: &str = "http://127.0.0.1:9100/vision";
pub const VISION_TOKEN_ENV: &str = "BOBBY_VISION_TOKEN";
pub const TEXT_TIER_ENDPOINT: &str = "http://127.0.0.1:9102";

/// CLI flags for `bobby vision connect`.
#[derive(Debug, Clone)]
pub struct ConnectOpts {
    pub config: Option<PathBuf>,
    pub provider: Option<String>,
    pub backend: String,
    pub command: Option<String>,
    pub args: Vec<String>,
    pub auth: String,
    pub base_url: Option<String>,
    pub model: Option<String>,
    pub api_key_env: Option<String>,
    pub yes: bool,
    pub activate: bool,
    pub download_model: bool,
    pub text_model: Option<String>,
    pub text_adapter: Option<PathBuf>,
    pub text_base_url: Option<String>,
    pub python: Option<PathBuf>,
}

impl Default for ConnectOpts {
    fn default() -> Self {
        Self {
            config: None,
            provider: None,
            backend: "direct".into(),
            command: None,
            args: Vec::new(),
            auth: "advertised".into(),
            base_url: None,
            model: None,
            api_key_env: None,
            yes: false,
            activate: false,
            download_model: false,
            text_model: None,
            text_adapter: None,
            text_base_url: None,
            python: None,
        }
    }
}

struct ResolvedProfile {
    provider_name: String,
    profile: VisionProviderConfig,
}

/// Configure vision provider settings and persist them to config.toml.
pub fn connect(opts: ConnectOpts) -> Result<()> {
    if opts
        .model
        .as_deref()
        .is_some_and(|model| model.trim().is_empty())
    {
        anyhow::bail!("--model must not be empty");
    }
    let config_path = crate::resolve_config_path(opts.config.clone());
    if opts.backend.eq_ignore_ascii_case("acp") {
        if opts.activate || opts.download_model {
            anyhow::bail!("--activate is available only for direct vision providers");
        }
        if opts.text_model.is_some() {
            anyhow::bail!("--text-model is available only for direct vision providers");
        }
        let name = opts
            .provider
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| anyhow!("ACP setup requires --provider as the profile name"))?;
        let command = opts
            .command
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| anyhow!("ACP setup requires --command"))?;
        let auth = parse_auth(&opts.auth)?;
        upsert_vision_acp_profile(
            &config_path,
            name,
            &VisionAcpProfile {
                command: command.to_owned(),
                args: opts.args,
                auth,
                env: Default::default(),
                session_meta: Default::default(),
            },
        )
        .map_err(|error| anyhow!("{error}"))?;
        println!(
            "Wrote ACP vision profile {name:?} to {}",
            config_path.display()
        );
        eprintln!(
            "Configured auth strategy {auth:?}; at runtime Bobby calls harness authenticate via auth-broker (no Keychain access)."
        );
        eprintln!(
            "No provider token was stored here. Unmatched harness auth methods fail closed; multi-step OAuth continue is not productized yet."
        );
        return Ok(());
    }
    if !opts.backend.eq_ignore_ascii_case("direct") {
        anyhow::bail!(
            "unknown vision backend {:?}; expected direct or acp",
            opts.backend
        );
    }
    let mut resolved = if opts.yes {
        resolve_non_interactive(&opts)?
    } else {
        resolve_interactive(&opts)?
    };

    if opts.download_model && resolved.provider_name != "mlx" {
        anyhow::bail!("--download-model requires --provider mlx");
    }

    let workbench = if resolved.provider_name == "mlx" && config_path.exists() {
        let vision = config::AppConfig::load(&config_path)?.vision;
        (vision.model_server.as_deref() == Some(crate::vision_readiness::WORKBENCH_MODEL_SERVER))
            .then_some(vision)
    } else {
        None
    };
    if let Some(vision) = &workbench {
        if opts.download_model {
            anyhow::bail!("--download-model does not apply to the MLX Workbench Vision slot");
        }
        if opts.model.is_none() {
            resolved.profile.model = vision
                .providers
                .get("mlx")
                .context("no saved MLX model; pass --model with the MLX Workbench Vision slot's model path")?
                .model
                .clone();
        }
    } else if opts.model.is_none() && !opts.yes {
        let Some(model) = crate::vision_models::pick(&resolved.provider_name, &resolved.profile)?
        else {
            println!("nothing changed");
            return Ok(());
        };
        resolved.profile.model = model;
    }

    if resolved.provider_name == "ollama" && opts.model.is_none() && opts.yes {
        resolved.profile.model = crate::vision_models::default_ollama_model(&resolved.profile)?;
    }

    let model_server = crate::vision_readiness::resolve_model_server_url(
        &resolved.provider_name,
        &resolved.profile.model,
        workbench
            .as_ref()
            .and_then(|vision| vision.model_server.as_deref()),
    )?;

    upsert_vision_platform(
        &config_path,
        LOOPBACK_ENDPOINT,
        VISION_TOKEN_ENV,
        &resolved.provider_name,
        &resolved.profile,
    )
    .map_err(|error| anyhow!("{error}"))?;

    println!(
        "Wrote vision provider settings and [nodes.vision] to {}",
        config_path.display()
    );
    if let Some(model) = opts
        .text_model
        .as_deref()
        .map(str::trim)
        .filter(|model| !model.is_empty())
    {
        upsert_vision_text_tier(
            &config_path,
            &VisionTextTierConfig {
                base_url: opts
                    .text_base_url
                    .clone()
                    .unwrap_or_else(|| TEXT_TIER_ENDPOINT.to_owned()),
                model: model.to_owned(),
                adapter: opts.text_adapter.clone(),
            },
        )
        .map_err(|error| anyhow!("{error}"))?;
        println!("Wrote [vision.text_tier] to {}", config_path.display());
    }
    if let Some(python) = &opts.python {
        upsert_vision_python(&config_path, python).map_err(|error| anyhow!("{error}"))?;
        println!(
            "Wrote [vision].python {} to {}",
            python.display(),
            config_path.display()
        );
    }
    // Detected controls are named by Apple Vision text, so the detector serves macOS only.
    if opts.download_model && cfg!(target_os = "macos") {
        let detector = crate::vision_readiness::download_detector_model()?;
        upsert_vision_detector_model(&config_path, &detector)
            .map_err(|error| anyhow!("{error}"))?;
        println!(
            "Wrote [vision].detector_model {} to {}",
            detector.display(),
            config_path.display()
        );
    }
    print_env_hints(&resolved)?;

    if opts.activate {
        let outcome = match model_server.as_deref() {
            Some(url) => crate::vision_readiness::check_model_server_readiness(
                url,
                &resolved.profile.model,
                Duration::from_secs(5),
            ),
            None => crate::vision_readiness::check_provider_readiness(
                &resolved.provider_name,
                &resolved.profile,
                &crate::vision_readiness::ReadinessOptions {
                    timeout: Duration::from_secs(45),
                    allow_download: opts.download_model,
                    allow_start: true,
                    python: opts.python.clone().or_else(|| {
                        config::AppConfig::load(&config_path)
                            .ok()
                            .and_then(|loaded| loaded.vision.python)
                    }),
                },
            )?,
        };
        match outcome {
            crate::vision_readiness::ReadinessOutcome::Ready { provider, model } => {
                println!("Loaded and readiness-tested {provider} model {model}");
            }
            outcome @ crate::vision_readiness::ReadinessOutcome::NeedsAction { .. } => {
                anyhow::bail!("vision activation: {}", outcome.detail());
            }
        }
    }

    if !opts.yes {
        smoke_probe_upstream(
            model_server
                .as_deref()
                .unwrap_or(&resolved.profile.base_url),
        );
    }

    Ok(())
}

fn parse_auth(value: &str) -> Result<VisionAuthKind> {
    match value.trim().to_ascii_lowercase().as_str() {
        "advertised" => Ok(VisionAuthKind::Advertised),
        "oauth-authorization-code" => Ok(VisionAuthKind::OAuthAuthorizationCode),
        "oauth-device-code" => Ok(VisionAuthKind::OAuthDeviceCode),
        "environment" => Ok(VisionAuthKind::Environment),
        "existing-session" => Ok(VisionAuthKind::ExistingSession),
        "none" => Ok(VisionAuthKind::None),
        _ => anyhow::bail!("unsupported auth path {value:?}"),
    }
}

fn resolve_non_interactive(opts: &ConnectOpts) -> Result<ResolvedProfile> {
    let provider = opts
        .provider
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow!("--yes requires --provider (openai|ollama|lmstudio|mlx|custom)"))?;

    if provider.eq_ignore_ascii_case("custom") {
        let base_url = opts
            .base_url
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| anyhow!("--yes --provider custom requires --base-url"))?;
        let model = opts
            .model
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| anyhow!("--yes --provider custom requires --model"))?;
        let api_key_env = normalize_api_key_env(opts.api_key_env.as_deref());
        return Ok(ResolvedProfile {
            provider_name: "custom".to_owned(),
            profile: VisionProviderConfig {
                base_url: base_url.to_owned(),
                model: model.to_owned(),
                api_key_env,
            },
        });
    }

    if let Some(overrides) = preset_overrides(provider, opts)? {
        return Ok(overrides);
    }

    Err(anyhow!(
        "unknown provider {provider:?}; expected openai, ollama, lmstudio, mlx, or custom"
    ))
}

fn preset_overrides(provider: &str, opts: &ConnectOpts) -> Result<Option<ResolvedProfile>> {
    let Some((name, mut profile)) = preset(provider) else {
        return Ok(None);
    };
    if let Some(base_url) = opts
        .base_url
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        profile.base_url = base_url.to_owned();
    }
    if let Some(model) = opts
        .model
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        profile.model = model.to_owned();
    }
    if opts.api_key_env.is_some() {
        profile.api_key_env = normalize_api_key_env(opts.api_key_env.as_deref());
    }
    Ok(Some(ResolvedProfile {
        provider_name: name,
        profile,
    }))
}

fn resolve_interactive(opts: &ConnectOpts) -> Result<ResolvedProfile> {
    if !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
        anyhow::bail!(
            "bobby vision connect needs a terminal for prompts, or pass --yes with --provider"
        );
    }

    if let Some(provider) = opts
        .provider
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        if provider.eq_ignore_ascii_case("custom") {
            let base_url = match opts
                .base_url
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                Some(value) => value.to_owned(),
                None => prompt_line("Base URL", None)?,
            };
            let model = match opts
                .model
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                Some(value) => value.to_owned(),
                None => String::new(),
            };
            let api_key_env = if opts.api_key_env.is_some() {
                normalize_api_key_env(opts.api_key_env.as_deref())
            } else {
                normalize_api_key_env(
                    prompt_optional("API key env var (empty for none)")?.as_deref(),
                )
            };
            return Ok(ResolvedProfile {
                provider_name: prompt_line("Provider name", Some("custom"))?,
                profile: VisionProviderConfig {
                    base_url,
                    model,
                    api_key_env,
                },
            });
        }
        if let Some(resolved) = preset_overrides(provider, opts)? {
            return Ok(resolved);
        }
        anyhow::bail!(
            "unknown provider {provider:?}; expected openai, ollama, lmstudio, mlx, or custom"
        );
    }

    println!("Vision provider:");
    println!("  1) openai   — OpenAI cloud API");
    println!("  2) ollama   — local Ollama");
    println!("  3) lmstudio — local LM Studio");
    println!("  4) mlx      — local MLX vision (canonical server, Apple Silicon)");
    println!("  5) custom   — other OpenAI-compatible endpoint");
    let choice = prompt_line("Choice [1-5]", Some("4"))?;
    let mut resolved = match choice.trim() {
        "1" | "openai" => preset("openai")
            .map(|(name, profile)| ResolvedProfile {
                provider_name: name,
                profile,
            })
            .ok_or_else(|| anyhow!("openai preset unavailable"))?,
        "2" | "ollama" => preset("ollama")
            .map(|(name, profile)| ResolvedProfile {
                provider_name: name,
                profile,
            })
            .ok_or_else(|| anyhow!("ollama preset unavailable"))?,
        "3" | "lmstudio" => preset("lmstudio")
            .map(|(name, profile)| ResolvedProfile {
                provider_name: name,
                profile,
            })
            .ok_or_else(|| anyhow!("lmstudio preset unavailable"))?,
        "4" | "mlx" => preset("mlx")
            .map(|(name, profile)| ResolvedProfile {
                provider_name: name,
                profile,
            })
            .ok_or_else(|| anyhow!("mlx preset unavailable"))?,
        "5" | "custom" => ResolvedProfile {
            provider_name: prompt_line("Provider name", Some("custom"))?,
            profile: VisionProviderConfig {
                base_url: prompt_line("Base URL", None)?,
                model: String::new(),
                api_key_env: normalize_api_key_env(
                    prompt_optional("API key env var (empty for none)")?.as_deref(),
                ),
            },
        },
        other => return Err(anyhow!("invalid choice {other:?}")),
    };
    if let Some(model) = opts.model.as_deref() {
        resolved.profile.model = model.trim().to_owned();
    }
    if let Some(base_url) = opts.base_url.as_deref() {
        resolved.profile.base_url = base_url.trim().to_owned();
    }
    if opts.api_key_env.is_some() {
        resolved.profile.api_key_env = normalize_api_key_env(opts.api_key_env.as_deref());
    }
    Ok(resolved)
}

pub(crate) fn preset(name: &str) -> Option<(String, VisionProviderConfig)> {
    let profile = match name {
        "openai" => VisionProviderConfig {
            base_url: "https://api.openai.com/v1".into(),
            model: "gpt-4o-mini".into(),
            api_key_env: Some("OPENAI_API_KEY".into()),
        },
        "ollama" => VisionProviderConfig {
            base_url: "http://127.0.0.1:11434".into(),
            model: vision_proxy::OLLAMA_DEFAULT_MODEL.into(),
            api_key_env: None,
        },
        "lmstudio" => VisionProviderConfig {
            base_url: "http://127.0.0.1:1234/v1".into(),
            model: "local-model".into(),
            api_key_env: None,
        },
        "mlx" => VisionProviderConfig {
            base_url: "http://127.0.0.1:9101".into(),
            model: "cavi-ai/Qwen3-VL-8B-Instruct-MLX-4bit".into(),
            api_key_env: None,
        },
        _ => return None,
    };
    Some((name.to_owned(), profile))
}

fn normalize_api_key_env(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
}

fn print_env_hints(resolved: &ResolvedProfile) -> Result<()> {
    eprintln!("Set the loopback bearer before `bobby serve --vision`:");
    eprintln!("  export {VISION_TOKEN_ENV}=…");
    if resolved.profile.api_key_env.is_some() {
        eprintln!(
            "Set the upstream API key in the environment variable configured by api_key_env."
        );
    }
    Ok(())
}

fn smoke_probe_upstream(base_url: &str) {
    let Ok(url) = url::Url::parse(base_url) else {
        eprintln!("warn: could not parse base URL for reachability check: {base_url}");
        return;
    };
    let host = match url.host_str() {
        Some(host) => host.to_owned(),
        None => {
            eprintln!("warn: base URL has no host for reachability check: {base_url}");
            return;
        }
    };
    let port = url.port_or_known_default().unwrap_or(80);
    let target = format!("{host}:{port}");
    let addrs: Vec<SocketAddr> = match target.to_socket_addrs() {
        Ok(addrs) => addrs.collect(),
        Err(error) => {
            eprintln!("warn: could not resolve {target} for reachability check: {error}");
            return;
        }
    };
    let reachable = addrs
        .iter()
        .any(|addr| std::net::TcpStream::connect_timeout(addr, Duration::from_millis(500)).is_ok());
    if reachable {
        eprintln!("ok: upstream reachable at {base_url}");
    } else {
        eprintln!("warn: upstream not reachable at {base_url} (is the server running?)");
    }
}

fn prompt_line(label: &str, default: Option<&str>) -> Result<String> {
    let mut stdout = std::io::stdout();
    match default {
        Some(default) => write!(stdout, "{label} [{default}]: ")?,
        None => write!(stdout, "{label}: ")?,
    }
    stdout.flush()?;
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    let trimmed = line.trim();
    if trimmed.is_empty() {
        default
            .map(str::to_owned)
            .ok_or_else(|| anyhow!("{label} is required"))
    } else {
        Ok(trimmed.to_owned())
    }
}

fn prompt_optional(label: &str) -> Result<Option<String>> {
    let value = prompt_line(label, Some(""))?;
    Ok(normalize_api_key_env(Some(&value)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use config::AppConfig;

    #[test]
    fn connect_yes_lmstudio_writes_profile() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        connect(ConnectOpts {
            config: Some(config_path.clone()),
            provider: Some("lmstudio".into()),
            yes: true,
            ..ConnectOpts::default()
        })
        .unwrap();

        let loaded = AppConfig::load(&config_path).unwrap();
        assert_eq!(loaded.vision.provider.as_deref(), Some("lmstudio"));
        // The endpoint lives in [nodes.vision]; `upsert_vision_platform`
        // drops the legacy [vision] copies so there is one source of truth.
        let node = loaded.nodes.get("vision").expect("[nodes.vision] written");
        assert_eq!(node.endpoint_url, LOOPBACK_ENDPOINT);
        assert_eq!(node.token_env.as_deref(), Some(VISION_TOKEN_ENV));
        assert!(loaded.vision.endpoint_url.is_none());
        assert!(loaded.vision.token_env.is_none());
        let (_, profile) = loaded.vision.selected_provider().unwrap();
        assert_eq!(profile.base_url, "http://127.0.0.1:1234/v1");
        assert_eq!(profile.model, "local-model");
        assert!(profile.api_key_env.is_none());

        let text = std::fs::read_to_string(&config_path).unwrap();
        assert!(!text.contains("sk-"));
        assert!(!text.contains("api_key ="));
    }

    #[test]
    fn connect_writes_the_text_tier_beside_the_image_provider() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        connect(ConnectOpts {
            config: Some(config_path.clone()),
            provider: Some("ollama".into()),
            model: Some("image-model".into()),
            text_model: Some("text-model".into()),
            text_adapter: Some("adapters/v1".into()),
            yes: true,
            ..ConnectOpts::default()
        })
        .unwrap();

        let loaded = AppConfig::load(&config_path).unwrap();
        let (provider, profile) = loaded.vision.selected_provider().unwrap();
        assert_eq!(
            (provider, profile.model.as_str()),
            ("ollama", "image-model")
        );
        assert_eq!(
            loaded.vision.text_tier,
            Some(VisionTextTierConfig {
                base_url: TEXT_TIER_ENDPOINT.into(),
                model: "text-model".into(),
                adapter: Some("adapters/v1".into()),
            })
        );
    }

    #[test]
    fn connect_yes_acp_writes_no_secret() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        connect(ConnectOpts {
            config: Some(config_path.clone()),
            backend: "acp".into(),
            provider: Some("codex".into()),
            command: Some("codex".into()),
            args: vec!["acp".into()],
            auth: "advertised".into(),
            yes: true,
            ..ConnectOpts::default()
        })
        .unwrap();
        let loaded = AppConfig::load(&config_path).unwrap();
        assert!(matches!(
            loaded.vision.selected_backend(),
            Some(config::VisionBackendSelection::Acp { name: "codex", .. })
        ));
        let text = std::fs::read_to_string(config_path).unwrap();
        assert!(!text.contains("token"));
        assert!(!text.contains("secret"));
    }

    #[test]
    fn connect_yes_openai_writes_profile_without_secret() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        connect(ConnectOpts {
            config: Some(config_path.clone()),
            provider: Some("openai".into()),
            yes: true,
            ..ConnectOpts::default()
        })
        .unwrap();

        let loaded = AppConfig::load(&config_path).unwrap();
        assert_eq!(loaded.vision.provider.as_deref(), Some("openai"));
        let (_, profile) = loaded.vision.selected_provider().unwrap();
        assert_eq!(profile.base_url, "https://api.openai.com/v1");
        assert_eq!(profile.model, "gpt-4o-mini");
        assert_eq!(profile.api_key_env.as_deref(), Some("OPENAI_API_KEY"));

        let text = std::fs::read_to_string(&config_path).unwrap();
        assert!(text.contains("api_key_env = \"OPENAI_API_KEY\""));
        assert!(!text.contains("sk-"));
    }

    #[test]
    fn connect_yes_custom_requires_base_url_and_model() {
        let error = connect(ConnectOpts {
            provider: Some("custom".into()),
            yes: true,
            ..ConnectOpts::default()
        })
        .unwrap_err();
        assert!(format!("{error:#}").contains("--base-url"));
    }

    #[test]
    fn preset_values_match_spec() {
        let (_, openai) = preset("openai").unwrap();
        assert_eq!(openai.base_url, "https://api.openai.com/v1");
        assert_eq!(openai.model, "gpt-4o-mini");
        assert_eq!(openai.api_key_env.as_deref(), Some("OPENAI_API_KEY"));

        let (_, ollama) = preset("ollama").unwrap();
        assert_eq!(ollama.base_url, "http://127.0.0.1:11434");
        assert_eq!(ollama.model, "qwen3-vl:8b-instruct");
        assert!(ollama.api_key_env.is_none());

        let (_, lmstudio) = preset("lmstudio").unwrap();
        assert_eq!(lmstudio.base_url, "http://127.0.0.1:1234/v1");
        assert_eq!(lmstudio.model, "local-model");
        assert!(lmstudio.api_key_env.is_none());
    }
}
