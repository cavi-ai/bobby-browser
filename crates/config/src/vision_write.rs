use std::path::Path;

use toml_edit::{value, DocumentMut, Item, Table};

use crate::{
    VisionAcpProfile, VisionAuthKind, VisionConfig, VisionProviderConfig, VisionTextTierConfig,
};

/// Error returned when surgically writing vision settings to a TOML file fails.
#[derive(Debug)]
pub enum ConfigWriteError {
    Io(std::io::Error),
    Parse(toml_edit::TomlError),
    Invalid(String),
}

impl std::fmt::Display for ConfigWriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConfigWriteError::Io(err) => write!(f, "failed to write config file: {err}"),
            ConfigWriteError::Parse(err) => write!(f, "failed to parse config file: {err}"),
            ConfigWriteError::Invalid(reason) => write!(f, "invalid config: {reason}"),
        }
    }
}

impl std::error::Error for ConfigWriteError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ConfigWriteError::Io(err) => Some(err),
            ConfigWriteError::Parse(err) => Some(err),
            ConfigWriteError::Invalid(_) => None,
        }
    }
}

const DEFAULT_LOOPBACK_ENDPOINT: &str = "http://127.0.0.1:9100/vision";
const DEFAULT_VISION_TOKEN_ENV: &str = "BOBBY_VISION_TOKEN";

/// Fill missing loopback vision defaults on an in-memory [`VisionConfig`].
///
/// Used before persisting config during `--vision` setup; does not write secrets.
pub fn ensure_loopback_vision_defaults(config: &mut VisionConfig) {
    if config.endpoint_url.is_none() {
        config.endpoint_url = Some(DEFAULT_LOOPBACK_ENDPOINT.to_string());
    }
    if config.token_env.is_none() {
        config.token_env = Some(DEFAULT_VISION_TOKEN_ENV.to_string());
    }
}

/// Upsert vision platform settings into `path`, preserving unrelated tables.
///
/// The HTTP vision endpoint is written under `[nodes.vision]` (`kind = "vision"`)
/// so runtime resolution goes through `NodeRegistry` without a dual-truth
/// `[vision].endpoint_url`. Provider profiles stay under `[vision.providers.*]`.
///
/// Only env var names are written — never secret values.
pub fn upsert_vision_platform(
    path: &Path,
    endpoint_url: &str,
    token_env: &str,
    provider: &str,
    profile: &VisionProviderConfig,
) -> Result<(), ConfigWriteError> {
    let mut doc = if path.exists() {
        let text = std::fs::read_to_string(path).map_err(ConfigWriteError::Io)?;
        text.parse::<DocumentMut>()
            .map_err(ConfigWriteError::Parse)?
    } else {
        DocumentMut::new()
    };

    apply_vision_platform(&mut doc, endpoint_url, token_env, provider, profile)?;
    std::fs::write(path, doc.to_string()).map_err(ConfigWriteError::Io)?;
    Ok(())
}

fn apply_vision_platform(
    doc: &mut DocumentMut,
    endpoint_url: &str,
    token_env: &str,
    provider: &str,
    profile: &VisionProviderConfig,
) -> Result<(), ConfigWriteError> {
    let vision = ensure_table(doc.as_table_mut(), "vision")?;
    // Prefer [nodes.vision] for the HTTP endpoint; drop legacy dual-truth keys.
    vision.remove("endpoint_url");
    vision.remove("token_env");
    vision["provider"] = value(provider);

    let providers = ensure_table(vision, "providers")?;
    let provider_table = ensure_table(providers, provider)?;

    provider_table["base_url"] = value(&profile.base_url);
    provider_table["model"] = value(&profile.model);
    if let Some(api_key_env) = &profile.api_key_env {
        provider_table["api_key_env"] = value(api_key_env);
    } else {
        provider_table.remove("api_key_env");
    }

    let nodes = ensure_table(doc.as_table_mut(), "nodes")?;
    let node = ensure_table(nodes, "vision")?;
    node["kind"] = value("vision");
    node["endpoint_url"] = value(endpoint_url);
    node["token_env"] = value(token_env);
    Ok(())
}

