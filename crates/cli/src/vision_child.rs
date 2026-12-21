use std::io::BufRead;
use std::net::SocketAddr;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result};
use config::{AppConfig, NodeKind, VisionConfig, VisionProviderConfig, VisionTextTierConfig};
use node_registry::{NodeRegistry, LEGACY_VISION_NODE};
use url::Url;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VisionSpawnPolicy {
    Off,
    Auto,
    ForceOn,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisionChildDecision {
    pub should_spawn: bool,
    pub bind: SocketAddr,
    pub path: String,
    pub reason: String,
}

const DEFAULT_BIND: SocketAddr =
    SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 9100);

impl VisionChildDecision {
    fn skipped(reason: impl Into<String>) -> Self {
        Self {
            should_spawn: false,
            bind: DEFAULT_BIND,
            path: "/vision".to_string(),
            reason: reason.into(),
        }
    }
}

/// When `--vision` is set, refuse to start unless the runtime spawns its own
/// vision proxy.
pub fn enforce_force_on_spawn(
    policy: VisionSpawnPolicy,
    decision: &VisionChildDecision,
) -> Result<()> {
    if matches!(policy, VisionSpawnPolicy::ForceOn) && !decision.should_spawn {
        anyhow::bail!(
            "--vision requires a managed loopback vision-proxy: {}",
            decision.reason
        );
    }
    Ok(())
}

/// Whether this runtime starts its own vision proxy. A loopback node with a
/// selected provider always gets one, on a port the OS picks; whatever already
/// answers on the configured port (a proxy an older runtime left behind, or
/// another service) is never adopted.
pub fn decide_vision_child(config: &AppConfig, policy: VisionSpawnPolicy) -> VisionChildDecision {
    if matches!(policy, VisionSpawnPolicy::Off) {
        return VisionChildDecision::skipped("vision spawn policy is off");
    }

    let registry = NodeRegistry::from_config(config);
    if registry.is_empty() {
        return VisionChildDecision::skipped(match policy {
            VisionSpawnPolicy::ForceOn => "no vision node configured; mint required before spawn",
            _ => "no vision node configured",
        });
    }

    let Some(node_name) = select_vision_node_name(&registry, policy) else {
        return VisionChildDecision::skipped("multiple vision nodes configured; refusing to spawn");
    };

    let Some(node) = registry.http_node(&node_name).cloned() else {
        return VisionChildDecision::skipped(format!(
            "vision node {node_name} not found in registry"
        ));
    };

    if !node.is_local() {
        return VisionChildDecision::skipped(format!(
            "vision node {node_name} is not loopback-local"
        ));
    }

    let Some((bind, path)) = parse_loopback_endpoint(&node.endpoint_url) else {
        return VisionChildDecision::skipped(format!(
            "vision node {node_name} endpoint URL is invalid"
        ));
    };

    if config.vision.selected_provider().is_none() {
        return VisionChildDecision {
            should_spawn: false,
            bind,
            path,
            reason: match policy {
                VisionSpawnPolicy::ForceOn => {
                    "no vision provider selected; connect or configure a provider".to_string()
                }
                _ => "no vision provider selected".to_string(),
            },
        };
    }

    VisionChildDecision {
        should_spawn: true,
        bind,
        path,
        reason: "loopback vision provider selected; spawning this runtime's proxy".to_string(),
    }
}

fn select_vision_node_name(registry: &NodeRegistry, policy: VisionSpawnPolicy) -> Option<String> {
    if registry
        .resolve(LEGACY_VISION_NODE, NodeKind::Vision)
        .is_ok()
    {
        return Some(LEGACY_VISION_NODE.to_string());
    }

    let vision_names: Vec<String> = registry
        .names()
        .filter(|name| registry.resolve(name, NodeKind::Vision).is_ok())
        .map(str::to_owned)
        .collect();

    match vision_names.len() {
        0 => None,
        1 => Some(vision_names[0].clone()),
        _ => match policy {
            VisionSpawnPolicy::ForceOn => registry
                .resolve(LEGACY_VISION_NODE, NodeKind::Vision)
                .ok()
                .map(|_| LEGACY_VISION_NODE.to_string()),
            _ => None,
        },
    }
}

