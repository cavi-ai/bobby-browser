mod vision;
mod vision_write;

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub use vision::{
    NodeConfig, NodeKind, VisionAcpProfile, VisionAuthKind, VisionBackendKind,
    VisionBackendSelection, VisionConfig, VisionCorpusMode, VisionDirectProfile,
    VisionProviderConfig, VisionTextTierConfig,
};
pub use vision_write::{
    ensure_loopback_vision_defaults, set_success_screenshots, set_vision_install_state,
    upsert_vision_acp_profile, upsert_vision_detector_model, upsert_vision_platform,
    upsert_vision_python, upsert_vision_text_tier, ConfigWriteError,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BrowserEngineConfig {
    Firefox,
    Chromium,
    WebKit,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "camelCase")]
pub enum EnginePreferenceConfig {
    ManagedChromium,
    Exact {
        engine: BrowserEngineConfig,
        #[serde(default, rename = "profileId")]
        profile_id: Option<String>,
    },
    Prefer {
        engines: Vec<BrowserEngineConfig>,
    },
}

impl Default for EnginePreferenceConfig {
    fn default() -> Self {
        Self::Exact {
            engine: BrowserEngineConfig::Firefox,
            profile_id: None,
        }
    }
}

/// The context-store identity of a managed Chromium selection without a
/// profile id. Its browser profile stays disposable per session; only the
/// structural site memory persists, under `<context.dir>/managed-chromium`.
pub const MANAGED_CHROMIUM_CONTEXT_PROFILE: &str = "managed-chromium";

impl EnginePreferenceConfig {
    /// The durable profile identity a runtime promotes verified intent
    /// outcomes under. An exact Firefox or Chromium selection with an
    /// explicit profile id carries its own -- Chromium's also persists its
    /// user-data-dir at `<profiles_dir>/chromium/<profileId>`. Managed
    /// Chromium without a profile id remembers under
    /// [`MANAGED_CHROMIUM_CONTEXT_PROFILE`] while its browser profile stays
    /// disposable. A profile-less Firefox selection and a `prefer` list, whose
    /// engine is only picked per session, have nothing stable to key memory on.
    pub fn durable_profile_id(&self) -> Option<&str> {
        match self {
            Self::Exact {
                engine: BrowserEngineConfig::Firefox | BrowserEngineConfig::Chromium,
                profile_id: Some(profile_id),
            } => Some(profile_id.as_str()),
            Self::ManagedChromium
            | Self::Exact {
                engine: BrowserEngineConfig::Chromium,
                profile_id: None,
            } => Some(MANAGED_CHROMIUM_CONTEXT_PROFILE),
            _ => None,
        }
    }
}

/// The default shared-context store root, used when the selection carries a
/// durable profile identity but `[context].dir` is unset. `None` when the
/// platform has no config directory.
pub fn default_context_dir() -> Option<PathBuf> {
    bobby_config_dir().map(|dir| dir.join("context"))
}

/// The local scope root selected by the CLI; absent keeps existing user paths.
pub fn bobby_config_dir() -> Option<PathBuf> {
    std::env::var_os("BOBBY_BROWSER_SCOPE_DIR")
        .map(PathBuf::from)
        .or_else(|| dirs::config_dir().map(|dir| dir.join("bobby-browser")))
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserSelectionConfig {
    #[serde(default)]
    pub preference: EnginePreferenceConfig,
    #[serde(default)]
    pub firefox: Vec<FirefoxCompanionConfig>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chromium: Vec<ChromiumProfileConfig>,
}

/// A durable Chromium profile kept in its own directory instead of
/// `<profiles_dir>/chromium/<profileId>`. A Chrome already running on that
/// directory with remote debugging is attached to, not relaunched.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ChromiumProfileConfig {
    pub profile_id: String,
    pub profile_dir: PathBuf,
    /// Launch its Chrome with the system keychain and password store instead
    /// of the mock keychain. Off by default.
    #[serde(default, skip_serializing_if = "is_false")]
    pub system_keychain: bool,
    /// Ids of installed extensions whose own windows (connect, sign, approve)
    /// sessions on this profile may drive once their `executionPolicy` opts in.
    /// Empty by default. Password manager extensions are refused.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "extension_window_ids"
    )]
    pub extension_windows: Vec<String>,
}

/// Extensions that keep their own sign-in path; their windows are never driven.
pub const PASSWORD_MANAGER_EXTENSION_IDS: &[&str] = &["aeblfdkhhhdcdjpifhhbdiojplfjncoa"];

fn extension_window_ids<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error;
    let ids = Vec::<String>::deserialize(deserializer)?;
    for id in &ids {
        if id.len() != 32 || !id.bytes().all(|byte| (b'a'..=b'p').contains(&byte)) {
            return Err(D::Error::custom(format!(
                "extensionWindows entry {id:?} is not an extension id (32 letters a-p)"
            )));
        }
        if PASSWORD_MANAGER_EXTENSION_IDS.contains(&id.as_str()) {
            return Err(D::Error::custom(format!(
                "extensionWindows entry {id} is a password manager, which keeps its own sign-in path"
            )));
        }
    }
    Ok(ids)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FirefoxCompanionConfig {
    pub profile_id: String,
    pub bidi_url: String,
    pub profile_dir: PathBuf,
    pub companion_bind: String,
    pub descriptor_path: PathBuf,
    /// Attach to the existing browser without extension reload or browser restart.
    #[serde(default, skip_serializing_if = "is_false")]
    pub attachment_only: bool,
    #[serde(default = "default_companion_timeout_ms")]
    pub timeout_ms: u64,
    #[serde(default = "default_pairing_code_ttl_ms")]
    pub pairing_code_ttl_ms: u64,
    #[serde(default = "default_attachment_ttl_ms")]
    pub attachment_ttl_ms: u64,
}