/// Persist installer-owned vision state while retaining configured provider
/// profiles when vision is disabled. The active node is the sole on/off
/// switch; provider/model choices remain available for reversible re-enable.
/// `model_server` sets `[vision].model_server`, and `None` removes it.
pub fn set_vision_install_state(
    path: &Path,
    enabled: bool,
    provider: &str,
    profile: &VisionProviderConfig,
    model_server: Option<&str>,
    collect_training_data: bool,
    training_data_dir: &Path,
) -> Result<(), ConfigWriteError> {
    let mut doc = if path.exists() {
        std::fs::read_to_string(path)
            .map_err(ConfigWriteError::Io)?
            .parse::<DocumentMut>()
            .map_err(ConfigWriteError::Parse)?
    } else {
        DocumentMut::new()
    };
    apply_vision_platform(
        &mut doc,
        DEFAULT_LOOPBACK_ENDPOINT,
        DEFAULT_VISION_TOKEN_ENV,
        provider,
        profile,
    )?;
    let vision = ensure_table(doc.as_table_mut(), "vision")?;
    vision["collect_training_data"] = value(collect_training_data);
    vision["training_data_dir"] = value(training_data_dir.to_string_lossy().as_ref());
    vision.remove("modelServer");
    match model_server {
        Some(url) => vision["model_server"] = value(url),
        None => {
            vision.remove("model_server");
        }
    }
    if !enabled {
        if let Some(nodes) = doc.get_mut("nodes").and_then(Item::as_table_mut) {
            nodes.remove("vision");
        }
    }
    std::fs::write(path, doc.to_string()).map_err(ConfigWriteError::Io)
}

/// Upsert an ACP harness profile. Only the executable, arguments, and auth
/// strategy are persisted; provider credentials remain owned by the harness.
pub fn upsert_vision_acp_profile(
    path: &Path,
    profile_name: &str,
    profile: &VisionAcpProfile,
) -> Result<(), ConfigWriteError> {
    let mut doc = if path.exists() {
        std::fs::read_to_string(path)
            .map_err(ConfigWriteError::Io)?
            .parse::<DocumentMut>()
            .map_err(ConfigWriteError::Parse)?
    } else {
        DocumentMut::new()
    };
    let vision = ensure_table(doc.as_table_mut(), "vision")?;
    vision["backend"] = value("acp");
    vision["profile"] = value(profile_name);
    let profiles = ensure_table(vision, "acp_profiles")?;
    let selected = ensure_table(profiles, profile_name)?;
    selected["command"] = value(&profile.command);
    let mut args = toml_edit::Array::new();
    for arg in &profile.args {
        args.push(arg);
    }
    selected["args"] = value(args);
    selected["auth"] = value(match profile.auth {
        VisionAuthKind::Advertised => "advertised",
        VisionAuthKind::OAuthAuthorizationCode => "oauth-authorization-code",
        VisionAuthKind::OAuthDeviceCode => "oauth-device-code",
        VisionAuthKind::Environment => "environment",
        VisionAuthKind::ExistingSession => "existing-session",
        VisionAuthKind::None => "none",
    });
    std::fs::write(path, doc.to_string()).map_err(ConfigWriteError::Io)
}

/// Upsert `[vision.text_tier]`, preserving every other table.
pub fn upsert_vision_text_tier(
    path: &Path,
    tier: &VisionTextTierConfig,
) -> Result<(), ConfigWriteError> {
    let mut doc = if path.exists() {
        std::fs::read_to_string(path)
            .map_err(ConfigWriteError::Io)?
            .parse::<DocumentMut>()
            .map_err(ConfigWriteError::Parse)?
    } else {
        DocumentMut::new()
    };
    let vision = ensure_table(doc.as_table_mut(), "vision")?;
    let text_tier = ensure_table(vision, "text_tier")?;
    text_tier["base_url"] = value(&tier.base_url);
    text_tier["model"] = value(&tier.model);
    match &tier.adapter {
        Some(adapter) => text_tier["adapter"] = value(adapter.to_string_lossy().as_ref()),
        None => {
            text_tier.remove("adapter");
        }
    }
    std::fs::write(path, doc.to_string()).map_err(ConfigWriteError::Io)
}

/// Sets `[vision].detector_model`, keeping every other setting.
pub fn upsert_vision_detector_model(path: &Path, model: &Path) -> Result<(), ConfigWriteError> {
    let mut doc = if path.exists() {
        std::fs::read_to_string(path)
            .map_err(ConfigWriteError::Io)?
            .parse::<DocumentMut>()
            .map_err(ConfigWriteError::Parse)?
    } else {
        DocumentMut::new()
    };
    let vision = ensure_table(doc.as_table_mut(), "vision")?;
    vision["detector_model"] = value(model.to_string_lossy().as_ref());
    std::fs::write(path, doc.to_string()).map_err(ConfigWriteError::Io)
}