fn parse_loopback_endpoint(endpoint_url: &str) -> Option<(SocketAddr, String)> {
    let url = Url::parse(endpoint_url).ok()?;
    let port = url.port_or_known_default()?;
    // Prefer typed host parsing so localhost / IPv6 match `NodeConfig::is_local`
    // without stringly `"{host}:{port}"` SocketAddr failures.
    let bind = match url.host()? {
        url::Host::Ipv4(ip) => SocketAddr::new(std::net::IpAddr::V4(ip), port),
        url::Host::Ipv6(ip) => SocketAddr::new(std::net::IpAddr::V6(ip), port),
        url::Host::Domain(domain) if domain.eq_ignore_ascii_case("localhost") => {
            SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), port)
        }
        url::Host::Domain(_) => return None,
    };
    let path = if url.path().is_empty() {
        "/".to_string()
    } else {
        url.path().to_string()
    };
    Some((bind, path))
}

pub struct ManagedVisionProxy {
    child: Child,
    /// The child exits when this pipe closes, however the runtime ends.
    _lifeline: std::process::ChildStdin,
    endpoint: SocketAddr,
}

impl ManagedVisionProxy {
    pub fn spawn_from_current_exe(
        decision: &VisionChildDecision,
        provider_name: &str,
        profile: &VisionProviderConfig,
        token_env: &str,
        vision: &VisionConfig,
    ) -> Result<Self> {
        if !decision.should_spawn {
            anyhow::bail!("vision child spawn not requested: {}", decision.reason);
        }

        let token_value = std::env::var(token_env)
            .ok()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                anyhow::anyhow!("{token_env} must be set before spawning vision-proxy")
            })?;

        if let Some(name) = profile
            .api_key_env
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            let key_set = std::env::var(name)
                .ok()
                .is_some_and(|value| !value.is_empty());
            if !key_set {
                anyhow::bail!(
                    "{name} is missing or empty (required by the selected vision provider)"
                );
            }
        }

        let exe = std::env::current_exe().context("failed to resolve current executable")?;
        let mut cmd = Command::new(exe);
        // vision-proxy validates BOBBY_VISION_TOKEN; copy from configurable token_env.
        cmd.env("BOBBY_VISION_TOKEN", &token_value);
        let ephemeral = VisionChildDecision {
            bind: SocketAddr::new(decision.bind.ip(), 0),
            ..decision.clone()
        };
        configure_vision_proxy_command(&mut cmd, &ephemeral, provider_name, profile, vision)?;
        cmd.arg("--managed");
        // stdin is the child's lifeline and stdout carries its one
        // `listening <addr>` line; stderr is inherited so it cannot fill a pipe.
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());

        let mut child = cmd.spawn().context("failed to spawn vision-proxy child")?;
        let lifeline = child.stdin.take().context("vision-proxy stdin")?;
        let stdout = child.stdout.take().context("vision-proxy stdout")?;
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut line = String::new();
            let _ = std::io::BufReader::new(stdout).read_line(&mut line);
            let _ = sender.send(line);
        });
        let endpoint = receiver
            .recv_timeout(Duration::from_secs(15))
            .ok()
            .and_then(|line| line.trim().strip_prefix("listening ")?.parse().ok());
        let Some(endpoint) = endpoint else {
            let _ = child.kill();
            let _ = child.wait();
            anyhow::bail!("vision-proxy did not report its listening address");
        };
        Ok(Self {
            child,
            _lifeline: lifeline,
            endpoint,
        })
    }

    /// The address the proxy is serving on.
    pub fn endpoint(&self) -> SocketAddr {
        self.endpoint
    }
}

/// Point every vision node that named the configured loopback endpoint at the
/// address this runtime's proxy actually serves on.
pub(crate) fn point_vision_nodes_at(
    config: &mut AppConfig,
    decision: &VisionChildDecision,
    served: SocketAddr,
) {
    let url = format!("http://{served}{}", decision.path);
    let configured = Some((decision.bind, decision.path.clone()));
    for node in config.nodes.values_mut() {
        if node.kind == NodeKind::Vision
            && parse_loopback_endpoint(&node.endpoint_url) == configured
        {
            node.endpoint_url = url.clone();
        }
    }
    if let Some(endpoint) = config.vision.endpoint_url.as_mut() {
        if parse_loopback_endpoint(endpoint) == configured {
            *endpoint = url;
        }
    }
}

