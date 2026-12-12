//! Vision and named-node configuration surfaces.
//!
//! `[vision]` holds provider/ACP settings and an optional legacy HTTP endpoint.
//! `[nodes.<name>]` holds named HTTP vision nodes. Runtime merge policy lives in
//! `node_registry::NodeRegistry::from_config` — this module only owns the types.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The corpus remains disabled until a directory is configured.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum VisionCorpusMode {
    /// Backwards-compatible local diagnostics including a masked screenshot.
    #[default]
    Masked,
    /// Image-free selector records containing only projected control labels.
    Structural,
}

/// Vision-assist provider configuration. Deny by default: no endpoint means
/// vision escalation is unavailable even when sessions and tokens opt in.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VisionConfig {
    #[serde(default, alias = "endpointUrl")]
    pub endpoint_url: Option<String>,
    /// Environment variable holding the provider bearer token. The token
    /// itself is never stored in the config file.
    #[serde(default, alias = "tokenEnv")]
    pub token_env: Option<String>,
    #[serde(default = "default_vision_timeout_ms", alias = "timeoutMs")]
    pub timeout_ms: u64,
    /// Operator-set health budget for one vision propose round-trip, in
    /// milliseconds. `bobby doctor`'s vision probe warns when the measured
    /// round-trip exceeds it, and `/v1/runtime` advertises it. Unset means
    /// no budget gate — the timeout stays the only bound.
    #[serde(default, alias = "proposeBudgetMs")]
    pub propose_budget_ms: Option<u64>,
    /// Consecutive provider failures — or consecutive propose-budget
    /// violations — before `/v1/runtime` reports the provider `unhealthy`
    /// (failures) or `degraded` (budget). Report-only: vision escalation
    /// behavior is unchanged.
    #[serde(
        default = "default_health_failure_threshold",
        alias = "healthFailureThreshold"
    )]
    pub health_failure_threshold: u32,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub providers: BTreeMap<String, VisionProviderConfig>,
    #[serde(default)]
    pub backend: Option<VisionBackendKind>,
    #[serde(default)]
    pub profile: Option<String>,
    #[serde(default)]
    pub fallback_profile: Option<String>,
    #[serde(default)]
    pub acp_profiles: BTreeMap<String, VisionAcpProfile>,
    #[serde(default)]
    pub provider_profiles: BTreeMap<String, VisionDirectProfile>,
    /// Proactive candidate-grounded prefill for unresolved complete-form
    /// fields. Explicitly disable it to retain per-field live escalation.
    #[serde(default = "default_vision_prefill")]
    pub prefill: bool,
    /// Write decisions with a candidate window to `vision-corpus.jsonl`.
    /// Leave unset to disable local corpus collection.
    #[serde(default, alias = "corpusDir")]
    pub corpus_dir: Option<std::path::PathBuf>,
    #[serde(default, alias = "corpusMode")]
    pub corpus_mode: VisionCorpusMode,
    /// Browser profiles whose sessions always run with vision assist, so every
    /// escalation on them reaches the corpus. Applies while a vision provider is configured.
    #[serde(default, alias = "assistProfiles")]
    pub assist_profiles: Vec<String>,
    /// Capture masked proxy request/proposal pairs for later outcome labeling.
    /// This remains off unless the operator explicitly enables it.
    #[serde(default, alias = "collectTrainingData")]
    pub collect_training_data: bool,
    #[serde(default = "default_training_data_dir", alias = "trainingDataDir")]
    pub training_data_dir: std::path::PathBuf,
    /// Text-only vision server that answers candidate windows without a
    /// screenshot. Unset keeps every request on the selected provider.
    #[serde(default, alias = "textTier")]
    pub text_tier: Option<VisionTextTierConfig>,
    /// ONNX interactable-control detector. When set, a vision window also
    /// offers on-screen controls the page's accessibility tree does not expose,
    /// named by the text inside them (macOS). Unset detects nothing.
    #[serde(default, alias = "detectorModel")]
    pub detector_model: Option<std::path::PathBuf>,
    /// Python interpreter that runs the managed vision servers (MLX and the
    /// text tier). Unset runs `python3` from PATH.
    #[serde(default)]
    pub python: Option<std::path::PathBuf>,
    /// MLX model server URL, or `mlx-workbench` to resolve its saved Vision slot at startup.
    #[serde(default, alias = "modelServer")]
    pub model_server: Option<String>,
}

impl Default for VisionConfig {
    fn default() -> Self {
        Self {
            endpoint_url: None,
            token_env: None,
            timeout_ms: default_vision_timeout_ms(),
            propose_budget_ms: None,
            health_failure_threshold: default_health_failure_threshold(),
            provider: None,
            providers: BTreeMap::new(),
            backend: None,
            profile: None,
            fallback_profile: None,
            acp_profiles: BTreeMap::new(),
            provider_profiles: BTreeMap::new(),
            prefill: default_vision_prefill(),
            corpus_dir: None,
            corpus_mode: VisionCorpusMode::default(),
            assist_profiles: Vec::new(),
            collect_training_data: false,
            training_data_dir: default_training_data_dir(),
            text_tier: None,
            detector_model: None,
            python: None,
            model_server: None,
        }
    }
}