/// Sets `[vision].python`, keeping every other setting.
pub fn upsert_vision_python(path: &Path, python: &Path) -> Result<(), ConfigWriteError> {
    let mut doc = if path.exists() {
        std::fs::read_to_string(path)
            .map_err(ConfigWriteError::Io)?
            .parse::<DocumentMut>()
            .map_err(ConfigWriteError::Parse)?
    } else {
        DocumentMut::new()
    };
    let vision = ensure_table(doc.as_table_mut(), "vision")?;
    vision["python"] = value(python.to_string_lossy().as_ref());
    std::fs::write(path, doc.to_string()).map_err(ConfigWriteError::Io)
}

/// Sets `[mcp].success_screenshots`, keeping every other setting.
pub fn set_success_screenshots(path: &Path, enabled: bool) -> Result<(), ConfigWriteError> {
    let mut doc = if path.exists() {
        std::fs::read_to_string(path)
            .map_err(ConfigWriteError::Io)?
            .parse::<DocumentMut>()
            .map_err(ConfigWriteError::Parse)?
    } else {
        DocumentMut::new()
    };
    let mcp = ensure_table(doc.as_table_mut(), "mcp")?;
    mcp["success_screenshots"] = value(enabled);
    std::fs::write(path, doc.to_string()).map_err(ConfigWriteError::Io)
}