/// Whether this runtime starts the text-tier server itself: only for a
/// loopback address.
pub(crate) fn text_tier_is_local(tier: &VisionTextTierConfig) -> bool {
    parse_loopback_endpoint(&tier.base_url).is_some()
}

pub(crate) fn configure_vision_proxy_command(
    cmd: &mut Command,
    decision: &VisionChildDecision,
    provider_name: &str,
    profile: &VisionProviderConfig,
    vision: &VisionConfig,
) -> Result<()> {
    cmd.arg("vision-proxy")
        .arg("--bind")
        .arg(decision.bind.to_string())
        .arg("--path")
        .arg(&decision.path);
    let is_ollama = provider_name.eq_ignore_ascii_case("ollama");
    let is_mlx = provider_name.eq_ignore_ascii_case("mlx");
    if is_ollama {
        cmd.arg("--upstream").arg("ollama");
    } else if is_mlx {
        cmd.arg("--upstream").arg("mlx").arg("--spawn-server");
        if let Some(url) = crate::vision_readiness::resolve_model_server_url(
            provider_name,
            &profile.model,
            vision.model_server.as_deref(),
        )? {
            cmd.arg("--model-server").arg(url);
        }
    } else {
        cmd.arg("--upstream").arg("openai");
    }
    cmd.arg("--model")
        .arg(&profile.model)
        .arg("--vision-base-url")
        .arg(&profile.base_url);
    if !is_ollama && !is_mlx {
        cmd.arg("--api-key-env")
            .arg(profile.api_key_env.as_deref().unwrap_or(""));
    }
    if vision.collect_training_data {
        cmd.arg("--collect-training-data")
            .arg("--training-data-dir")
            .arg(&vision.training_data_dir);
    }
    if let Some(tier) = &vision.text_tier {
        cmd.arg("--text-base-url")
            .arg(&tier.base_url)
            .arg("--text-model")
            .arg(&tier.model);
        if text_tier_is_local(tier) {
            cmd.arg("--spawn-text-server");
            if let Some(adapter) = &tier.adapter {
                cmd.arg("--text-adapter").arg(adapter);
            }
        }
    }
    if let Some(python) = &vision.python {
        cmd.arg("--python").arg(python);
    }
    Ok(())
}

impl Drop for ManagedVisionProxy {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use config::NodeConfig;
    use config::{VisionConfig, VisionProviderConfig, VisionTextTierConfig};
    use std::collections::BTreeMap;

    fn sample_provider() -> VisionProviderConfig {
        VisionProviderConfig {
            base_url: "https://api.openai.com/v1".into(),
            model: "gpt-4o".into(),
            api_key_env: Some("OPENAI_API_KEY".into()),
        }
    }

    #[test]
    fn mlx_managed_proxy_uses_canonical_worker_model_and_training_switches() {
        let decision = VisionChildDecision {
            should_spawn: true,
            bind: "127.0.0.1:9100".parse().unwrap(),
            path: "/vision".into(),
            reason: "test".into(),
        };
        let profile = VisionProviderConfig {
            base_url: "http://127.0.0.1:9101".into(),
            model: "mlx-community/Qwen2.5-VL-7B-Instruct-4bit".into(),
            api_key_env: None,
        };
        let mut command = Command::new("bobby");
        configure_vision_proxy_command(
            &mut command,
            &decision,
            "mlx",
            &profile,
            &VisionConfig {
                collect_training_data: true,
                training_data_dir: "training".into(),
                ..VisionConfig::default()
            },
        )
        .unwrap();
        let args: Vec<String> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(args.windows(2).any(|pair| pair == ["--upstream", "mlx"]));
        assert!(args.contains(&"--spawn-server".to_owned()));
        assert!(args
            .windows(2)
            .any(|pair| { pair == ["--model", "mlx-community/Qwen2.5-VL-7B-Instruct-4bit",] }));
        assert!(args.contains(&"--collect-training-data".to_owned()));
        assert!(args
            .windows(2)
            .any(|pair| pair == ["--training-data-dir", "training"]));
    }