fn is_false(value: &bool) -> bool {
    !*value
}

const fn default_companion_timeout_ms() -> u64 {
    5_000
}
const fn default_pairing_code_ttl_ms() -> u64 {
    300_000
}
const fn default_attachment_ttl_ms() -> u64 {
    300_000
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AppConfig {
    #[serde(default)]
    pub server: ServerConfig,
    #[serde(default)]
    pub browser: BrowserConfig,
    #[serde(default)]
    pub storage: StorageConfig,
    #[serde(default)]
    pub http: HttpConfig,
    #[serde(default)]
    pub interface: InterfaceConfig,
    #[serde(default)]
    pub observability: ObservabilityConfig,
    #[serde(default)]
    pub vision: VisionConfig,
    #[serde(default)]
    pub context: ContextConfig,
    /// Named nodes, selected per session. Absent means no node is reachable.
    #[serde(default)]
    pub nodes: std::collections::BTreeMap<String, NodeConfig>,
    #[serde(default)]
    pub cdp: CdpConfig,
    #[serde(default)]
    pub mcp: McpConfig,
    /// Secrets an agent fills into a password field by name.
    #[serde(default)]
    pub credentials: Vec<CredentialConfig>,
}

/// A `[[credentials]]` entry: `command` prints the secret, typed only into a
/// password field whose page origin is `origin`. Never set from a tool call.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CredentialConfig {
    /// The name a fill passes as `{kind: "credential", name}`.
    pub name: String,
    /// Exact origin of the field's page, such as `https://login.example.com`.
    pub origin: String,
    /// Program and arguments that print the secret on stdout.
    pub command: Vec<String>,
}

/// MCP gateway presentation settings. Nothing here is an enforcement
/// boundary -- capability gates remain the only one.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct McpConfig {
    /// Toolset phase a connection starts in: `full` (default), `explore`,
    /// `act`, `intent`, or `verify`. A narrow phase cuts the `tools/list`
    /// handshake substantially -- the full surface is ~127 KB, `explore` is
    /// ~76 KB -- which the agent would otherwise pay before its first call.
    /// Hidden tools stay callable, and the agent can widen with
    /// `toolset_select` at any time. `BOBBY_MCP_TOOLSET` overrides this.
    #[serde(default)]
    pub startup_toolset: Option<String>,
    /// Attach a viewport screenshot, at most 1280 px on its longest side, to
    /// a completed `intent_complete_form` or `intent_submit_and_verify` whose
    /// call does not set `screenshot`.
    #[serde(default)]
    pub success_screenshots: bool,
    /// More directories of `<name>.json` workflow files for `workflow_run`,
    /// searched after `<config dir>/workflows`.
    #[serde(default)]
    pub workflow_dirs: Vec<PathBuf>,
}

impl McpConfig {
    /// `BOBBY_WORKFLOW_DIR`, then `<config dir>/workflows`, then
    /// `workflow_dirs`: the first file with a name wins.
    pub fn workflow_search_dirs(&self) -> Vec<PathBuf> {
        std::env::var_os("BOBBY_WORKFLOW_DIR")
            .map(PathBuf::from)
            .into_iter()
            .chain(bobby_config_dir().map(|dir| dir.join("workflows")))
            .chain(self.workflow_dirs.iter().cloned())
            .collect()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct CdpConfig {
    pub enabled: bool,
    pub host: String,
    pub port: u16,
    /// Open a runtime page for a connecting client that holds `session:write`
    /// and `page:write` and has no session yet. CDP cannot create a session
    /// itself, so without this a connected client has nothing to drive.
    pub auto_session: bool,
}

impl Default for CdpConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            host: "127.0.0.1".to_string(),
            port: 9222,
            auto_session: true,
        }
    }
}

/// Durable shared-context-graph configuration (Spec C). The store only ever
/// opens for runtimes whose engine selection carries a durable profile
/// identity (Firefox companion); `dir` unset disables promotion entirely.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ContextConfig {
    /// Store root; profile id is appended as a subdirectory. The CLI fills
    /// `<config-dir>/bobby-browser/context` when unset.
    #[serde(default)]
    pub dir: Option<PathBuf>,
    /// Days a control record is kept without a successful verification.
    #[serde(default = "default_context_ttl_days")]
    pub ttl_days: u32,
    /// Bounded site decoding and resident structural-memory cache.
    #[serde(default)]
    pub limits: context_store::ContextLimits,
}

const fn default_context_ttl_days() -> u32 {
    90
}

#[cfg(test)]
mod context_limit_tests {
    #[test]
    fn corpus_mode_requires_an_explicit_directory_and_a_known_schema() {
        use super::{VisionConfig, VisionCorpusMode};
        let legacy: VisionConfig = toml::from_str("corpus_dir = 'local'").unwrap();
        assert_eq!(legacy.corpus_mode, VisionCorpusMode::Masked);
        let structural: VisionConfig = toml::from_str("corpus_mode = 'structural'").unwrap();
        assert_eq!(structural.corpus_mode, VisionCorpusMode::Structural);
        assert!(structural.corpus_dir.is_none());
        assert!(toml::from_str::<VisionConfig>("corpus_mode = 'raw'").is_err());
    }