fn ensure_table<'a>(parent: &'a mut Table, key: &str) -> Result<&'a mut Table, ConfigWriteError> {
    if parent.contains_key(key) && !parent[key].is_table() {
        return Err(ConfigWriteError::Invalid(format!(
            "{key} must be a TOML table"
        )));
    }
    parent
        .entry(key)
        .or_insert(Item::Table(Table::new()))
        .as_table_mut()
        .ok_or_else(|| ConfigWriteError::Invalid(format!("{key} must be a TOML table")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AppConfig;

    #[test]
    fn success_screenshots_round_trip_and_leave_the_provider_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let provider = VisionProviderConfig {
            base_url: "http://127.0.0.1:9101".into(),
            model: "image-model".into(),
            api_key_env: None,
        };
        upsert_vision_platform(&path, DEFAULT_LOOPBACK_ENDPOINT, "TOKEN", "mlx", &provider)
            .unwrap();
        assert!(!AppConfig::load(&path).unwrap().mcp.success_screenshots);

        set_success_screenshots(&path, true).unwrap();
        let loaded = AppConfig::load(&path).unwrap();
        assert!(loaded.mcp.success_screenshots);
        assert_eq!(loaded.vision.selected_provider(), Some(("mlx", &provider)));

        set_success_screenshots(&path, false).unwrap();
        assert!(!AppConfig::load(&path).unwrap().mcp.success_screenshots);
    }

    #[test]
    fn the_text_tier_round_trips_and_leaves_the_provider_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let provider = VisionProviderConfig {
            base_url: "http://127.0.0.1:9101".into(),
            model: "image-model".into(),
            api_key_env: None,
        };
        upsert_vision_platform(&path, DEFAULT_LOOPBACK_ENDPOINT, "TOKEN", "mlx", &provider)
            .unwrap();
        let tier = VisionTextTierConfig {
            base_url: "http://127.0.0.1:9102".into(),
            model: "text-model".into(),
            adapter: Some("adapters/v1".into()),
        };
        upsert_vision_text_tier(&path, &tier).unwrap();

        let loaded = AppConfig::load(&path).unwrap();
        assert_eq!(loaded.vision.text_tier.as_ref(), Some(&tier));
        assert_eq!(loaded.vision.selected_provider(), Some(("mlx", &provider)));

        upsert_vision_text_tier(
            &path,
            &VisionTextTierConfig {
                adapter: None,
                ..tier
            },
        )
        .unwrap();
        let loaded = AppConfig::load(&path).unwrap();
        assert_eq!(loaded.vision.text_tier.unwrap().adapter, None);
    }

    #[test]
    fn the_detector_model_round_trips_and_leaves_the_provider_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let provider = VisionProviderConfig {
            base_url: "http://127.0.0.1:9101".into(),
            model: "image-model".into(),
            api_key_env: None,
        };
        upsert_vision_platform(&path, DEFAULT_LOOPBACK_ENDPOINT, "TOKEN", "mlx", &provider)
            .unwrap();
        let model = dir.path().join("onnx").join("model.onnx");
        upsert_vision_detector_model(&path, &model).unwrap();

        let loaded = AppConfig::load(&path).unwrap();
        assert_eq!(loaded.vision.detector_model, Some(model));
        assert_eq!(loaded.vision.selected_provider(), Some(("mlx", &provider)));
    }

    #[test]
    fn upsert_vision_platform_preserves_unrelated_tables() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[server]\nhost = \"127.0.0.1\"\nport = 7777\n\n[browser]\nheadless = true\n",
        )
        .unwrap();
        let profile = VisionProviderConfig {
            base_url: "http://127.0.0.1:1234/v1".into(),
            model: "local-model".into(),
            api_key_env: None,
        };
        upsert_vision_platform(
            &path,
            "http://127.0.0.1:9100/vision",
            "BOBBY_VISION_TOKEN",
            "lmstudio",
            &profile,
        )
        .unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("host = \"127.0.0.1\""));
        assert!(text.contains("[vision.providers.lmstudio]"));
        assert!(text.contains("[nodes.vision]"));
        assert!(text.contains("kind = \"vision\""));
        let loaded = AppConfig::load(&path).unwrap();
        assert_eq!(loaded.vision.provider.as_deref(), Some("lmstudio"));
        assert!(loaded.vision.endpoint_url.is_none());
        assert_eq!(
            loaded.nodes.get("vision").map(|n| n.endpoint_url.as_str()),
            Some("http://127.0.0.1:9100/vision")
        );
    }

    #[test]
    fn upsert_rejects_non_table_vision_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "vision = \"not-a-table\"\n").unwrap();
        let profile = VisionProviderConfig {
            base_url: "http://127.0.0.1:1234/v1".into(),
            model: "local-model".into(),
            api_key_env: None,
        };
        let err = upsert_vision_platform(
            &path,
            "http://127.0.0.1:9100/vision",
            "BOBBY_VISION_TOKEN",
            "lmstudio",
            &profile,
        )
        .expect_err("non-table vision must fail");
        assert!(err.to_string().contains("table"));
    }

    #[test]
    fn install_state_turns_node_off_and_back_on_without_losing_profile() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let profile = VisionProviderConfig {
            base_url: "http://127.0.0.1:11434/v1".into(),
            model: "llava".into(),
            api_key_env: None,
        };

        set_vision_install_state(
            &path,
            false,
            "ollama",
            &profile,
            None,
            true,
            Path::new("train"),
        )
        .unwrap();
        let off = AppConfig::load(&path).unwrap();
        assert!(!off.nodes.contains_key("vision"));
        assert_eq!(off.vision.provider.as_deref(), Some("ollama"));
        assert_eq!(off.vision.selected_provider().unwrap().1.model, "llava");
        assert!(off.vision.collect_training_data);
        assert_eq!(off.vision.training_data_dir, Path::new("train"));

        set_vision_install_state(
            &path,
            true,
            "ollama",
            &profile,
            None,
            false,
            Path::new("data/vision"),
        )
        .unwrap();
        let on = AppConfig::load(&path).unwrap();
        assert!(on.nodes.contains_key("vision"));
        assert_eq!(on.vision.provider.as_deref(), Some("ollama"));
        assert!(!on.vision.collect_training_data);
    }

    #[test]
    fn ensure_loopback_vision_defaults_fills_missing_fields_only() {
        let mut config = VisionConfig {
            endpoint_url: Some("http://custom/vision".into()),
            token_env: None,
            ..VisionConfig::default()
        };
        ensure_loopback_vision_defaults(&mut config);
        assert_eq!(config.endpoint_url.as_deref(), Some("http://custom/vision"));
        assert_eq!(config.token_env.as_deref(), Some("BOBBY_VISION_TOKEN"));

        let mut empty = VisionConfig::default();
        ensure_loopback_vision_defaults(&mut empty);
        assert_eq!(
            empty.endpoint_url.as_deref(),
            Some("http://127.0.0.1:9100/vision")
        );
        assert_eq!(empty.token_env.as_deref(), Some("BOBBY_VISION_TOKEN"));
    }
}