    #[test]
    fn provider_identity_survives_a_nondefault_base_url() {
        let decision = VisionChildDecision {
            should_spawn: true,
            bind: "127.0.0.1:9100".parse().unwrap(),
            path: "/vision".into(),
            reason: "test".into(),
        };
        let profile = VisionProviderConfig {
            base_url: "http://127.0.0.1:19101".into(),
            model: "mlx-community/Qwen2.5-VL-7B-Instruct-4bit".into(),
            api_key_env: None,
        };
        let mut command = Command::new("bobby");
        configure_vision_proxy_command(
            &mut command,
            &decision,
            "mlx",
            &profile,
            &VisionConfig::default(),
        )
        .unwrap();
        let args = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert!(args.windows(2).any(|pair| pair == ["--upstream", "mlx"]));
        assert!(args.contains(&"--spawn-server".to_owned()));
        assert!(!args.iter().any(|arg| arg.starts_with("--text")));
    }

    #[test]
    fn a_model_server_reaches_the_mlx_proxy_and_no_other() {
        let decision = VisionChildDecision {
            should_spawn: true,
            bind: "127.0.0.1:9100".parse().unwrap(),
            path: "/vision".into(),
            reason: "test".into(),
        };
        let profile = VisionProviderConfig {
            base_url: "http://127.0.0.1:9101".into(),
            model: "vision-model".into(),
            api_key_env: None,
        };
        let vision = VisionConfig {
            model_server: Some("http://127.0.0.1:8083".into()),
            ..VisionConfig::default()
        };
        let args = |provider: &str| {
            let mut command = Command::new("bobby");
            configure_vision_proxy_command(&mut command, &decision, provider, &profile, &vision)
                .unwrap();
            command
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        };
        assert!(args("mlx")
            .windows(2)
            .any(|pair| pair == ["--model-server", "http://127.0.0.1:8083"]));
        assert!(!args("ollama").contains(&"--model-server".to_owned()));
    }