    #[test]
    fn invalid_context_limits_are_rejected_before_runtime_start() {
        for field in [
            "max_file_bytes",
            "max_site_records",
            "max_resident_sites",
            "max_resident_bytes",
        ] {
            let document = format!("[context.limits]\n{field} = 0\n");
            assert!(
                super::AppConfig::from_toml_str(&document).is_err(),
                "{field}"
            );
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InterfaceConfig {
    #[serde(default = "default_max_request_bytes", alias = "maxRequestBytes")]
    pub max_request_bytes: usize,
    #[serde(default = "default_max_event_batch", alias = "maxEventBatch")]
    pub max_event_batch: usize,
    #[serde(default = "default_max_event_retention", alias = "maxEventRetention")]
    pub max_event_retention: usize,
    #[serde(default = "default_max_connections", alias = "maxConnections")]
    pub max_connections: usize,
    #[serde(
        default = "default_max_rejection_workers",
        alias = "maxRejectionWorkers"
    )]
    pub max_rejection_workers: usize,
    #[serde(default = "default_token_records_path", alias = "tokenRecordsPath")]
    pub token_records_path: PathBuf,
    #[serde(default = "default_max_principals", alias = "maxPrincipals")]
    pub max_principals: usize,
    #[serde(
        default = "default_max_in_flight_per_principal",
        alias = "maxInFlightPerPrincipal"
    )]
    pub max_in_flight_per_principal: usize,
    #[serde(
        default = "default_idle_session_ttl_secs",
        alias = "idleSessionTtlSecs"
    )]
    pub idle_session_ttl_secs: u64,
    /// Sessions that may be open at once, idle or busy; `browser.max_active`
    /// separately bounds the commands driving workers at the same time.
    #[serde(default = "default_max_sessions", alias = "maxSessions")]
    pub max_sessions: usize,
}

const fn default_max_request_bytes() -> usize {
    1024 * 1024
}

const fn default_max_event_batch() -> usize {
    256
}

const fn default_max_event_retention() -> usize {
    16_384
}

const fn default_max_connections() -> usize {
    64
}

const fn default_max_rejection_workers() -> usize {
    16
}

fn default_token_records_path() -> PathBuf {
    PathBuf::from("./data/storage/authorities.json")
}

const fn default_max_principals() -> usize {
    16
}

const fn default_max_in_flight_per_principal() -> usize {
    8
}

const fn default_idle_session_ttl_secs() -> u64 {
    1_800
}

const fn default_max_sessions() -> usize {
    64
}

impl Default for InterfaceConfig {
    fn default() -> Self {
        Self {
            max_request_bytes: default_max_request_bytes(),
            max_event_batch: default_max_event_batch(),
            max_event_retention: default_max_event_retention(),
            max_connections: default_max_connections(),
            max_rejection_workers: default_max_rejection_workers(),
            token_records_path: default_token_records_path(),
            max_principals: default_max_principals(),
            max_in_flight_per_principal: default_max_in_flight_per_principal(),
            idle_session_ttl_secs: default_idle_session_ttl_secs(),
            max_sessions: default_max_sessions(),
        }
    }
}

impl InterfaceConfig {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.max_request_bytes == 0 {
            return Err("interface max_request_bytes must be positive");
        }
        if self.max_event_batch == 0 {
            return Err("interface max_event_batch must be positive");
        }
        if self.max_event_retention == 0 {
            return Err("interface max_event_retention must be positive");
        }
        if self.max_connections == 0 {
            return Err("interface max_connections must be positive");
        }
        if self.max_rejection_workers == 0 {
            return Err("interface max_rejection_workers must be positive");
        }
        if self.token_records_path.as_os_str().is_empty() {
            return Err("interface token_records_path must not be empty");
        }
        if self.max_principals == 0 {
            return Err("interface max_principals must be positive");
        }
        if self.max_in_flight_per_principal == 0 {
            return Err("interface max_in_flight_per_principal must be positive");
        }
        if self.max_sessions == 0 {
            return Err("interface max_sessions must be positive");
        }
        Ok(())
    }
}

/// Error returned when loading or parsing an [`AppConfig`] from TOML fails.
#[derive(Debug)]
pub enum ConfigLoadError {
    /// The config file could not be read; a missing file is not an error,
    /// see [`AppConfig::load`].
    Io(std::io::Error),
    /// The file contents were not valid TOML, or did not match the
    /// [`AppConfig`] schema.
    Parse(toml::de::Error),
    /// The parsed config failed [`AppConfig::validate`].
    Invalid(&'static str),
}

impl std::fmt::Display for ConfigLoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConfigLoadError::Io(err) => write!(f, "failed to read config file: {err}"),
            ConfigLoadError::Parse(err) => write!(f, "failed to parse config file: {err}"),
            ConfigLoadError::Invalid(reason) => write!(f, "invalid config: {reason}"),
        }
    }
}

impl std::error::Error for ConfigLoadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ConfigLoadError::Io(err) => Some(err),
            ConfigLoadError::Parse(err) => Some(err),
            ConfigLoadError::Invalid(_) => None,
        }
    }
}