fn default_vision_prefill() -> bool {
    true
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum VisionBackendKind {
    Acp,
    Direct,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum VisionAuthKind {
    Advertised,
    #[serde(rename = "oauth-authorization-code")]
    OAuthAuthorizationCode,
    #[serde(rename = "oauth-device-code")]
    OAuthDeviceCode,
    Environment,
    ExistingSession,
    None,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct VisionAcpProfile {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    pub auth: VisionAuthKind,
    /// Environment set on the harness process, over the runtime's own.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Sent as `_meta` on every `session/new`; the harness reads its own keys.
    #[serde(default, skip_serializing_if = "toml::Table::is_empty")]
    pub session_meta: toml::Table,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VisionDirectProfile {
    pub kind: String,
    pub base_url: String,
    pub model: String,
    pub auth: VisionAuthKind,
    #[serde(default)]
    pub credential_handle: Option<String>,
    #[serde(default)]
    pub credential_env: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VisionProviderConfig {
    #[serde(alias = "baseUrl")]
    pub base_url: String,
    pub model: String,
    #[serde(default, alias = "apiKeyEnv")]
    pub api_key_env: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VisionTextTierConfig {
    /// Server speaking the vision wire with a text provider.
    #[serde(alias = "baseUrl")]
    pub base_url: String,
    pub model: String,
    /// Adapter directory the text model loads, when it has one.
    #[serde(default)]
    pub adapter: Option<std::path::PathBuf>,
}

#[derive(Debug, Clone, Copy)]
pub enum VisionBackendSelection<'a> {
    Acp {
        name: &'a str,
        profile: &'a VisionAcpProfile,
    },
    Direct {
        name: &'a str,
        profile: &'a VisionDirectProfile,
    },
    LegacyDirect {
        name: &'a str,
        profile: &'a VisionProviderConfig,
    },
}

impl VisionConfig {
    pub fn selected_provider(&self) -> Option<(&str, &VisionProviderConfig)> {
        let name = self.provider.as_deref()?;
        let profile = self.providers.get(name)?;
        Some((name, profile))
    }

    pub fn selected_backend(&self) -> Option<VisionBackendSelection<'_>> {
        match self.backend {
            Some(VisionBackendKind::Acp) => {
                let name = self.profile.as_deref()?;
                self.acp_profiles
                    .get(name)
                    .map(|profile| VisionBackendSelection::Acp { name, profile })
            }
            Some(VisionBackendKind::Direct) => {
                let name = self.profile.as_deref()?;
                self.provider_profiles
                    .get(name)
                    .map(|profile| VisionBackendSelection::Direct { name, profile })
            }
            None => self
                .selected_provider()
                .map(|(name, profile)| VisionBackendSelection::LegacyDirect { name, profile }),
        }
    }
}

fn default_vision_timeout_ms() -> u64 {
    15_000
}

fn default_health_failure_threshold() -> u32 {
    3
}

fn default_training_data_dir() -> std::path::PathBuf {
    "data/vision".into()
}

/// One addressable node: a separate process with a bounded contract, reached
/// over HTTP.
///
/// The privacy property comes from the node's *address*, not from trusting
/// whoever runs it: a loopback node cannot send page pixels or page text off
/// the machine, and [`NodeConfig::is_local`] is the check the runtime records.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeConfig {
    /// What contract this node speaks.
    pub kind: NodeKind,
    #[serde(alias = "endpointUrl")]
    pub endpoint_url: String,
    /// Environment variable holding the node's bearer token. The token itself
    /// is never stored in the config file.
    #[serde(default, alias = "tokenEnv")]
    pub token_env: Option<String>,
    #[serde(default = "default_vision_timeout_ms", alias = "timeoutMs")]
    pub timeout_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum NodeKind {
    /// Proposes an action from a screenshot. The `VisionAssist` contract.
    Vision,
    // No `Context` variant: retained page structure is answered in-process by
    // `page_runtime::ContextGraph`, so `kind = "context"` would reach nothing.
    // An unknown kind fails to load with the legal values named.
}

impl NodeConfig {
    /// Whether this node's address is on the local machine.
    ///
    /// An address that cannot be parsed answers `false`: callers use this to
    /// decide whether page material leaves the machine.
    pub fn is_local(&self) -> bool {
        url::Url::parse(&self.endpoint_url).is_ok_and(|url| {
            matches!(
                url.host_str(),
                Some("localhost" | "127.0.0.1" | "::1" | "[::1]")
            )
        })
    }
}