    fn proxy_args(text_tier: &VisionTextTierConfig) -> Vec<String> {
        let decision = VisionChildDecision {
            should_spawn: true,
            bind: "127.0.0.1:9100".parse().unwrap(),
            path: "/vision".into(),
            reason: "test".into(),
        };
        let mut command = Command::new("bobby");
        configure_vision_proxy_command(
            &mut command,
            &decision,
            "ollama",
            &VisionProviderConfig {
                base_url: "http://127.0.0.1:11434".into(),
                model: "image-model".into(),
                api_key_env: None,
            },
            &VisionConfig {
                text_tier: Some(text_tier.clone()),
                ..VisionConfig::default()
            },
        )
        .unwrap();
        command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn a_loopback_text_tier_is_spawned_and_routed_beside_the_image_provider() {
        let args = proxy_args(&VisionTextTierConfig {
            base_url: "http://127.0.0.1:9102".into(),
            model: "text-model".into(),
            adapter: Some("adapters/v1".into()),
        });
        assert!(args.windows(2).any(|pair| pair == ["--upstream", "ollama"]));
        assert!(args
            .windows(2)
            .any(|pair| pair == ["--text-base-url", "http://127.0.0.1:9102"]));
        assert!(args
            .windows(2)
            .any(|pair| pair == ["--text-model", "text-model"]));
        assert!(args.contains(&"--spawn-text-server".to_owned()));
        assert!(args
            .windows(2)
            .any(|pair| pair == ["--text-adapter", "adapters/v1"]));
    }

    #[test]
    fn a_remote_text_tier_is_routed_but_never_spawned() {
        let args = proxy_args(&VisionTextTierConfig {
            base_url: "https://text.example/vision".into(),
            model: "text-model".into(),
            adapter: Some("adapters/v1".into()),
        });
        assert!(args
            .windows(2)
            .any(|pair| pair == ["--text-base-url", "https://text.example/vision"]));
        assert!(!args.contains(&"--spawn-text-server".to_owned()));
        assert!(!args.contains(&"--text-adapter".to_owned()));
    }

    fn loopback_config(endpoint: &str, with_provider: bool) -> AppConfig {
        AppConfig {
            vision: VisionConfig {
                endpoint_url: Some(endpoint.into()),
                token_env: Some("BOBBY_VISION_TOKEN".into()),
                timeout_ms: 15_000,
                provider: if with_provider {
                    Some("openai".into())
                } else {
                    None
                },
                providers: if with_provider {
                    BTreeMap::from([("openai".into(), sample_provider())])
                } else {
                    BTreeMap::new()
                },
                ..VisionConfig::default()
            },
            ..AppConfig::default()
        }
    }

    #[test]
    fn no_vision_policy_never_spawns() {
        let config = loopback_config("http://127.0.0.1:19876/vision", true);
        let decision = decide_vision_child(&config, VisionSpawnPolicy::Off);
        assert!(!decision.should_spawn);
        assert!(decision.reason.contains("off"));
    }

    #[test]
    fn non_loopback_never_spawns() {
        let config = loopback_config("https://vision.example/vision", true);
        let decision = decide_vision_child(&config, VisionSpawnPolicy::Auto);
        assert!(!decision.should_spawn);
        assert!(decision.reason.contains("loopback"));
    }

    #[test]
    fn loopback_with_provider_auto_spawns() {
        let config = loopback_config("http://127.0.0.1:19876/vision", true);
        let decision = decide_vision_child(&config, VisionSpawnPolicy::Auto);
        assert!(decision.should_spawn);
        assert_eq!(decision.bind, "127.0.0.1:19876".parse().unwrap());
        assert_eq!(decision.path, "/vision");
    }

    #[test]
    fn localhost_endpoint_maps_to_ipv4_loopback_bind() {
        let config = loopback_config("http://localhost:19876/vision", true);
        let decision = decide_vision_child(&config, VisionSpawnPolicy::Auto);
        assert!(decision.should_spawn);
        assert_eq!(decision.bind, "127.0.0.1:19876".parse().unwrap());
    }

    #[test]
    fn ipv6_loopback_endpoint_parses_bind() {
        let config = loopback_config("http://[::1]:19876/vision", true);
        let decision = decide_vision_child(&config, VisionSpawnPolicy::Auto);
        assert!(
            decision.should_spawn,
            "unexpected skip: {}",
            decision.reason
        );
        assert_eq!(decision.bind, "[::1]:19876".parse().unwrap());
    }

    #[test]
    fn loopback_without_provider_auto_skips() {
        let config = loopback_config("http://127.0.0.1:19876/vision", false);
        let decision = decide_vision_child(&config, VisionSpawnPolicy::Auto);
        assert!(!decision.should_spawn);
        assert!(decision.reason.contains("provider"));
    }

    #[test]
    fn vision_nodes_follow_the_proxy_to_its_served_port() {
        let mut config = loopback_config("http://127.0.0.1:9100/vision", true);
        let decision = decide_vision_child(&config, VisionSpawnPolicy::Auto);
        assert!(decision.should_spawn, "{decision:?}");
        let mut with_nodes = config.clone();
        with_nodes.vision.endpoint_url = None;
        for (name, endpoint) in [
            ("vision", "http://127.0.0.1:9100/vision"),
            ("remote", "https://vision.example/vision"),
        ] {
            with_nodes.nodes.insert(
                name.into(),
                NodeConfig {
                    kind: NodeKind::Vision,
                    endpoint_url: endpoint.into(),
                    token_env: None,
                    timeout_ms: 1_000,
                },
            );
        }
        let served = "127.0.0.1:53111".parse().unwrap();

        point_vision_nodes_at(&mut config, &decision, served);
        assert_eq!(
            config.vision.endpoint_url.as_deref(),
            Some("http://127.0.0.1:53111/vision")
        );
        point_vision_nodes_at(&mut with_nodes, &decision, served);
        assert_eq!(
            with_nodes.nodes["vision"].endpoint_url,
            "http://127.0.0.1:53111/vision"
        );
        assert_eq!(
            with_nodes.nodes["remote"].endpoint_url,
            "https://vision.example/vision"
        );
    }

    /// Something already answering on the configured port (a proxy an older
    /// runtime left running, or another service) is never adopted.
    #[test]
    fn a_held_configured_port_still_gets_this_runtimes_own_proxy() {
        let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let config = loopback_config(
            &format!("http://{}/vision", held.local_addr().unwrap()),
            true,
        );
        let decision = decide_vision_child(&config, VisionSpawnPolicy::Auto);
        assert!(decision.should_spawn, "{decision:?}");
    }

    #[test]
    fn empty_registry_auto_skips() {
        let config = AppConfig::default();
        let decision = decide_vision_child(&config, VisionSpawnPolicy::Auto);
        assert!(!decision.should_spawn);
        assert!(decision.reason.contains("no vision node"));
    }

    #[test]
    fn multiple_vision_nodes_auto_skips() {
        let mut config = AppConfig::default();
        config.nodes.insert(
            "alpha".into(),
            NodeConfig {
                kind: NodeKind::Vision,
                endpoint_url: "http://127.0.0.1:19876/vision".into(),
                token_env: None,
                timeout_ms: 15_000,
            },
        );
        config.nodes.insert(
            "beta".into(),
            NodeConfig {
                kind: NodeKind::Vision,
                endpoint_url: "http://127.0.0.1:19877/vision".into(),
                token_env: None,
                timeout_ms: 15_000,
            },
        );
        config.vision.provider = Some("openai".into());
        config
            .vision
            .providers
            .insert("openai".into(), sample_provider());

        let decision = decide_vision_child(&config, VisionSpawnPolicy::Auto);
        assert!(!decision.should_spawn);
        assert!(decision.reason.contains("multiple"));
    }

    #[test]
    fn force_on_bails_when_non_loopback() {
        let config = loopback_config("https://vision.example/vision", true);
        let decision = decide_vision_child(&config, VisionSpawnPolicy::ForceOn);
        assert!(!decision.should_spawn);
        assert!(enforce_force_on_spawn(VisionSpawnPolicy::ForceOn, &decision).is_err());
    }

    #[test]
    fn force_on_bails_on_multiple_vision_nodes() {
        let mut config = AppConfig::default();
        config.nodes.insert(
            "alpha".into(),
            NodeConfig {
                kind: NodeKind::Vision,
                endpoint_url: "http://127.0.0.1:19876/vision".into(),
                token_env: None,
                timeout_ms: 15_000,
            },
        );
        config.nodes.insert(
            "beta".into(),
            NodeConfig {
                kind: NodeKind::Vision,
                endpoint_url: "http://127.0.0.1:19877/vision".into(),
                token_env: None,
                timeout_ms: 15_000,
            },
        );
        config.vision.provider = Some("openai".into());
        config
            .vision
            .providers
            .insert("openai".into(), sample_provider());

        let decision = decide_vision_child(&config, VisionSpawnPolicy::ForceOn);
        assert!(!decision.should_spawn);
        assert!(enforce_force_on_spawn(VisionSpawnPolicy::ForceOn, &decision).is_err());
    }

    #[test]
    fn prefers_legacy_vision_node_name() {
        let mut config = AppConfig::default();
        config.nodes.insert(
            "vision".into(),
            NodeConfig {
                kind: NodeKind::Vision,
                endpoint_url: "http://127.0.0.1:19878/vision".into(),
                token_env: None,
                timeout_ms: 15_000,
            },
        );
        config.nodes.insert(
            "other".into(),
            NodeConfig {
                kind: NodeKind::Vision,
                endpoint_url: "http://127.0.0.1:19879/vision".into(),
                token_env: None,
                timeout_ms: 15_000,
            },
        );
        config.vision.provider = Some("openai".into());
        config
            .vision
            .providers
            .insert("openai".into(), sample_provider());

        let decision = decide_vision_child(&config, VisionSpawnPolicy::Auto);
        assert!(decision.should_spawn);
        assert_eq!(decision.bind, "127.0.0.1:19878".parse().unwrap());
    }
}