impl AppConfig {
    pub fn validate(&self) -> Result<(), &'static str> {
        self.interface.validate()?;
        self.context.limits.validate()?;
        if self.cdp.enabled {
            let loopback = self.cdp.host == "localhost"
                || self
                    .cdp
                    .host
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|address| address.is_loopback());
            if !loopback {
                return Err("cdp host must be loopback when enabled");
            }
            if self.cdp.port == self.server.port {
                return Err("cdp port must differ from server port when enabled");
            }
        }
        Ok(())
    }

    /// Parse an [`AppConfig`] from a TOML document and validate it.
    pub fn from_toml_str(text: &str) -> Result<Self, ConfigLoadError> {
        let config: AppConfig = toml::from_str(text).map_err(ConfigLoadError::Parse)?;
        config.validate().map_err(ConfigLoadError::Invalid)?;
        Ok(config)
    }

    /// Load an [`AppConfig`] from a TOML file at `path`.
    ///
    /// A missing file is not an error: built-in defaults ([`AppConfig::default`])
    /// are returned in that case. Any other I/O failure, parse failure, or
    /// validation failure is returned as a [`ConfigLoadError`].
    /// Loads `path`, resolving its relative storage and browser paths
    /// against the directory that holds it, so one file names the same
    /// places from any working directory. A missing file loads the defaults,
    /// anchored the same way.
    pub fn load(path: &std::path::Path) -> Result<Self, ConfigLoadError> {
        let mut config = match std::fs::read_to_string(path) {
            Ok(text) => Self::from_toml_str(&text)?,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => AppConfig::default(),
            Err(err) => return Err(ConfigLoadError::Io(err)),
        };
        let path = std::path::absolute(path).map_err(ConfigLoadError::Io)?;
        if let Some(base) = path.parent() {
            config.anchor_relative_paths(base);
            config
                .storage
                .journal_key_path
                .get_or_insert_with(|| base.join("journal.key"));
        }
        Ok(config)
    }

    fn anchor_relative_paths(&mut self, base: &std::path::Path) {
        let anchor = |path: &mut PathBuf| {
            if path.is_relative() {
                *path = base.join(&*path);
            }
        };
        anchor(&mut self.browser.profiles_dir);
        self.browser.upload_roots.iter_mut().for_each(anchor);
        anchor(&mut self.browser.downloads_dir);
        anchor(&mut self.browser.artifacts_dir);
        anchor(&mut self.storage.journal_path);
        anchor(&mut self.storage.checkpoints_dir);
        anchor(&mut self.storage.authority_path);
        anchor(&mut self.storage.scheduler_journal_path);
        if let Some(path) = self.storage.journal_key_path.as_mut() {
            anchor(path);
        }
        anchor(&mut self.interface.token_records_path);
        self.mcp.workflow_dirs.iter_mut().for_each(anchor);
        if let Some(dir) = self.context.dir.as_mut() {
            anchor(dir);
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct HttpConfig {
    pub allow_loopback: bool,
    pub allow_private_network: bool,
    /// Lets `navigate` open `file://` URLs, for local previews. Off by
    /// default: navigation accepts only `http`, `https` and `data` URLs.
    pub allow_file_urls: bool,
    pub max_redirects: usize,
    pub max_header_bytes: usize,
    pub max_download_bytes: usize,
    pub request_timeout_ms: u64,
    pub max_concurrent_requests: usize,
}

impl Default for HttpConfig {
    fn default() -> Self {
        Self {
            allow_loopback: false,
            allow_private_network: false,
            allow_file_urls: false,
            max_redirects: 5,
            max_header_bytes: 64 * 1024,
            max_download_bytes: 64 * 1024 * 1024,
            request_timeout_ms: 30_000,
            max_concurrent_requests: 8,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerConfig {
    pub host: String,
    pub port: u16,
    #[serde(default = "default_shutdown_timeout_ms")]
    pub shutdown_timeout_ms: u64,
}

const fn default_shutdown_timeout_ms() -> u64 {
    10_000
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".to_string(),
            port: 7777,
            shutdown_timeout_ms: default_shutdown_timeout_ms(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct BrowserConfig {
    pub executable: Option<PathBuf>,
    pub profiles_dir: PathBuf,
    pub headless: bool,
    pub max_active: usize,
    pub upload_roots: Vec<PathBuf>,
    pub downloads_dir: PathBuf,
    pub artifacts_dir: PathBuf,
    pub max_artifact_bytes: usize,
    pub max_screenshot_dimension: u32,
    pub max_js_result_bytes: usize,
    /// Upper bound, in milliseconds, on a single `EvaluateJavaScript` command's
    /// `timeout_ms`. Larger requests are clamped, not rejected, so a caller cannot
    /// pin a worker lease open indefinitely.
    pub max_js_timeout_ms: u64,
}

impl Default for BrowserConfig {
    fn default() -> Self {
        Self {
            executable: std::env::var_os("BOBBY_CHROME_EXECUTABLE")
                .filter(|value| !value.is_empty())
                .map(PathBuf::from),
            profiles_dir: PathBuf::from("./data/profiles"),
            headless: true,
            max_active: 8,
            upload_roots: vec![PathBuf::from("./data/uploads")],
            downloads_dir: PathBuf::from("./data/downloads"),
            artifacts_dir: PathBuf::from("./data/artifacts"),
            max_artifact_bytes: 8 * 1024 * 1024,
            max_screenshot_dimension: 16_384,
            max_js_result_bytes: 64 * 1024,
            max_js_timeout_ms: 30_000,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StorageConfig {
    pub journal_path: PathBuf,
    pub checkpoints_dir: PathBuf,
    pub authority_path: PathBuf,
    /// Append-only JSONL journal for the in-process task scheduler.
    #[serde(default = "default_scheduler_journal_path")]
    pub scheduler_journal_path: PathBuf,
    /// Key file that seals command journal records. `AppConfig::load` defaults
    /// it to `journal.key` beside the config file; unset leaves records plaintext.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub journal_key_path: Option<PathBuf>,
}

fn default_scheduler_journal_path() -> PathBuf {
    PathBuf::from("./data/storage/scheduler-jobs.jsonl")
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            journal_path: PathBuf::from("./data/storage/commands.jsonl"),
            checkpoints_dir: PathBuf::from("./data/storage/checkpoints"),
            authority_path: PathBuf::from("./data/storage/authority.json"),
            scheduler_journal_path: default_scheduler_journal_path(),
            journal_key_path: None,
        }
    }
}

#[cfg(test)]
mod tests {
    /// A node kind that does not exist must fail to load rather than parse
    /// into something.
    #[test]
    fn an_unknown_node_kind_is_rejected() {
        for kind in ["context", "Vision", "planner", ""] {
            let text = format!(
                "{}\n[nodes.helper]\nkind = \"{kind}\"\nendpoint_url = \"http://127.0.0.1:8081/x\"\n",
                MINIMAL_CONFIG
            );
            assert!(
                toml::from_str::<super::AppConfig>(&text).is_err(),
                "kind = {kind:?} parsed instead of being rejected"
            );
        }
    }

    #[test]
    fn a_vision_node_kind_loads() {
        let text = format!(
            "{}\n[nodes.helper]\nkind = \"vision\"\nendpoint_url = \"http://127.0.0.1:8081/x\"\n",
            MINIMAL_CONFIG
        );
        let config: super::AppConfig = toml::from_str(&text).expect("vision node loads");
        assert_eq!(config.nodes.len(), 1);
    }

    #[test]
    fn vision_prefill_defaults_on_and_explicit_false_round_trips() {
        let config = super::VisionConfig::default();
        assert!(config.prefill, "prefill must default on");
        let text = r#"
[vision]
prefill = false
"#;
        let parsed: super::AppConfig = toml::from_str(text).expect("parse prefill flag");
        assert!(!parsed.vision.prefill);
        let absent: super::AppConfig = toml::from_str("[vision]\n").expect("parse empty vision");
        assert!(absent.vision.prefill);
    }

    #[test]
    fn durable_profile_id_exists_for_every_selection_with_a_stable_engine() {
        let firefox = super::EnginePreferenceConfig::Exact {
            engine: super::BrowserEngineConfig::Firefox,
            profile_id: Some("work".to_string()),
        };
        assert_eq!(firefox.durable_profile_id(), Some("work"));
        let profile_less = super::EnginePreferenceConfig::Exact {
            engine: super::BrowserEngineConfig::Firefox,
            profile_id: None,
        };
        assert_eq!(profile_less.durable_profile_id(), None);
        let chromium = super::EnginePreferenceConfig::Exact {
            engine: super::BrowserEngineConfig::Chromium,
            profile_id: Some("work".to_string()),
        };
        assert_eq!(chromium.durable_profile_id(), Some("work"));
        // Disposable Chromium remembers under one shared identity; its
        // browser profile is still discarded per session.
        let chromium_profile_less = super::EnginePreferenceConfig::Exact {
            engine: super::BrowserEngineConfig::Chromium,
            profile_id: None,
        };
        assert_eq!(
            chromium_profile_less.durable_profile_id(),
            Some(super::MANAGED_CHROMIUM_CONTEXT_PROFILE)
        );
        assert_eq!(
            super::EnginePreferenceConfig::ManagedChromium.durable_profile_id(),
            Some(super::MANAGED_CHROMIUM_CONTEXT_PROFILE)
        );
        let prefer = super::EnginePreferenceConfig::Prefer {
            engines: vec![super::BrowserEngineConfig::Chromium],
        };
        assert_eq!(prefer.durable_profile_id(), None);
    }

    #[test]
    fn vision_propose_budget_defaults_unset_and_parses() {
        let config = super::VisionConfig::default();
        assert_eq!(config.propose_budget_ms, None);
        let parsed: super::AppConfig =
            toml::from_str("[vision]\npropose_budget_ms = 1500\n").expect("parse propose budget");
        assert_eq!(parsed.vision.propose_budget_ms, Some(1500));
        let aliased: super::AppConfig =
            toml::from_str("[vision]\nproposeBudgetMs = 1500\n").expect("parse camelCase alias");
        assert_eq!(aliased.vision.propose_budget_ms, Some(1500));
    }

    #[test]
    fn vision_health_failure_threshold_defaults_and_parses() {
        let config = super::VisionConfig::default();
        assert_eq!(config.health_failure_threshold, 3);
        let parsed: super::AppConfig =
            toml::from_str("[vision]\nhealth_failure_threshold = 5\n").expect("parse threshold");
        assert_eq!(parsed.vision.health_failure_threshold, 5);
        let aliased: super::AppConfig = toml::from_str("[vision]\nhealthFailureThreshold = 5\n")
            .expect("parse camelCase alias");
        assert_eq!(aliased.vision.health_failure_threshold, 5);
    }

    #[test]
    fn observability_slo_defaults_unset_and_parses() {
        let config = super::ObservabilityConfig::default();
        assert_eq!(config.slo, super::SloConfig::default());
        let parsed: super::AppConfig = toml::from_str(
            "[observability.slo]\nvision_max_failure_rate = 0.25\nvision_min_acceptance_rate = 0.5\n",
        )
        .expect("parse slo");
        assert_eq!(parsed.observability.slo.vision_max_failure_rate, Some(0.25));
        assert_eq!(
            parsed.observability.slo.vision_min_acceptance_rate,
            Some(0.5)
        );
        let aliased: super::AppConfig =
            toml::from_str("[observability.slo]\nvisionMaxFailureRate = 0.25\n")
                .expect("parse camelCase slo");
        assert_eq!(
            aliased.observability.slo.vision_max_failure_rate,
            Some(0.25)
        );
    }

    #[test]
    fn vision_providers_table_loads_and_selects() {
        let text = r#"
[vision]
endpoint_url = "http://127.0.0.1:9100/vision"
token_env = "BOBBY_VISION_TOKEN"
provider = "lmstudio"

[vision.providers.lmstudio]
base_url = "http://127.0.0.1:1234/v1"
model = "local-model"
"#;
        let config: super::AppConfig = toml::from_str(text).expect("parse");
        let (name, profile) = config.vision.selected_provider().expect("selected");
        assert_eq!(name, "lmstudio");
        assert_eq!(profile.base_url, "http://127.0.0.1:1234/v1");
        assert_eq!(profile.model, "local-model");
        assert!(profile.api_key_env.is_none());
    }

    #[test]
    fn acp_backend_profile_loads_without_credentials() {
        let text = r#"
[vision]
backend = "acp"
profile = "codex"

[vision.acp_profiles.codex]
command = "codex"
args = ["acp"]
auth = "advertised"
"#;
        let config: super::AppConfig = toml::from_str(text).expect("parse ACP profile");
        let selected = config
            .vision
            .selected_backend()
            .expect("selected ACP backend");
        assert!(matches!(
            selected,
            super::VisionBackendSelection::Acp { name: "codex", .. }
        ));
    }

    #[test]
    fn legacy_provider_maps_to_direct_backend() {
        let text = r#"
[vision]
provider = "lmstudio"

[vision.providers.lmstudio]
base_url = "http://127.0.0.1:1234/v1"
model = "local-model"
"#;
        let config: super::AppConfig = toml::from_str(text).expect("parse legacy profile");
        let selected = config
            .vision
            .selected_backend()
            .expect("selected legacy backend");
        assert!(matches!(
            selected,
            super::VisionBackendSelection::LegacyDirect {
                name: "lmstudio",
                ..
            }
        ));
    }

    #[test]
    fn vision_provider_missing_from_table_returns_none() {
        let text = r#"
[vision]
provider = "missing"
"#;
        let config: super::AppConfig = toml::from_str(text).unwrap();
        assert!(config.vision.selected_provider().is_none());
    }

    #[test]
    fn nodes_still_load_alongside_vision_providers() {
        let text = r#"
[vision]
provider = "openai"
[vision.providers.openai]
base_url = "https://api.openai.com/v1"
model = "gpt-4o-mini"
api_key_env = "OPENAI_API_KEY"

[nodes.helper]
kind = "vision"
endpoint_url = "http://127.0.0.1:8081/x"
"#;
        let config: super::AppConfig = toml::from_str(text).unwrap();
        assert!(config.nodes.contains_key("helper"));
        assert!(config.vision.selected_provider().is_some());
    }

    const MINIMAL_CONFIG: &str = r#"
[server]
host = "127.0.0.1"
port = 7777
shutdown_timeout_ms = 1000
[browser]
profiles_dir = "p"
headless = true
max_active = 1
upload_roots = []
downloads_dir = "d"
artifacts_dir = "a"
max_artifact_bytes = 1
max_screenshot_dimension = 1
max_js_result_bytes = 1
max_js_timeout_ms = 1
[storage]
journal_path = "j"
checkpoints_dir = "c"
authority_path = "au"
scheduler_journal_path = "s"
"#;

    use super::{
        AppConfig, BrowserEngineConfig, BrowserSelectionConfig, ConfigLoadError,
        EnginePreferenceConfig, InterfaceConfig,
    };

    #[test]
    fn missing_browser_selection_defaults_to_exact_firefox_without_fallback() {
        let parsed: BrowserSelectionConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(
            parsed.preference,
            EnginePreferenceConfig::Exact {
                engine: BrowserEngineConfig::Firefox,
                profile_id: None,
            }
        );
        assert!(parsed.firefox.is_empty());
    }

    #[test]
    fn a_chromium_profile_names_its_own_directory() {
        let parsed: BrowserSelectionConfig = serde_json::from_value(serde_json::json!({
            "preference": { "mode": "exact", "engine": "chromium", "profileId": "signed-in" },
            "chromium": [{ "profileId": "signed-in", "profileDir": "/profiles/signed-in" }]
        }))
        .unwrap();
        assert_eq!(parsed.chromium[0].profile_id, "signed-in");
        assert_eq!(
            parsed.chromium[0].profile_dir,
            std::path::PathBuf::from("/profiles/signed-in")
        );
        assert!(!parsed.chromium[0].system_keychain);
        let system: BrowserSelectionConfig = serde_json::from_value(serde_json::json!({
            "chromium": [{ "profileId": "p", "profileDir": "/p", "systemKeychain": true }]
        }))
        .unwrap();
        assert!(system.chromium[0].system_keychain);
        assert!(
            serde_json::from_value::<BrowserSelectionConfig>(serde_json::json!({
                "chromium": [{ "profileId": "signed-in", "profileDir": "/p", "port": 9222 }]
            }))
            .is_err()
        );
        let without: BrowserSelectionConfig = serde_json::from_str("{}").unwrap();
        assert!(!serde_json::to_string(&without)
            .unwrap()
            .contains("chromium"));
    }

    #[test]
    fn a_chromium_profile_lists_only_real_non_password_manager_extensions() {
        let profile = |ids: serde_json::Value| {
            serde_json::from_value::<BrowserSelectionConfig>(serde_json::json!({
                "chromium": [{ "profileId": "p", "profileDir": "/p", "extensionWindows": ids }]
            }))
        };
        let listed = profile(serde_json::json!(["mgkhaghdpkjmppcmnkfdedceidnbemnm"])).unwrap();
        assert_eq!(
            listed.chromium[0].extension_windows,
            vec!["mgkhaghdpkjmppcmnkfdedceidnbemnm"]
        );
        let unlisted = profile(serde_json::json!([])).unwrap();
        assert!(!serde_json::to_string(&unlisted)
            .unwrap()
            .contains("extensionWindows"));
        let not_an_id = profile(serde_json::json!(["Wallet"])).unwrap_err();
        assert!(not_an_id.to_string().contains("not an extension id"));
        let manager =
            profile(serde_json::json!(crate::PASSWORD_MANAGER_EXTENSION_IDS)).unwrap_err();
        assert!(manager.to_string().contains("password manager"));
    }

    #[test]
    fn exact_firefox_profile_and_ordered_preferences_parse_from_config() {
        let exact: BrowserSelectionConfig = serde_json::from_value(serde_json::json!({
            "preference": { "mode": "exact", "engine": "firefox", "profileId": "profile-a" },
            "firefox": [{
                "profileId": "profile-a",
                "bidiUrl": "ws://127.0.0.1:9222/session",
                "profileDir": "/profiles/default-release",
                "companionBind": "127.0.0.1:0",
                "descriptorPath": "./data/storage/firefox-companion.json"
            }]
        }))
        .unwrap();
        assert_eq!(
            exact.preference,
            EnginePreferenceConfig::Exact {
                engine: BrowserEngineConfig::Firefox,
                profile_id: Some("profile-a".into()),
            }
        );
        assert_eq!(exact.firefox.len(), 1);

        let prefer: BrowserSelectionConfig = serde_json::from_value(serde_json::json!({
            "preference": { "mode": "prefer", "engines": ["firefox", "chromium"] }
        }))
        .unwrap();
        assert_eq!(
            prefer.preference,
            EnginePreferenceConfig::Prefer {
                engines: vec![BrowserEngineConfig::Firefox, BrowserEngineConfig::Chromium],
            }
        );
    }

    #[test]
    fn http_defaults_deny_private_destinations_and_bound_concurrency() {
        let http = AppConfig::default().http;
        assert!(!http.allow_loopback);
        assert!(!http.allow_private_network);
        assert_eq!(http.max_concurrent_requests, 8);
        assert!(http.max_redirects > 0);
        assert!(http.request_timeout_ms > 0);
    }

    #[test]
    fn interface_defaults_are_bounded_and_store_only_an_authority_record_path() {
        let config = AppConfig::default();
        let interface = config.interface;

        assert_eq!(interface.max_request_bytes, 1024 * 1024);
        assert_eq!(interface.max_event_batch, 256);
        assert_eq!(interface.max_event_retention, 16_384);
        assert_eq!(interface.max_connections, 64);
        assert_eq!(interface.max_rejection_workers, 16);
        assert_eq!(interface.max_in_flight_per_principal, 8);
        assert_eq!(interface.max_sessions, 64);
        assert_eq!(
            interface.token_records_path,
            std::path::PathBuf::from("./data/storage/authorities.json")
        );
        assert!(interface.validate().is_ok());
        assert!(!format!("{:?}", AppConfig::default())
            .to_ascii_lowercase()
            .contains("bearer"));
    }

    #[test]
    fn partial_interface_blocks_use_field_defaults_and_app_validation() {
        let baseline = AppConfig::default();
        let mut value = serde_json::to_value(&baseline).unwrap();
        value["interface"] = serde_json::json!({ "maxRequestBytes": 4096 });
        let parsed: AppConfig = serde_json::from_value(value).unwrap();

        assert_eq!(parsed.interface.max_request_bytes, 4096);
        assert_eq!(parsed.interface.max_event_batch, 256);
        assert!(parsed.validate().is_ok());

        let invalid = AppConfig {
            interface: InterfaceConfig {
                max_connections: 0,
                ..InterfaceConfig::default()
            },
            ..baseline
        };
        assert!(invalid.validate().is_err());
    }

    #[test]
    fn interface_rejects_zero_bounds_and_an_empty_authority_path() {
        for invalid in [
            InterfaceConfig {
                max_request_bytes: 0,
                ..InterfaceConfig::default()
            },
            InterfaceConfig {
                max_event_batch: 0,
                ..InterfaceConfig::default()
            },
            InterfaceConfig {
                max_event_retention: 0,
                ..InterfaceConfig::default()
            },
            InterfaceConfig {
                max_connections: 0,
                ..InterfaceConfig::default()
            },
            InterfaceConfig {
                max_rejection_workers: 0,
                ..InterfaceConfig::default()
            },
            InterfaceConfig {
                token_records_path: std::path::PathBuf::new(),
                ..InterfaceConfig::default()
            },
            InterfaceConfig {
                max_in_flight_per_principal: 0,
                ..InterfaceConfig::default()
            },
            InterfaceConfig {
                max_sessions: 0,
                ..InterfaceConfig::default()
            },
        ] {
            assert!(invalid.validate().is_err());
        }
    }

    #[test]
    fn default_includes_scheduler_journal_path() {
        let config = AppConfig::default();
        assert_eq!(
            config.storage.scheduler_journal_path,
            std::path::PathBuf::from("./data/storage/scheduler-jobs.jsonl")
        );
    }

    #[test]
    fn cdp_defaults_disabled_on_loopback_9222() {
        let cfg = AppConfig::default();
        assert!(!cfg.cdp.enabled);
        assert_eq!(cfg.cdp.host, "127.0.0.1");
        assert_eq!(cfg.cdp.port, 9222);
    }

    #[test]
    fn cdp_table_parses_from_toml() {
        let cfg = AppConfig::from_toml_str(
            r#"
            [cdp]
            enabled = true
            host = "127.0.0.1"
            port = 9333
            "#,
        )
        .expect("parse");
        assert!(cfg.cdp.enabled);
        assert_eq!(cfg.cdp.port, 9333);
    }

    #[test]
    fn enabled_cdp_rejects_non_loopback_hosts() {
        let mut config = super::AppConfig::default();
        config.cdp.enabled = true;
        config.cdp.host = "0.0.0.0".into();
        assert_eq!(
            config.validate(),
            Err("cdp host must be loopback when enabled")
        );
    }

    #[test]
    fn enabled_cdp_rejects_the_http_port() {
        let mut config = super::AppConfig::default();
        config.cdp.enabled = true;
        config.cdp.port = config.server.port;
        assert_eq!(
            config.validate(),
            Err("cdp port must differ from server port when enabled")
        );
    }

    #[test]
    fn from_toml_str_round_trips_the_default_config() {
        let text = toml::to_string(&AppConfig::default()).unwrap();
        let parsed = AppConfig::from_toml_str(&text).unwrap();
        assert_eq!(
            serde_json::to_value(&parsed).unwrap(),
            serde_json::to_value(AppConfig::default()).unwrap()
        );
    }

    #[test]
    fn from_toml_str_rejects_a_config_that_fails_validation() {
        let invalid = AppConfig {
            interface: InterfaceConfig {
                max_principals: 0,
                ..InterfaceConfig::default()
            },
            ..AppConfig::default()
        };
        let text = toml::to_string(&invalid).unwrap();

        let err = AppConfig::from_toml_str(&text).unwrap_err();
        assert!(matches!(err, ConfigLoadError::Invalid(_)));
    }

    #[test]
    fn from_toml_str_reports_malformed_toml_as_a_parse_error() {
        let err = AppConfig::from_toml_str("not valid toml === [[[").unwrap_err();
        assert!(matches!(err, ConfigLoadError::Parse(_)));
    }

    #[test]
    fn load_of_a_missing_file_returns_defaults_next_to_it() {
        let dir = std::path::Path::new("/nonexistent/definitely-not-there");
        let config = AppConfig::load(&dir.join("config.toml")).unwrap();
        let defaults = AppConfig::default();
        assert_eq!(config.server.port, defaults.server.port);
        assert_eq!(
            config.storage.journal_path,
            dir.join(&defaults.storage.journal_path)
        );
        assert_eq!(
            config.browser.profiles_dir,
            dir.join(&defaults.browser.profiles_dir)
        );
    }

    /// The same file names the same storage from any working directory.
    #[test]
    fn relative_paths_resolve_next_to_the_config_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[storage]\njournal_path = \"data/commands.jsonl\"\ncheckpoints_dir = \"/abs/checkpoints\"\nauthority_path = \"data/authority.json\"\n\n\
             [browser]\nupload_roots = [\"up\"]\n\n[context]\ndir = \"memory\"\n",
        )
        .unwrap();
        let config = AppConfig::load(&path).unwrap();
        assert_eq!(
            config.storage.journal_path,
            dir.path().join("data/commands.jsonl")
        );
        assert_eq!(
            config.storage.checkpoints_dir,
            std::path::Path::new("/abs/checkpoints")
        );
        assert_eq!(config.browser.upload_roots, vec![dir.path().join("up")]);
        assert_eq!(config.context.dir, Some(dir.path().join("memory")));
    }

    #[test]
    fn loaded_config_defaults_the_journal_key_beside_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "").unwrap();
        let config = AppConfig::load(&path).unwrap();
        assert_eq!(
            config.storage.journal_key_path,
            Some(dir.path().join("journal.key"))
        );
        assert_eq!(AppConfig::default().storage.journal_key_path, None);

        std::fs::write(
            &path,
            "[storage]\njournal_path = \"j\"\ncheckpoints_dir = \"c\"\nauthority_path = \"a\"\njournal_key_path = \"keys/j.key\"\n",
        )
        .unwrap();
        let explicit = AppConfig::load(&path).unwrap();
        assert_eq!(
            explicit.storage.journal_key_path,
            Some(dir.path().join("keys/j.key"))
        );
    }

    #[test]
    fn partial_http_section_fills_missing_fields_from_defaults() {
        let config = AppConfig::from_toml_str(
            r#"
[http]
allow_loopback = true
"#,
        )
        .expect("partial [http] must parse");
        assert!(config.http.allow_loopback);
        assert!(!config.http.allow_private_network);
        assert_eq!(config.http.max_redirects, 5);
        assert_eq!(config.http.request_timeout_ms, 30_000);
    }

    #[test]
    fn load_of_the_repo_config_toml_parses_and_validates() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config.toml");
        let config = AppConfig::load(&path).expect("repo config.toml must parse and validate");
        assert!(config.validate().is_ok());
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ObservabilityConfig {
    #[serde(default = "default_observability_level")]
    pub level: String,
    #[serde(default)]
    pub format: LogFormat,
    #[serde(default)]
    pub sink: LogSink,
    /// Operator-facing SLOs evaluated by `bobby doctor` against the runtime's
    /// operational metrics. Every objective is optional; unset means the
    /// objective is not evaluated and cannot fail a doctor run.
    #[serde(default)]
    pub slo: SloConfig,
}

/// Operator-facing SLO objectives (`[observability.slo]`). Rates are 0.0–1.0
/// fractions of attempted vision proposals.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct SloConfig {
    /// Maximum tolerated fraction of vision proposals ending `failed` or
    /// `timed_out`. Doctor fails when the observed rate exceeds it.
    #[serde(
        default,
        alias = "visionMaxFailureRate",
        skip_serializing_if = "Option::is_none"
    )]
    pub vision_max_failure_rate: Option<f64>,
    /// Minimum required fraction of vision proposals accepted. Doctor fails
    /// when the observed rate falls below it.
    #[serde(
        default,
        alias = "visionMinAcceptanceRate",
        skip_serializing_if = "Option::is_none"
    )]
    pub vision_min_acceptance_rate: Option<f64>,
}

impl Default for ObservabilityConfig {
    fn default() -> Self {
        Self {
            level: default_observability_level(),
            format: LogFormat::default(),
            sink: LogSink::default(),
            slo: SloConfig::default(),
        }
    }
}

fn default_observability_level() -> String {
    "info".to_string()
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LogFormat {
    #[default]
    Json,
    Pretty,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LogSink {
    #[default]
    Stdout,
}
