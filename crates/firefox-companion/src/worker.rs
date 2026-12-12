mod locate;
mod wait_observer;
mod web_state;
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex as TaskMutex, Weak,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use wait_observer::FirefoxWaitObserver;
use worker_pool::wait::text_matches as bounded_text_matches;

use artifact_store::ArtifactStore;
use async_trait::async_trait;
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use behavioral_engine::{
    session_pause, BehavioralConfig, BezierMouseSimulator, MousePath, ScrollAction,
    ScrollSimulator, SessionRandom, TypingSimulator,
};
use companion_core::{
    AttachmentLease, CompanionServerHandle, CompanionSessionError, PageBindingTicket,
};
use companion_protocol::{
    ActionRequest, BrowserEngine, CompanionEvent, InteractionPath, PROTOCOL_VERSION,
};
use dom_engine::{
    accessibility_candidates, rank_candidates, resolve_candidates, Candidate, CandidateState,
    ResolutionDecision, ResolutionPolicy,
};
use fingerprinting::FingerprintApplyPlan;
use fingerprinting::FingerprintConfig;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::{
    runtime::Handle,
    sync::{watch, Mutex as AsyncMutex, RwLock},
    task::JoinHandle,
};
use types::ProfileId;
use types::{
    CaptureScreenshotCommand, ClickAndWaitForDownloadCommand, ClickAndWaitForPopupCommand,
    ClickCommand, ClosePageCommand, CommandError, CommandId, ControlAction, ControlActionCommand,
    ErrorCode, ErrorLayer, EvaluateJavaScriptCommand, Evidence, FormControl, FormControlTarget,
    InspectCommand, ListPagesCommand, NavigateCommand, OpenPageCommand, PageEvidence, PageId,
    ScreenshotMode, SessionId, TargetSpec, TypeTextCommand, UploadFilesCommand, WaitUntil,
    WorkerId,
};
use url::Url;
use worker_pool::navigation_settle::{
    navigation_settle_expression, parse_settled, run_settle, ProbeStep, SettleSession,
    NAVIGATION_SETTLE_CAP,
};
use worker_pool::secret_material::page_title_evidence;
use worker_pool::{count_a11y_nodes, truncate_a11y_preorder};
use worker_pool::{BrowserWorker, WorkerFactory};

use crate::bidi::{BidiClient, BidiEvent, BidiTransport, SharedBiDiTransport};
use crate::generate_session_seed;
use crate::network_quiet::FirefoxNetworkQuiet;

const COMPANION_SANDBOX: &str = "automation-runtime-companion";

#[derive(Clone, Copy)]
enum ShadowRead {
    Element,
    Selector,
    Text,
    Value,
}

/// A page function returning the element a selector names. A selector joined
/// by " >>> " names each open shadow root's host in turn, then the element.
struct ComposedQueryFn;
impl std::fmt::Display for ComposedQueryFn {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(dom_engine::composed_query_function())
    }
}
const COMPOSED_QUERY: ComposedQueryFn = ComposedQueryFn;
/// [`COMPOSED_QUERY`] returning every element the last part matches.
struct ComposedQueryAllFn;
impl std::fmt::Display for ComposedQueryAllFn {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(dom_engine::composed_query_all_function())
    }
}
const COMPOSED_QUERY_ALL: ComposedQueryAllFn = ComposedQueryAllFn;

/// Accessibility nodes read to build intent candidates.
const CANDIDATE_MAX_NODES: u32 = 1024;
/// Visible controls in one document, read through BiDi. `owners_only` keeps
/// just the iframes a frame hop picks from, over the whole document.
fn frame_candidates_script(owners_only: bool) -> String {
    let (selector, max_nodes) = if owners_only {
        ("'iframe'", "null")
    } else {
        ("null", "4096")
    };
    format!("(()=>{{const gathered=({})(document,{{controlsOnly:true,selector:{selector},redact:true,maxNodes:{max_nodes},maxCandidates:128}});const controls=gathered.candidates.map(c=>({{css:c.css,role:c.role||'',name:c.name||'',label:c.label||'',disabled:!c.enabled,type:(c.attributes&&c.attributes.type)||''}}));const output=JSON.stringify({{truncated:gathered.truncated,controls}});return output.length<=65536?output:JSON.stringify({{truncated:true,controls:[]}});}})()", dom_engine::candidate_gather_function())
}

const DEFAULT_NAVIGATION_TIMEOUT: Duration = Duration::from_secs(30);

fn session_subscribe_params() -> Value {
    json!({"events": [
        "browsingContext.contextCreated",
        "browsingContext.contextDestroyed",
        "browsingContext.downloadWillBegin",
        "browsingContext.downloadEnd",
        "browsingContext.userPromptOpened",
        "browsingContext.domContentLoaded",
        "network.beforeRequestSent",
        "network.responseCompleted",
        "network.fetchError"
    ]})
}
const MAX_TYPE_CODEPOINTS: usize = 4_096;
const MAX_OBSERVATION_BYTES: usize = 1024 * 1024 - 64 * 1024;
const MAX_SCREENSHOT_BYTES: usize = 16 * 1024 * 1024;
const MAX_VISIBLE_TEXT_BYTES: usize = 64 * 1024;
const MAX_SANITIZED_HTML_BYTES: usize = 128 * 1024;
const MAX_CONTROL_COUNT: usize = 512;
const MAX_SELECTOR_BYTES: usize = 512;
const MAX_CONTROL_FIELD_BYTES: usize = 256;
const MAX_URL_BYTES: usize = 2 * 1024;
const MAX_TITLE_BYTES: usize = 1024;
const PAGE_BINDING_TITLE_PREFIX: &str = "automation-runtime-binding:";
pub const MAX_TRACKED_PAGES: usize = 256;
const PAGE_BINDING_RELEASE_ATTEMPTS: usize = 3;
const MAX_FRAME_PATH_DEPTH: usize = 8;
const MAX_JS_RESULT_BYTES: usize = 256 * 1024;
const MAX_JS_TIMEOUT_MS: u64 = 30_000;

use worker_pool::upload::MAX_UPLOAD_BYTES;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ExtensionObservation {
    pub url: String,
    pub title: String,
    pub visible_text: String,
    pub controls: Vec<ExtensionControl>,
    #[serde(default)]
    pub html: Option<String>,
    /// The page-side control walk stopped at a bound, so `controls` may omit
    /// visible controls.
    #[serde(default)]
    pub controls_truncated: bool,
    /// Kinds of page-derived field the companion replaced with `[redacted]`
    /// (never their values). Set by the companion, never read from the page.
    #[serde(default, skip_deserializing, skip_serializing_if = "Vec::is_empty")]
    pub redacted_fields: Vec<String>,
}

/// The outcome of an unbounded-by-count search for one target.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TargetLocation {
    pub found: bool,
    pub ambiguous: bool,
    #[serde(default)]
    pub css_path: Option<String>,
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub input_type: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub disabled: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AccessibilitySnapshot {
    pub nodes: Vec<types::AccessibilityNode>,
    pub truncated: bool,
    #[serde(default)]
    pub target_counts: Option<Vec<worker_pool::AccessibilityTargetCount>>,
    /// Frames whose documents the snapshotting content script cannot read,
    /// each left as a leaf `iframe` node; their own content scripts build them.
    #[serde(default)]
    pub remote_frames: Vec<RemoteFrame>,
    #[serde(default)]
    pub frame_path: Vec<types::SemanticTargetSegment>,
}

/// A frame of the page another content script reads: its extension frame id
/// and the hop that re-resolves its iframe element.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RemoteFrame {
    pub frame_id: u64,
    pub hop: types::SemanticTargetSegment,
    #[serde(default)]
    pub frame_path: Vec<types::SemanticTargetSegment>,
}

impl From<(Vec<types::AccessibilityNode>, bool)> for AccessibilitySnapshot {
    fn from((nodes, truncated): (Vec<types::AccessibilityNode>, bool)) -> Self {
        Self {
            nodes,
            truncated,
            target_counts: None,
            remote_frames: Vec::new(),
            frame_path: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ExtensionControl {
    pub css_path: String,
    #[serde(default)]
    pub test_id: Option<String>,
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub value: Option<String>,
    #[serde(default)]
    pub attributes: std::collections::BTreeMap<String, String>,
    pub disabled: bool,
}

#[async_trait]
pub trait ExtensionPageBinding: Send {
    fn nonce(&self) -> &str;

    async fn complete(self: Box<Self>) -> Result<(), CommandError>;
}

#[async_trait]
pub trait ExtensionObserver: Send + Sync {
    /// Read existing connection state without binding, refreshing, or sending a request.
    async fn attachment_connected(&self, _lease: &AttachmentLease) -> Option<bool> {
        None
    }

    fn operation_timeout(&self) -> Duration {
        DEFAULT_NAVIGATION_TIMEOUT
    }

    async fn begin_page_binding(
        &self,
        lease: &AttachmentLease,
        page_id: &PageId,
    ) -> Result<Box<dyn ExtensionPageBinding>, CommandError>;

    async fn observe(
        &self,
        lease: &AttachmentLease,
        page_id: &PageId,
        command: &InspectCommand,
    ) -> Result<ExtensionObservation, CommandError>;

    async fn release_page_binding(
        &self,
        lease: &AttachmentLease,
        page_id: &PageId,
    ) -> Result<(), CommandError>;

    /// Capture a compact accessibility tree for the page, or for the subtree
    /// rooted at `target` when one is given. With `include_text`, visible
    /// text outside named nodes is reported as `StaticText` leaves. Returns
    /// the tree and whether it was truncated to the node bound.
    async fn a11y_snapshot(
        &self,
        lease: &AttachmentLease,
        page_id: &PageId,
        max_nodes: u32,
        target: Option<&types::TargetSpec>,
        include_text: bool,
    ) -> Result<AccessibilitySnapshot, CommandError> {
        let _ = (lease, page_id, max_nodes, target, include_text);
        Err(driver_error(
            ErrorCode::BrowserCommandFailed,
            "accessibility snapshot is not supported by this observer",
            false,
        ))
    }

    /// The accessibility tree of a page frame whose document the page's own
    /// content script cannot read, built by that frame's content script.
    /// `frame_id` is the frame's extension id, as a snapshot's
    /// `remote_frames` reports it.
    async fn frame_a11y_snapshot(
        &self,
        lease: &AttachmentLease,
        page_id: &PageId,
        frame_id: u64,
        max_nodes: u32,
        include_text: bool,
    ) -> Result<AccessibilitySnapshot, CommandError> {
        let _ = (lease, page_id, frame_id, max_nodes, include_text);
        Err(driver_error(
            ErrorCode::BrowserCommandFailed,
            "frame accessibility snapshot is not supported by this observer",
            false,
        ))
    }

    /// Searches the whole page for the one control `target` names, past the
    /// bounds that cap `observe` and `a11y_snapshot`. Observers that cannot
    /// search report the bounded walks' truncation instead.
    async fn locate_target(
        &self,
        lease: &AttachmentLease,
        page_id: &PageId,
        target: &types::TargetSpec,
    ) -> Result<TargetLocation, CommandError> {
        let _ = (lease, page_id, target);
        Err(driver_error(
            ErrorCode::BrowserCommandFailed,
            "target location is not supported by this observer",
            false,
        ))
    }

    /// Renew a live attachment lease, returning the extended lease. Observers
    /// that cannot renew leave leases to expire at their original TTL.
    async fn renew_lease(&self, lease: &AttachmentLease) -> Result<AttachmentLease, CommandError> {
        let _ = lease;
        Err(driver_error(
            ErrorCode::BrowserCommandFailed,
            "attachment lease renewal is not supported by this observer",
            false,
        ))
    }
}

struct CompanionPageBinding {
    ticket: PageBindingTicket,
    expected_page_id: PageId,
    timeout: Duration,
}

#[async_trait]
impl ExtensionPageBinding for CompanionPageBinding {
    fn nonce(&self) -> &str {
        self.ticket.binding_nonce()
    }

    async fn complete(self: Box<Self>) -> Result<(), CommandError> {
        let grant = self
            .ticket
            .complete(self.timeout)
            .await
            .map_err(session_error)?;
        if !grant
            .pages
            .iter()
            .any(|page| page.page_id == self.expected_page_id)
        {
            return Err(driver_error(
                ErrorCode::BrowserCommandFailed,
                "page binding grant omitted the expected page ID",
                false,
            ));
        }
        Ok(())
    }
}

pub struct CompanionExtensionObserver {
    server: Arc<CompanionServerHandle>,
    timeout: Duration,
    refreshed_leases: Arc<AsyncMutex<std::collections::HashMap<ProfileId, AttachmentLease>>>,
}

impl CompanionExtensionObserver {
    pub fn new(server: Arc<CompanionServerHandle>, timeout: Duration) -> Self {
        Self {
            server,
            timeout,
            refreshed_leases: Arc::new(AsyncMutex::new(std::collections::HashMap::new())),
        }
    }

    /// The freshest attachment for this profile. After a companion re-pair
    /// the original attachment is dead; `refresh_lease` replaces it and all
    /// later dispatches use the replacement.
    async fn effective_lease(&self, lease: &AttachmentLease) -> AttachmentLease {
        self.refreshed_leases
            .lock()
            .await
            .get(&lease.profile_id)
            .cloned()
            .unwrap_or_else(|| lease.clone())
    }

    async fn refresh_lease(
        &self,
        lease: &AttachmentLease,
    ) -> Result<AttachmentLease, CompanionSessionError> {
        let grant = self.server.grant_attachment(&lease.profile_id).await?;
        let fresh = self
            .server
            .registry()
            .resolve_attachment(&grant.attachment_id)
            .await
            .map_err(|_| CompanionSessionError::GrantUnavailable)?;
        self.refreshed_leases
            .lock()
            .await
            .insert(lease.profile_id.clone(), fresh.clone());
        Ok(fresh)
    }

    /// Dispatch an action, recovering once from a stale attachment when the
    /// companion connection has cycled since the lease was issued.
    async fn dispatch_with_refresh(
        &self,
        mut action: ActionRequest,
        lease: &AttachmentLease,
    ) -> Result<CompanionEvent, CompanionSessionError> {
        let lease = self.effective_lease(lease).await;
        action.attachment_id = lease.attachment_id.clone();
        match self.server.dispatch_action(action.clone()).await {
            Err(CompanionSessionError::ConnectionClosed) => {
                // The same attachment first: a reconnecting companion
                // re-adopts its grant, and dispatch waits for that.
                match self.server.dispatch_action(action.clone()).await {
                    Err(CompanionSessionError::GrantUnavailable) => {
                        let refreshed = self.refresh_lease(&lease).await?;
                        action.attachment_id = refreshed.attachment_id;
                        self.server.dispatch_action(action).await
                    }
                    result => result,
                }
            }
            result => result,
        }
    }

    /// One `a11yTree` request: the page's frame, or the frame `input` names
    /// by `frameId`. A scoped request whose content action fails reports the
    /// target as missing.
    async fn a11y_tree(
        &self,
        lease: &AttachmentLease,
        page_id: &PageId,
        input: Value,
        scoped: bool,
        max_nodes: u32,
    ) -> Result<AccessibilitySnapshot, CommandError> {
        if lease.expires_at <= Instant::now() {
            return Err(lease_error());
        }
        let command_id = CommandId::new();
        let action = ActionRequest {
            protocol_version: PROTOCOL_VERSION,
            attachment_id: lease.attachment_id.clone(),
            command_id: command_id.clone(),
            page_id: page_id.clone(),
            operation: "a11yTree".into(),
            input,
            deadline_unix_ms: deadline_unix_ms(self.timeout),
        };
        match self
            .dispatch_with_refresh(action, lease)
            .await
            .map_err(session_error)?
        {
            CompanionEvent::ActionCompleted(result)
                if result.command_id == command_id
                    && result.interaction_path == InteractionPath::ExtensionApi =>
            {
                let snapshot: AccessibilitySnapshot = serde_json::from_value(result.output)
                    .map_err(|error| {
                        driver_error(
                            ErrorCode::BrowserCommandFailed,
                            format!("invalid extension accessibility snapshot: {error}"),
                            false,
                        )
                    })?;
                if snapshot.nodes.len() > max_nodes as usize {
                    return Err(driver_error(
                        ErrorCode::BrowserCommandFailed,
                        "extension accessibility snapshot exceeded its node bound",
                        false,
                    ));
                }
                Ok(snapshot)
            }
            CompanionEvent::ActionCompleted(_) => Err(driver_error(
                ErrorCode::BrowserCommandFailed,
                "extension accessibility snapshot returned an invalid execution path",
                false,
            )),
            CompanionEvent::ActionFailed { code, message, .. } => Err(driver_error(
                content_failure_code(
                    &code,
                    if scoped && code == "actionFailed" {
                        ErrorCode::TargetNotFound
                    } else {
                        ErrorCode::BrowserCommandFailed
                    },
                ),
                format!("extension accessibility snapshot failed ({code}): {message}"),
                false,
            )),
            _ => Err(driver_error(
                ErrorCode::BrowserCommandFailed,
                "extension returned an unexpected accessibility snapshot event",
                false,
            )),
        }
    }
}

#[async_trait]
impl ExtensionObserver for CompanionExtensionObserver {
    async fn attachment_connected(&self, lease: &AttachmentLease) -> Option<bool> {
        Some(
            self.server
                .extension_connection(&lease.profile_id)
                .await
                .is_some(),
        )
    }

    fn operation_timeout(&self) -> Duration {
        self.timeout
    }

    async fn renew_lease(&self, lease: &AttachmentLease) -> Result<AttachmentLease, CommandError> {
        let lease = self.effective_lease(lease).await;
        match self.server.renew_grant(&lease.attachment_id).await {
            Ok(grant) => self
                .server
                .registry()
                .resolve_attachment(&grant.attachment_id)
                .await
                .map_err(|error| {
                    driver_error(ErrorCode::BrowserCommandFailed, error.to_string(), true)
                }),
            Err(_) => self.refresh_lease(&lease).await.map_err(|error| {
                driver_error(ErrorCode::BrowserCommandFailed, error.to_string(), true)
            }),
        }
    }

    async fn begin_page_binding(
        &self,
        lease: &AttachmentLease,
        page_id: &PageId,
    ) -> Result<Box<dyn ExtensionPageBinding>, CommandError> {
        if lease.expires_at <= Instant::now() {
            return Err(lease_error());
        }
        let ticket = self
            .server
            .begin_page_binding(&lease.attachment_id, page_id.clone())
            .await
            .map_err(session_error)?;
        Ok(Box::new(CompanionPageBinding {
            ticket,
            expected_page_id: page_id.clone(),
            timeout: self.timeout,
        }))
    }

    async fn observe(
        &self,
        lease: &AttachmentLease,
        page_id: &PageId,
        command: &InspectCommand,
    ) -> Result<ExtensionObservation, CommandError> {
        if lease.expires_at <= Instant::now() {
            return Err(lease_error());
        }
        let command_id = CommandId::new();
        let action = ActionRequest {
            protocol_version: PROTOCOL_VERSION,
            attachment_id: lease.attachment_id.clone(),
            command_id: command_id.clone(),
            page_id: page_id.clone(),
            operation: "observe".into(),
            input: json!({
                "selector": command.selector,
                "target": command.target,
                "includeHtml": command.include_html,
            }),
            deadline_unix_ms: deadline_unix_ms(self.timeout),
        };
        match self
            .dispatch_with_refresh(action, lease)
            .await
            .map_err(session_error)?
        {
            CompanionEvent::ActionCompleted(result) => {
                if result.command_id != command_id
                    || result.interaction_path != InteractionPath::ExtensionApi
                {
                    return Err(driver_error(
                        ErrorCode::BrowserCommandFailed,
                        "extension observation returned an invalid execution path",
                        false,
                    ));
                }
                let mut observation: ExtensionObservation = serde_json::from_value(result.output)
                    .map_err(|error| {
                    driver_error(
                        ErrorCode::BrowserCommandFailed,
                        format!("invalid extension observation: {error}"),
                        false,
                    )
                })?;
                validate_observation(&mut observation)?;
                Ok(observation)
            }
            CompanionEvent::ActionFailed { code, message, .. } => Err(driver_error(
                content_failure_code(
                    &code,
                    if command.target.is_some() || command.selector.is_some() {
                        ErrorCode::TargetNotFound
                    } else {
                        ErrorCode::BrowserCommandFailed
                    },
                ),
                format!("extension observation failed ({code}): {message}"),
                false,
            )),
            _ => Err(driver_error(
                ErrorCode::BrowserCommandFailed,
                "extension returned an unexpected observation event",
                false,
            )),
        }
    }

    async fn a11y_snapshot(
        &self,
        lease: &AttachmentLease,
        page_id: &PageId,
        max_nodes: u32,
        target: Option<&types::TargetSpec>,
        include_text: bool,
    ) -> Result<AccessibilitySnapshot, CommandError> {
        let scope = match target {
            Some(target) => Some(a11y_scope_input(target)?),
            None => None,
        };
        let input = json!({"maxNodes": max_nodes, "target": scope, "includeText": include_text, "includeTargetCounts": true});
        self.a11y_tree(lease, page_id, input, target.is_some(), max_nodes)
            .await
    }

    async fn frame_a11y_snapshot(
        &self,
        lease: &AttachmentLease,
        page_id: &PageId,
        frame_id: u64,
        max_nodes: u32,
        include_text: bool,
    ) -> Result<AccessibilitySnapshot, CommandError> {
        let input =
            json!({"maxNodes": max_nodes, "frameId": frame_id, "includeText": include_text});
        self.a11y_tree(lease, page_id, input, false, max_nodes)
            .await
    }

    async fn locate_target(
        &self,
        lease: &AttachmentLease,
        page_id: &PageId,
        target: &types::TargetSpec,
    ) -> Result<TargetLocation, CommandError> {
        if lease.expires_at <= Instant::now() {
            return Err(lease_error());
        }
        let scope = a11y_scope_input(target)?;
        let command_id = CommandId::new();
        let action = ActionRequest {
            protocol_version: PROTOCOL_VERSION,
            attachment_id: lease.attachment_id.clone(),
            command_id: command_id.clone(),
            page_id: page_id.clone(),
            operation: "locateTarget".into(),
            input: json!({"target": scope}),
            deadline_unix_ms: deadline_unix_ms(self.timeout),
        };
        match self
            .dispatch_with_refresh(action, lease)
            .await
            .map_err(session_error)?
        {
            CompanionEvent::ActionCompleted(result)
                if result.command_id == command_id
                    && result.interaction_path == InteractionPath::ExtensionApi =>
            {
                serde_json::from_value(result.output).map_err(|error| {
                    driver_error(
                        ErrorCode::BrowserCommandFailed,
                        format!("invalid extension target location: {error}"),
                        false,
                    )
                })
            }
            CompanionEvent::ActionFailed { code, message, .. } => Err(driver_error(
                content_failure_code(&code, ErrorCode::BrowserCommandFailed),
                format!("extension target location failed ({code}): {message}"),
                false,
            )),
            _ => Err(driver_error(
                ErrorCode::BrowserCommandFailed,
                "extension returned an unexpected target location event",
                false,
            )),
        }
    }

    async fn release_page_binding(
        &self,
        lease: &AttachmentLease,
        page_id: &PageId,
    ) -> Result<(), CommandError> {
        self.server
            .release_page_binding(&lease.attachment_id, page_id)
            .await
            .map_err(session_error)
    }
}

pub struct FirefoxCompanionFactory {
    bidi_url: Url,
    timeout: Duration,
    profile_dir: PathBuf,
    lease: AttachmentLease,
    observer: Arc<dyn ExtensionObserver>,
    artifacts: Option<ArtifactStore>,
    upload_roots: Vec<PathBuf>,
    credentials: Vec<config::CredentialConfig>,
    downloads_dir: Option<PathBuf>,
    shared_transport: Option<BidiClient>,
}

impl FirefoxCompanionFactory {
    pub fn new(
        bidi_url: Url,
        timeout: Duration,
        profile_dir: PathBuf,
        lease: AttachmentLease,
        observer: Arc<dyn ExtensionObserver>,
    ) -> Self {
        Self {
            bidi_url,
            timeout,
            profile_dir,
            lease,
            observer,
            artifacts: None,
            upload_roots: Vec::new(),
            credentials: Vec::new(),
            downloads_dir: None,
            shared_transport: None,
        }
    }

    /// Reuse an existing profile-wide BiDi session instead of opening one per
    /// worker. Firefox's RemoteAgent accepts exactly one active WebDriver
    /// session, so multi-session runtimes must share the connection.
    pub fn with_shared_transport(mut self, client: BidiClient) -> Self {
        self.shared_transport = Some(client);
        self
    }

    pub fn with_artifacts(mut self, artifacts: ArtifactStore) -> Self {
        self.artifacts = Some(artifacts);
        self
    }

    pub fn with_upload_roots(mut self, upload_roots: Vec<PathBuf>) -> Self {
        self.upload_roots = upload_roots;
        self
    }

    /// Credentials it may fill, by name, on their configured origins.
    pub fn with_credentials(mut self, credentials: Vec<config::CredentialConfig>) -> Self {
        self.credentials = credentials;
        self
    }

    pub fn with_downloads_dir(mut self, downloads_dir: PathBuf) -> Self {
        self.downloads_dir = Some(downloads_dir);
        self
    }
}

#[async_trait]
impl WorkerFactory for FirefoxCompanionFactory {
    fn engine_feature_support(&self) -> Vec<worker_pool::EngineFeatureSupport> {
        vec![worker_pool::EngineFeatureSupport::for_engine(
            BrowserEngine::Firefox,
        )]
    }

    async fn launch(&self, session_id: &SessionId) -> Result<Arc<dyn BrowserWorker>, CommandError> {
        validate_lease(&self.lease)?;
        let transport: Arc<dyn BidiTransport> = match &self.shared_transport {
            Some(client) => Arc::new(SharedBiDiTransport::new(client.clone())),
            None => {
                Arc::new(BidiClient::connect_session(self.bidi_url.clone(), self.timeout).await?)
            }
        };
        let mut worker = FirefoxCompanionWorker::new(
            WorkerId::new(),
            self.profile_dir.clone(),
            self.lease.clone(),
            transport,
            Arc::clone(&self.observer),
        )
        .await?;
        worker.session_id = Some(session_id.clone());
        worker.artifacts = self.artifacts.clone();
        worker.upload_roots = self.upload_roots.clone();
        worker.credentials = self.credentials.clone();
        worker.downloads_dir = self.downloads_dir.clone();
        Ok(Arc::new(worker))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PageContext {
    Opening(Option<String>),
    Ready { context: String, title: String },
    Releasing { context: Option<String> },
}

struct PendingPrompt {
    prompt_type: String,
    message: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ScrollMetrics {
    needed: bool,
    current_y: f64,
    target_y: f64,
    viewport_height: f64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct FrameCandidateObservation {
    truncated: bool,
    controls: Vec<FrameCandidateControl>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct FrameCandidateControl {
    css: String,
    role: String,
    name: String,
    label: String,
    disabled: bool,
    /// An input's normalized type; empty for every other element.
    #[serde(default, rename = "type")]
    input_type: String,
}

struct FramePointerOwner {
    context: String,
    selector: String,
    ordinal: Option<usize>,
}

#[derive(Debug, Deserialize)]
struct PointerOriginBounds {
    cx: f64,
    cy: f64,
    width: f64,
    height: f64,
}

impl PointerOriginBounds {
    fn element_origin_limits(&self) -> (f64, f64, f64, f64) {
        let width = self.width.max(1.0);
        let height = self.height.max(1.0);
        let min_x = 1.0 - self.cx;
        let max_x = width - 2.0 - self.cx;
        let min_y = 1.0 - self.cy;
        let max_y = height - 2.0 - self.cy;
        (min_x, max_x, min_y, max_y)
    }
}

pub struct FirefoxCompanionWorker {
    id: WorkerId,
    profile_dir: PathBuf,
    lease: Arc<std::sync::RwLock<AttachmentLease>>,
    transport: Arc<dyn BidiTransport>,
    observer: Arc<dyn ExtensionObserver>,
    pages: Arc<RwLock<HashMap<PageId, PageContext>>>,
    page_cleanups: Arc<RwLock<HashMap<PageId, OpenPageCleanup>>>,
    pending_prompts: Arc<RwLock<HashMap<String, PendingPrompt>>>,
    har_recorder: Arc<worker_pool::HarRecorder>,
    network_quiet: Arc<AsyncMutex<FirefoxNetworkQuiet>>,
    redacted_fields: TaskMutex<BTreeSet<String>>,
    closed: AtomicBool,
    lifecycle: AsyncMutex<()>,
    shutdown: Arc<WorkerShutdown>,
    cleanup_failure: Arc<TaskMutex<Option<CommandError>>>,
    cleanup_task: Arc<TaskMutex<Option<JoinHandle<()>>>>,
    renewal_task: Arc<TaskMutex<Option<JoinHandle<()>>>>,
    session_id: Option<SessionId>,
    artifacts: Option<ArtifactStore>,
    upload_roots: Vec<PathBuf>,
    credentials: Vec<config::CredentialConfig>,
    downloads_dir: Option<PathBuf>,
    session_random: TaskMutex<SessionRandom>,
    upload_cache: Arc<AsyncMutex<worker_pool::upload::UploadCache>>,
    mouse_simulator: BezierMouseSimulator,
    typing_simulator: TypingSimulator,
    scroll_simulator: ScrollSimulator,
    session_jitter: Duration,
    fingerprint: TaskMutex<FingerprintConfig>,
    fingerprint_enabled: AtomicBool,
    /// Whether input is synthesized through `behavioral-engine` rather than
    /// driven directly. Deny-by-default: `PageRuntime` writes the session's
    /// `ExecutionPolicy.humanize` onto every lease, so a session that did not
    /// opt in never gets synthesized timing.
    humanization_enabled: AtomicBool,
    fingerprint_preload_script: TaskMutex<Option<String>>,
}

struct WorkerShutdown {
    started: AtomicBool,
    result: watch::Sender<Option<Result<(), CommandError>>>,
    runtime: Handle,
}

#[derive(Clone)]
struct WorkerShutdownResources {
    transport: Arc<dyn BidiTransport>,
    observer: Arc<dyn ExtensionObserver>,
    pages: Arc<RwLock<HashMap<PageId, PageContext>>>,
    page_cleanups: Arc<RwLock<HashMap<PageId, OpenPageCleanup>>>,
    cleanup_failure: Arc<TaskMutex<Option<CommandError>>>,
    cleanup_task: Arc<TaskMutex<Option<JoinHandle<()>>>>,
    renewal_task: Arc<TaskMutex<Option<JoinHandle<()>>>>,
    upload_cache: Arc<AsyncMutex<worker_pool::upload::UploadCache>>,
}

#[derive(Clone)]
struct PageOpenResources {
    lease: AttachmentLease,
    transport: Arc<dyn BidiTransport>,
    observer: Arc<dyn ExtensionObserver>,
    pages: Arc<RwLock<HashMap<PageId, PageContext>>>,
    page_cleanups: Weak<RwLock<HashMap<PageId, OpenPageCleanup>>>,
    cleanup_timeout: Duration,
}

struct CallerCancellation {
    cancelled: Arc<AtomicBool>,
    armed: bool,
}

impl CallerCancellation {
    fn new(cancelled: Arc<AtomicBool>) -> Self {
        Self {
            cancelled,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for CallerCancellation {
    fn drop(&mut self) {
        if self.armed {
            self.cancelled.store(true, Ordering::Release);
        }
    }
}

#[derive(Clone)]
struct OpenPageCleanup {
    resources: PageOpenResources,
    page_id: PageId,
    details: Arc<TaskMutex<OpenPageCleanupDetails>>,
    cancelled: Arc<AtomicBool>,
    execution: Arc<OpenPageCleanupExecution>,
}

#[derive(Clone, Default)]
struct OpenPageCleanupDetails {
    context: Option<String>,
    original_title: Option<String>,
    binding_started: bool,
    exposed: bool,
    opening_settled: bool,
}

struct OpenPageCleanupExecution {
    run: AsyncMutex<()>,
    stage: AtomicUsize,
    failures: TaskMutex<Vec<String>>,
}

const CLEANUP_RESTORE_DONE: usize = 1 << 0;
const CLEANUP_CLOSE_DONE: usize = 1 << 1;
const CLEANUP_MAPPING_DONE: usize = 1 << 2;
const CLEANUP_BINDING_DONE: usize = 1 << 3;
const CLEANUP_REGISTRY_DONE: usize = 1 << 4;
const CLEANUP_ACTIONS_DONE: usize =
    CLEANUP_RESTORE_DONE | CLEANUP_CLOSE_DONE | CLEANUP_MAPPING_DONE | CLEANUP_BINDING_DONE;

impl OpenPageCleanup {
    fn new(resources: PageOpenResources, page_id: PageId, cancelled: Arc<AtomicBool>) -> Self {
        Self {
            resources,
            page_id,
            details: Arc::new(TaskMutex::new(OpenPageCleanupDetails::default())),
            cancelled,
            execution: Arc::new(OpenPageCleanupExecution {
                run: AsyncMutex::new(()),
                stage: AtomicUsize::new(0),
                failures: TaskMutex::new(Vec::new()),
            }),
        }
    }

    async fn run(&self) -> Vec<String> {
        let _run = self.execution.run.lock().await;
        self.run_locked(true).await
    }

    async fn run_destroyed(&self) -> Vec<String> {
        let _run = self.execution.run.lock().await;
        if self.details().exposed {
            self.execution
                .stage
                .fetch_or(CLEANUP_RESTORE_DONE | CLEANUP_CLOSE_DONE, Ordering::AcqRel);
        }
        self.run_locked(false).await
    }

    async fn run_locked(&self, include_context: bool) -> Vec<String> {
        if include_context
            && self.execution.stage.load(Ordering::Acquire) & CLEANUP_RESTORE_DONE == 0
        {
            let details = self.details();
            if let (Some(context), Some(title)) = (details.context, details.original_title) {
                let restored = tokio::time::timeout(
                    self.resources.cleanup_timeout,
                    restore_context_title(&self.resources.transport, &context, &title),
                )
                .await;
                if let Err(error) = restored.unwrap_or_else(|_| {
                    Err(cleanup_deadline_error("restoring the original page title"))
                }) {
                    self.record_failure(format!(
                        "restoring the original page title: {}",
                        error.message
                    ));
                }
            }
            self.execution
                .stage
                .fetch_or(CLEANUP_RESTORE_DONE, Ordering::AcqRel);
        }
        if include_context && self.execution.stage.load(Ordering::Acquire) & CLEANUP_CLOSE_DONE == 0
        {
            if let Some(context) = self.details().context {
                let closed = tokio::time::timeout(
                    self.resources.cleanup_timeout,
                    self.resources
                        .transport
                        .send("browsingContext.close", json!({"context": context})),
                )
                .await;
                if let Err(error) = closed
                    .unwrap_or_else(|_| Err(cleanup_deadline_error("closing the Firefox context")))
                {
                    self.record_failure(format!("closing the Firefox context: {}", error.message));
                }
            }
            self.execution
                .stage
                .fetch_or(CLEANUP_CLOSE_DONE, Ordering::AcqRel);
        }
        if self.execution.stage.load(Ordering::Acquire) & CLEANUP_MAPPING_DONE == 0 {
            let context = self.details().context;
            remove_page_mapping(&self.resources.pages, &self.page_id, context.as_deref()).await;
            self.execution
                .stage
                .fetch_or(CLEANUP_MAPPING_DONE, Ordering::AcqRel);
        }
        if self.execution.stage.load(Ordering::Acquire) & CLEANUP_BINDING_DONE == 0 {
            if self.details().binding_started {
                if let Err(error) = release_page_binding_with_retries(
                    &self.resources.observer,
                    &self.resources.lease,
                    &self.page_id,
                )
                .await
                {
                    self.record_failure(format!(
                        "releasing the companion page binding: {}",
                        error.message
                    ));
                }
            }
            self.execution
                .stage
                .fetch_or(CLEANUP_BINDING_DONE, Ordering::AcqRel);
        }
        let progress = self.execution.stage.load(Ordering::Acquire);
        if progress & CLEANUP_ACTIONS_DONE == CLEANUP_ACTIONS_DONE
            && progress & CLEANUP_REGISTRY_DONE == 0
            && self.details().opening_settled
        {
            if let Some(cleanups) = self.resources.page_cleanups.upgrade() {
                cleanups.write().await.remove(&self.page_id);
            }
            self.execution
                .stage
                .fetch_or(CLEANUP_REGISTRY_DONE, Ordering::AcqRel);
        }
        self.failures()
    }

    async fn binding_started(&self) {
        let _run = self.execution.run.lock().await;
        self.details
            .lock()
            .expect("open-page cleanup details mutex poisoned")
            .binding_started = true;
        self.execution
            .stage
            .fetch_and(!CLEANUP_BINDING_DONE, Ordering::AcqRel);
    }

    async fn context_created(&self, context: String) {
        let _run = self.execution.run.lock().await;
        self.details
            .lock()
            .expect("open-page cleanup details mutex poisoned")
            .context = Some(context);
        self.execution.stage.fetch_and(
            !(CLEANUP_RESTORE_DONE | CLEANUP_CLOSE_DONE),
            Ordering::AcqRel,
        );
    }

    async fn title_captured(&self, title: String) {
        let _run = self.execution.run.lock().await;
        self.details
            .lock()
            .expect("open-page cleanup details mutex poisoned")
            .original_title = Some(title);
        self.execution
            .stage
            .fetch_and(!CLEANUP_RESTORE_DONE, Ordering::AcqRel);
    }

    async fn commit_exposure(&self) -> Result<(), Vec<String>> {
        let _run = self.execution.run.lock().await;
        let details = self.details();
        let ready = self
            .resources
            .pages
            .read()
            .await
            .get(&self.page_id)
            .is_some_and(|mapped| {
                matches!(
                    (mapped, details.context.as_deref()),
                    (PageContext::Ready { context, .. }, Some(expected)) if context == expected
                )
            });
        if ready {
            let mut details = self
                .details
                .lock()
                .expect("open-page cleanup details mutex poisoned");
            details.exposed = true;
            details.opening_settled = true;
            return Ok(());
        }

        self.settle_opening();
        Err(self.run_locked(true).await)
    }

    fn settle_opening(&self) {
        self.details
            .lock()
            .expect("open-page cleanup details mutex poisoned")
            .opening_settled = true;
    }

    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    fn details(&self) -> OpenPageCleanupDetails {
        self.details
            .lock()
            .expect("open-page cleanup details mutex poisoned")
            .clone()
    }

    fn record_failure(&self, failure: String) {
        self.execution
            .failures
            .lock()
            .expect("open-page cleanup failure mutex poisoned")
            .push(failure);
    }

    fn failures(&self) -> Vec<String> {
        self.execution
            .failures
            .lock()
            .expect("open-page cleanup failure mutex poisoned")
            .clone()
    }
}

struct OpenPageGuard {
    cleanup: Option<OpenPageCleanup>,
}

impl OpenPageGuard {
    fn new(cleanup: OpenPageCleanup) -> Self {
        Self {
            cleanup: Some(cleanup),
        }
    }

    async fn binding_started(&mut self) {
        self.cleanup
            .as_ref()
            .expect("open-page cleanup is armed")
            .binding_started()
            .await;
    }

    async fn context_created(&mut self, context: String) {
        self.cleanup
            .as_ref()
            .expect("open-page cleanup is armed")
            .context_created(context)
            .await;
    }

    async fn title_captured(&mut self, title: String) {
        self.cleanup
            .as_ref()
            .expect("open-page cleanup is armed")
            .title_captured(title)
            .await;
    }

    async fn fail(mut self, mut primary: CommandError) -> CommandError {
        if let Some(cleanup) = self.cleanup.as_ref() {
            cleanup.settle_opening();
            let failures = cleanup.run().await;
            self.cleanup = None;
            if !failures.is_empty() {
                primary.message = format!(
                    "{}; cleanup failed while {}",
                    primary.message,
                    failures.join("; ")
                );
            }
        }
        primary
    }

    async fn disarm(mut self) -> Result<(), CommandError> {
        let cleanup = self.cleanup.as_ref().expect("open-page cleanup is armed");
        match cleanup.commit_exposure().await {
            Ok(()) => {
                self.cleanup = None;
                Ok(())
            }
            Err(failures) => {
                self.cleanup = None;
                let mut error = driver_error(
                    ErrorCode::BrowserCommandFailed,
                    "Firefox page was destroyed before exposure commit",
                    true,
                );
                if !failures.is_empty() {
                    error.message = format!(
                        "{}; cleanup failed while {}",
                        error.message,
                        failures.join("; ")
                    );
                }
                Err(error)
            }
        }
    }

    fn settle_opening(&self) {
        self.cleanup
            .as_ref()
            .expect("open-page cleanup is armed")
            .settle_opening();
    }
}

impl Drop for OpenPageGuard {
    fn drop(&mut self) {
        let Some(cleanup) = self.cleanup.as_ref().cloned() else {
            return;
        };
        cleanup.settle_opening();
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        runtime.spawn(async move {
            let _ = cleanup.run().await;
        });
    }
}

struct PageOpenOperation {
    resources: PageOpenResources,
    page_id: PageId,
    cancelled: Arc<AtomicBool>,
    guard: Option<OpenPageGuard>,
}

impl FirefoxCompanionWorker {
    pub fn with_upload_roots(mut self, upload_roots: Vec<PathBuf>) -> Self {
        self.upload_roots = upload_roots;
        self
    }

    /// Credentials it may fill, by name, on their configured origins.
    pub fn with_credentials(mut self, credentials: Vec<config::CredentialConfig>) -> Self {
        self.credentials = credentials;
        self
    }

    /// The origin of browsing context `context`, from the browser's own tree;
    /// page scripts cannot change it.
    async fn context_origin(&self, context: &str) -> Result<String, CommandError> {
        context_url(&self.transport, context)
            .await
            .and_then(|url| worker_pool::credentials::serialized_origin(&url))
            .ok_or_else(|| {
                driver_error(
                    ErrorCode::PolicyDenied,
                    "the field's page has no origin a credential can match",
                    false,
                )
            })
    }

    /// Puts each remote frame's subtree, built by that frame's own content
    /// script, under its `iframe` node; every target in it gains the frame's
    /// hop. `max_nodes` bounds the composed tree, kept in document order: a
    /// frame is read only while its owner is kept. Frames past `max_frames`
    /// are left out, and a frame that no longer answers stays a leaf. Returns
    /// whether anything was cut.
    async fn splice_remote_frames(
        &self,
        page_id: &PageId,
        nodes: &mut Vec<types::AccessibilityNode>,
        remote_frames: Vec<RemoteFrame>,
        max_nodes: u32,
        include_text: bool,
        max_frames: Option<usize>,
    ) -> bool {
        let mut pending: std::collections::VecDeque<_> = remote_frames.into();
        let mut visited = std::collections::BTreeSet::new();
        let mut truncated = false;
        let mut reads = 0;
        while let Some(frame) = pending.pop_front() {
            if max_frames.is_some_and(|max| reads >= max) {
                break;
            }
            let mut path = frame.frame_path;
            path.push(frame.hop);
            if path.len() > MAX_FRAME_PATH_DEPTH || !visited.insert(frame.frame_id) {
                truncated = true;
                continue;
            }
            // Nested frames queue after every top-level one, so a cut owner
            // skips only its own frame.
            if frame_node_at_path(nodes, &path).is_none() {
                truncated = true;
                continue;
            }
            reads += 1;
            let Ok(mut inner) = self
                .observer
                .frame_a11y_snapshot(
                    &self.current_lease(),
                    page_id,
                    frame.frame_id,
                    max_nodes,
                    include_text,
                )
                .await
            else {
                truncated = true;
                continue;
            };
            if count_a11y_nodes(&inner.nodes) > max_nodes as usize
                || annotate_snapshot_targets(&mut inner.nodes, inner.target_counts, max_nodes)
                    .is_err()
            {
                truncated = true;
                continue;
            }
            truncated |= inner.truncated;
            stamp_frame_path(&mut inner.nodes, &path);
            let Some(owner) = frame_node_at_path(nodes, &path) else {
                truncated = true;
                continue;
            };
            owner.children = inner.nodes;
            truncated |= truncate_a11y_preorder(nodes, max_nodes as usize);
            for mut child in inner.remote_frames {
                child.frame_path.splice(0..0, path.iter().cloned());
                pending.push_back(child);
            }
        }
        truncated
    }

    pub fn with_downloads_dir(mut self, downloads_dir: PathBuf) -> Self {
        self.downloads_dir = Some(downloads_dir);
        self
    }

    pub fn with_runtime_storage(
        mut self,
        session_id: SessionId,
        artifacts: ArtifactStore,
        downloads_dir: PathBuf,
    ) -> Self {
        self.session_id = Some(session_id);
        self.artifacts = Some(artifacts);
        self.downloads_dir = Some(downloads_dir);
        self
    }

    pub fn with_behavioral_config(mut self, config: BehavioralConfig) -> Self {
        let config = config.sanitize();
        self.mouse_simulator = BezierMouseSimulator::new(config.mouse);
        self.typing_simulator = TypingSimulator::new(config.typing);
        self.scroll_simulator = ScrollSimulator::new(config.scroll);
        self.session_jitter = config.session_jitter;
        self
    }

    pub fn with_fingerprint_config(mut self, config: FingerprintConfig) -> Self {
        self.fingerprint_enabled
            .store(config.enabled, Ordering::Relaxed);
        self.fingerprint = TaskMutex::new(config);
        self
    }

    pub fn session_seed(&self) -> u64 {
        self.session_random
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .seed()
    }

    async fn sync_fingerprint_preload(&self) -> Result<(), CommandError> {
        let enabled = self.fingerprint_enabled.load(Ordering::Relaxed);
        let existing = self
            .fingerprint_preload_script
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();

        if enabled && existing.is_some() {
            return Ok(());
        }
        if !enabled && existing.is_none() {
            return Ok(());
        }

        let host = crate::fingerprint_host::FirefoxBidiHost {
            transport: self.transport.as_ref(),
            context: None,
        };

        if let Some(script_id) = existing {
            let _ = host.remove_preload_script(&script_id).await;
            *self
                .fingerprint_preload_script
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        }

        if !enabled {
            return Ok(());
        }

        let config = {
            let mut config = self
                .fingerprint
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            config.enabled = true;
            config
        };
        let plan = match FingerprintApplyPlan::from_config(&config) {
            Ok(Some(plan)) => plan,
            Ok(None) => return Ok(()),
            Err(error) => {
                return Err(driver_error(
                    ErrorCode::BrowserCommandFailed,
                    error.to_string(),
                    false,
                ))
            }
        };
        let script_id = host.add_preload_script(&plan).await.map_err(|error| {
            driver_error(ErrorCode::BrowserCommandFailed, error.to_string(), false)
        })?;
        // Session-level UA/locale/tz (no browsing context yet). Viewport/DPR
        // require a context — see apply_fingerprint_emulation_for_context.
        let _ = host.apply_emulation_overrides(&plan).await;
        *self
            .fingerprint_preload_script
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(script_id);
        Ok(())
    }

    /// Re-apply UA/locale/tz plus `browsingContext.setViewport` for a tab.
    /// Session preload uses `context: None` so viewport never runs until here.
    async fn apply_fingerprint_emulation_for_context(
        &self,
        context: &str,
    ) -> Result<(), CommandError> {
        if !self.fingerprint_enabled.load(Ordering::Relaxed) {
            return Ok(());
        }
        let config = {
            let mut config = self
                .fingerprint
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            config.enabled = true;
            config
        };
        let plan = match FingerprintApplyPlan::from_config(&config) {
            Ok(Some(plan)) => plan,
            Ok(None) => return Ok(()),
            Err(error) => {
                return Err(driver_error(
                    ErrorCode::BrowserCommandFailed,
                    error.to_string(),
                    false,
                ))
            }
        };
        let host = crate::fingerprint_host::FirefoxBidiHost {
            transport: self.transport.as_ref(),
            context: Some(context),
        };
        let _ = host.apply_emulation_overrides(&plan).await;
        Ok(())
    }

    fn with_session_random<R>(&self, f: impl FnOnce(&mut SessionRandom) -> R) -> R {
        let mut random = self
            .session_random
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        f(&mut random)
    }

    pub async fn new(
        id: WorkerId,
        profile_dir: PathBuf,
        lease: AttachmentLease,
        transport: Arc<dyn BidiTransport>,
        observer: Arc<dyn ExtensionObserver>,
    ) -> Result<Self, CommandError> {
        validate_lease(&lease)?;
        let mut events = transport.subscribe_events().ok_or_else(|| {
            driver_error(
                ErrorCode::BrowserCommandFailed,
                "Firefox BiDi transport cannot receive subscribed context events",
                false,
            )
        })?;
        let subscription = transport
            .send("session.subscribe", session_subscribe_params())
            .await?;
        if !subscription.is_object() {
            return Err(driver_error(
                ErrorCode::BrowserCommandFailed,
                "Firefox BiDi session.subscribe result was not an object",
                false,
            ));
        }
        let pages = Arc::new(RwLock::new(HashMap::<PageId, PageContext>::new()));
        let page_cleanups = Arc::new(RwLock::new(HashMap::<PageId, OpenPageCleanup>::new()));
        let pending_prompts = Arc::new(RwLock::new(HashMap::<String, PendingPrompt>::new()));
        let cleanup_prompts = Arc::clone(&pending_prompts);
        let har_recorder = Arc::new(worker_pool::HarRecorder::default());
        let har_pending = Arc::new(RwLock::new(HashMap::<
            String,
            (Option<String>, worker_pool::HarEntry),
        >::new()));
        let har_recorder_task = Arc::clone(&har_recorder);
        let har_pending_task = Arc::clone(&har_pending);
        let network_quiet = Arc::new(AsyncMutex::new(FirefoxNetworkQuiet::default()));
        let network_quiet_task = Arc::clone(&network_quiet);
        let cleanup_pages = Arc::clone(&pages);
        let cleanup_registry = Arc::clone(&page_cleanups);
        let cleanup_transport = Arc::clone(&transport);
        let cleanup_failure = Arc::new(TaskMutex::new(None));
        let task_failure = Arc::clone(&cleanup_failure);
        let cleanup_task = Arc::new(TaskMutex::new(Some(tokio::spawn(async move {
            let mut har_limit_reported = false;
            loop {
                match events.recv().await {
                    Ok(event) if event.method == "browsingContext.contextDestroyed" => {
                        if let Some(context) = event.params.get("context").and_then(Value::as_str) {
                            network_quiet_task.lock().await.drop_context(context);
                            let removals =
                                mark_destroyed_context(&cleanup_pages, &cleanup_registry, context)
                                    .await;
                            // Releasing a page is a companion round trip; this loop keeps
                            // reading events meanwhile so none are dropped.
                            if !removals.is_empty() {
                                let failure = Arc::clone(&task_failure);
                                tokio::spawn(async move {
                                    release_removed_pages(&failure, removals).await;
                                });
                            }
                            // A prompt pending on a destroyed context can
                            // never be handled; drop it or the map grows one
                            // orphan per killed tab with an open dialog.
                            cleanup_prompts.write().await.remove(context);
                            har_pending_task
                                .write()
                                .await
                                .retain(|_, (owner, _)| owner.as_deref() != Some(context));
                        }
                    }
                    Ok(event) if event.method == "browsingContext.domContentLoaded" => {
                        network_quiet_task
                            .lock()
                            .await
                            .observe_event(&event.method, &event.params);
                    }
                    Ok(event) if event.method == "network.beforeRequestSent" => {
                        network_quiet_task
                            .lock()
                            .await
                            .observe_event(&event.method, &event.params);
                        let id = event
                            .params
                            .pointer("/request/request")
                            .and_then(Value::as_str)
                            .map(str::to_owned);
                        if let Some(id) = id {
                            let url = event
                                .params
                                .pointer("/request/url")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned();
                            let method = event
                                .params
                                .pointer("/request/method")
                                .and_then(Value::as_str)
                                .unwrap_or("GET")
                                .to_owned();
                            let mut pending = har_pending_task.write().await;
                            if pending.len() >= 512 && !pending.contains_key(&id) {
                                if !har_limit_reported {
                                    tracing::warn!(
                                        "HAR pending request limit reached; request omitted"
                                    );
                                    har_limit_reported = true;
                                }
                                continue;
                            }
                            har_limit_reported = false;
                            pending.insert(
                                id,
                                (
                                    event
                                        .params
                                        .get("context")
                                        .and_then(Value::as_str)
                                        .map(str::to_owned),
                                    worker_pool::HarEntry {
                                        url,
                                        method,
                                        status: None,
                                        status_text: None,
                                        redirect_url: None,
                                        started_unix_ms: now_unix_seconds() * 1000.0,
                                        elapsed_ms: None,
                                        transfer_bytes: None,
                                        mime_type: None,
                                        error_text: None,
                                    },
                                ),
                            );
                        }
                    }
                    Ok(event) if event.method == "network.responseCompleted" => {
                        network_quiet_task
                            .lock()
                            .await
                            .observe_event(&event.method, &event.params);
                        let id = event
                            .params
                            .pointer("/request/request")
                            .and_then(Value::as_str)
                            .map(str::to_owned);
                        if let Some(id) = id {
                            if let Some((_, mut entry)) = har_pending_task.write().await.remove(&id)
                            {
                                entry.status = event
                                    .params
                                    .pointer("/response/status")
                                    .and_then(Value::as_u64)
                                    .map(|status| status as u16);
                                entry.status_text = event
                                    .params
                                    .pointer("/response/statusText")
                                    .and_then(Value::as_str)
                                    .map(str::to_owned);
                                entry.mime_type = event
                                    .params
                                    .pointer("/response/mimeType")
                                    .and_then(Value::as_str)
                                    .map(str::to_owned);
                                entry.transfer_bytes = event
                                    .params
                                    .pointer("/response/content/size")
                                    .and_then(Value::as_u64);
                                entry.elapsed_ms = Some(0.0);
                                har_recorder_task.record(entry).await;
                            }
                        }
                    }
                    Ok(event) if event.method == "network.fetchError" => {
                        network_quiet_task
                            .lock()
                            .await
                            .observe_event(&event.method, &event.params);
                        let id = event
                            .params
                            .pointer("/request/request")
                            .and_then(Value::as_str)
                            .map(str::to_owned);
                        if let Some(id) = id {
                            if let Some((_, mut entry)) = har_pending_task.write().await.remove(&id)
                            {
                                entry.error_text = event
                                    .params
                                    .get("errorText")
                                    .and_then(Value::as_str)
                                    .map(str::to_owned);
                                har_recorder_task.record(entry).await;
                            }
                        }
                    }
                    Ok(event) if event.method == "browsingContext.userPromptOpened" => {
                        let context = event.params.get("context").and_then(Value::as_str);
                        let prompt_type = event.params.get("type").and_then(Value::as_str);
                        let message = event.params.get("message").and_then(Value::as_str);
                        if let (Some(context), Some(prompt_type), Some(message)) =
                            (context, prompt_type, message)
                        {
                            cleanup_prompts.write().await.insert(
                                context.to_owned(),
                                PendingPrompt {
                                    prompt_type: prompt_type.to_owned(),
                                    message: message.to_owned(),
                                },
                            );
                        }
                    }
                    Ok(_) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        network_quiet_task
                            .lock()
                            .await
                            .mark_tracking_lost(worker_pool::TrackingLoss::Lagged);
                        har_pending_task.write().await.clear();
                        tracing::warn!("Firefox event stream lost events; pending HAR discarded and network quiet marked uncertain");
                        let transport = Arc::clone(&cleanup_transport);
                        let pages = Arc::clone(&cleanup_pages);
                        let registry = Arc::clone(&cleanup_registry);
                        let failure = Arc::clone(&task_failure);
                        tokio::spawn(async move {
                            reconcile_contexts(&transport, &pages, &registry, &failure).await;
                        });
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        let removals = mark_all_contexts(&cleanup_pages, &cleanup_registry).await;
                        release_removed_pages(&task_failure, removals).await;
                        break;
                    }
                }
            }
        }))));
        let (shutdown_result, _) = watch::channel(None);
        let lease = Arc::new(std::sync::RwLock::new(lease));
        let renewal_task = Arc::new(TaskMutex::new(Some(tokio::spawn(renew_lease_task(
            Arc::clone(&lease),
            Arc::clone(&observer),
        )))));
        let session_seed = generate_session_seed();
        let session_random = TaskMutex::new(SessionRandom::new(session_seed));
        let behavioral_config = BehavioralConfig::default().sanitize();
        let mouse_simulator = BezierMouseSimulator::new(behavioral_config.mouse);
        let typing_simulator = TypingSimulator::new(behavioral_config.typing);
        let scroll_simulator = ScrollSimulator::new(behavioral_config.scroll);
        let session_jitter = behavioral_config.session_jitter;
        let fingerprint = FingerprintConfig::default()
            .with_session_seed(session_seed)
            .with_inject_chrome(false)
            .with_browser_flavor(fingerprinting::BrowserFlavor::Firefox);
        let fingerprint_enabled = AtomicBool::new(fingerprint.enabled);
        let humanization_enabled = AtomicBool::new(false);

        let worker = Self {
            id,
            profile_dir,
            lease,
            transport,
            observer,
            pages,
            page_cleanups,
            pending_prompts,
            har_recorder,
            network_quiet,
            redacted_fields: TaskMutex::new(BTreeSet::new()),
            closed: AtomicBool::new(false),
            lifecycle: AsyncMutex::new(()),
            shutdown: Arc::new(WorkerShutdown {
                started: AtomicBool::new(false),
                result: shutdown_result,
                runtime: Handle::current(),
            }),
            cleanup_failure,
            cleanup_task,
            renewal_task,
            session_id: None,
            artifacts: None,
            upload_roots: Vec::new(),
            credentials: Vec::new(),
            downloads_dir: None,
            session_random,
            upload_cache: Arc::new(AsyncMutex::new(worker_pool::upload::UploadCache::default())),
            mouse_simulator,
            typing_simulator,
            scroll_simulator,
            session_jitter,
            fingerprint: TaskMutex::new(fingerprint),
            fingerprint_enabled,
            humanization_enabled,
            fingerprint_preload_script: TaskMutex::new(None),
        };
        worker.sync_fingerprint_preload().await?;
        Ok(worker)
    }

    fn start_shutdown(&self) {
        if self.shutdown.started.swap(true, Ordering::AcqRel) {
            return;
        }

        self.closed.store(true, Ordering::Release);
        let resources = WorkerShutdownResources {
            transport: Arc::clone(&self.transport),
            observer: Arc::clone(&self.observer),
            pages: Arc::clone(&self.pages),
            page_cleanups: Arc::clone(&self.page_cleanups),
            cleanup_failure: Arc::clone(&self.cleanup_failure),
            cleanup_task: Arc::clone(&self.cleanup_task),
            renewal_task: Arc::clone(&self.renewal_task),
            upload_cache: Arc::clone(&self.upload_cache),
        };
        let shutdown = Arc::clone(&self.shutdown);
        let runtime = shutdown.runtime.clone();
        runtime.spawn(async move {
            let result = run_worker_shutdown(resources).await;
            shutdown.result.send_replace(Some(result));
        });
    }

    async fn wait_for_shutdown(&self) -> Result<(), CommandError> {
        let mut result = self.shutdown.result.subscribe();
        loop {
            if let Some(result) = result.borrow().clone() {
                return result;
            }
            result.changed().await.map_err(|_| {
                driver_error(
                    ErrorCode::BrowserCommandFailed,
                    "Firefox worker shutdown ended without a result",
                    false,
                )
            })?;
        }
    }

    async fn context(&self, page_id: &PageId) -> Result<String, CommandError> {
        self.ensure_active()?;
        self.pages
            .read()
            .await
            .get(page_id)
            .and_then(|context| match context {
                PageContext::Ready { context, .. } => Some(context.clone()),
                PageContext::Opening(_) | PageContext::Releasing { .. } => None,
            })
            .ok_or_else(page_missing)
    }

    async fn page_title(&self, page_id: &PageId) -> Result<String, CommandError> {
        self.pages
            .read()
            .await
            .get(page_id)
            .and_then(|context| match context {
                PageContext::Ready { title, .. } => Some(title.clone()),
                PageContext::Opening(_) | PageContext::Releasing { .. } => None,
            })
            .ok_or_else(page_missing)
    }

    fn ensure_active(&self) -> Result<(), CommandError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(driver_error(
                ErrorCode::BrowserCommandFailed,
                worker_pool::FIREFOX_WORKER_CLOSED_MESSAGE,
                false,
            ));
        }
        if let Some(error) = self
            .cleanup_failure
            .lock()
            .expect("cleanup failure mutex poisoned")
            .clone()
        {
            return Err(error);
        }
        if self.current_lease().expires_at <= Instant::now() {
            return Err(lease_error());
        }
        Ok(())
    }

    fn current_lease(&self) -> AttachmentLease {
        self.lease
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn note_redactions(&self, observation: &ExtensionObservation) {
        if observation.redacted_fields.is_empty() {
            return;
        }
        self.redacted_fields
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend(observation.redacted_fields.iter().cloned());
    }

    /// Appends one `redactedFields` diagnostic naming the page-field kinds
    /// the companion redacted since the last command finished.
    fn with_redaction_diagnostics(&self, mut evidence: Vec<Evidence>) -> Vec<Evidence> {
        let kinds = std::mem::take(
            &mut *self
                .redacted_fields
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        if !kinds.is_empty() {
            evidence.push(Evidence::Configuration {
                name: "redactedFields".into(),
                value: kinds.into_iter().collect::<Vec<_>>().join(","),
            });
        }
        evidence
    }

    fn evidence(&self, interaction_path: InteractionPath) -> Evidence {
        let lease = self.current_lease();
        Evidence::BrowserExecution {
            engine: engine_name(&lease.identity.engine).into(),
            browser_version: lease.identity.browser_version.clone(),
            profile_id: lease.profile_id.0.to_string(),
            interaction_path: interaction_path_name(interaction_path).into(),
        }
    }

    async fn reserve_page(
        &self,
        page_id: &PageId,
        cleanup: OpenPageCleanup,
    ) -> Result<(), CommandError> {
        let _lifecycle = self.lifecycle.lock().await;
        self.ensure_active()?;
        let mut pages = self.pages.write().await;
        if pages.contains_key(page_id) {
            return Err(driver_error(
                ErrorCode::InvalidRequest,
                "page ID already has a Firefox browsing context",
                false,
            ));
        }
        if pages.len() >= MAX_TRACKED_PAGES {
            return Err(driver_error(
                ErrorCode::ResourceExhausted,
                "Firefox companion page-context capacity is exhausted",
                true,
            ));
        }
        pages.insert(page_id.clone(), PageContext::Opening(None));
        self.page_cleanups
            .write()
            .await
            .insert(page_id.clone(), cleanup);
        Ok(())
    }

    async fn open_page_owned(&self, page_id: PageId) -> Result<OpenPageGuard, CommandError> {
        self.ensure_active()?;
        if !self.current_lease().capabilities.tabs {
            return Err(capability_error("tab creation"));
        }
        let resources = PageOpenResources {
            lease: self.current_lease(),
            transport: Arc::clone(&self.transport),
            observer: Arc::clone(&self.observer),
            pages: Arc::clone(&self.pages),
            page_cleanups: Arc::downgrade(&self.page_cleanups),
            cleanup_timeout: self.observer.operation_timeout(),
        };
        let cancelled = Arc::new(AtomicBool::new(false));
        let cleanup =
            OpenPageCleanup::new(resources.clone(), page_id.clone(), Arc::clone(&cancelled));
        self.reserve_page(&page_id, cleanup.clone()).await?;
        let guard = OpenPageGuard::new(cleanup);
        let mut caller_cancellation = CallerCancellation::new(Arc::clone(&cancelled));
        let operation = tokio::spawn(
            PageOpenOperation {
                resources,
                page_id,
                cancelled,
                guard: Some(guard),
            }
            .run(),
        );
        let result = match operation.await {
            Ok(result) => result,
            Err(error) => Err(driver_error(
                ErrorCode::BrowserCommandFailed,
                format!("Firefox page-opening task failed: {error}"),
                true,
            )),
        };
        caller_cancellation.disarm();
        result
    }

    async fn resolve_element(
        &self,
        context: &str,
        selector: &str,
        target_scoped: bool,
    ) -> Result<String, CommandError> {
        if selector.is_empty() {
            return Err(driver_error(
                ErrorCode::InvalidRequest,
                "native input requires a CSS selector",
                false,
            ));
        }
        let selector = serde_json::to_string(selector).map_err(|error| {
            driver_error(
                ErrorCode::InvalidRequest,
                format!("invalid native input selector: {error}"),
                false,
            )
        })?;
        let response = self
            .transport
            .send(
                "script.evaluate",
                json!({
                    "expression": format!("{COMPOSED_QUERY}({selector})"),
                    "target": {"context": context, "sandbox": COMPANION_SANDBOX},
                    "awaitPromise": false,
                    "resultOwnership": "none",
                }),
            )
            .await?;
        response
            .pointer("/result/sharedId")
            .or_else(|| response.get("sharedId"))
            .and_then(Value::as_str)
            .filter(|shared_id| !shared_id.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                driver_error(
                    if target_scoped {
                        ErrorCode::TargetNotFound
                    } else {
                        ErrorCode::NotFound
                    },
                    "native input target was not found",
                    false,
                )
            })
    }

    /// Validates `target` and descends its `frame_path`, returning the
    /// context its candidates (or direct selector) resolve against. Shared
    /// by [`Self::resolve_input_target`] and
    /// [`Self::resolve_ambiguous_wait_selectors`], which both need the same
    /// context before diverging on how they turn a target into a selector.
    async fn resolve_input_context(
        &self,
        top_context: &str,
        target: &types::TargetSpec,
    ) -> Result<String, CommandError> {
        Ok(self.resolve_input_scope(top_context, target).await?.0)
    }

    async fn resolve_input_scope(
        &self,
        top_context: &str,
        target: &types::TargetSpec,
    ) -> Result<(String, Vec<FramePointerOwner>), CommandError> {
        if target.frame_path.len() > MAX_FRAME_PATH_DEPTH {
            return Err(driver_error(
                ErrorCode::InvalidRequest,
                format!("Firefox frame path exceeds {MAX_FRAME_PATH_DEPTH} segments"),
                false,
            ));
        }
        worker_pool::validate_target_spec(target)?;
        let mut context = top_context.to_owned();
        let mut owners = Vec::new();
        for frame in &target.frame_path {
            let exact_selector = dom_engine::exact_target_selector(frame);
            let ordinal = exact_selector.as_ref().and(frame.ordinal);
            let frame_selector = if let Some(selector) = exact_selector {
                selector
            } else {
                let candidates = self.gather_bidi_context_candidates(&context, true).await?;
                // Snapshot-stamped unnamed frame hops carry an empty name.
                // Match Chromium's frame normalization before ranking.
                let normalized_frame = dom_engine::normalize_frame_hop(frame);
                match resolve_candidates(
                    &normalized_frame,
                    &candidates,
                    &ResolutionPolicy::default(),
                ) {
                    Ok(ResolutionDecision::Resolved { candidate, .. }) => {
                        candidate.css.ok_or_else(|| {
                            driver_error(
                                ErrorCode::FrameNotFound,
                                "Firefox frame has no CSS identity",
                                false,
                            )
                        })?
                    }
                    Ok(ResolutionDecision::Ambiguous { .. }) => {
                        return Err(driver_error(
                            ErrorCode::TargetAmbiguous,
                            "Firefox semantic frame is ambiguous",
                            false,
                        ))
                    }
                    Ok(ResolutionDecision::NotFound) => {
                        return Err(driver_error(
                            ErrorCode::FrameNotFound,
                            "Firefox semantic frame was not found",
                            false,
                        ))
                    }
                    Err(error) => {
                        return Err(driver_error(
                            ErrorCode::InvalidRequest,
                            error.to_string(),
                            false,
                        ))
                    }
                }
            };
            owners.push(FramePointerOwner {
                context: context.clone(),
                selector: frame_selector.clone(),
                ordinal,
            });
            context = self
                .descend_frame_context(&context, &frame_selector, ordinal)
                .await?;
        }
        Ok((context, owners))
    }

    /// Observes the page and turns its controls into semantic-resolution
    /// candidates, without choosing a match. Shared by
    /// [`Self::resolve_input_target`] and
    /// [`Self::resolve_ambiguous_wait_selectors`].
    async fn gather_input_candidates(
        &self,
        page_id: &PageId,
    ) -> Result<(Vec<Candidate>, bool), CommandError> {
        let observation = self
            .observer
            .observe(
                &self.current_lease(),
                page_id,
                &InspectCommand {
                    selector: None,
                    target: None,
                    include_html: false,
                },
            )
            .await?;
        let mut observation = observation;
        validate_observation(&mut observation)?;
        self.note_redactions(&observation);
        let truncated = observation.controls_truncated;
        let candidates = observation
            .controls
            .into_iter()
            .enumerate()
            .map(|(index, control)| {
                let text = control
                    .name
                    .clone()
                    .or_else(|| control.label.clone())
                    .or_else(|| control.value.clone())
                    .unwrap_or_default();
                Candidate {
                    id: format!("control-{index}"),
                    css: Some(control.css_path),
                    tag: None,
                    test_id: control.test_id,
                    role: control.role,
                    name: control.name,
                    label: control.label,
                    text,
                    attributes: control.attributes,
                    state: CandidateState {
                        attached: true,
                        visible: true,
                        enabled: !control.disabled,
                    },
                    frame_path: Vec::new(),
                }
            })
            .collect::<Vec<_>>();
        Ok((candidates, truncated))
    }

    /// The candidates in `context` and whether the page-side walk stopped at
    /// a bound before reaching every visible control.
    async fn gather_candidates_for_context(
        &self,
        page_id: &PageId,
        top_context: &str,
        context: &str,
    ) -> Result<(Vec<Candidate>, bool), CommandError> {
        if context == top_context {
            return self.gather_input_candidates(page_id).await;
        }
        Ok((
            self.gather_bidi_context_candidates(context, false).await?,
            false,
        ))
    }

    async fn gather_bidi_context_candidates(
        &self,
        context: &str,
        owners_only: bool,
    ) -> Result<Vec<Candidate>, CommandError> {
        let response = self
            .transport
            .send(
                "script.evaluate",
                json!({
                    "expression": frame_candidates_script(owners_only),
                    "target": {"context": context, "sandbox": COMPANION_SANDBOX},
                    "awaitPromise": false,
                    "resultOwnership": "none",
                }),
            )
            .await?;
        let value = response
            .pointer("/result/value")
            .and_then(Value::as_str)
            .filter(|value| value.len() <= 65_536)
            .ok_or_else(|| {
                driver_error(
                    ErrorCode::BrowserCommandFailed,
                    "Firefox frame observation was unavailable or oversized",
                    false,
                )
            })?;
        let observation: FrameCandidateObservation = serde_json::from_str(value).map_err(|_| {
            driver_error(
                ErrorCode::BrowserCommandFailed,
                "Firefox frame observation was invalid",
                false,
            )
        })?;
        if observation.truncated || observation.controls.len() > 128 {
            return Err(driver_error(
                ErrorCode::ResourceExhausted,
                "Firefox frame observation exceeded a safety bound",
                false,
            ));
        }
        observation
            .controls
            .into_iter()
            .enumerate()
            .map(|(index, control)| {
                if control.css.is_empty()
                    || control.css.len() > MAX_SELECTOR_BYTES
                    || [&control.role, &control.name, &control.label]
                        .iter()
                        .any(|field| {
                            field.len() > MAX_CONTROL_FIELD_BYTES
                                || !safe_frame_candidate_metadata(field)
                        })
                    || control.input_type.len() > 32
                    || !control
                        .input_type
                        .bytes()
                        .all(|byte| byte.is_ascii_lowercase() || byte == b'-')
                {
                    return Err(driver_error(
                        ErrorCode::BrowserCommandFailed,
                        "Firefox frame control exceeded a safety bound",
                        false,
                    ));
                }
                Ok(Candidate {
                    id: format!("frame-control-{index}"),
                    css: Some(control.css),
                    tag: None,
                    test_id: None,
                    role: (!control.role.is_empty()).then_some(control.role),
                    name: (!control.name.is_empty()).then_some(control.name.clone()),
                    label: (!control.label.is_empty()).then_some(control.label),
                    text: control.name,
                    attributes: (!control.input_type.is_empty())
                        .then(|| ("type".to_owned(), control.input_type))
                        .into_iter()
                        .collect(),
                    state: CandidateState {
                        attached: true,
                        visible: true,
                        enabled: !control.disabled,
                    },
                    frame_path: Vec::new(),
                })
            })
            .collect()
    }

    async fn resolve_input_target(
        &self,
        page_id: &PageId,
        top_context: &str,
        selector: &str,
        target: Option<&types::TargetSpec>,
    ) -> Result<(String, String), CommandError> {
        let (context, selector, _) = self
            .resolve_input_target_with_frames(page_id, top_context, selector, target)
            .await?;
        Ok((context, selector))
    }

    async fn resolve_input_target_with_frames(
        &self,
        page_id: &PageId,
        top_context: &str,
        selector: &str,
        target: Option<&types::TargetSpec>,
    ) -> Result<(String, String, Vec<FramePointerOwner>), CommandError> {
        let Some(target) = target else {
            return Ok((top_context.to_owned(), selector.to_owned(), Vec::new()));
        };
        let (context, owners) = self.resolve_input_scope(top_context, target).await?;
        let semantic = match dom_engine::without_control_stamp(target) {
            Some(semantic) if !self.control_stamp_held(&context, target).await? => Some(semantic),
            _ => None,
        };
        let target = semantic.as_ref().unwrap_or(target);
        if let Some(selector) =
            dom_engine::control_stamp_selector(target).filter(|_| target.shadow_path.is_empty())
        {
            return Ok((context, selector, owners));
        }
        if !target.shadow_path.is_empty() || dom_engine::is_unnamed_file_target(target) {
            let response = self
                .shadow_target_response(&context, target, ShadowRead::Selector)
                .await?;
            let selector = response
                .pointer("/result/value")
                .and_then(Value::as_str)
                .filter(|selector| !selector.is_empty() && selector.len() <= MAX_SELECTOR_BYTES)
                .ok_or_else(|| {
                    driver_error(
                        ErrorCode::BrowserCommandFailed,
                        "Firefox shadow target has no bounded CSS identity",
                        false,
                    )
                })?;
            return Ok((context, selector.to_owned(), owners));
        }
        if let Some(selector) = dom_engine::exact_target_selector(target) {
            return Ok((context, selector, owners));
        }
        let (candidates, truncated) = self
            .gather_candidates_for_context(page_id, top_context, &context)
            .await?;
        let resolution = resolve_candidates(target, &candidates, &ResolutionPolicy::default());
        if matches!(resolution, Ok(ResolutionDecision::NotFound)) {
            let located = self
                .observer
                .locate_target(&self.current_lease(), page_id, target)
                .await;
            match locate::follow_not_found(truncated, locate::answer(&located)) {
                locate::Follow::Obscured => {
                    return Err(located.expect_err("an obscured locate is an error"));
                }
                locate::Follow::Ambiguous => {
                    return Err(driver_error(
                        ErrorCode::TargetAmbiguous,
                        "Firefox semantic target is ambiguous",
                        false,
                    ))
                }
                locate::Follow::Css(css_path) => return Ok((context, css_path.to_owned(), owners)),
                locate::Follow::Unresolved => {}
            }
        }
        match resolution {
            Ok(ResolutionDecision::Resolved { candidate, .. }) => candidate
                .css
                .map(|selector| (context, selector, owners))
                .ok_or_else(|| {
                    driver_error(
                        ErrorCode::TargetDetached,
                        "resolved Firefox target has no CSS identity",
                        false,
                    )
                }),
            Ok(ResolutionDecision::Ambiguous { .. }) => Err(driver_error(
                ErrorCode::TargetAmbiguous,
                "Firefox semantic target is ambiguous",
                false,
            )),
            Ok(ResolutionDecision::NotFound) if truncated => Err(driver_error(
                ErrorCode::ResourceExhausted,
                "Firefox semantic target was not found, but the candidate set was truncated before every visible control was read; narrow the target with a CSS selector or test ID",
                false,
            )),
            Ok(ResolutionDecision::NotFound) => Err(driver_error(
                ErrorCode::TargetNotFound,
                "Firefox semantic target was not found",
                false,
            )),
            Err(error) => Err(driver_error(
                ErrorCode::InvalidRequest,
                error.to_string(),
                false,
            )),
        }
    }

    /// For a `Text`/`Value` wait whose target matches more than one Firefox
    /// candidate: returns every ranked candidate's `(context, selector)`
    /// instead of erroring with `TargetAmbiguous`, so the caller's matcher
    /// (not identity) decides which one satisfies the wait.
    async fn resolve_ambiguous_wait_selectors(
        &self,
        page_id: &PageId,
        top_context: &str,
        target: &types::TargetSpec,
    ) -> Result<Vec<(String, String)>, CommandError> {
        let context = self.resolve_input_context(top_context, target).await?;
        let (candidates, _) = self
            .gather_candidates_for_context(page_id, top_context, &context)
            .await?;
        let ranked = rank_candidates(target, &candidates, &ResolutionPolicy::default())
            .map_err(|error| driver_error(ErrorCode::InvalidRequest, error.to_string(), false))?;
        Ok(ranked
            .into_iter()
            .filter_map(|(candidate, _)| candidate.css.clone().map(|css| (context.clone(), css)))
            .collect())
    }

    /// Select one option by value or label and return the committed option
    /// value, so post-action verification compares values against values
    /// even when the caller named the option by its label.
    async fn select_option_committed(
        &self,
        page_id: &PageId,
        target: &TargetSpec,
        value: &str,
    ) -> Result<String, CommandError> {
        let context = self.context(page_id).await?;
        let (context, selector) = self
            .resolve_input_target(page_id, &context, "", Some(target))
            .await?;
        let selector = serde_json::to_string(&selector)
            .map_err(|error| driver_error(ErrorCode::InvalidRequest, error.to_string(), false))?;
        let value_json = serde_json::to_string(value)
            .map_err(|error| driver_error(ErrorCode::InvalidRequest, error.to_string(), false))?;
        let response = self.transport.send("script.evaluate", json!({
            "expression": format!("(()=>{{const el={COMPOSED_QUERY}({selector});if(!(el instanceof HTMLSelectElement)||el.multiple)return null;const wanted={value_json};const norm=s=>s.trim().toLowerCase();const byValue=[...el.options].filter(option=>option.value===wanted);const matches=byValue.length?byValue:[...el.options].filter(option=>norm(option.label)===norm(wanted)||norm(option.textContent)===norm(wanted));if(matches.length!==1||matches[0].disabled)return null;el.value=matches[0].value;el.dispatchEvent(new Event('input',{{bubbles:true}}));el.dispatchEvent(new Event('change',{{bubbles:true}}));return el.value}})()"),
            "target": {"context": context, "sandbox": COMPANION_SANDBOX},
            "awaitPromise": false,
            "resultOwnership": "none",
        })).await?;
        response
            .pointer("/result/value")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .ok_or_else(|| {
                driver_error(
                    ErrorCode::BrowserCommandFailed,
                    "Firefox select action was rejected (missing, ambiguous, or disabled option)",
                    false,
                )
            })
    }

    async fn evaluate_control_script(
        &self,
        page_id: &PageId,
        target: &TargetSpec,
        body: &str,
    ) -> Result<(), CommandError> {
        let context = self.context(page_id).await?;
        let (context, selector) = self
            .resolve_input_target(page_id, &context, "", Some(target))
            .await?;
        let selector = serde_json::to_string(&selector)
            .map_err(|error| driver_error(ErrorCode::InvalidRequest, error.to_string(), false))?;
        let response = self.transport.send("script.evaluate", json!({
            "expression": format!("(()=>{{const el={COMPOSED_QUERY}({selector});if(!el)return false;{body}el.dispatchEvent(new Event('input',{{bubbles:true}}));el.dispatchEvent(new Event('change',{{bubbles:true}}));return true}})()"),
            "target": {"context": context, "sandbox": COMPANION_SANDBOX},
            "awaitPromise": false,
            "resultOwnership": "none",
        })).await?;
        if response.pointer("/result/value").and_then(Value::as_bool) != Some(true) {
            return Err(driver_error(
                ErrorCode::BrowserCommandFailed,
                "Firefox control action was rejected",
                false,
            ));
        }
        Ok(())
    }

    /// The element `selector` finds, read as one form control the caller's
    /// `target` names; `None` when it is detached or not a form control.
    async fn describe_control(
        &self,
        context: &str,
        selector: &str,
        target: &types::FormControlTarget,
    ) -> Result<Option<FormControl>, CommandError> {
        let selector = serde_json::to_string(selector)
            .map_err(|error| driver_error(ErrorCode::InvalidRequest, error.to_string(), false))?;
        let script = worker_pool::form_control_script();
        let response = self
            .transport
            .send(
                "script.evaluate",
                json!({
                    "expression": format!("(()=>{{const el={COMPOSED_QUERY}({selector});if(!el)return null;{script}}})()"),
                    "target": {"context": context, "sandbox": COMPANION_SANDBOX},
                    "awaitPromise": false,
                    "resultOwnership": "none",
                }),
            )
            .await?;
        match response.pointer("/result/value").and_then(Value::as_str) {
            Some(encoded) => worker_pool::decode_form_control(encoded, target.clone()).map(Some),
            None => Ok(None),
        }
    }

    async fn descend_frame_context(
        &self,
        context: &str,
        selector: &str,
        ordinal: Option<usize>,
    ) -> Result<String, CommandError> {
        let selector_json = serde_json::to_string(selector)
            .map_err(|error| driver_error(ErrorCode::InvalidRequest, error.to_string(), false))?;
        let ordinal_json = serde_json::to_string(&ordinal)
            .map_err(|error| driver_error(ErrorCode::InvalidRequest, error.to_string(), false))?;
        let probe = self.transport.send("script.evaluate", json!({
            "expression": format!("(()=>{{const matches={COMPOSED_QUERY_ALL}({selector_json});const ordinal={ordinal_json};if(matches.length===0||(ordinal!==null&&ordinal>=matches.length))return 'missing';if(ordinal===null&&matches.length!==1)return 'ambiguous';const frame=matches[ordinal??0];if(!(frame instanceof HTMLIFrameElement||frame instanceof HTMLFrameElement))return 'non-frame';return `index:${{[...document.querySelectorAll('iframe,frame')].indexOf(frame)}}`;}})()"),
            "target": {"context": context, "sandbox": COMPANION_SANDBOX},
            "awaitPromise": false,
            "resultOwnership": "none",
        })).await?;
        let result = probe
            .pointer("/result/value")
            .and_then(Value::as_str)
            .unwrap_or("");
        let index = match result {
            "missing" => {
                return Err(driver_error(
                    ErrorCode::FrameNotFound,
                    "Firefox frame target was not found",
                    false,
                ))
            }
            "ambiguous" => {
                return Err(driver_error(
                    ErrorCode::TargetAmbiguous,
                    "Firefox frame target is ambiguous",
                    false,
                ))
            }
            "non-frame" => {
                return Err(driver_error(
                    ErrorCode::FrameNotFound,
                    "Firefox frame target resolved to a non-frame element",
                    false,
                ))
            }
            value => value
                .strip_prefix("index:")
                .and_then(|value| value.parse::<usize>().ok())
                .ok_or_else(|| {
                    driver_error(
                        ErrorCode::BrowserCommandFailed,
                        "Firefox frame probe returned an invalid result",
                        false,
                    )
                })?,
        };
        let tree = self
            .transport
            .send(
                "browsingContext.getTree",
                json!({"root": context, "maxDepth": 1}),
            )
            .await?;
        tree.pointer("/contexts/0/children")
            .and_then(Value::as_array)
            .and_then(|children| children.get(index))
            .and_then(|child| child.get("context"))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| {
                driver_error(
                    ErrorCode::FrameNotFound,
                    "Firefox frame has no matching child browsing context",
                    false,
                )
            })
    }

    async fn shadow_target_response(
        &self,
        context: &str,
        target: &types::TargetSpec,
        read: ShadowRead,
    ) -> Result<Value, CommandError> {
        if target.shadow_path.len() > MAX_FRAME_PATH_DEPTH {
            return Err(driver_error(
                ErrorCode::InvalidRequest,
                format!("Firefox shadow path exceeds {MAX_FRAME_PATH_DEPTH} segments"),
                false,
            ));
        }
        let hosts = target
            .shadow_path
            .iter()
            .map(|host| dom_engine::shadow_segment_descriptor(host))
            .collect::<Result<Vec<_>, _>>()?;
        // The caller already descended frame_path to obtain this context.
        let mut local_target = target.clone();
        local_target.frame_path.clear();
        let target_selector = dom_engine::shadow_segment_descriptor(&local_target)?;
        let read_values;
        let (max_matches, finish) = match read {
            ShadowRead::Selector => (
                2,
                "if(matches.length!==1)return 'target-ambiguous';const result=gather(root,{maxNodes:10000,pierceOpen:false,includeElements:true,redact:true});if(result.truncated)return 'too-many';return result.candidates.find(candidate=>candidate.element===matches[0])?.css??null;",
            ),
            ShadowRead::Element => (
                2,
                "if(matches.length!==1)return 'target-ambiguous';return matches[0];",
            ),
            ShadowRead::Text | ShadowRead::Value => {
                let expression = worker_pool::wait::bound_text_read(matches!(read, ShadowRead::Value));
                read_values = format!("return JSON.stringify(matches.map(el=>({expression})));");
                (10000, read_values.as_str())
            }
        };
        let hosts_json = serde_json::to_string(&hosts)
            .map_err(|error| driver_error(ErrorCode::InvalidRequest, error.to_string(), false))?;
        let target_json = serde_json::to_string(&target_selector)
            .map_err(|error| driver_error(ErrorCode::InvalidRequest, error.to_string(), false))?;
        let response = self.transport.send("script.evaluate", json!({
            "expression": format!("(()=>{{const gather=({});const match=({});const resolve=(root,spec,limit=2)=>match(root,spec,gather,limit);let root=document;for(const spec of {hosts_json}){{const matches=resolve(root,spec);if(matches==='too-many')return 'too-many';if(matches.length===0)return 'host-missing';if(matches.length!==1)return 'host-ambiguous';if(!matches[0].shadowRoot)return 'shadow-unavailable';root=matches[0].shadowRoot;}}const matches=resolve(root,{target_json},{max_matches});if(matches==='too-many')return 'too-many';if(matches.length===0)return 'target-missing';{finish}}})()", dom_engine::candidate_gather_function(), dom_engine::shadow_segment_function()),
            "target": {"context": context, "sandbox": COMPANION_SANDBOX},
            "awaitPromise": false,
            "resultOwnership": "none",
        })).await?;
        if let Some(error) = response
            .pointer("/result/value")
            .and_then(Value::as_str)
            .and_then(dom_engine::shadow_probe_error)
        {
            return Err(error);
        }
        Ok(response)
    }

    async fn control_stamp_held(
        &self,
        context: &str,
        target: &types::TargetSpec,
    ) -> Result<bool, CommandError> {
        match self
            .shadow_target_response(context, target, ShadowRead::Element)
            .await
        {
            Ok(_) => Ok(true),
            Err(error) if error.code == ErrorCode::TargetNotFound => Ok(false),
            Err(error) => Err(error),
        }
    }

    async fn resolve_shadow_element(
        &self,
        context: &str,
        target: &types::TargetSpec,
    ) -> Result<String, CommandError> {
        self.shadow_target_response(context, target, ShadowRead::Element)
            .await?
            .pointer("/result/sharedId")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| {
                driver_error(
                    ErrorCode::BrowserCommandFailed,
                    "Firefox shadow probe returned an invalid result",
                    false,
                )
            })
    }

    async fn read_shadow_wait_values(
        &self,
        context: &str,
        target: &types::TargetSpec,
        is_value: bool,
    ) -> Result<Vec<String>, CommandError> {
        let read = if is_value {
            ShadowRead::Value
        } else {
            ShadowRead::Text
        };
        let response = self.shadow_target_response(context, target, read).await?;
        response
            .pointer("/result/value")
            .and_then(Value::as_str)
            .and_then(|value| serde_json::from_str(value).ok())
            .ok_or_else(|| {
                driver_error(
                    ErrorCode::BrowserCommandFailed,
                    "Firefox shadow wait returned an invalid observation",
                    false,
                )
            })
    }

    async fn perform_pointer_click(
        &self,
        context: &str,
        shared_id: &str,
        mouse_path: Option<&MousePath>,
        modifiers: &[types::ClickModifier],
    ) -> Result<(), CommandError> {
        let shared_id = self.preflight_pointer_target(context, shared_id).await?;
        self.dispatch_pointer_click(context, &shared_id, mouse_path, modifiers)
            .await
    }

    /// The pointer input half of [`Self::perform_pointer_click`], for a
    /// `shared_id` that [`Self::preflight_pointer_target`] already returned.
    async fn dispatch_pointer_click(
        &self,
        context: &str,
        shared_id: &str,
        mouse_path: Option<&MousePath>,
        modifiers: &[types::ClickModifier],
    ) -> Result<(), CommandError> {
        let bounds = self.pointer_origin_bounds(context, shared_id).await?;
        let (min_x, max_x, min_y, max_y) = bounds.element_origin_limits();
        let clamped_path;
        let mouse_path = match mouse_path {
            Some(path) if !path.points.is_empty() => {
                clamped_path = path.clamp_element_origin(min_x, max_x, min_y, max_y);
                Some(&clamped_path)
            }
            other => other,
        };
        let pointer_actions = match mouse_path {
            Some(path) if !path.points.is_empty() => {
                let pointer_moves = self.pointer_moves_for_path(&path.points, shared_id);
                let mut actions_array = Vec::new();
                actions_array.extend(pointer_moves);
                let mut dwell_ms = path.hover_dwell_ms;
                let jitter_ms = self.with_session_random(|random| {
                    let config = BehavioralConfig {
                        session_jitter: self.session_jitter,
                        ..BehavioralConfig::default()
                    };
                    session_pause(random, &config).as_millis() as u64
                });
                dwell_ms = dwell_ms.saturating_add(jitter_ms / 4);
                if dwell_ms > 0 {
                    actions_array.push(serde_json::json!({
                        "type": "pause",
                        "duration": dwell_ms
                    }));
                }
                actions_array.push(serde_json::json!({"type": "pointerDown", "button": 0}));
                actions_array.push(serde_json::json!({"type": "pointerUp", "button": 0}));
                actions_array
            }
            _ => pointer_action_sequence(shared_id),
        };
        let actions = if modifiers.is_empty() {
            serde_json::json!({
                "context": context,
                "actions": [{
                    "type": "pointer",
                    "id": "automation-runtime-pointer",
                    "parameters": {"pointerType": "mouse"},
                    "actions": pointer_actions
                }]
            })
        } else {
            let modifier_values = modifiers
                .iter()
                .map(firefox_modifier_key)
                .collect::<Vec<_>>();
            let core_pointer_ticks = pointer_actions.len();
            let mut aligned_pointer_actions =
                Vec::with_capacity(core_pointer_ticks + modifier_values.len().saturating_mul(2));
            aligned_pointer_actions.extend(
                std::iter::repeat_with(|| serde_json::json!({"type": "pause"}))
                    .take(modifier_values.len()),
            );
            aligned_pointer_actions.extend(pointer_actions);
            aligned_pointer_actions.extend(
                std::iter::repeat_with(|| serde_json::json!({"type": "pause"}))
                    .take(modifier_values.len()),
            );

            let mut key_actions = Vec::with_capacity(aligned_pointer_actions.len());
            key_actions.extend(
                modifier_values
                    .iter()
                    .map(|value| serde_json::json!({"type": "keyDown", "value": value})),
            );
            key_actions.extend(
                std::iter::repeat_with(|| serde_json::json!({"type": "pause"}))
                    .take(core_pointer_ticks),
            );
            key_actions.extend(
                modifier_values
                    .iter()
                    .rev()
                    .map(|value| serde_json::json!({"type": "keyUp", "value": value})),
            );

            serde_json::json!({
                "context": context,
                "actions": [
                    {
                        "type": "pointer",
                        "id": "automation-runtime-pointer",
                        "parameters": {"pointerType": "mouse"},
                        "actions": aligned_pointer_actions
                    },
                    {
                        "type": "key",
                        "id": "automation-runtime-click-modifiers",
                        "actions": key_actions
                    }
                ]
            })
        };
        self.transport.send("input.performActions", actions).await?;
        Ok(())
    }

    fn pointer_moves_for_path(
        &self,
        points: &[behavioral_engine::MousePoint],
        shared_id: &str,
    ) -> Vec<serde_json::Value> {
        let mut previous_ts = 0u64;
        points
            .iter()
            .enumerate()
            .map(|(index, point)| {
                let duration = if index == 0 {
                    0
                } else {
                    point.timestamp_ms.saturating_sub(previous_ts)
                };
                previous_ts = point.timestamp_ms;
                serde_json::json!({
                    "type": "pointerMove",
                    "x": point.x,
                    "y": point.y,
                    "duration": duration,
                    "origin": {"type": "element", "element": {"sharedId": shared_id}}
                })
            })
            .collect()
    }

    async fn behavioral_scroll_into_view_if_needed(
        &self,
        context: &str,
        shared_id: &str,
    ) -> Result<(), CommandError> {
        let response = self
            .transport
            .send(
                "script.callFunction",
                json!({
                    "functionDeclaration": "function automationScrollMetrics(element){if(!(element instanceof Element)||!element.isConnected)return JSON.stringify({needed:false});const rect=element.getBoundingClientRect();const viewportHeight=window.innerHeight||document.documentElement.clientHeight||1;const pageHeight=Math.max(document.documentElement.scrollHeight,document.body?document.body.scrollHeight:0,viewportHeight);const currentY=window.scrollY||document.documentElement.scrollTop||0;const margin=Math.min(80,viewportHeight*0.15);let targetY=currentY;if(rect.top<margin){targetY=Math.max(0,currentY+rect.top-margin);}else if(rect.bottom>viewportHeight-margin){targetY=Math.max(0,currentY+(rect.bottom-(viewportHeight-margin)));}const needed=Math.abs(targetY-currentY)>8;return JSON.stringify({needed,currentY,targetY,viewportHeight,pageHeight});}",
                    "target": {"context": context, "sandbox": COMPANION_SANDBOX},
                    "arguments": [{"sharedId": shared_id}],
                    "awaitPromise": false,
                    "resultOwnership": "none",
                }),
            )
            .await?;
        let payload = response
            .pointer("/result/value")
            .and_then(Value::as_str)
            .unwrap_or("{\"needed\":false}");
        let metrics: ScrollMetrics = serde_json::from_str(payload).unwrap_or(ScrollMetrics {
            needed: false,
            current_y: 0.0,
            target_y: 0.0,
            viewport_height: 800.0,
        });
        if !metrics.needed {
            return Ok(());
        }
        let actions = self.with_session_random(|random| {
            self.scroll_simulator.generate_to_position(
                random,
                metrics.target_y,
                metrics.current_y,
                metrics.viewport_height.max(1.0),
            )
        });
        self.perform_scroll_actions(context, &actions).await
    }

    async fn perform_scroll_actions(
        &self,
        context: &str,
        actions: &[ScrollAction],
    ) -> Result<(), CommandError> {
        if actions.is_empty() {
            return Ok(());
        }

        let mut wheel_batch = Vec::new();
        let flush_wheel = |batch: &mut Vec<Value>| -> Result<Option<Value>, CommandError> {
            if batch.is_empty() {
                return Ok(None);
            }
            let actions = std::mem::take(batch);
            Ok(Some(json!({
                "context": context,
                "actions": [{
                    "type": "wheel",
                    "id": "automation-runtime-wheel",
                    "actions": actions
                }]
            })))
        };

        for action in actions {
            match action {
                ScrollAction::Scroll {
                    delta_y,
                    duration_ms,
                }
                | ScrollAction::Bounce {
                    delta_y,
                    duration_ms,
                } => {
                    wheel_batch.push(json!({
                        "type": "scroll",
                        "x": 0,
                        "y": 0,
                        "deltaX": 0,
                        "deltaY": delta_y,
                        "duration": duration_ms,
                        "origin": "viewport"
                    }));
                }
                ScrollAction::Pause { duration_ms } => {
                    if let Some(payload) = flush_wheel(&mut wheel_batch)? {
                        self.transport.send("input.performActions", payload).await?;
                    }
                    if *duration_ms > 0 {
                        self.transport
                            .send(
                                "input.performActions",
                                json!({
                                    "context": context,
                                    "actions": [{
                                        "type": "none",
                                        "id": "automation-runtime-scroll-pause",
                                        "actions": [{
                                            "type": "pause",
                                            "duration": duration_ms
                                        }]
                                    }]
                                }),
                            )
                            .await?;
                    }
                }
            }
        }
        if let Some(payload) = flush_wheel(&mut wheel_batch)? {
            self.transport.send("input.performActions", payload).await?;
        }
        Ok(())
    }

    async fn preflight_pointer_target(
        &self,
        context: &str,
        shared_id: &str,
    ) -> Result<String, CommandError> {
        let function_declaration = format!(
            "async(element)=>{{if(!(element instanceof Element)||!element.isConnected)return 'detached';element.scrollIntoView({{block:'center',inline:'center'}});await new Promise(resolve=>requestAnimationFrame(()=>resolve()));const verdict=({})(element);if(verdict!=='ok')return verdict;return element;}}",
            worker_pool::pointer_hit_function(),
        );
        let response = self
            .transport
            .send(
                "script.callFunction",
                json!({
                    "functionDeclaration": function_declaration,
                    "target": {"context": context, "sandbox": COMPANION_SANDBOX},
                    "arguments": [{"sharedId": shared_id}],
                    "awaitPromise": true,
                    "resultOwnership": "none",
                }),
            )
            .await?;
        if let Some(shared_id) = response
            .pointer("/result/sharedId")
            .and_then(Value::as_str)
            .filter(|shared_id| !shared_id.is_empty())
        {
            return Ok(shared_id.to_owned());
        }
        match response.pointer("/result/value").and_then(Value::as_str) {
            Some("detached") => Err(driver_error(
                ErrorCode::TargetDetached,
                "Firefox native click target detached during viewport preflight",
                false,
            )),
            Some("obscured") => Err(driver_error(
                ErrorCode::TargetObscured,
                worker_pool::FIREFOX_POINTER_OBSCURED,
                false,
            )),
            Some("out-of-bounds") => Err(driver_error(
                ErrorCode::TargetOutOfBounds,
                worker_pool::FIREFOX_POINTER_OUT_OF_BOUNDS,
                false,
            )),
            _ => Err(driver_error(
                ErrorCode::BrowserCommandFailed,
                "Firefox native click viewport preflight returned an invalid result",
                false,
            )),
        }
    }

    async fn preflight_frame_owners(
        &self,
        context: &str,
        shared_id: &str,
        owners: &[FramePointerOwner],
    ) -> Result<(), CommandError> {
        if owners.is_empty() {
            return Ok(());
        }
        let bounds = self.pointer_origin_bounds(context, shared_id).await?;
        let viewport = self.transport.send("script.evaluate", json!({"expression":"JSON.stringify([window.innerWidth,window.innerHeight])", "target":{"context":context,"sandbox":COMPANION_SANDBOX},"awaitPromise":false,"resultOwnership":"none"})).await?;
        let viewport: (f64, f64) = viewport
            .pointer("/result/value")
            .and_then(Value::as_str)
            .and_then(|value| serde_json::from_str(value).ok())
            .ok_or_else(|| {
                driver_error(
                    ErrorCode::BrowserCommandFailed,
                    "Firefox frame viewport was unavailable",
                    false,
                )
            })?;
        let mut point = json!({"x":bounds.cx,"y":bounds.cy,"width":viewport.0,"height":viewport.1});
        for owner in owners.iter().rev() {
            let selector = serde_json::to_string(&owner.selector).map_err(|error| {
                driver_error(ErrorCode::InvalidRequest, error.to_string(), false)
            })?;
            let ordinal = serde_json::to_string(&owner.ordinal).map_err(|error| {
                driver_error(ErrorCode::InvalidRequest, error.to_string(), false)
            })?;
            let expression = format!(
                r#"(()=>{{
const frames={COMPOSED_QUERY_ALL}({selector}), ordinal={ordinal}, point={point};
const frame=frames[ordinal??0];if(!frame||!frame.isConnected)return JSON.stringify({{verdict:'detached'}});
if(ordinal===null&&frames.length!==1)return JSON.stringify({{verdict:'detached'}});
if(point.width<=0||point.height<=0)return JSON.stringify({{verdict:'out-of-bounds'}});
let matrix=new DOMMatrix(), depth=0;
for(let node=frame;node;node=node.parentElement||node.getRootNode().host){{
if(++depth>256)return JSON.stringify({{verdict:'out-of-bounds'}});
const style=getComputedStyle(node), transform=style.transform==='none'?new DOMMatrix():new DOMMatrix(style.transform);
if(!transform.is2D)return JSON.stringify({{verdict:'out-of-bounds'}});
let local=transform;
if(style.scale&&style.scale!=='none'){{const scales=style.scale.split(/\s+/).map(Number);if(scales.length>2)return JSON.stringify({{verdict:'out-of-bounds'}});local=new DOMMatrix().scale(scales[0],scales[1]??scales[0]).multiply(local);}}
if(style.rotate&&style.rotate!=='none'){{const match=style.rotate.match(/^(?:z\s+)?([+-]?[\d.]+)(deg|rad|grad|turn)$/);if(!match)return JSON.stringify({{verdict:'out-of-bounds'}});const angle=Number(match[1])*({{deg:1,rad:180/Math.PI,grad:0.9,turn:360}}[match[2]]);local=new DOMMatrix().rotate(angle).multiply(local);}}
matrix=local.multiply(matrix);
}}
const rect=frame.getBoundingClientRect(), width=frame.offsetWidth,height=frame.offsetHeight;
const xs=[0,matrix.a*width,matrix.c*height,matrix.a*width+matrix.c*height];
const ys=[0,matrix.b*width,matrix.d*height,matrix.b*width+matrix.d*height];
const spanX=Math.max(...xs)-Math.min(...xs), spanY=Math.max(...ys)-Math.min(...ys);
if(spanX<=0||spanY<=0)return JSON.stringify({{verdict:'out-of-bounds'}});
const style=getComputedStyle(frame), px=parseFloat(style.paddingLeft)||0,py=parseFloat(style.paddingTop)||0;
const lx=frame.clientLeft+px+point.x/point.width*(frame.clientWidth-px-(parseFloat(style.paddingRight)||0));
const ly=frame.clientTop+py+point.y/point.height*(frame.clientHeight-py-(parseFloat(style.paddingBottom)||0));
const x=rect.left+(matrix.a*lx+matrix.c*ly-Math.min(...xs))*rect.width/spanX;
const y=rect.top+(matrix.b*lx+matrix.d*ly-Math.min(...ys))*rect.height/spanY;
const root=frame.getRootNode(), hit=root.elementFromPoint(x,y);
return JSON.stringify({{verdict:hit===frame?'ok':'obscured',x,y,width:window.innerWidth,height:window.innerHeight}});
}})()"#
            );
            let response = self.transport.send("script.evaluate", json!({"expression":expression,
                "target":{"context":owner.context,"sandbox":COMPANION_SANDBOX},"awaitPromise":false,"resultOwnership":"none"})).await?;
            point = response
                .pointer("/result/value")
                .and_then(Value::as_str)
                .and_then(|value| serde_json::from_str(value).ok())
                .ok_or_else(|| {
                    driver_error(
                        ErrorCode::BrowserCommandFailed,
                        "Firefox frame pointer preflight returned an invalid result",
                        false,
                    )
                })?;
            match point.get("verdict").and_then(Value::as_str) {
                Some("ok") => {}
                Some("detached") => {
                    return Err(driver_error(
                        ErrorCode::TargetDetached,
                        "Firefox frame owner detached before click",
                        false,
                    ))
                }
                Some("out-of-bounds") => {
                    return Err(driver_error(
                        ErrorCode::TargetOutOfBounds,
                        worker_pool::FIREFOX_POINTER_OUT_OF_BOUNDS,
                        false,
                    ))
                }
                Some("obscured") => {
                    return Err(driver_error(
                        ErrorCode::TargetObscured,
                        worker_pool::FIREFOX_POINTER_OBSCURED,
                        false,
                    ))
                }
                _ => {
                    return Err(driver_error(
                        ErrorCode::BrowserCommandFailed,
                        "Firefox frame pointer preflight returned an invalid verdict",
                        false,
                    ))
                }
            }
        }
        Ok(())
    }

    async fn pointer_origin_bounds(
        &self,
        context: &str,
        shared_id: &str,
    ) -> Result<PointerOriginBounds, CommandError> {
        let response = self
            .transport
            .send(
                "script.callFunction",
                json!({
                    "functionDeclaration": "function automationPointerBounds(element){if(!(element instanceof Element)||!element.isConnected)return JSON.stringify({cx:0,cy:0,width:0,height:0});const rect=element.getBoundingClientRect();const width=document.documentElement.clientWidth||window.innerWidth||1;const height=document.documentElement.clientHeight||window.innerHeight||1;return JSON.stringify({cx:rect.left+rect.width/2,cy:rect.top+rect.height/2,width,height});}",
                    "target": {"context": context, "sandbox": COMPANION_SANDBOX},
                    "arguments": [{"sharedId": shared_id}],
                    "awaitPromise": false,
                    "resultOwnership": "none",
                }),
            )
            .await?;
        let payload = response
            .pointer("/result/value")
            .and_then(Value::as_str)
            .unwrap_or("{\"cx\":0,\"cy\":0,\"width\":0,\"height\":0}");
        serde_json::from_str(payload).map_err(|_| {
            driver_error(
                ErrorCode::BrowserCommandFailed,
                "Firefox pointer bounds probe returned an invalid result",
                false,
            )
        })
    }

    async fn bind_existing_popup(
        &self,
        context: &str,
        page_id: PageId,
        binding: Box<dyn ExtensionPageBinding>,
    ) -> Result<(PageId, String), CommandError> {
        let original_title = capture_context_title(&self.transport, context).await?;
        set_context_binding_title(&self.transport, context, binding.nonce()).await?;
        binding.complete().await?;
        restore_context_title(&self.transport, context, &original_title).await?;
        let mut pages = self.pages.write().await;
        if pages.len() >= MAX_TRACKED_PAGES {
            return Err(driver_error(
                ErrorCode::ResourceExhausted,
                "Firefox popup would exceed the tracked page bound",
                false,
            ));
        }
        let cleanup = OpenPageCleanup::new(
            PageOpenResources {
                lease: self.current_lease(),
                transport: Arc::clone(&self.transport),
                observer: Arc::clone(&self.observer),
                pages: Arc::clone(&self.pages),
                page_cleanups: Arc::downgrade(&self.page_cleanups),
                cleanup_timeout: self.observer.operation_timeout(),
            },
            page_id.clone(),
            Arc::new(AtomicBool::new(false)),
        );
        *cleanup
            .details
            .lock()
            .expect("open-page cleanup details mutex poisoned") = OpenPageCleanupDetails {
            context: Some(context.to_owned()),
            original_title: Some(original_title.clone()),
            binding_started: true,
            exposed: true,
            opening_settled: true,
        };
        pages.insert(
            page_id.clone(),
            PageContext::Ready {
                context: context.to_owned(),
                title: original_title.clone(),
            },
        );
        self.page_cleanups
            .write()
            .await
            .insert(page_id.clone(), cleanup);
        Ok((page_id, original_title))
    }
}

impl PageOpenOperation {
    fn cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    async fn run(mut self) -> Result<OpenPageGuard, CommandError> {
        let mut guard = self.guard.take().expect("page-open cleanup guard exists");
        if self.cancelled() {
            return Err(guard.fail(open_cancelled_error()).await);
        }

        let binding = match self
            .resources
            .observer
            .begin_page_binding(&self.resources.lease, &self.page_id)
            .await
        {
            Ok(binding) => binding,
            Err(error) => return Err(guard.fail(error).await),
        };
        guard.binding_started().await;
        if self.cancelled() {
            drop(binding);
            return Err(guard.fail(open_cancelled_error()).await);
        }

        let response = match self
            .resources
            .transport
            .send(
                "browsingContext.create",
                json!({"type": "tab", "background": true}),
            )
            .await
        {
            Ok(response) => response,
            Err(error) => return Err(guard.fail(error).await),
        };
        let context = match response
            .get("context")
            .and_then(Value::as_str)
            .filter(|context| !context.is_empty())
        {
            Some(context) => context.to_owned(),
            None => {
                return Err(guard
                    .fail(driver_error(
                        ErrorCode::BrowserCommandFailed,
                        "Firefox BiDi did not return a browsing context",
                        false,
                    ))
                    .await);
            }
        };
        guard.context_created(context.clone()).await;
        if self.cancelled() {
            drop(binding);
            return Err(guard.fail(open_cancelled_error()).await);
        }
        if let Err(error) =
            record_opening_context(&self.resources.pages, &self.page_id, &context).await
        {
            drop(binding);
            return Err(guard.fail(error).await);
        }
        if self.cancelled() {
            drop(binding);
            return Err(guard.fail(open_cancelled_error()).await);
        }

        let original_title = match capture_context_title(&self.resources.transport, &context).await
        {
            Ok(title) => title,
            Err(error) => {
                drop(binding);
                return Err(guard.fail(error).await);
            }
        };
        guard.title_captured(original_title.clone()).await;
        if self.cancelled() {
            drop(binding);
            return Err(guard.fail(open_cancelled_error()).await);
        }
        if let Err(error) =
            set_context_binding_title(&self.resources.transport, &context, binding.nonce()).await
        {
            drop(binding);
            return Err(guard.fail(error).await);
        }
        if self.cancelled() {
            drop(binding);
            return Err(guard.fail(open_cancelled_error()).await);
        }
        if let Err(error) = binding.complete().await {
            return Err(guard.fail(error).await);
        }
        if self.cancelled() {
            return Err(guard.fail(open_cancelled_error()).await);
        }
        if let Err(error) =
            restore_context_title(&self.resources.transport, &context, &original_title).await
        {
            return Err(guard.fail(error).await);
        }
        if self.cancelled() {
            return Err(guard.fail(open_cancelled_error()).await);
        }

        let mut pages = self.resources.pages.write().await;
        if self.cancelled() {
            drop(pages);
            return Err(guard.fail(open_cancelled_error()).await);
        }
        if pages.get(&self.page_id) != Some(&PageContext::Opening(Some(context.clone()))) {
            drop(pages);
            return Err(guard
                .fail(driver_error(
                    ErrorCode::BrowserCommandFailed,
                    "page binding was invalidated before context activation",
                    true,
                ))
                .await);
        }
        pages.insert(
            self.page_id,
            PageContext::Ready {
                context,
                title: original_title,
            },
        );
        guard.settle_opening();
        Ok(guard)
    }
}

struct FirefoxSettle<'a> {
    transport: &'a Arc<dyn BidiTransport>,
    context: &'a str,
    network: &'a AsyncMutex<FirefoxNetworkQuiet>,
    // A new document's performance entries cannot describe an earlier redirect.
    redirected: bool,
}

fn navigation_url_changed(requested: &str, observed: &str) -> bool {
    let (Ok(mut requested), Ok(mut observed)) =
        (url::Url::parse(requested), url::Url::parse(observed))
    else {
        return false;
    };
    requested.set_fragment(None);
    observed.set_fragment(None);
    requested != observed
}

#[async_trait]
impl SettleSession for FirefoxSettle<'_> {
    async fn probe(&mut self, remaining: Duration, requested_url: &str) -> ProbeStep {
        // Firefox does not always reject a pending evaluation when a script
        // redirect replaces the document under it, so the probe races a watch
        // on the context's URL and restarts in the new document when it moves.
        let started_at = context_url(self.transport, self.context).await;
        self.redirected |= started_at
            .as_deref()
            .is_some_and(|current| navigation_url_changed(requested_url, current));
        let expression = navigation_settle_expression(
            remaining.as_millis().max(1),
            requested_url,
            self.redirected,
        );
        let probe = tokio::time::timeout(
            remaining + Duration::from_secs(1),
            self.transport.send(
                "script.evaluate",
                json!({
                    "expression": expression,
                    "target": {"context": self.context, "sandbox": COMPANION_SANDBOX},
                    "awaitPromise": true,
                    "resultOwnership": "none",
                }),
            ),
        );
        let moved = async {
            let Some(started_at) = started_at else {
                return std::future::pending::<bool>().await;
            };
            loop {
                tokio::time::sleep(SETTLE_URL_WATCH_INTERVAL).await;
                if let Some(current) = context_url(self.transport, self.context)
                    .await
                    .filter(|current| current != &started_at)
                {
                    return navigation_url_changed(&started_at, &current);
                }
            }
        };
        tokio::select! {
            attempt = probe => {
                let read = if let Ok(Ok(response)) = attempt {
                    response
                        .pointer("/result/value")
                        .or_else(|| response.get("value"))
                        .and_then(Value::as_str)
                        .and_then(parse_settled)
                } else {
                    None
                };
                ProbeStep::Finished(read)
            }
            redirected = moved => {
                self.redirected |= redirected;
                ProbeStep::Replaced
            },
        }
    }

    async fn current_page(&mut self) -> Option<(String, String)> {
        current_page(self.transport, self.context).await
    }

    async fn landed_loads(&mut self) -> u64 {
        self.network.lock().await.landed_page_loads(self.context)
    }

    async fn pending_loads(&mut self) -> Option<usize> {
        self.network.lock().await.pending_page_loads(self.context)
    }
}

/// Waits until the document in `context` has loaded, `network` reports no
/// script or fetch/XHR load in flight for it, and it has had no content change
/// for the probe's quiet window, and returns the URL and title read at that
/// point. A redirect that replaces the document while the probe runs restarts
/// it. When `budget` runs out first, returns the URL and title the context
/// shows then; `None` only when the context cannot be read. Unknown loads
/// cost one more probe.
async fn settle_document(
    transport: &Arc<dyn BidiTransport>,
    context: &str,
    budget: Duration,
    requested_url: &str,
    redirected: bool,
    network: &AsyncMutex<FirefoxNetworkQuiet>,
) -> Option<(String, String)> {
    run_settle(
        "firefox",
        budget,
        requested_url,
        &mut FirefoxSettle {
            transport,
            context,
            network,
            redirected,
        },
    )
    .await
}

/// The URL and title `context` shows now, `None` when it cannot be read.
async fn current_page(
    transport: &Arc<dyn BidiTransport>,
    context: &str,
) -> Option<(String, String)> {
    let url = context_url(transport, context).await?;
    let title = capture_context_title(transport, context).await.ok()?;
    Some((url, title))
}

const SETTLE_URL_WATCH_INTERVAL: Duration = Duration::from_millis(50);

/// Every browsing context a `browsingContext.getTree` response lists, nested
/// ones included.
fn tree_contexts(tree: &Value) -> HashSet<String> {
    let mut contexts = HashSet::new();
    let mut pending: Vec<&Value> = tree
        .pointer("/contexts")
        .and_then(Value::as_array)
        .map(|roots| roots.iter().collect())
        .unwrap_or_default();
    while let Some(node) = pending.pop() {
        if let Some(context) = node.get("context").and_then(Value::as_str) {
            contexts.insert(context.to_owned());
        }
        if let Some(children) = node.get("children").and_then(Value::as_array) {
            pending.extend(children);
        }
    }
    contexts
}

/// The URL the browser currently reports for `context`, `None` when the tree
/// does not list it.
async fn context_url(transport: &Arc<dyn BidiTransport>, context: &str) -> Option<String> {
    let tree = transport
        .send(
            "browsingContext.getTree",
            json!({"root": context, "maxDepth": 0}),
        )
        .await
        .ok()?;
    tree.pointer("/contexts/0/url")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

async fn capture_context_title(
    transport: &Arc<dyn BidiTransport>,
    context: &str,
) -> Result<String, CommandError> {
    let response = transport
        .send(
            "script.evaluate",
            json!({
                "expression": "document.title",
                "target": {"context": context, "sandbox": COMPANION_SANDBOX},
                "awaitPromise": false,
                "resultOwnership": "none",
            }),
        )
        .await?;
    response
        .pointer("/result/value")
        .or_else(|| response.get("value"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| {
            driver_error(
                ErrorCode::BrowserCommandFailed,
                "Firefox BiDi did not return the original page title",
                false,
            )
        })
}

async fn set_context_binding_title(
    transport: &Arc<dyn BidiTransport>,
    context: &str,
    binding_nonce: &str,
) -> Result<(), CommandError> {
    let marker = serde_json::to_string(&format!("{PAGE_BINDING_TITLE_PREFIX}{binding_nonce}"))
        .map_err(|error| {
            driver_error(
                ErrorCode::BrowserCommandFailed,
                format!("failed to encode page-binding title: {error}"),
                false,
            )
        })?;
    let response = transport
        .send(
            "script.evaluate",
            json!({
                "expression": format!(
                    "(()=>{{document.title={marker};return document.title==={marker};}})()"
                ),
                "target": {"context": context, "sandbox": COMPANION_SANDBOX},
                "awaitPromise": false,
                "resultOwnership": "none",
            }),
        )
        .await?;
    require_remote_true(
        &response,
        "Firefox BiDi could not mark the new context for companion binding",
    )
}

async fn restore_context_title(
    transport: &Arc<dyn BidiTransport>,
    context: &str,
    original_title: &str,
) -> Result<(), CommandError> {
    let title = serde_json::to_string(original_title).map_err(|error| {
        driver_error(
            ErrorCode::BrowserCommandFailed,
            format!("failed to encode the original page title: {error}"),
            false,
        )
    })?;
    let response = transport
        .send(
            "script.evaluate",
            json!({
                "expression": format!(
                    "(()=>{{document.title={title};return document.title==={title};}})()"
                ),
                "target": {"context": context, "sandbox": COMPANION_SANDBOX},
                "awaitPromise": false,
                "resultOwnership": "none",
            }),
        )
        .await?;
    require_remote_true(
        &response,
        "Firefox BiDi could not restore the original page title",
    )
}

fn require_remote_true(response: &Value, message: &'static str) -> Result<(), CommandError> {
    if response.pointer("/result/value").and_then(Value::as_bool) == Some(true)
        || response.get("value").and_then(Value::as_bool) == Some(true)
    {
        return Ok(());
    }
    Err(driver_error(
        ErrorCode::BrowserCommandFailed,
        message,
        false,
    ))
}

/// Waits for focus to settle after the typing click; true when focus moved
/// to a replacement control the page swapped in for the field.
async fn settle_typing_focus(
    transport: &Arc<dyn BidiTransport>,
    context: &str,
    selector_json: &str,
) -> Result<bool, CommandError> {
    let script = worker_pool::typed_focus::FOCUS_SETTLE_SCRIPT;
    let response = transport
        .send(
            "script.evaluate",
            json!({
                "expression": format!("(()=>{{const el={COMPOSED_QUERY}({selector_json});const doc=document;{script}}})()"),
                "target": {"context": context, "sandbox": COMPANION_SANDBOX},
                "awaitPromise": true,
                "resultOwnership": "none",
            }),
        )
        .await?;
    Ok(response
        .pointer("/result/value")
        .and_then(Value::as_bool)
        .unwrap_or(false))
}

/// The text of the focused control, read once typing moved to a replacement.
async fn read_focused_text(
    transport: &Arc<dyn BidiTransport>,
    context: &str,
) -> Result<String, CommandError> {
    let script = worker_pool::typed_focus::FOCUSED_TEXT_SCRIPT;
    let response = transport
        .send(
            "script.evaluate",
            json!({
                "expression": format!("(()=>{{const doc=document;{script}}})()"),
                "target": {"context": context, "sandbox": COMPANION_SANDBOX},
                "awaitPromise": false,
                "resultOwnership": "none",
            }),
        )
        .await?;
    Ok(response
        .pointer("/result/value")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned())
}

async fn read_typed_control_value(
    transport: &Arc<dyn BidiTransport>,
    context: &str,
    selector_json: &str,
) -> Result<String, CommandError> {
    let response = transport
        .send(
            "script.evaluate",
            json!({
                "expression": format!("(()=>{{const el={COMPOSED_QUERY}({selector_json});if(!el)return null;const typed=el instanceof HTMLInputElement||el instanceof HTMLTextAreaElement?el.value:(el.isContentEditable?String(el.innerText||el.textContent||''):(typeof el.value==='string'?el.value:''));return JSON.stringify({{automationTypedControlValue:String(typed).slice(0,8192)}});}})()"),
                "target": {"context": context, "sandbox": COMPANION_SANDBOX},
                "awaitPromise": false,
                "resultOwnership": "none",
            }),
        )
        .await?;
    if response.pointer("/result/type").and_then(Value::as_str) == Some("null") {
        return Err(driver_error(
            ErrorCode::TargetDetached,
            "Firefox control detached during post-input readback",
            false,
        ));
    }
    let encoded = response
        .pointer("/result/value")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            driver_error(
                ErrorCode::BrowserCommandFailed,
                "Firefox typed-value probe returned an invalid result",
                false,
            )
        })?;
    let decoded: Value = serde_json::from_str(encoded).map_err(|_| {
        driver_error(
            ErrorCode::BrowserCommandFailed,
            "Firefox typed-value probe returned malformed JSON",
            false,
        )
    })?;
    decoded
        .get("automationTypedControlValue")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| {
            driver_error(
                ErrorCode::BrowserCommandFailed,
                "Firefox typed-value probe omitted the control value",
                false,
            )
        })
}

async fn form_control_validity_evidence(
    transport: &Arc<dyn BidiTransport>,
    context: &str,
    selector_json: &str,
) -> Result<Vec<Evidence>, CommandError> {
    let response = transport
        .send(
            "script.evaluate",
            json!({
                "expression": format!("(()=>{{const el={COMPOSED_QUERY}({selector_json});if(!el)return null;const validates=typeof el.willValidate==='boolean'&&el.willValidate;return JSON.stringify({{valid:!validates||el.validity.valid,message:validates&&!el.validity.valid?el.validationMessage.slice(0,1024):''}});}})()"),
                "target": {"context": context, "sandbox": COMPANION_SANDBOX},
                "awaitPromise": false,
                "resultOwnership": "none",
            }),
        )
        .await?;
    if response.pointer("/result/type").and_then(Value::as_str) == Some("null") {
        return Err(driver_error(
            ErrorCode::TargetDetached,
            "Firefox control detached during post-input readback",
            false,
        ));
    }
    let encoded = response
        .pointer("/result/value")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            driver_error(
                ErrorCode::BrowserCommandFailed,
                "Firefox form validity probe returned an invalid result",
                false,
            )
        })?;
    let decoded: Value = serde_json::from_str(encoded).map_err(|_| {
        driver_error(
            ErrorCode::BrowserCommandFailed,
            "Firefox form validity probe returned malformed JSON",
            false,
        )
    })?;
    let valid = decoded
        .get("valid")
        .and_then(Value::as_bool)
        .ok_or_else(|| {
            driver_error(
                ErrorCode::BrowserCommandFailed,
                "Firefox form validity probe omitted validity",
                false,
            )
        })?;
    let message = decoded
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    Ok(vec![
        Evidence::Configuration {
            name: "formControlValid".into(),
            value: valid.to_string(),
        },
        Evidence::Configuration {
            name: "formControlValidationMessage".into(),
            value: message,
        },
    ])
}

async fn record_opening_context(
    pages: &Arc<RwLock<HashMap<PageId, PageContext>>>,
    page_id: &PageId,
    context: &str,
) -> Result<(), CommandError> {
    let mut pages = pages.write().await;
    if pages.get(page_id) != Some(&PageContext::Opening(None)) {
        return Err(driver_error(
            ErrorCode::BrowserCommandFailed,
            "page creation was invalidated before Firefox returned its context",
            true,
        ));
    }
    pages.insert(
        page_id.clone(),
        PageContext::Opening(Some(context.to_owned())),
    );
    Ok(())
}

async fn remove_page_mapping(
    pages: &Arc<RwLock<HashMap<PageId, PageContext>>>,
    page_id: &PageId,
    context: Option<&str>,
) {
    let mut pages = pages.write().await;
    let remove = match (pages.get(page_id), context) {
        (Some(PageContext::Opening(None)), None | Some(_)) => true,
        (Some(PageContext::Opening(Some(mapped))), Some(context)) => mapped == context,
        (
            Some(PageContext::Ready {
                context: mapped, ..
            }),
            Some(context),
        ) => mapped == context,
        (Some(PageContext::Releasing { context: None }), None | Some(_)) => true,
        (
            Some(PageContext::Releasing {
                context: Some(mapped),
            }),
            Some(context),
        ) => mapped == context,
        _ => false,
    };
    if remove {
        pages.remove(page_id);
    }
}

fn open_cancelled_error() -> CommandError {
    driver_error(
        ErrorCode::BrowserCommandFailed,
        "Firefox page opening was cancelled",
        true,
    )
}

#[async_trait]
impl BrowserWorker for FirefoxCompanionWorker {
    async fn feature_observation(&self) -> worker_pool::WorkerFeatureObservation {
        let connection = if self.closed.load(Ordering::Acquire) {
            types::SessionConnectionState::Disconnected
        } else if self.ensure_active().is_err() {
            types::SessionConnectionState::Unknown
        } else {
            match (
                self.transport.observed_connection(),
                self.observer
                    .attachment_connected(&self.current_lease())
                    .await,
            ) {
                (Some(false), _) | (_, Some(false)) => types::SessionConnectionState::Disconnected,
                (Some(true), Some(true)) => types::SessionConnectionState::Connected,
                _ => types::SessionConnectionState::Unknown,
            }
        };
        worker_pool::WorkerFeatureObservation {
            support: Some(worker_pool::EngineFeatureSupport::for_engine(
                BrowserEngine::Firefox,
            )),
            connection,
        }
    }

    fn worker_id(&self) -> WorkerId {
        self.id.clone()
    }

    fn profile_dir(&self) -> &Path {
        &self.profile_dir
    }

    async fn reconnect_live_process(&self) -> Result<Vec<Evidence>, CommandError> {
        self.transport.reconnect_live().await?;
        let subscription = self
            .transport
            .send("session.subscribe", session_subscribe_params())
            .await?;
        if !subscription.is_object() {
            return Err(driver_error(
                ErrorCode::BrowserCommandFailed,
                "Firefox BiDi session.subscribe result was not an object",
                false,
            ));
        }
        tracing::info!(
            worker_id = %self.id.0,
            "reattached to live Firefox after BiDi transport reset; page state preserved"
        );
        Ok(vec![Evidence::Configuration {
            name: "cdpReattach".into(),
            value: "websocket reset with the browser process still alive; reattached \
                    to the same process and page state is preserved"
                .into(),
        }])
    }

    async fn close(&self) -> Result<(), CommandError> {
        {
            let _lifecycle = self.lifecycle.lock().await;
            self.start_shutdown();
        }
        self.wait_for_shutdown().await
    }

    fn session_settings(&self) -> Option<&dyn worker_pool::SessionSettings> {
        Some(self)
    }

    fn tabs(&self) -> Option<&dyn worker_pool::TabsEngine> {
        Some(self)
    }

    fn navigation(&self) -> Option<&dyn worker_pool::NavigationEngine> {
        Some(self)
    }

    fn observation(&self) -> Option<&dyn worker_pool::ObservationEngine> {
        Some(self)
    }

    fn input(&self) -> Option<&dyn worker_pool::InputEngine> {
        Some(self)
    }

    fn events(&self) -> Option<&dyn worker_pool::EventsEngine> {
        Some(self)
    }

    fn capture(&self) -> Option<&dyn worker_pool::CaptureEngine> {
        Some(self)
    }

    fn page_configuration(&self) -> Option<&dyn worker_pool::PageConfigurationEngine> {
        Some(self)
    }

    fn javascript(&self) -> Option<&dyn worker_pool::JavaScriptEngine> {
        Some(self)
    }

    fn web_state(&self) -> Option<&dyn worker_pool::WebStateEngine> {
        Some(self)
    }

    fn wait_provider(&self) -> Option<&dyn worker_pool::WaitProvider> {
        Some(self)
    }
}

#[async_trait]
impl worker_pool::SessionSettings for FirefoxCompanionWorker {
    async fn set_humanization_enabled(&self, enabled: bool) -> Result<(), CommandError> {
        self.humanization_enabled.store(enabled, Ordering::Relaxed);
        Ok(())
    }

    fn humanization_enabled(&self) -> bool {
        self.humanization_enabled.load(Ordering::Relaxed)
    }

    async fn set_fingerprint_enabled(&self, enabled: bool) -> Result<(), CommandError> {
        self.fingerprint_enabled.store(enabled, Ordering::Relaxed);
        // Force resync: clear cached preload id so sync re-adds or removes now.
        if !enabled {
            let existing = self
                .fingerprint_preload_script
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take();
            if let Some(script_id) = existing {
                let host = crate::fingerprint_host::FirefoxBidiHost {
                    transport: self.transport.as_ref(),
                    context: None,
                };
                let _ = host.remove_preload_script(&script_id).await;
            }
            return Ok(());
        }
        *self
            .fingerprint_preload_script
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        self.sync_fingerprint_preload().await
    }

    fn fingerprint_enabled(&self) -> bool {
        self.fingerprint_enabled.load(Ordering::Relaxed)
    }
}

#[async_trait]
impl worker_pool::TabsEngine for FirefoxCompanionWorker {
    async fn open_page(&self, page_id: PageId) -> Result<(), CommandError> {
        self.sync_fingerprint_preload().await?;
        let guard = self.open_page_owned(page_id.clone()).await?;
        guard.disarm().await?;
        // Viewport/DPR need a browsing context id (session preload has none).
        if let Ok(context) = self.context(&page_id).await {
            self.apply_fingerprint_emulation_for_context(&context)
                .await?;
        }
        Ok(())
    }

    async fn open_page_command(
        &self,
        command: &OpenPageCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        let page_id = PageId::new();
        let guard = self.open_page_owned(page_id.clone()).await?;
        let (url, title) = if let Some(url) = &command.url {
            let navigation = match worker_pool::NavigationEngine::navigate(
                self,
                &page_id,
                &NavigateCommand {
                    url: url.clone(),
                    wait_until: WaitUntil::NetworkIdle,
                    timeout_ms: DEFAULT_NAVIGATION_TIMEOUT.as_millis() as u64,
                },
            )
            .await
            {
                Ok(navigation) => navigation,
                Err(error) => return Err(guard.fail(error).await),
            };
            navigation
                .into_iter()
                .find_map(|evidence| match evidence {
                    Evidence::Navigation { url, title } => Some((url, title)),
                    _ => None,
                })
                .unwrap_or_else(|| (url.clone(), String::new()))
        } else {
            let title = match self.page_title(&page_id).await {
                Ok(title) => title,
                Err(error) => return Err(guard.fail(error).await),
            };
            ("about:blank".into(), title)
        };
        let evidence = vec![
            Evidence::Page {
                page_id,
                url,
                title,
            },
            self.evidence(InteractionPath::EngineNative),
        ];
        guard.disarm().await?;
        Ok(evidence)
    }

    async fn list_pages(&self, _command: &ListPagesCommand) -> Result<Vec<Evidence>, CommandError> {
        self.ensure_active()?;
        let tree = self
            .transport
            .send("browsingContext.getTree", json!({}))
            .await?;
        let live = live_contexts(&tree).ok_or_else(|| {
            driver_error(
                ErrorCode::BrowserCommandFailed,
                "Firefox page listing returned an invalid context tree",
                false,
            )
        })?;
        let stale = self
            .pages
            .read()
            .await
            .values()
            .filter_map(|page| match page {
                PageContext::Ready { context, .. } if !live.contains(context) => {
                    Some(context.clone())
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        for context in stale {
            let removals = mark_destroyed_context(&self.pages, &self.page_cleanups, &context).await;
            release_removed_pages(&self.cleanup_failure, removals).await;
        }
        self.ensure_active()?;
        let contexts = tree["contexts"].as_array().ok_or_else(|| {
            driver_error(
                ErrorCode::BrowserCommandFailed,
                "Firefox page listing omitted root contexts",
                false,
            )
        })?;
        let urls = contexts
            .iter()
            .filter_map(|context| {
                Some((
                    context.get("context")?.as_str()?.to_owned(),
                    context.get("url")?.as_str()?.to_owned(),
                ))
            })
            .collect::<HashMap<_, _>>();
        let tracked = self
            .pages
            .read()
            .await
            .iter()
            .filter_map(|(page_id, page)| match page {
                PageContext::Ready { context, .. } if live.contains(context) => {
                    Some((page_id.clone(), context.clone()))
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        let mut listed = Vec::with_capacity(tracked.len());
        for (page_id, context) in tracked {
            let url = urls.get(&context).cloned().unwrap_or_default();
            if url.len() > MAX_URL_BYTES * 4 {
                return Err(driver_error(
                    ErrorCode::BrowserCommandFailed,
                    "Firefox page URL exceeded its bound",
                    false,
                ));
            }
            let title = capture_context_title(&self.transport, &context).await?;
            if title.len() > MAX_TITLE_BYTES * 4 {
                return Err(driver_error(
                    ErrorCode::BrowserCommandFailed,
                    "Firefox page title exceeded its bound",
                    false,
                ));
            }
            listed.push(PageEvidence {
                page_id,
                url,
                title: page_title_evidence(title),
            });
        }
        listed.sort_by_key(|page| page.page_id.0);
        Ok(vec![Evidence::Pages { pages: listed }])
    }

    async fn close_page_command(
        &self,
        command: &ClosePageCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        let context = self.context(&command.page_id).await?;
        // The executor requires Page evidence for close commands: capture the
        // page's identity BEFORE teardown, or a successful close records as a
        // verification failure and agents retry a destructive op.
        let response = self
            .transport
            .send(
                "script.evaluate",
                json!({
                    "expression": "globalThis.location.href",
                    "target": {"context": context, "sandbox": COMPANION_SANDBOX},
                    "awaitPromise": false,
                    "resultOwnership": "none",
                }),
            )
            .await?;
        let url = response
            .pointer("/result/value")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let title = self.page_title(&command.page_id).await.unwrap_or_default();
        let cleanup = self
            .page_cleanups
            .read()
            .await
            .get(&command.page_id)
            .cloned()
            .ok_or_else(page_missing)?;
        let failures = cleanup.run().await;
        if !failures.is_empty() {
            return Err(cleanup_failures_error(&failures));
        }
        Ok(vec![
            Evidence::Page {
                page_id: command.page_id.clone(),
                url,
                title,
            },
            self.evidence(InteractionPath::EngineNative),
        ])
    }

    async fn activate_page(
        &self,
        command: &types::ActivatePageCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        let context = self.context(&command.page_id).await?;
        self.transport
            .send("browsingContext.activate", json!({"context": context}))
            .await
            .map_err(|error| {
                driver_error(
                    ErrorCode::BrowserCommandFailed,
                    format!("Firefox page activation failed: {}", error.message),
                    true,
                )
            })?;
        Ok(vec![self.evidence(InteractionPath::EngineNative)])
    }
}

#[async_trait]
impl worker_pool::NavigationEngine for FirefoxCompanionWorker {
    async fn navigate(
        &self,
        page_id: &PageId,
        command: &NavigateCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        if !self.current_lease().capabilities.navigate {
            return Err(capability_error("navigation"));
        }
        let deadline = tokio::time::Instant::now() + Duration::from_millis(command.timeout_ms);
        tokio::time::timeout_at(deadline, async {
            let context = self.context(page_id).await?;
            let wait = match command.wait_until {
                WaitUntil::NetworkIdle => "complete",
                WaitUntil::Commit | WaitUntil::DomContentLoaded | WaitUntil::Interactive => {
                    "interactive"
                }
            };
            let response = self
                .transport
                .send(
                    "browsingContext.navigate",
                    json!({"context": context, "url": command.url, "wait": wait}),
                )
                .await?;
            let response_url = response
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or(&command.url)
                .to_owned();
            // A single-page app reports its load state long before it has built
            // the page, and a redirect chain can still be running. Report the
            // URL and title read after the document has stopped changing.
            let settle_budget = deadline
                .saturating_duration_since(tokio::time::Instant::now())
                .min(NAVIGATION_SETTLE_CAP);
            let settled = settle_document(
                &self.transport,
                &context,
                settle_budget,
                &command.url,
                navigation_url_changed(&command.url, &response_url),
                &self.network_quiet,
            )
            .await;
            let (url, title) = match settled {
                Some(settled) => settled,
                None => (
                    context_url(&self.transport, &context)
                        .await
                        .unwrap_or(response_url),
                    capture_context_title(&self.transport, &context).await?,
                ),
            };
            Ok(vec![
                Evidence::Navigation {
                    url,
                    title: page_title_evidence(title),
                },
                self.evidence(InteractionPath::EngineNative),
            ])
        })
        .await
        .map_err(|_| {
            driver_error(
                ErrorCode::DeadlineExceeded,
                format!("Firefox navigation exceeded {} ms", command.timeout_ms),
                true,
            )
        })?
    }

    async fn settle_page(
        &self,
        page_id: &PageId,
        budget: Duration,
        requested_url: Option<&str>,
    ) -> Option<(String, String)> {
        if !self.current_lease().capabilities.observe {
            return None;
        }
        let context = self.context(page_id).await.ok()?;
        let (url, title) = settle_document(
            &self.transport,
            &context,
            budget,
            requested_url.unwrap_or_default(),
            false,
            &self.network_quiet,
        )
        .await?;
        Some((url, page_title_evidence(title)))
    }
}

#[async_trait]
impl worker_pool::ObservationEngine for FirefoxCompanionWorker {
    async fn current_url(&self, page_id: &PageId) -> Option<String> {
        let context = self.context(page_id).await.ok()?;
        let tree = tokio::time::timeout(
            Duration::from_millis(500),
            self.transport.send(
                "browsingContext.getTree",
                json!({"root": context, "maxDepth": 0}),
            ),
        )
        .await
        .ok()?
        .ok()?;
        tree.pointer("/contexts/0/url")
            .and_then(Value::as_str)
            .filter(|url| !url.is_empty())
            .map(str::to_owned)
    }

    async fn pin_target(&self, page_id: &PageId, target: &TargetSpec) -> TargetSpec {
        if target.css.is_some() {
            return target.clone();
        }
        if !target.frame_path.is_empty() || !target.shadow_path.is_empty() {
            let resolved = match self.context(page_id).await {
                Ok(context) => self
                    .resolve_input_target(page_id, &context, "", Some(target))
                    .await
                    .ok(),
                Err(_) => None,
            };
            return resolved
                .map(|(_, css)| TargetSpec {
                    css: Some(css),
                    frame_path: target.frame_path.clone(),
                    ..TargetSpec::default()
                })
                .unwrap_or_else(|| target.clone());
        }
        match self
            .observer
            .locate_target(&self.current_lease(), page_id, target)
            .await
        {
            Ok(TargetLocation {
                found: true,
                ambiguous: false,
                css_path: Some(css_path),
                ..
            }) => TargetSpec {
                css: Some(css_path),
                ..TargetSpec::default()
            },
            _ => target.clone(),
        }
    }

    async fn enclosing_dialog(
        &self,
        page_id: &PageId,
        target: &types::TargetSpec,
    ) -> Result<Option<types::TargetSpec>, CommandError> {
        let top_context = self.context(page_id).await?;
        let (context, selector) = self
            .resolve_input_target(page_id, &top_context, "", Some(target))
            .await?;
        let selector = serde_json::to_string(&selector)
            .map_err(|error| driver_error(ErrorCode::InvalidRequest, error.to_string(), false))?;
        let script = dom_engine::enclosing_dialog_script(true);
        let response = self.transport.send(
            "script.evaluate",
            json!({
                "expression": format!("(()=>{{const el={COMPOSED_QUERY}({selector});{script}}})()"),
                "target": {"context": context, "sandbox": COMPANION_SANDBOX},
                "awaitPromise": false,
                "resultOwnership": "none",
            }),
        ).await?;
        let result = &response["result"];
        if result["type"] == "null" {
            return Ok(None);
        }
        let css = result["value"].as_str().ok_or_else(|| {
            driver_error(
                ErrorCode::BrowserCommandFailed,
                "could not identify the dismissal control's dialog",
                false,
            )
        })?;
        Ok(
            dom_engine::decode_enclosing_dialog(Some(css.into()))?.map(|css| types::TargetSpec {
                css: Some(css),
                frame_path: target.frame_path.clone(),
                ..types::TargetSpec::default()
            }),
        )
    }

    async fn read_attribute(
        &self,
        page_id: &PageId,
        target: &TargetSpec,
        attribute: &str,
    ) -> Result<Option<String>, CommandError> {
        let top_context = self.context(page_id).await?;
        let (context, selector) = self
            .resolve_input_target(page_id, &top_context, "", Some(target))
            .await?;
        let json = |value: &str| {
            serde_json::to_string(value)
                .map_err(|error| driver_error(ErrorCode::InvalidRequest, error.to_string(), false))
        };
        let (selector, attribute) = (json(&selector)?, json(attribute)?);
        let response = self
            .transport
            .send(
                "script.evaluate",
                json!({
                    "expression": format!("{COMPOSED_QUERY}({selector})?.getAttribute({attribute}) ?? null"),
                    "target": {"context": context, "sandbox": COMPANION_SANDBOX},
                    "awaitPromise": false,
                    "resultOwnership": "none",
                }),
            )
            .await?;
        Ok(response
            .pointer("/result/value")
            .and_then(Value::as_str)
            .map(str::to_owned))
    }

    async fn viewport_size(&self, page_id: &PageId) -> Result<(f64, f64), CommandError> {
        let context = self.context(page_id).await?;
        let response = self
            .transport
            .send(
                "script.evaluate",
                json!({
                    "expression": "JSON.stringify([window.innerWidth, window.innerHeight])",
                    "target": {"context": context, "sandbox": COMPANION_SANDBOX},
                    "awaitPromise": false,
                    "resultOwnership": "none",
                }),
            )
            .await?;
        response
            .pointer("/result/value")
            .and_then(Value::as_str)
            .and_then(|value| serde_json::from_str(value).ok())
            .ok_or_else(|| {
                driver_error(
                    ErrorCode::BrowserCommandFailed,
                    "Firefox viewport size was unavailable",
                    false,
                )
            })
    }

    async fn collect_candidates(
        &self,
        page_id: &PageId,
        target: &TargetSpec,
    ) -> Result<Vec<Candidate>, CommandError> {
        self.context(page_id).await?;
        if !target.shadow_path.is_empty() {
            return Err(driver_error(
                ErrorCode::InvalidRequest,
                "Firefox candidate collection does not support shadow paths",
                false,
            ));
        }
        let frame_scope = types::TargetSpec {
            frame_path: target.frame_path.clone(),
            ..Default::default()
        };
        let scope = (!target.frame_path.is_empty()).then_some(&frame_scope);
        let AccessibilitySnapshot {
            mut nodes,
            truncated,
            remote_frames,
            target_counts,
            frame_path,
        } = self
            .observer
            .a11y_snapshot(
                &self.current_lease(),
                page_id,
                CANDIDATE_MAX_NODES,
                scope,
                false,
            )
            .await?;
        if frame_path.len() != target.frame_path.len() {
            return Err(driver_error(
                ErrorCode::BrowserCommandFailed,
                "the snapshot did not resolve the requested frame path",
                false,
            ));
        }
        annotate_snapshot_targets(&mut nodes, target_counts, CANDIDATE_MAX_NODES)?;
        let truncated = self
            .splice_remote_frames(
                page_id,
                &mut nodes,
                remote_frames,
                CANDIDATE_MAX_NODES,
                false,
                Some(worker_pool::MAX_DESCENDED_FRAMES),
            )
            .await
            || truncated;
        stamp_frame_path(&mut nodes, &frame_path);
        // Accessibility candidates carry no selector, so the companion resolves
        // a CSS target; a hidden or detached element adds no candidate.
        if let Some(css) = target.css.as_ref().filter(|css| !css.is_empty()) {
            let mut candidates = accessibility_candidates(&nodes, "firefox-a11y");
            let location = self
                .observer
                .locate_target(&self.current_lease(), page_id, target)
                .await?;
            if location.found {
                candidates.push(located_candidate(&location, css.clone(), &frame_path));
            }
            return Ok(candidates);
        }
        if truncated && !accessibility_tree_has_match(&nodes, target) {
            // The bounded snapshot never reached the target; a search that is
            // not capped by the node budget decides whether it exists.
            if let Ok(location) = self
                .observer
                .locate_target(&self.current_lease(), page_id, target)
                .await
            {
                if location.ambiguous {
                    return Err(driver_error(
                        ErrorCode::TargetAmbiguous,
                        "Firefox semantic target is ambiguous",
                        false,
                    ));
                }
                if let (true, 0, Some(css_path)) = (
                    location.found,
                    target.ordinal.unwrap_or(0),
                    location.css_path.clone(),
                ) {
                    let mut candidates = accessibility_candidates(&nodes, "firefox-a11y");
                    candidates.push(located_candidate(&location, css_path, &frame_path));
                    return Ok(candidates);
                }
            }
            return Err(driver_error(
                ErrorCode::ResourceExhausted,
                format!(
                    "the candidate set was truncated at {CANDIDATE_MAX_NODES} accessibility nodes before the target was found; narrow the target or scope the snapshot"
                ),
                false,
            ));
        }
        Ok(accessibility_candidates(&nodes, "firefox-a11y"))
    }

    async fn form_snapshot(
        &self,
        page_id: &PageId,
        max_controls: Option<u32>,
    ) -> Result<Vec<Evidence>, CommandError> {
        let max_controls = max_controls.unwrap_or(512) as usize;
        let context = self.context(page_id).await?;
        let response = self
            .transport
            .send(
                "script.evaluate",
                json!({
                    "expression": worker_pool::form_snapshot_expression_with_limit(page_id, max_controls),
                    "target": {"context": context, "sandbox": COMPANION_SANDBOX},
                    "awaitPromise": false,
                    "resultOwnership": "none",
                }),
            )
            .await?;
        let encoded = response
            .pointer("/result/value")
            .or_else(|| response.get("value"))
            .and_then(Value::as_str)
            .ok_or_else(|| {
                driver_error(
                    ErrorCode::BrowserCommandFailed,
                    "Firefox BiDi returned an invalid form snapshot",
                    false,
                )
            })?;
        let snapshot = worker_pool::decode_form_snapshot(page_id.clone(), encoded, max_controls)?;
        Ok(vec![
            Evidence::FormSnapshot { snapshot },
            self.evidence(InteractionPath::EngineNative),
        ])
    }

    async fn inspect(
        &self,
        page_id: &PageId,
        command: &InspectCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        if !self.current_lease().capabilities.observe {
            return Err(capability_error("extension observation"));
        }
        let context = self.context(page_id).await?;
        self.transport
            .send(
                "script.evaluate",
                json!({
                    "expression": "Boolean(globalThis.document)",
                    "target": {"context": context, "sandbox": COMPANION_SANDBOX},
                    "awaitPromise": false,
                    "resultOwnership": "none",
                }),
            )
            .await?;
        if let Some(selector) = command.selector.as_deref() {
            let selector_json = serde_json::to_string(selector).map_err(|error| {
                driver_error(ErrorCode::InvalidRequest, error.to_string(), false)
            })?;
            let response = self
                .transport
                .send(
                    "script.evaluate",
                    json!({
                        "expression": format!("(()=>{{const node={COMPOSED_QUERY}({selector_json});return node instanceof HTMLScriptElement && node.type==='application/json' ? node.textContent : null;}})()"),
                        "target": {"context": context, "sandbox": COMPANION_SANDBOX},
                        "awaitPromise": false,
                        "resultOwnership": "none",
                    }),
                )
                .await?;
            if let Some(text) = response.pointer("/result/value").and_then(Value::as_str) {
                if text.len() > MAX_VISIBLE_TEXT_BYTES || unsafe_observation_text(text) {
                    return Err(driver_error(
                        ErrorCode::BrowserCommandFailed,
                        "inert JSON inspection failed its content safety bound",
                        false,
                    ));
                }
                return Ok(vec![
                    Evidence::Inspection {
                        selector: Some(selector.to_owned()),
                        url: String::new(),
                        title: String::new(),
                        text: text.to_owned(),
                        html: None,
                        truncated: false,
                    },
                    self.evidence(InteractionPath::EngineNative),
                ]);
            }
        }
        if let Some(target) = command
            .target
            .as_ref()
            .filter(|target| !target.frame_path.is_empty())
        {
            if command.include_html {
                return Err(driver_error(
                    ErrorCode::PolicyDenied,
                    "Firefox frame inspection cannot return unsanitized HTML",
                    false,
                ));
            }
            let (frame_context, selector) = self
                .resolve_input_target(page_id, &context, "", Some(target))
                .await?;
            let selector_json = serde_json::to_string(&selector).map_err(|error| {
                driver_error(ErrorCode::InvalidRequest, error.to_string(), false)
            })?;
            let response = self.transport.send("script.evaluate", json!({
                "expression": format!("(()=>{{const el={COMPOSED_QUERY}({selector_json});if(!el)return null;if(el instanceof HTMLInputElement||el instanceof HTMLTextAreaElement||el instanceof HTMLSelectElement)return '[redacted]';const value=String(el.innerText||el.textContent||'');const secret=/(?:authorization|authentication|bearer|token|secret|password|passwd|api[-_]?key|credential|card|cvc|cvv|otp|one[-_]?time|expiry|challenge|code)/i;const credentialShape=/(?:\\d[ -]?){{12,19}}|[a-zA-Z0-9_-]{{32,}}/;const sensitive=Array.from(el.attributes).some(attribute=>secret.test(attribute.name)||secret.test(attribute.value)||credentialShape.test(attribute.value))||credentialShape.test(value);return sensitive?'[redacted]':value.slice(0,8192);}})()"),
                "target": {"context": frame_context, "sandbox": COMPANION_SANDBOX},
                "awaitPromise": false,
                "resultOwnership": "none",
            })).await?;
            let text = response
                .pointer("/result/value")
                .and_then(Value::as_str)
                .filter(|text| text.len() <= MAX_VISIBLE_TEXT_BYTES)
                .ok_or_else(|| {
                    driver_error(
                        ErrorCode::TargetNotFound,
                        "Firefox frame inspection target was unavailable",
                        false,
                    )
                })?;
            // The browser-side probe redacts before serialization. Also
            // redact at this boundary when the requested field itself is
            // sensitive, so a malformed or older probe cannot echo it.
            let text = if is_framed_form_control_selector(&selector)
                || sensitive_frame_inspection_target(target, &selector)
                || !safe_frame_candidate_metadata(text)
            {
                "[redacted]"
            } else {
                text
            };
            return Ok(vec![
                Evidence::Inspection {
                    selector: Some(selector),
                    url: String::new(),
                    title: String::new(),
                    text: text.to_owned(),
                    html: None,
                    truncated: false,
                },
                self.evidence(InteractionPath::EngineNative),
            ]);
        }
        if let Some(target) = command
            .target
            .as_ref()
            .filter(|target| is_text_only_inspect_target(target))
        {
            let matcher = target.text.as_ref().expect("text-only inspect target");
            let mut observation = self
                .observer
                .observe(
                    &self.current_lease(),
                    page_id,
                    &InspectCommand {
                        selector: None,
                        target: None,
                        include_html: command.include_html,
                    },
                )
                .await?;
            if !command.include_html {
                observation.html = None;
            }
            self.note_redactions(&observation);
            if !bounded_text_matches(matcher, &observation.visible_text)? {
                return Err(driver_error(
                    ErrorCode::TargetNotFound,
                    "Firefox semantic target was not found",
                    false,
                ));
            }
            return Ok(self.with_redaction_diagnostics(vec![
                Evidence::Inspection {
                    selector: None,
                    url: observation.url,
                    title: observation.title,
                    text: observation.visible_text,
                    html: observation.html,
                    truncated: false,
                },
                self.evidence(InteractionPath::ExtensionApi),
            ]));
        }
        let semantic_target = command
            .target
            .as_ref()
            .is_some_and(|target| target.css.is_none());
        let effective;
        let command = if semantic_target {
            let context = self.context(page_id).await?;
            let (_, selector) = self
                .resolve_input_target(page_id, &context, "", command.target.as_ref())
                .await?;
            effective = InspectCommand {
                selector: Some(selector),
                target: None,
                include_html: command.include_html,
            };
            &effective
        } else {
            command
        };
        let mut observation = self
            .observer
            .observe(&self.current_lease(), page_id, command)
            .await?;
        if !command.include_html {
            observation.html = None;
        }
        self.note_redactions(&observation);
        let scoped_control_value = (semantic_target || command.selector.is_some())
            .then(|| {
                observation
                    .controls
                    .first()
                    .and_then(|control| control.value.clone())
            })
            .flatten();
        let text = if let Some(value) = scoped_control_value {
            value
        } else if observation.visible_text.is_empty()
            && (semantic_target || command.selector.is_some())
        {
            observation
                .controls
                .first()
                .and_then(|control| control.name.clone())
                .unwrap_or_else(|| observation.visible_text.clone())
        } else {
            observation.visible_text.clone()
        };
        Ok(self.with_redaction_diagnostics(vec![
            Evidence::Inspection {
                selector: command.selector.clone().or_else(|| {
                    command
                        .target
                        .as_ref()
                        .and_then(|target| target.css.clone())
                }),
                url: observation.url,
                title: observation.title,
                text,
                html: observation.html,
                truncated: false,
            },
            self.evidence(InteractionPath::ExtensionApi),
        ]))
    }

    async fn a11y_snapshot(
        &self,
        page_id: &PageId,
        command: &types::AccessibilitySnapshotCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        self.context(page_id).await?;
        let max_nodes = command.max_nodes.unwrap_or(256).clamp(1, 2048);
        let AccessibilitySnapshot {
            mut nodes,
            truncated,
            target_counts,
            remote_frames,
            frame_path,
        } = self
            .observer
            .a11y_snapshot(
                &self.current_lease(),
                page_id,
                max_nodes,
                command.target.as_ref(),
                true,
            )
            .await?;
        if frame_path.len()
            != command
                .target
                .as_ref()
                .map_or(0, |target| target.frame_path.len())
        {
            return Err(driver_error(
                ErrorCode::BrowserCommandFailed,
                "the snapshot did not resolve the requested frame path",
                false,
            ));
        }
        annotate_snapshot_targets(&mut nodes, target_counts, max_nodes)?;
        let truncated = self
            .splice_remote_frames(page_id, &mut nodes, remote_frames, max_nodes, true, None)
            .await
            || truncated;
        stamp_frame_path(&mut nodes, &frame_path);
        // Only a whole, unscoped tree can show that a control is missing from it.
        let controls_omitted =
            if truncated || command.target.is_some() || accessibility_contains_form_control(&nodes)
            {
                false
            } else {
                worker_pool::ObservationEngine::form_snapshot(self, page_id, Some(512))
                    .await
                    .ok()
                    .is_some_and(|evidence| {
                        evidence.iter().any(|item| {
                            matches!(
                                item,
                                Evidence::FormSnapshot { snapshot }
                                    if !snapshot.unowned_controls.is_empty()
                                        || snapshot
                                            .forms
                                            .iter()
                                            .any(|form| !form.controls.is_empty())
                            )
                        })
                    })
            };
        let mut evidence = vec![
            Evidence::AccessibilitySnapshot {
                page_id: page_id.clone(),
                nodes,
                truncated,
            },
            self.evidence(InteractionPath::EngineNative),
        ];
        if controls_omitted {
            evidence.push(Evidence::Configuration {
                name: "accessibilityControlsOmitted".into(),
                value: "true: form controls exist but were absent from the accessibility tree; use form_snapshot".into(),
            });
        }
        Ok(evidence)
    }
}

impl FirefoxCompanionWorker {
    async fn click_target(
        &self,
        page_id: &PageId,
        command: &ClickCommand,
        capture_download: bool,
    ) -> Result<Vec<Evidence>, CommandError> {
        let top_context = self.context(page_id).await?;
        // One re-resolve for a target the page re-rendered away between
        // resolution and the viewport preflight; a second detach just
        // fails. Only the preflight is retried: it runs before any pointer
        // input, so a click that landed is never repeated.
        let mut detach_retried = false;
        let (context, shared_id) = loop {
            let shadow_target = command
                .target
                .as_ref()
                .filter(|target| !target.shadow_path.is_empty());
            let (context, shared_id, owners) = if let Some(target) = shadow_target {
                let (context, owners) = self.resolve_input_scope(&top_context, target).await?;
                let shared_id = self.resolve_shadow_element(&context, target).await?;
                (context, shared_id, owners)
            } else {
                let (context, selector, owners) = self
                    .resolve_input_target_with_frames(
                        page_id,
                        &top_context,
                        &command.selector,
                        command.target.as_ref(),
                    )
                    .await?;
                let shared_id = self
                    .resolve_element(&context, &selector, command.target.is_some())
                    .await?;
                (context, shared_id, owners)
            };

            self.behavioral_scroll_into_view_if_needed(&context, &shared_id)
                .await?;
            match self.preflight_pointer_target(&context, &shared_id).await {
                Ok(shared_id) => {
                    self.preflight_frame_owners(&context, &shared_id, &owners)
                        .await?;
                    break (context, shared_id);
                }
                Err(error) if !detach_retried && error.code == ErrorCode::TargetDetached => {
                    detach_retried = true;
                }
                Err(error) => return Err(error),
            }
        };
        if capture_download {
            let response = self.transport.send(
                "script.callFunction",
                json!({
                    "functionDeclaration": "function automationDownloadLink(element){return element instanceof HTMLAnchorElement && element.hasAttribute('download');}",
                    "target": {"context": context, "sandbox": COMPANION_SANDBOX},
                    "arguments": [{"sharedId": shared_id}],
                    "awaitPromise": false,
                    "resultOwnership": "none",
                }),
            ).await?;
            let download_link = response
                .pointer("/result/value")
                .and_then(Value::as_bool)
                .ok_or_else(|| {
                    driver_error(
                        ErrorCode::BrowserCommandFailed,
                        "Firefox download-link inspection was unavailable",
                        false,
                    )
                })?;
            if download_link {
                if !command.modifiers.is_empty() {
                    return Err(driver_error(
                        ErrorCode::InvalidRequest,
                        "click modifiers are not supported by automatic download capture",
                        false,
                    ));
                }
                return worker_pool::EventsEngine::click_and_wait_for_download(
                    self,
                    page_id,
                    &ClickAndWaitForDownloadCommand {
                        selector: command.selector.clone(),
                        target: command.target.clone(),
                        timeout_ms: 30_000,
                    },
                )
                .await;
            }
        }
        let path =
            self.with_session_random(|random| self.mouse_simulator.generate_approach_path(random));

        self.dispatch_pointer_click(&context, &shared_id, Some(&path), &command.modifiers)
            .await?;
        Ok(self.with_redaction_diagnostics(vec![
            Evidence::Element {
                selector: command.selector.clone(),
                text: None,
            },
            self.evidence(InteractionPath::EngineNative),
        ]))
    }
}

#[async_trait]
impl worker_pool::InputEngine for FirefoxCompanionWorker {
    async fn control_action(
        &self,
        page_id: &PageId,
        command: &ControlActionCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        command
            .action
            .validate()
            .map_err(|message| driver_error(ErrorCode::InvalidRequest, message, false))?;
        let target = dom_engine::control_target_spec(&command.target);
        if !target.frame_path.is_empty()
            && matches!(command.action, ControlAction::SelectOne { .. })
        {
            return Err(driver_error(
                ErrorCode::PolicyDenied,
                "Firefox framed select control actions require private verification",
                false,
            ));
        }
        worker_pool::control_action_fill::run(self, page_id, command).await
    }

    async fn verify_framed_typed_value(
        &self,
        page_id: &PageId,
        command: &TypeTextCommand,
        _observed: Option<&str>,
        kind: &str,
    ) -> Result<Option<Vec<Evidence>>, CommandError> {
        let Some(target) = command
            .target
            .as_ref()
            .filter(|target| !target.frame_path.is_empty())
        else {
            return Ok(None);
        };
        let top_context = self.context(page_id).await?;
        let (context, selector) = self
            .resolve_input_target(page_id, &top_context, &command.selector, Some(target))
            .await?;
        let selector = serde_json::to_string(&selector)
            .map_err(|error| driver_error(ErrorCode::InvalidRequest, error.to_string(), false))?;
        let expected = serde_json::to_string(&command.value)
            .map_err(|error| driver_error(ErrorCode::InvalidRequest, error.to_string(), false))?;
        let kind = serde_json::to_string(kind)
            .map_err(|error| driver_error(ErrorCode::InvalidRequest, error.to_string(), false))?;
        let clear_first = command.clear_first;
        let response = self
            .transport
            .send(
                "script.evaluate",
                json!({
                    "expression": format!("(()=>{{const el={COMPOSED_QUERY}({selector});if(!el)return null;const expected={expected};const kind={kind};const actual=el instanceof HTMLInputElement&&(el.type==='checkbox'||el.type==='radio')?String(el.checked):String(el.value??'');const selected=kind==='select'&&el instanceof HTMLSelectElement?el.selectedOptions[0]:null;const norm=value=>String(value??'').trim().toLowerCase();const selectedLabelMatches=selected&&(norm(selected.label)===norm(expected)||norm(selected.textContent)===norm(expected));return actual===expected||(!{clear_first}&&kind!=='select'&&actual.endsWith(expected))||Boolean(selectedLabelMatches);}})()"),
                    "target": {"context": context, "sandbox": COMPANION_SANDBOX},
                    "awaitPromise": false,
                    "resultOwnership": "none",
                }),
            )
            .await?;
        match response.pointer("/result/value").and_then(Value::as_bool) {
            Some(true) => Ok(Some(vec![
                Evidence::Inspection {
                    selector: None,
                    url: String::new(),
                    title: String::new(),
                    text: "[redacted]".into(),
                    html: None,
                    truncated: false,
                },
                self.evidence(InteractionPath::EngineNative),
            ])),
            Some(false) => Err(driver_error(
                ErrorCode::VerificationFailed,
                "typed value did not match private frame state",
                true,
            )),
            None => Err(driver_error(
                ErrorCode::TargetNotFound,
                "Firefox framed input was unavailable for verification",
                false,
            )),
        }
    }

    async fn click(
        &self,
        page_id: &PageId,
        command: &ClickCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        self.click_target(page_id, command, true).await
    }

    async fn click_xy(
        &self,
        page_id: &PageId,
        x: f64,
        y: f64,
    ) -> Result<Vec<Evidence>, CommandError> {
        if !x.is_finite() || !y.is_finite() {
            return Err(driver_error(
                ErrorCode::InvalidRequest,
                "vision click coordinates must be finite",
                false,
            ));
        }
        let context = self.context(page_id).await?;
        self.transport
            .send(
                "input.performActions",
                json!({
                    "context": context,
                    "actions": [{
                        "type": "pointer",
                        "id": "automation-runtime-vision-pointer",
                        "parameters": {"pointerType": "mouse"},
                        "actions": [
                            {
                                "type": "pointerMove",
                                "x": x,
                                "y": y,
                                "duration": 0,
                                "origin": "viewport"
                            },
                            {"type": "pointerDown", "button": 0},
                            {"type": "pointerUp", "button": 0}
                        ]
                    }]
                }),
            )
            .await?;
        Ok(vec![
            Evidence::Configuration {
                name: "visionClick".into(),
                value: format!("{x},{y}"),
            },
            self.evidence(InteractionPath::EngineNative),
        ])
    }

    async fn upload_files(
        &self,
        page_id: &PageId,
        command: &UploadFilesCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        let download_dir = self
            .downloads_dir
            .as_ref()
            .zip(self.session_id.as_ref())
            .map(|(root, session)| worker_pool::session_download_dir(root, session));
        let resolved_uploads = worker_pool::upload::resolve_upload_sources(
            &command.paths,
            &self.upload_roots,
            self.artifacts.as_ref(),
            self.session_id.as_ref(),
            download_dir.as_deref(),
        )
        .await?;
        let context = self.context(page_id).await?;
        let (context, selector) = self
            .resolve_input_target(
                page_id,
                &context,
                &command.selector,
                command.target.as_ref(),
            )
            .await?;
        let selector_json = serde_json::to_string(&selector)
            .map_err(|error| driver_error(ErrorCode::InvalidRequest, error.to_string(), false))?;
        let probe = self.transport.send("script.evaluate", json!({
            "expression": format!("(()=>{{const matches={COMPOSED_QUERY_ALL}({selector_json});if(matches.length===0)return 'missing';if(matches.length!==1)return 'ambiguous';const input=matches[0];if(!(input instanceof HTMLInputElement)||input.type!=='file')return 'non-file';if(input.disabled)return 'disabled';return 'valid';}})()"),
            "target": {"context": context, "sandbox": COMPANION_SANDBOX},
            "awaitPromise": false,
            "resultOwnership": "none",
        })).await?;
        match probe.pointer("/result/value").and_then(Value::as_str) {
            Some("valid") => {}
            Some("ambiguous") => {
                return Err(driver_error(
                    ErrorCode::TargetAmbiguous,
                    "Firefox file input is ambiguous",
                    false,
                ))
            }
            Some("missing") => {
                return Err(driver_error(
                    ErrorCode::TargetNotFound,
                    "Firefox file input was not found",
                    false,
                ))
            }
            Some("non-file") | Some("disabled") => {
                return Err(driver_error(
                    ErrorCode::TargetNotFound,
                    "Firefox target is not an enabled file input",
                    false,
                ))
            }
            _ => {
                return Err(driver_error(
                    ErrorCode::BrowserCommandFailed,
                    "Firefox file input probe returned an invalid result",
                    false,
                ))
            }
        }
        // `input.setFiles` selects the files and fires trusted `input` and
        // `change` events whether or not the input is rendered.
        let shared_id = self.resolve_element(&context, &selector, true).await?;
        let mut upload_cache = self.upload_cache.lock().await;
        let resolved_uploads = upload_cache.prepare(resolved_uploads)?;
        let paths = &resolved_uploads.paths;
        let file_count = paths.len();
        let files = paths
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        let digests = worker_pool::upload::content_digests(paths)?;
        upload_cache.commit(resolved_uploads);
        self.transport
            .send(
                "input.setFiles",
                json!({
                    "context": context,
                    "element": {"sharedId": shared_id},
                    "files": files,
                }),
            )
            .await?;
        let verified = self
            .transport
            .send(
                "script.evaluate",
                json!({
                    "expression": format!("{COMPOSED_QUERY}({selector_json})?.files?.length ?? -1"),
                    "target": {"context": context, "sandbox": COMPANION_SANDBOX},
                    "awaitPromise": false,
                    "resultOwnership": "none",
                }),
            )
            .await?;
        if verified.pointer("/result/value").and_then(Value::as_u64) != Some(file_count as u64) {
            return Err(driver_error(
                ErrorCode::VerificationFailed,
                "Firefox file selection count did not match",
                false,
            ));
        }
        let opaque = worker_pool::upload::opaque_upload_paths(&command.paths);
        Ok(vec![
            Evidence::Upload {
                selector: command.selector.clone(),
                paths: opaque,
                sha256: digests,
            },
            self.evidence(InteractionPath::EngineNative),
        ])
    }

    async fn type_text(
        &self,
        page_id: &PageId,
        command: &TypeTextCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        if command.value.chars().count() > MAX_TYPE_CODEPOINTS {
            return Err(driver_error(
                ErrorCode::InvalidRequest,
                format!("native keyboard input exceeds {MAX_TYPE_CODEPOINTS} codepoints"),
                false,
            ));
        }
        let context = self.context(page_id).await?;
        if let Some(expected) = &command.expected_url {
            let tree = self
                .transport
                .send(
                    "browsingContext.getTree",
                    json!({"root": context, "maxDepth": 0}),
                )
                .await?;
            let current = tree
                .pointer("/contexts/0/url")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if current != expected {
                return Err(driver_error(
                    ErrorCode::VerificationFailed,
                    format!("page URL is {current}, not the expected {expected}"),
                    false,
                ));
            }
        }
        let (context, selector) = self
            .resolve_input_target(
                page_id,
                &context,
                &command.selector,
                command.target.as_ref(),
            )
            .await?;
        let selector_json = serde_json::to_string(&selector)
            .map_err(|error| driver_error(ErrorCode::InvalidRequest, error.to_string(), false))?;
        let value_json = serde_json::to_string(&command.value)
            .map_err(|error| driver_error(ErrorCode::InvalidRequest, error.to_string(), false))?;
        let private_frame = command
            .target
            .as_ref()
            .is_some_and(|target| !target.frame_path.is_empty());
        let selection = self.transport.send("script.evaluate", json!({
            "expression": format!("(()=>{{const element={COMPOSED_QUERY}({selector_json});if(element instanceof HTMLInputElement&&(element.type==='checkbox'||element.type==='radio')){{if({value_json}!=='true'&&{value_json}!=='false')return 'invalid-checked';const checked={value_json}==='true';if(element.type==='radio'&&!checked)return 'radio-uncheck';if(element.checked!==checked)element.click();return `checked:${{element.checked}}`;}}if(!(element instanceof HTMLSelectElement))return 'not-select';const wanted={value_json};const norm=s=>s.trim().toLowerCase();const byValue=[...element.options].filter(option=>option.value===wanted);const options=byValue.length?byValue:[...element.options].filter(option=>norm(option.label)===norm(wanted)||norm(option.textContent)===norm(wanted));if(options.length===0)return 'missing';if(options.length!==1)return 'ambiguous';if(options[0].disabled)return 'disabled';element.value=options[0].value;element.dispatchEvent(new Event('input',{{bubbles:true}}));element.dispatchEvent(new Event('change',{{bubbles:true}}));return element.value===options[0].value?({private_frame}?'selected:[redacted]':`selected:${{element.value}}`):'missing';}})()"),
            "target": {"context": context, "sandbox": COMPANION_SANDBOX},
            "awaitPromise": false,
            "resultOwnership": "none",
        })).await?;
        match selection.pointer("/result/value").and_then(Value::as_str) {
            Some(value) if value.starts_with("selected:") => {
                let selected_value = value.trim_start_matches("selected:");
                let selected_value = if command
                    .target
                    .as_ref()
                    .is_some_and(|target| !target.frame_path.is_empty())
                {
                    "[redacted]"
                } else {
                    selected_value
                };
                let mut evidence = vec![
                    Evidence::Element {
                        selector: command.selector.clone(),
                        text: Some(selected_value.to_owned()),
                    },
                    Evidence::Configuration {
                        name: "typedControlKind".into(),
                        value: "select".into(),
                    },
                    self.evidence(InteractionPath::ExtensionApi),
                ];
                evidence.extend(
                    form_control_validity_evidence(&self.transport, &context, &selector_json)
                        .await?,
                );
                return Ok(self.with_redaction_diagnostics(evidence));
            }
            Some("missing") | Some("disabled") => {
                return Err(driver_error(
                    ErrorCode::TargetNotFound,
                    "select option value is missing or disabled",
                    false,
                ))
            }
            Some("ambiguous") => {
                return Err(driver_error(
                    ErrorCode::TargetAmbiguous,
                    "select option value is ambiguous",
                    false,
                ))
            }
            Some("not-select") => {}
            Some(value @ ("checked:true" | "checked:false")) => {
                let mut evidence = vec![
                    Evidence::Element {
                        selector: command.selector.clone(),
                        text: Some(value.trim_start_matches("checked:").into()),
                    },
                    Evidence::Configuration {
                        name: "typedControlKind".into(),
                        value: "checkable".into(),
                    },
                    self.evidence(InteractionPath::ExtensionApi),
                ];
                evidence.extend(
                    form_control_validity_evidence(&self.transport, &context, &selector_json)
                        .await?,
                );
                return Ok(self.with_redaction_diagnostics(evidence));
            }
            Some("invalid-checked") | Some("radio-uncheck") => {
                return Err(driver_error(
                    ErrorCode::InvalidRequest,
                    "checkable control requires a valid supported checked state",
                    false,
                ))
            }
            _ => {
                return Err(driver_error(
                    ErrorCode::BrowserCommandFailed,
                    "Firefox select probe returned an invalid result",
                    false,
                ))
            }
        }
        let shared_id = self
            .resolve_element(&context, &selector, command.target.is_some())
            .await?;
        self.behavioral_scroll_into_view_if_needed(&context, &shared_id)
            .await?;
        let path =
            self.with_session_random(|random| self.mouse_simulator.generate_approach_path(random));
        self.perform_pointer_click(&context, &shared_id, Some(&path), &[])
            .await?;
        // A page may swap the field for an editor as it takes focus; keys sent
        // before focus settles land in the field being removed.
        let replaced = settle_typing_focus(&self.transport, &context, &selector_json).await?;

        let humanize = self.humanization_enabled.load(Ordering::Relaxed);
        // A simulated mistake can trigger a page action before the correction
        // arrives, such as advancing focus to the next code box.
        let literal_typing = (!humanize).then(|| {
            TypingSimulator::new(
                behavioral_engine::TextConfig::default()
                    .with_correction_probability(0.0)
                    .with_copy_paste_probability(0.0),
            )
        });
        let simulator = literal_typing.as_ref().unwrap_or(&self.typing_simulator);
        let typing_actions = self.with_session_random(|random| {
            let mut actions = Vec::new();
            if humanize {
                let config = BehavioralConfig {
                    session_jitter: self.session_jitter,
                    ..BehavioralConfig::default()
                };
                let pause_ms = session_pause(random, &config).as_millis() as u64;
                if pause_ms > 0 {
                    actions.push(behavioral_engine::TypingAction::Pause {
                        duration_ms: pause_ms,
                    });
                }
            }
            actions.extend(simulator.generate_with_clear(
                random,
                &command.value,
                command.clear_first,
            ));
            actions
        });

        let bidi_actions = Self::behavioral_typing_to_bidi(&context, &typing_actions);

        self.transport
            .send("input.performActions", bidi_actions)
            .await?;
        let typed = if command
            .target
            .as_ref()
            .is_some_and(|target| !target.frame_path.is_empty())
        {
            "[redacted]".to_owned()
        } else if replaced {
            read_focused_text(&self.transport, &context).await?
        } else {
            // Enter in the text submits the form; once the page navigates
            // the control is gone and cannot be read back.
            match read_typed_control_value(&self.transport, &context, &selector_json).await {
                Ok(value) => value,
                Err(_) if command.value.contains(['\n', '\r']) => {
                    command.value.replace(['\n', '\r'], "")
                }
                Err(error) => return Err(error),
            }
        };
        let mut evidence = vec![
            Evidence::Element {
                selector: command.selector.clone(),
                text: Some(typed),
            },
            Evidence::Configuration {
                name: "typedControlKind".into(),
                value: "text".into(),
            },
            self.evidence(InteractionPath::EngineNative),
        ];
        if replaced {
            evidence.push(Evidence::Configuration {
                name: "typedControlReplaced".into(),
                value: "true".into(),
            });
        }
        // Only record humanization evidence when timing was actually
        // synthesized; a session that did not opt in drives input directly.
        if humanize {
            evidence.push(Evidence::Humanization {
                engine: "behavioral-engine".to_owned(),
                actions: u32::try_from(typing_actions.len()).unwrap_or(u32::MAX),
                synthesized_ms: behavioral_engine::synthesized_total_ms(&typing_actions),
            });
        }
        // A replaced field is gone or inert; the replacement has no validity
        // state of its own to report.
        match form_control_validity_evidence(&self.transport, &context, &selector_json).await {
            Ok(validity) => evidence.extend(validity),
            Err(_) if replaced || command.value.contains(['\n', '\r']) => {}
            Err(error) => return Err(error),
        }
        Ok(self.with_redaction_diagnostics(evidence))
    }
}

pub struct FirefoxPreparedControl {
    context: String,
    selector: String,
    spec: TargetSpec,
}

#[async_trait]
impl worker_pool::control_action_fill::ControlActionAdapter for FirefoxCompanionWorker {
    type Prepared = FirefoxPreparedControl;

    fn detached(&self) -> CommandError {
        driver_error(
            ErrorCode::TargetDetached,
            "form control was replaced after dispatch",
            true,
        )
    }

    async fn read_snapshot(
        &self,
        page_id: &PageId,
        after: bool,
    ) -> Result<types::FormSnapshot, CommandError> {
        let evidence = worker_pool::ObservationEngine::form_snapshot(self, page_id, None).await?;
        evidence
            .into_iter()
            .find_map(|item| match item {
                Evidence::FormSnapshot { snapshot } => Some(snapshot),
                _ => None,
            })
            .ok_or_else(|| {
                driver_error(
                    ErrorCode::BrowserCommandFailed,
                    if after {
                        "missing post-action form snapshot"
                    } else {
                        "missing form snapshot"
                    },
                    after,
                )
            })
    }

    async fn resolve(
        &self,
        page_id: &PageId,
        target: &FormControlTarget,
        _require_visible: bool,
    ) -> Result<FirefoxPreparedControl, CommandError> {
        let spec = dom_engine::control_target_spec(target);
        let top_context = self.context(page_id).await?;
        let (context, selector) = self
            .resolve_input_target(page_id, &top_context, "", Some(&spec))
            .await?;
        Ok(FirefoxPreparedControl {
            context,
            selector,
            spec,
        })
    }

    async fn describe(
        &self,
        prepared: &FirefoxPreparedControl,
        target: &FormControlTarget,
    ) -> Result<Option<FormControl>, CommandError> {
        self.describe_control(&prepared.context, &prepared.selector, target)
            .await
    }

    async fn recover(
        &self,
        page_id: &PageId,
        target: &FormControlTarget,
        require_visible: bool,
        _activated: bool,
    ) -> Result<Option<(FirefoxPreparedControl, FormControl)>, CommandError> {
        match self.resolve(page_id, target, require_visible).await {
            Ok(prepared) => Ok(self
                .describe(&prepared, target)
                .await
                .ok()
                .flatten()
                .map(|control| (prepared, control))),
            Err(_) => Ok(None),
        }
    }

    async fn leave(&self, prepared: &FirefoxPreparedControl) -> Result<bool, CommandError> {
        let selector = serde_json::to_string(&prepared.selector)
            .map_err(|error| driver_error(ErrorCode::InvalidRequest, error.to_string(), false))?;
        let script = worker_pool::typed_focus::LEAVE_FIELD_SCRIPT;
        let response = self
            .transport
            .send(
                "script.evaluate",
                json!({
                    "expression": format!("(()=>{{const el={COMPOSED_QUERY}({selector});if(!el)return false;{script}}})()"),
                    "target": {"context": prepared.context, "sandbox": COMPANION_SANDBOX},
                    "awaitPromise": true,
                    "resultOwnership": "none",
                }),
            )
            .await?;
        Ok(response
            .pointer("/result/value")
            .and_then(Value::as_bool)
            .unwrap_or(false))
    }

    async fn type_text(
        &self,
        page_id: &PageId,
        prepared: &FirefoxPreparedControl,
        _target: &FormControlTarget,
        value: &str,
        clear_first: bool,
    ) -> Result<(), CommandError> {
        worker_pool::InputEngine::type_text(
            self,
            page_id,
            &TypeTextCommand {
                selector: String::new(),
                target: Some(prepared.spec.clone()),
                value: value.to_owned(),
                clear_first,
                expected_url: None,
            },
        )
        .await?;
        Ok(())
    }

    async fn set_checked(
        &self,
        page_id: &PageId,
        prepared: &FirefoxPreparedControl,
        _target: &FormControlTarget,
        checked: bool,
    ) -> Result<(), CommandError> {
        // Firefox checks a box by typing the bool. That is this adapter's
        // primitive, not a Chromium call.
        worker_pool::InputEngine::type_text(
            self,
            page_id,
            &TypeTextCommand {
                selector: String::new(),
                target: Some(prepared.spec.clone()),
                value: checked.to_string(),
                clear_first: false,
                expected_url: None,
            },
        )
        .await?;
        Ok(())
    }

    async fn select_one(
        &self,
        page_id: &PageId,
        prepared: &FirefoxPreparedControl,
        _target: &FormControlTarget,
        value: &str,
        _kind: types::FormControlKind,
    ) -> Result<String, CommandError> {
        self.select_option_committed(page_id, &prepared.spec, value)
            .await
    }

    async fn select_many(
        &self,
        page_id: &PageId,
        prepared: &FirefoxPreparedControl,
        _target: &FormControlTarget,
        values: &[String],
        _kind: types::FormControlKind,
    ) -> Result<Option<Vec<String>>, CommandError> {
        self.evaluate_control_script(page_id, &prepared.spec, &format!("const requested=new Set({});if(!(el instanceof HTMLSelectElement)||!el.multiple)return false;const norm=s=>s.trim().toLowerCase();const wanted=new Map();for(const value of requested){{const byValue=[...el.options].filter(option=>option.value===value);const matches=byValue.length?byValue:[...el.options].filter(option=>norm(option.label)===norm(value)||norm(option.textContent)===norm(value));if(matches.length!==1||matches[0].disabled)return false;wanted.set(matches[0].value,true)}}for(const option of el.options)option.selected=wanted.has(option.value);", serde_json::to_string(values).map_err(|error| driver_error(ErrorCode::InvalidRequest, error.to_string(), false))?)).await?;
        Ok(None)
    }

    async fn set_files(
        &self,
        page_id: &PageId,
        prepared: &FirefoxPreparedControl,
        _target: &FormControlTarget,
        _before: &FormControl,
        paths: &[String],
    ) -> Result<(), CommandError> {
        worker_pool::InputEngine::upload_files(
            self,
            page_id,
            &UploadFilesCommand {
                selector: String::new(),
                target: Some(prepared.spec.clone()),
                paths: paths.to_vec(),
            },
        )
        .await?;
        Ok(())
    }

    async fn clear(
        &self,
        page_id: &PageId,
        prepared: &FirefoxPreparedControl,
        _target: &FormControlTarget,
        kind: types::FormControlKind,
    ) -> Result<(), CommandError> {
        if kind == types::FormControlKind::ContentEditable {
            worker_pool::InputEngine::type_text(
                self,
                page_id,
                &TypeTextCommand {
                    selector: String::new(),
                    target: Some(prepared.spec.clone()),
                    value: String::new(),
                    clear_first: true,
                    expected_url: None,
                },
            )
            .await?;
            return Ok(());
        }
        self.evaluate_control_script(page_id, &prepared.spec, "if(el instanceof HTMLSelectElement)for(const option of el.options)option.selected=false;else if(el instanceof HTMLInputElement&&(el.type==='checkbox'||el.type==='radio'))el.checked=false;else if('value'in el)el.value='';else if(el.isContentEditable)el.textContent='';else return false;").await?;
        Ok(())
    }

    async fn activate(
        &self,
        page_id: &PageId,
        prepared: &FirefoxPreparedControl,
        _target: &FormControlTarget,
    ) -> Result<(), CommandError> {
        worker_pool::InputEngine::click(
            self,
            page_id,
            &ClickCommand {
                selector: String::new(),
                target: Some(prepared.spec.clone()),
                boundary: false,
                expected_url: None,
                modifiers: Vec::new(),
            },
        )
        .await?;
        Ok(())
    }

    async fn fill_credential(
        &self,
        page_id: &PageId,
        prepared: &FirefoxPreparedControl,
        _target: &FormControlTarget,
        name: &str,
    ) -> Result<(), CommandError> {
        let origin = self.context_origin(&prepared.context).await?;
        let credential = worker_pool::credentials::select(&self.credentials, name, &origin)?;
        let secret = worker_pool::credentials::resolve(credential).await?;
        if self.context_origin(&prepared.context).await? != origin {
            return Err(driver_error(
                ErrorCode::PolicyDenied,
                "the field's page changed origin while its credential was read",
                false,
            ));
        }
        self.evaluate_control_script(page_id, &prepared.spec, &secret.fill_script())
            .await?;
        Ok(())
    }

    fn decorate(&self, mut evidence: Vec<Evidence>) -> Vec<Evidence> {
        evidence.push(self.evidence(InteractionPath::EngineNative));
        evidence
    }
}

#[async_trait]
impl worker_pool::EventsEngine for FirefoxCompanionWorker {
    async fn click_and_wait_for_popup(
        &self,
        page_id: &PageId,
        command: &ClickAndWaitForPopupCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        let opener = self.context(page_id).await?;
        let mut events = self.transport.subscribe_events().ok_or_else(|| {
            driver_error(
                ErrorCode::BrowserCommandFailed,
                "Firefox BiDi transport cannot observe popup contexts",
                false,
            )
        })?;
        // Capture the discovery generation before the click creates the popup.
        // A ticket opened afterward treats that already-known target as stale.
        let popup_page_id = PageId::new();
        let binding = self
            .observer
            .begin_page_binding(&self.current_lease(), &popup_page_id)
            .await?;
        let click_command = ClickCommand {
            selector: command.selector.clone(),
            target: command.target.clone(),
            boundary: true,
            expected_url: None,
            modifiers: Vec::new(),
        };
        let deadline =
            tokio::time::Instant::now() + Duration::from_millis(command.timeout_ms.max(1));
        let click = worker_pool::InputEngine::click(self, page_id, &click_command);
        // Consume contextCreated while the popup is still blank. Waiting for
        // native click completion lets its navigation outrun the title proof.
        let bind_popup = async {
            let (popup_context, popup_url) = tokio::time::timeout_at(deadline, async {
                loop {
                    let event = events.recv().await.map_err(|_| {
                        driver_error(
                            ErrorCode::BrowserCommandFailed,
                            "Firefox popup event stream closed",
                            false,
                        )
                    })?;
                    if let Some(popup) = popup_context_from_event(&event, &opener) {
                        return Ok::<_, CommandError>(popup);
                    }
                }
            })
            .await
            .map_err(|_| {
                driver_error(
                    ErrorCode::WaitConditionTimedOut,
                    format!(
                        "Firefox popup did not open within {} ms",
                        command.timeout_ms
                    ),
                    false,
                )
            })??;
            tokio::task::yield_now().await;
            while let Ok(event) = events.try_recv() {
                if popup_context_from_event(&event, &opener).is_some() {
                    return Err(driver_error(
                        ErrorCode::TargetAmbiguous,
                        "Firefox click opened multiple popup contexts",
                        false,
                    ));
                }
            }
            let (popup_page_id, title) = self
                .bind_existing_popup(&popup_context, popup_page_id, binding)
                .await?;
            Ok::<_, CommandError>((popup_page_id, title, popup_url))
        };
        let (click_evidence, (popup_page_id, title, popup_url)) =
            tokio::try_join!(click, bind_popup)?;
        let budget = deadline
            .saturating_duration_since(tokio::time::Instant::now())
            .min(worker_pool::navigation_settle::NAVIGATION_SETTLE_CAP);
        let settled = if budget.is_zero() {
            None
        } else {
            // A BiDi read can outlast the settle loop's own budget.
            tokio::time::timeout_at(
                deadline,
                worker_pool::NavigationEngine::settle_page(
                    self,
                    &popup_page_id,
                    budget,
                    Some(&popup_url),
                ),
            )
            .await
            .ok()
            .flatten()
        };
        // Settlement can return a cached read after the context was destroyed.
        let fate = match self.context(&popup_page_id).await {
            Ok(_) => {
                let (url, title) =
                    settled.unwrap_or_else(|| (popup_url, page_title_evidence(title)));
                worker_pool::PopupFate::Open {
                    page_id: popup_page_id,
                    url,
                    title,
                }
            }
            Err(error) if error.code == ErrorCode::NotFound => worker_pool::PopupFate::Closed {
                page_id: popup_page_id,
            },
            Err(error) => return Err(error),
        };
        Ok(worker_pool::popup_evidence(
            page_id.clone(),
            fate,
            click_evidence,
        ))
    }

    async fn click_and_wait_for_download(
        &self,
        page_id: &PageId,
        command: &ClickAndWaitForDownloadCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        let context = self.context(page_id).await?;
        let session = self.session_id.as_ref().ok_or_else(|| {
            driver_error(
                ErrorCode::InvalidRequest,
                "Firefox download requires a runtime session",
                false,
            )
        })?;
        let artifacts = self.artifacts.as_ref().ok_or_else(|| {
            driver_error(
                ErrorCode::InvalidRequest,
                "Firefox download artifact store is not configured",
                false,
            )
        })?;
        let root = self.downloads_dir.as_ref().ok_or_else(|| {
            driver_error(
                ErrorCode::InvalidRequest,
                "Firefox download directory is not configured",
                false,
            )
        })?;
        let destination = root.join(session.0.to_string());
        std::fs::create_dir_all(&destination).map_err(|_| {
            driver_error(
                ErrorCode::PolicyDenied,
                "Firefox download directory is unavailable",
                false,
            )
        })?;
        let destination = std::fs::canonicalize(&destination).map_err(|_| {
            driver_error(
                ErrorCode::PolicyDenied,
                "Firefox download directory is invalid",
                false,
            )
        })?;
        self.transport
            .send(
                "browser.setDownloadBehavior",
                json!({
                    "downloadBehavior": {"type": "allowed", "destinationFolder": destination},
                }),
            )
            .await?;
        let mut events = self.transport.subscribe_events().ok_or_else(|| {
            driver_error(
                ErrorCode::BrowserCommandFailed,
                "Firefox BiDi transport cannot observe downloads",
                false,
            )
        })?;
        // A frame reports its downloads under its own browsing context.
        let contexts = tree_contexts(
            &self
                .transport
                .send("browsingContext.getTree", json!({"root": context}))
                .await?,
        );
        let ours = |event: &crate::bidi::BidiEvent| {
            event
                .params
                .get("context")
                .and_then(Value::as_str)
                .is_some_and(|context| contexts.contains(context))
        };
        let click_evidence = self
            .click_target(
                page_id,
                &ClickCommand {
                    selector: command.selector.clone(),
                    target: command.target.clone(),
                    boundary: true,
                    expected_url: None,
                    modifiers: Vec::new(),
                },
                false,
            )
            .await?;
        let timeout = Duration::from_millis(command.timeout_ms.max(1));
        let (navigation, filename) = tokio::time::timeout(timeout, async {
            loop {
                let event = events.recv().await.map_err(|_| {
                    driver_error(
                        ErrorCode::BrowserCommandFailed,
                        "Firefox download event stream closed",
                        false,
                    )
                })?;
                if event.method == "browsingContext.downloadWillBegin" && ours(&event) {
                    let navigation = event
                        .params
                        .get("navigation")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    let filename = event
                        .params
                        .get("suggestedFilename")
                        .and_then(Value::as_str)
                        .ok_or_else(|| {
                            driver_error(
                                ErrorCode::BrowserCommandFailed,
                                "Firefox download event has no filename",
                                false,
                            )
                        })?;
                    return Ok::<_, CommandError>((navigation, filename.to_owned()));
                }
            }
        })
        .await
        .map_err(|_| {
            driver_error(
                ErrorCode::WaitConditionTimedOut,
                "Firefox download did not begin before timeout",
                false,
            )
        })??;
        tokio::time::timeout(timeout, async {
            loop {
                let event = events.recv().await.map_err(|_| {
                    driver_error(
                        ErrorCode::BrowserCommandFailed,
                        "Firefox download event stream closed",
                        false,
                    )
                })?;
                if event.method == "browsingContext.downloadWillBegin" && ours(&event) {
                    return Err(driver_error(
                        ErrorCode::TargetAmbiguous,
                        "Firefox click began multiple downloads",
                        false,
                    ));
                }
                if event.method == "browsingContext.downloadEnd"
                    && ours(&event)
                    && event.params.get("navigation").and_then(Value::as_str)
                        == navigation.as_deref()
                {
                    return match event.params.get("status").and_then(Value::as_str) {
                        Some("complete") => Ok(()),
                        _ => Err(driver_error(
                            ErrorCode::BrowserCommandFailed,
                            "Firefox download was canceled or failed",
                            false,
                        )),
                    };
                }
            }
        })
        .await
        .map_err(|_| {
            driver_error(
                ErrorCode::WaitConditionTimedOut,
                "Firefox download did not complete before timeout",
                false,
            )
        })??;
        let safe_name = std::path::Path::new(&filename)
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| *name == filename && !name.is_empty())
            .ok_or_else(|| {
                driver_error(
                    ErrorCode::BrowserCommandFailed,
                    "Firefox suggested an unsafe download filename",
                    false,
                )
            })?;
        let path = destination.join(safe_name);
        let canonical = std::fs::canonicalize(&path).map_err(|_| {
            driver_error(
                ErrorCode::BrowserCommandFailed,
                "Firefox completed download file is unavailable",
                false,
            )
        })?;
        if !canonical.starts_with(&destination) {
            return Err(driver_error(
                ErrorCode::PolicyDenied,
                "Firefox download escaped its owned directory",
                false,
            ));
        }
        let bytes = std::fs::read(&canonical).map_err(|_| {
            driver_error(
                ErrorCode::BrowserCommandFailed,
                "Firefox completed download cannot be read",
                false,
            )
        })?;
        let record = artifacts
            .put(
                session,
                page_id,
                "application/octet-stream",
                "bin",
                &bytes,
                MAX_UPLOAD_BYTES as usize,
            )
            .await
            .map_err(|error| {
                driver_error(
                    ErrorCode::BrowserCommandFailed,
                    format!("Firefox download artifact failed: {error}"),
                    false,
                )
            })?;
        let mut evidence = vec![Evidence::Download {
            filename: safe_name.to_owned(),
            path: format!("artifact://{}", record.artifact_id),
            bytes: record.bytes,
            sha256: record.sha256,
            saved_to: Some(safe_name.to_owned()),
        }];
        evidence.extend(click_evidence);
        Ok(evidence)
    }

    async fn network_log(
        &self,
        page_id: &PageId,
        command: &types::NetworkLogCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        let entries = self.har_recorder.take(command.clear).await;
        let page_url = String::new();
        let document = worker_pool::har_document(&entries, &page_url);
        let bytes = serde_json::to_vec(&document)
            .map_err(|error| driver_error(ErrorCode::Internal, error.to_string(), false))?;
        let record = self
            .artifacts
            .as_ref()
            .ok_or_else(|| {
                driver_error(
                    ErrorCode::BrowserCommandFailed,
                    "Firefox HAR artifact storage is not configured",
                    false,
                )
            })?
            .put(
                self.session_id.as_ref().ok_or_else(page_missing)?,
                page_id,
                "application/json",
                "har",
                &bytes,
                MAX_SCREENSHOT_BYTES,
            )
            .await
            .map_err(|error| {
                driver_error(ErrorCode::BrowserCommandFailed, error.to_string(), false)
            })?;
        Ok(vec![Evidence::HarArtifact {
            artifact_id: record.artifact_id,
            media_type: record.media_type,
            bytes: record.bytes,
            sha256: record.sha256,
            entries: entries.len() as u32,
        }])
    }

    async fn handle_dialog(
        &self,
        page_id: &PageId,
        command: &types::HandleDialogCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        let timeout = std::time::Duration::from_millis(
            command.timeout_ms.unwrap_or(30_000).clamp(1, 300_000),
        );
        let context = self.context(page_id).await?;
        let deadline = std::time::Instant::now() + timeout;
        let prompt = loop {
            let pending = self.pending_prompts.write().await.remove(&context);
            if let Some(prompt) = pending {
                break prompt;
            }
            if std::time::Instant::now() >= deadline {
                return Err(driver_error(
                    ErrorCode::DeadlineExceeded,
                    format!("no user prompt opened within {}ms", timeout.as_millis()),
                    true,
                ));
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        };
        let accept = matches!(command.action, types::DialogAction::Accept);
        self.transport
            .send(
                "browsingContext.handleUserPrompt",
                json!({"context": context, "accept": accept}),
            )
            .await
            .map_err(|error| {
                driver_error(
                    ErrorCode::BrowserCommandFailed,
                    format!("Firefox user prompt handling failed: {}", error.message),
                    false,
                )
            })?;
        Ok(vec![Evidence::Dialog {
            dialog_type: prompt.prompt_type,
            message: prompt.message,
            action: if accept {
                "accept".into()
            } else {
                "dismiss".into()
            },
        }])
    }
}

#[async_trait]
impl worker_pool::CaptureEngine for FirefoxCompanionWorker {
    async fn capture_screenshot(
        &self,
        page_id: &PageId,
        command: &CaptureScreenshotCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        if !matches!(command.mode, ScreenshotMode::Viewport) {
            return Err(driver_error(
                ErrorCode::InvalidRequest,
                "Firefox currently supports viewport screenshots only",
                false,
            ));
        }
        let session_id = self.session_id.as_ref().ok_or_else(|| {
            driver_error(
                ErrorCode::ScreenshotCaptureFailed,
                "Firefox screenshot artifact storage is not configured",
                false,
            )
        })?;
        let artifacts = self.artifacts.as_ref().ok_or_else(|| {
            driver_error(
                ErrorCode::ScreenshotCaptureFailed,
                "Firefox screenshot artifact storage is not configured",
                false,
            )
        })?;
        let context = self.context(page_id).await?;
        let captured_at = types::WireTimestamp::now();
        let url = self
            .transport
            .send(
                "script.evaluate",
                json!({
                    "expression": "globalThis.location.href",
                    "target": {"context": context, "sandbox": COMPANION_SANDBOX},
                    "awaitPromise": false,
                    "resultOwnership": "none",
                }),
            )
            .await
            .ok()
            .and_then(|response| {
                response
                    .pointer("/result/value")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            });
        let response = self
            .transport
            .send(
                "browsingContext.captureScreenshot",
                json!({"context": context, "origin": "viewport"}),
            )
            .await?;
        let encoded = response
            .get("data")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                driver_error(
                    ErrorCode::ScreenshotCaptureFailed,
                    "Firefox screenshot omitted PNG data",
                    false,
                )
            })?;
        if encoded.len() > MAX_SCREENSHOT_BYTES.saturating_mul(4) / 3 + 8 {
            return Err(driver_error(
                ErrorCode::ScreenshotCaptureFailed,
                "Firefox screenshot exceeded its encoded bound",
                false,
            ));
        }
        let bytes = BASE64.decode(encoded).map_err(|_| {
            driver_error(
                ErrorCode::ScreenshotCaptureFailed,
                "Firefox screenshot returned invalid base64",
                false,
            )
        })?;
        if bytes.len() > MAX_SCREENSHOT_BYTES {
            return Err(driver_error(
                ErrorCode::ScreenshotCaptureFailed,
                "Firefox screenshot exceeded its byte bound",
                false,
            ));
        }
        let bytes = command
            .max_edge
            .and_then(|edge| artifact_store::image::shrink_png(&bytes, edge))
            .unwrap_or(bytes);
        let record = artifacts
            .put_png(session_id, page_id, &bytes)
            .await
            .map_err(|error| {
                driver_error(ErrorCode::ScreenshotCaptureFailed, error.to_string(), false)
            })?;
        Ok(vec![Evidence::Screenshot {
            artifact_id: record.artifact_id,
            media_type: record.media_type,
            width: record.width,
            height: record.height,
            bytes: record.bytes,
            sha256: record.sha256,
            origin: types::ScreenshotOrigin {
                session_id: Some(session_id.clone()),
                workflow_id: None,
                page_id: Some(page_id.clone()),
                url,
                captured_at: Some(captured_at),
            },
        }])
    }

    async fn print_to_pdf(
        &self,
        page_id: &PageId,
        command: &types::PrintToPdfCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        let context = self.context(page_id).await?;
        if let Some(scale) = command.scale {
            if !(0.1..=2.0).contains(&scale) {
                return Err(driver_error(
                    ErrorCode::InvalidRequest,
                    "PDF scale must be within 0.1..=2.0",
                    false,
                ));
            }
        }
        let mut params = json!({
            "context": context,
            "landscape": command.landscape,
            "background": command.print_background,
        });
        if let Some(scale) = command.scale {
            params["scale"] = json!(scale);
        }
        if let Some(ranges) = &command.page_ranges {
            params["pageRanges"] = json!([ranges]);
        }
        let response = self.transport.send("browsingContext.print", params).await?;
        let encoded = response
            .get("data")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                driver_error(
                    ErrorCode::BrowserCommandFailed,
                    "Firefox PDF omitted document data",
                    false,
                )
            })?;
        if encoded.len() > MAX_SCREENSHOT_BYTES.saturating_mul(4) / 3 + 8 {
            return Err(driver_error(
                ErrorCode::BrowserCommandFailed,
                "Firefox PDF exceeded its encoded bound",
                false,
            ));
        }
        let bytes = BASE64.decode(encoded).map_err(|_| {
            driver_error(
                ErrorCode::BrowserCommandFailed,
                "Firefox PDF returned invalid base64",
                false,
            )
        })?;
        if bytes.len() > MAX_SCREENSHOT_BYTES {
            return Err(driver_error(
                ErrorCode::BrowserCommandFailed,
                "Firefox PDF exceeded its byte bound",
                false,
            ));
        }
        if bytes.len() < 5 || &bytes[..5] != b"%PDF-" {
            return Err(driver_error(
                ErrorCode::BrowserCommandFailed,
                "Firefox print did not return PDF bytes",
                false,
            ));
        }
        let record = self
            .artifacts
            .as_ref()
            .ok_or_else(|| {
                driver_error(
                    ErrorCode::BrowserCommandFailed,
                    "Firefox PDF artifact storage is not configured",
                    false,
                )
            })?
            .put(
                self.session_id.as_ref().ok_or_else(page_missing)?,
                page_id,
                "application/pdf",
                "pdf",
                &bytes,
                MAX_SCREENSHOT_BYTES,
            )
            .await
            .map_err(|error| {
                driver_error(ErrorCode::BrowserCommandFailed, error.to_string(), false)
            })?;
        Ok(vec![Evidence::PdfArtifact {
            artifact_id: record.artifact_id,
            media_type: record.media_type,
            bytes: record.bytes,
            sha256: record.sha256,
        }])
    }

    async fn screenshot_bytes(&self, page_id: &PageId) -> Result<Vec<u8>, CommandError> {
        let context = self.context(page_id).await?;
        let response = self
            .transport
            .send(
                "browsingContext.captureScreenshot",
                json!({"context": context, "origin": "viewport"}),
            )
            .await?;
        let encoded = response
            .get("data")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                driver_error(
                    ErrorCode::ScreenshotCaptureFailed,
                    "Firefox screenshot omitted PNG data",
                    false,
                )
            })?;
        if encoded.len() > MAX_SCREENSHOT_BYTES.saturating_mul(4) / 3 + 8 {
            return Err(driver_error(
                ErrorCode::ScreenshotCaptureFailed,
                "Firefox screenshot exceeded its encoded bound",
                false,
            ));
        }
        let bytes = BASE64.decode(encoded).map_err(|_| {
            driver_error(
                ErrorCode::ScreenshotCaptureFailed,
                "Firefox screenshot returned invalid base64",
                false,
            )
        })?;
        if bytes.len() > MAX_SCREENSHOT_BYTES {
            return Err(driver_error(
                ErrorCode::ScreenshotCaptureFailed,
                "Firefox screenshot exceeded its byte bound",
                false,
            ));
        }
        Ok(bytes)
    }
}

#[async_trait]
impl worker_pool::PageConfigurationEngine for FirefoxCompanionWorker {
    async fn set_focus_emulation(
        &self,
        _page_id: &PageId,
        _command: &types::SetFocusEmulationCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        Err(driver_error(
            ErrorCode::BrowserCommandFailed,
            "Firefox does not support setFocusEmulation; select Chromium for this operation",
            false,
        ))
    }

    async fn set_emulated_media(
        &self,
        _page_id: &PageId,
        _command: &types::SetEmulatedMediaCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        Err(driver_error(
            ErrorCode::BrowserCommandFailed,
            "Firefox does not support setEmulatedMedia; select Chromium for this operation",
            false,
        ))
    }

    async fn emulate(
        &self,
        page_id: &PageId,
        command: &types::EmulateCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        let context = self.context(page_id).await?;
        if let Some(viewport) = command.viewport {
            if viewport.width == 0
                || viewport.height == 0
                || viewport.width > 16384
                || viewport.height > 16384
            {
                return Err(driver_error(
                    ErrorCode::InvalidRequest,
                    "viewport dimensions must be within 1..=16384",
                    false,
                ));
            }
            self.transport
                .send(
                    "browsingContext.setViewport",
                    json!({
                        "context": context,
                        "viewport": {"width": viewport.width, "height": viewport.height},
                    }),
                )
                .await?;
        }
        if let Some(coordinates) = command.geolocation {
            if !coordinates.latitude.is_finite()
                || !coordinates.longitude.is_finite()
                || !(-90.0..=90.0).contains(&coordinates.latitude)
                || !(-180.0..=180.0).contains(&coordinates.longitude)
            {
                return Err(driver_error(
                    ErrorCode::InvalidRequest,
                    "geolocation coordinates are out of range",
                    false,
                ));
            }
            let mut params = json!({
                "context": context,
                "coordinates": {
                    "latitude": coordinates.latitude,
                    "longitude": coordinates.longitude,
                },
            });
            if let Some(accuracy) = coordinates.accuracy {
                params["coordinates"]["accuracy"] = json!(accuracy);
            }
            self.transport
                .send("session.setGeolocationOverride", params)
                .await
                .map_err(|error| {
                    driver_error(
                        ErrorCode::BrowserCommandFailed,
                        format!(
                            "geolocation override is not supported by this browser: {}",
                            error.message
                        ),
                        false,
                    )
                })?;
        }
        Ok(vec![Evidence::Emulation {
            viewport: command.viewport,
            geolocation: command.geolocation,
        }])
    }
}

#[async_trait]
impl worker_pool::JavaScriptEngine for FirefoxCompanionWorker {
    async fn evaluate_javascript(
        &self,
        page_id: &PageId,
        command: &EvaluateJavaScriptCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        let context = self.context(page_id).await?;
        let timeout_ms = command.timeout_ms.clamp(1, MAX_JS_TIMEOUT_MS);
        // Page realm (no companion sandbox) so fingerprint preload patches are visible.
        // JSON.stringify avoids BiDi RemoteValue object graphs for collector probes.
        let wrapped = format!(
            "(async () => {{\n  const __bobby_v = await ({expr});\n  return JSON.stringify(__bobby_v === undefined ? null : __bobby_v);\n}})()",
            expr = command.expression
        );
        let response = tokio::time::timeout(
            Duration::from_millis(timeout_ms),
            self.transport.send(
                "script.evaluate",
                json!({
                    "expression": wrapped,
                    "target": {"context": context},
                    "awaitPromise": true,
                    "resultOwnership": "none",
                }),
            ),
        )
        .await
        .map_err(|_| {
            driver_error(
                ErrorCode::DeadlineExceeded,
                format!("Firefox JavaScript evaluation exceeded {timeout_ms} ms"),
                true,
            )
        })??;
        if let Some(exception) = response.get("exceptionDetails") {
            return Err(driver_error(
                ErrorCode::BrowserCommandFailed,
                format!("Firefox JavaScript evaluation failed: {exception}"),
                false,
            ));
        }
        let raw = response
            .pointer("/result/value")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                driver_error(
                    ErrorCode::BrowserCommandFailed,
                    "Firefox JavaScript evaluation did not return a JSON string",
                    false,
                )
            })?;
        let truncated = raw.len() > MAX_JS_RESULT_BYTES;
        let slice = truncate_utf8(raw, MAX_JS_RESULT_BYTES);
        let value: Value = serde_json::from_str(slice).map_err(|error| {
            driver_error(
                ErrorCode::BrowserCommandFailed,
                format!("Firefox JavaScript result was not valid JSON: {error}"),
                false,
            )
        })?;
        Ok(vec![
            Evidence::JavaScriptResult { value, truncated },
            self.evidence(InteractionPath::EngineNative),
        ])
    }
}

impl worker_pool::WaitProvider for FirefoxCompanionWorker {
    fn observer<'a>(
        &'a self,
        page_id: &'a PageId,
    ) -> Box<dyn worker_pool::wait::WaitObserver + 'a> {
        Box::new(FirefoxWaitObserver {
            worker: self,
            page_id,
        })
    }
}

fn accessibility_tree_contains(nodes: &[types::AccessibilityNode], target: &TargetSpec) -> bool {
    nodes.iter().any(|node| {
        node.role.as_deref() == target.role.as_deref()
            && node.name.as_deref() == target.accessible_name.as_deref()
            || accessibility_tree_contains(&node.children, target)
    })
}

/// Whether any node could be the target: its role matches and, when the
/// target names one, so does its accessible name.
fn accessibility_tree_has_match(nodes: &[types::AccessibilityNode], target: &TargetSpec) -> bool {
    nodes.iter().any(|node| {
        target
            .role
            .as_deref()
            .is_none_or(|role| node.role.as_deref() == Some(role))
            && target
                .accessible_name
                .as_deref()
                .is_none_or(|name| node.name.as_deref() == Some(name))
            || accessibility_tree_has_match(&node.children, target)
    })
}

fn located_candidate(
    location: &TargetLocation,
    css_path: String,
    frame_path: &[types::SemanticTargetSegment],
) -> Candidate {
    Candidate {
        id: "firefox-located-target".into(),
        css: Some(css_path),
        tag: None,
        test_id: None,
        role: location.role.clone(),
        name: location.name.clone(),
        label: None,
        text: location.name.clone().unwrap_or_default(),
        attributes: location
            .input_type
            .iter()
            .map(|kind| ("type".into(), kind.clone()))
            .collect(),
        state: CandidateState {
            attached: true,
            visible: true,
            enabled: !location.disabled,
        },
        frame_path: frame_path
            .iter()
            .map(|hop| Box::new(dom_engine::hop_spec(hop)))
            .collect(),
    }
}

#[cfg(test)]
mod observation_redaction_tests {
    use super::{validate_observation, ExtensionControl, ExtensionObservation};

    fn control(css_path: &str, name: &str, value: Option<&str>) -> ExtensionControl {
        ExtensionControl {
            css_path: css_path.into(),
            test_id: None,
            role: Some("textbox".into()),
            name: Some(name.into()),
            label: None,
            value: value.map(str::to_owned),
            attributes: Default::default(),
            disabled: false,
        }
    }

    fn observation(visible_text: &str, controls: Vec<ExtensionControl>) -> ExtensionObservation {
        ExtensionObservation {
            url: "https://example.test/feed".into(),
            title: "Feed".into(),
            visible_text: visible_text.into(),
            controls,
            html: None,
            controls_truncated: false,
            redacted_fields: Vec::new(),
        }
    }

    #[test]
    fn matching_page_fields_are_redacted_and_named_never_rejected() {
        let mut observed = observation(
            "Session token: k8Qm41ZzK2 Zx9Kq2Lm7Rt4Vw8Yb3Nc6Hd1Jf5Gs0Ae2PuXo7Ti9QaB4cDe",
            vec![control(
                "div:nth-of-type(2) > input",
                "Search",
                Some("Zx9Kq2Lm7Rt4Vw8Yb3Nc6Hd1Jf5Gs0Ae2PuXo7Ti9QaB4cDe"),
            )],
        );
        validate_observation(&mut observed).expect("a redactable field never fails the action");
        assert_eq!(observed.visible_text, "[redacted]");
        assert_eq!(observed.controls[0].value.as_deref(), Some("[redacted]"));
        assert_eq!(observed.controls[0].name.as_deref(), Some("Search"));
        assert_eq!(observed.redacted_fields, ["control.value", "visibleText"]);
    }

    #[test]
    fn companion_generated_fields_are_never_scanned() {
        let long_path = format!("main > ul > li:nth-of-type(3) > {}", "div > ".repeat(8));
        let mut observed = observation("Plain text", vec![control(&long_path, "Search", None)]);
        observed.controls[0].role = Some("aB3dE5gH7jK9mN1pQ3sT5vW7yZ9bC1dE3fG5hJ7kL9".into());
        validate_observation(&mut observed).unwrap();
        assert!(observed.redacted_fields.is_empty());
        assert_eq!(observed.controls[0].css_path, long_path);
    }

    #[test]
    fn unsanitized_markup_in_text_is_redacted() {
        let mut observed = observation("see <script>alert(1)</script>", Vec::new());
        validate_observation(&mut observed).unwrap();
        assert_eq!(observed.visible_text, "[redacted]");
        assert_eq!(observed.redacted_fields, ["visibleText"]);
    }

    #[test]
    fn a_credential_url_keeps_its_origin_and_path() {
        let mut observed = observation("ok", Vec::new());
        observed.url = "https://example.test/feed?access_token=abcd1234efgh".into();
        validate_observation(&mut observed).unwrap();
        assert_eq!(observed.url, "https://example.test/feed");
        assert_eq!(observed.redacted_fields, ["url"]);
    }

    #[test]
    fn oversized_observations_are_still_rejected() {
        let mut observed = observation(&"a ".repeat(super::MAX_VISIBLE_TEXT_BYTES), Vec::new());
        assert!(validate_observation(&mut observed).is_err());
    }
}

#[cfg(test)]
mod accessibility_candidate_tests {
    use super::{accessibility_candidates, accessibility_tree_contains};

    #[test]
    fn native_file_input_metadata_survives_candidate_collection() {
        let nodes: Vec<types::AccessibilityNode> = serde_json::from_value(serde_json::json!([
            {"role":"button", "name":"Resume", "inputType":"file"},
            {"role":"button", "name":"Resume"}
        ]))
        .unwrap();
        let candidates = accessibility_candidates(&nodes, "firefox-a11y");
        assert_eq!(
            candidates[0].attributes.get("type").map(String::as_str),
            Some("file")
        );
        assert!(!candidates[1].attributes.contains_key("type"));
        let location: super::TargetLocation = serde_json::from_value(serde_json::json!({
            "found":true,"ambiguous":false,"role":"button","name":"Resume","inputType":"file"
        }))
        .unwrap();
        let frame_path = vec![types::SemanticTargetSegment {
            role: "iframe".into(),
            accessible_name: "Widget".into(),
            ordinal: Some(1),
        }];
        let located = super::located_candidate(&location, "#upload".into(), &frame_path);
        assert_eq!(
            located.frame_path,
            vec![Box::new(types::TargetSpec {
                role: Some("iframe".into()),
                accessible_name: Some("Widget".into()),
                ordinal: Some(1),
                ..Default::default()
            })]
        );
        assert_eq!(
            located.attributes.get("type").map(String::as_str),
            Some("file")
        );
    }

    #[test]
    fn structural_wait_finds_named_navigation_inside_the_tree() {
        let nodes = [types::AccessibilityNode {
            role: Some("complementary".into()),
            children: vec![types::AccessibilityNode {
                role: Some("navigation".into()),
                name: Some("Primary navigation".into()),
                ..Default::default()
            }],
            ..Default::default()
        }];
        let target = types::TargetSpec {
            role: Some("navigation".into()),
            accessible_name: Some("Primary navigation".into()),
            ..Default::default()
        };
        assert!(accessibility_tree_contains(&nodes, &target));
        let other = types::TargetSpec {
            accessible_name: Some("Secondary navigation".into()),
            ..target
        };
        assert!(!accessibility_tree_contains(&nodes, &other));
    }

    #[test]
    fn invalid_accessibility_nodes_preserve_validation_metadata() {
        let nodes = [types::AccessibilityNode {
            role: Some("textbox".into()),
            name: Some("Postal code".into()),
            invalid: Some(true),
            ..Default::default()
        }];

        let candidates = accessibility_candidates(&nodes, "firefox-a11y");

        assert_eq!(
            candidates[0]
                .attributes
                .get("aria-invalid")
                .map(String::as_str),
            Some("true")
        );
    }
}

fn accessibility_contains_form_control(nodes: &[types::AccessibilityNode]) -> bool {
    nodes.iter().any(|node| {
        node.role.as_deref().is_some_and(|role| {
            matches!(
                role.to_ascii_lowercase().as_str(),
                "button"
                    | "checkbox"
                    | "combobox"
                    | "listbox"
                    | "option"
                    | "radio"
                    | "searchbox"
                    | "slider"
                    | "spinbutton"
                    | "switch"
                    | "textbox"
            )
        }) || accessibility_contains_form_control(&node.children)
    })
}

impl Drop for FirefoxCompanionWorker {
    fn drop(&mut self) {
        self.start_shutdown();
    }
}

async fn run_worker_shutdown(resources: WorkerShutdownResources) -> Result<(), CommandError> {
    let cleanups = resources
        .page_cleanups
        .read()
        .await
        .values()
        .cloned()
        .collect::<Vec<_>>();
    {
        let mut pages = resources.pages.write().await;
        for context in pages.values_mut() {
            let owned = match context {
                PageContext::Opening(context) | PageContext::Releasing { context } => {
                    context.clone()
                }
                PageContext::Ready { context, .. } => Some(context.clone()),
            };
            *context = PageContext::Releasing { context: owned };
        }
    }

    let mut failures = Vec::new();
    if let Some(error) = resources
        .cleanup_failure
        .lock()
        .expect("cleanup failure mutex poisoned")
        .clone()
    {
        failures.push(error.message);
    }
    for cleanup in cleanups {
        cleanup.cancel();
        failures.extend(cleanup.run().await);
    }
    resources.pages.write().await.clear();
    resources.upload_cache.lock().await.clear();
    for slot in [&resources.cleanup_task, &resources.renewal_task] {
        if let Some(task) = slot.lock().expect("worker task mutex poisoned").take() {
            task.abort();
        }
    }
    match tokio::time::timeout(
        resources.observer.operation_timeout(),
        resources.transport.close(),
    )
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            failures.push(format!("closing the Firefox transport: {}", error.message))
        }
        Err(_) => failures.push(format!(
            "closing the Firefox transport: {}",
            cleanup_deadline_error("closing the Firefox transport").message
        )),
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(cleanup_failures_error(&failures))
    }
}

async fn reconcile_contexts(
    transport: &Arc<dyn BidiTransport>,
    pages: &Arc<RwLock<HashMap<PageId, PageContext>>>,
    page_cleanups: &Arc<RwLock<HashMap<PageId, OpenPageCleanup>>>,
    cleanup_failure: &Arc<TaskMutex<Option<CommandError>>>,
) {
    let live = match transport.send("browsingContext.getTree", json!({})).await {
        Ok(response) => live_contexts(&response),
        Err(_) => None,
    };
    let removals = mark_missing_contexts(pages, page_cleanups, live.as_ref()).await;
    release_removed_pages(cleanup_failure, removals).await;
}

#[derive(Clone)]
struct PageRemoval {
    cleanup: OpenPageCleanup,
}

async fn mark_destroyed_context(
    pages: &Arc<RwLock<HashMap<PageId, PageContext>>>,
    page_cleanups: &Arc<RwLock<HashMap<PageId, OpenPageCleanup>>>,
    destroyed: &str,
) -> Vec<PageRemoval> {
    let mut pages = pages.write().await;
    let removals = pages
        .iter()
        .filter_map(|(page_id, mapped)| {
            let context = match mapped {
                PageContext::Opening(Some(context)) | PageContext::Ready { context, .. }
                    if context == destroyed =>
                {
                    context.clone()
                }
                _ => return None,
            };
            Some((page_id.clone(), context))
        })
        .collect::<Vec<_>>();
    for (page_id, context) in &removals {
        pages.insert(
            page_id.clone(),
            PageContext::Releasing {
                context: Some(context.clone()),
            },
        );
    }
    drop(pages);
    let cleanups = page_cleanups.read().await;
    removals
        .into_iter()
        .filter_map(|(page_id, _)| cleanups.get(&page_id).cloned())
        .map(|cleanup| PageRemoval { cleanup })
        .collect()
}

async fn mark_all_contexts(
    pages: &Arc<RwLock<HashMap<PageId, PageContext>>>,
    page_cleanups: &Arc<RwLock<HashMap<PageId, OpenPageCleanup>>>,
) -> Vec<PageRemoval> {
    mark_missing_contexts(pages, page_cleanups, None).await
}

async fn mark_missing_contexts(
    pages: &Arc<RwLock<HashMap<PageId, PageContext>>>,
    page_cleanups: &Arc<RwLock<HashMap<PageId, OpenPageCleanup>>>,
    live: Option<&HashSet<String>>,
) -> Vec<PageRemoval> {
    let mut pages = pages.write().await;
    let removals = pages
        .iter()
        .filter_map(|(page_id, mapped)| {
            let context = match mapped {
                PageContext::Opening(None) => None,
                PageContext::Opening(Some(context)) | PageContext::Ready { context, .. } => {
                    Some(context.clone())
                }
                PageContext::Releasing { .. } => return None,
            };
            if live.is_some_and(|live| {
                context
                    .as_ref()
                    .is_some_and(|context| live.contains(context))
            }) {
                return None;
            }
            Some((page_id.clone(), context))
        })
        .collect::<Vec<_>>();
    for (page_id, context) in &removals {
        pages.insert(
            page_id.clone(),
            PageContext::Releasing {
                context: context.clone(),
            },
        );
    }
    drop(pages);
    let cleanups = page_cleanups.read().await;
    removals
        .into_iter()
        .filter_map(|(page_id, _)| cleanups.get(&page_id).cloned())
        .map(|cleanup| PageRemoval { cleanup })
        .collect()
}

async fn release_removed_pages(
    cleanup_failure: &Arc<TaskMutex<Option<CommandError>>>,
    removals: Vec<PageRemoval>,
) {
    for removal in removals {
        let failures = removal.cleanup.run_destroyed().await;
        if !failures.is_empty() {
            let error = cleanup_failures_error(&failures);
            let mut failure = cleanup_failure
                .lock()
                .expect("cleanup failure mutex poisoned");
            if failure.is_none() {
                *failure = Some(error);
            }
        }
    }
}

async fn release_page_binding_with_retries(
    observer: &Arc<dyn ExtensionObserver>,
    lease: &AttachmentLease,
    page_id: &PageId,
) -> Result<(), CommandError> {
    let timeout = observer.operation_timeout();
    let mut last_error = None;
    for attempt in 0..PAGE_BINDING_RELEASE_ATTEMPTS {
        match tokio::time::timeout(timeout, observer.release_page_binding(lease, page_id)).await {
            Ok(Ok(())) => return Ok(()),
            Ok(Err(error)) => last_error = Some(error),
            Err(_) => {
                last_error = Some(driver_error(
                    ErrorCode::BrowserCommandFailed,
                    format!(
                        "companion page-binding release timed out after {} ms",
                        timeout.as_millis()
                    ),
                    true,
                ));
            }
        }
        if attempt + 1 < PAGE_BINDING_RELEASE_ATTEMPTS {
            tokio::task::yield_now().await;
        }
    }
    let mut error = last_error.expect("at least one binding release attempt is configured");
    error.message = format!(
        "Firefox page-binding cleanup failed after {PAGE_BINDING_RELEASE_ATTEMPTS} attempts: {}",
        error.message
    );
    Err(error)
}

fn cleanup_deadline_error(operation: &str) -> CommandError {
    driver_error(
        ErrorCode::DeadlineExceeded,
        format!("Firefox lifecycle cleanup timed out while {operation}"),
        true,
    )
}

fn cleanup_failures_error(failures: &[String]) -> CommandError {
    driver_error(
        ErrorCode::BrowserCommandFailed,
        format!(
            "Firefox lifecycle cleanup failed while {}",
            failures.join("; ")
        ),
        false,
    )
}

fn live_contexts(response: &Value) -> Option<HashSet<String>> {
    let roots = response.get("contexts")?.as_array()?;
    let mut pending = roots.iter().collect::<Vec<_>>();
    let mut contexts = HashSet::new();
    let mut visited = 0_usize;
    while let Some(context) = pending.pop() {
        visited += 1;
        if visited > MAX_TRACKED_PAGES * 4 {
            return None;
        }
        let id = context
            .get("context")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())?;
        contexts.insert(id.to_owned());
        if let Some(children) = context.get("children") {
            let children = children.as_array()?;
            pending.extend(children);
        }
    }
    Some(contexts)
}

const REDACTED: &str = "[redacted]";

fn redact_string(kinds: &mut BTreeSet<String>, kind: &str, value: &mut String) {
    if unsafe_observation_text(value) {
        *value = REDACTED.into();
        kinds.insert(kind.into());
    }
}

fn redact_optional(kinds: &mut BTreeSet<String>, kind: &str, value: &mut Option<String>) {
    if let Some(value) = value {
        redact_string(kinds, kind, value);
    }
}

/// A URL that carries a credential loses its query and fragment first, so
/// the origin and path still identify the page.
fn redact_url(kinds: &mut BTreeSet<String>, url: &mut String) {
    if !unsafe_observation_text(url) {
        return;
    }
    kinds.insert("url".into());
    if let Some(end) = url.find(['?', '#']) {
        url.truncate(end);
    }
    if unsafe_observation_text(url) {
        *url = REDACTED.into();
    }
}

/// Bounds the observation and redacts page-derived fields that carry secret
/// material or unsanitized markup. A redacted field never fails the action;
/// `redacted_fields` names the kinds. Companion-generated fields (CSS paths,
/// roles) cannot carry page text and are never scanned.
fn validate_observation(observation: &mut ExtensionObservation) -> Result<(), CommandError> {
    let bounded = observation.url.len() <= MAX_URL_BYTES
        && observation.title.len() <= MAX_TITLE_BYTES
        && observation.visible_text.len() <= MAX_VISIBLE_TEXT_BYTES
        && observation.controls.len() <= MAX_CONTROL_COUNT
        && observation
            .html
            .as_ref()
            .is_none_or(|html| html.len() <= MAX_SANITIZED_HTML_BYTES)
        && observation.controls.iter().all(|control| {
            control.css_path.len() <= MAX_SELECTOR_BYTES
                && [
                    control.role.as_deref(),
                    control.name.as_deref(),
                    control.label.as_deref(),
                    control.value.as_deref(),
                ]
                .into_iter()
                .flatten()
                .all(|value| value.len() <= MAX_CONTROL_FIELD_BYTES)
        })
        && serde_json::to_vec(observation)
            .is_ok_and(|encoded| encoded.len() <= MAX_OBSERVATION_BYTES);
    if !bounded {
        return Err(driver_error(
            ErrorCode::BrowserCommandFailed,
            "extension observation exceeded a companion safety bound",
            false,
        ));
    }
    let mut kinds = BTreeSet::new();
    redact_url(&mut kinds, &mut observation.url);
    redact_string(&mut kinds, "title", &mut observation.title);
    redact_string(&mut kinds, "visibleText", &mut observation.visible_text);
    redact_optional(&mut kinds, "html", &mut observation.html);
    for control in &mut observation.controls {
        redact_optional(&mut kinds, "control.name", &mut control.name);
        redact_optional(&mut kinds, "control.label", &mut control.label);
        redact_optional(&mut kinds, "control.value", &mut control.value);
    }
    observation.redacted_fields = kinds.into_iter().collect();
    Ok(())
}

/// Page text the companion must not forward: disclosed secret material, or
/// markup that was supposed to be sanitized away. A word like "password" is
/// not a disclosure; a password FIELD's value is withheld at the control
/// level by the content script.
fn unsafe_observation_text(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    worker_pool::secret_material::contains_secret_material(value)
        || ["<script", " onclick=", " onload="]
            .iter()
            .any(|marker| lower.contains(marker))
}

/// Whether a target descriptor names a credential field (as opposed to page
/// text that merely uses the word).
fn names_credential_field(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    [
        "authorization",
        "bearer ",
        "token",
        "secret",
        "password",
        "passwd",
        "api-key",
        "api_key",
        "credential",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

fn safe_frame_candidate_metadata(value: &str) -> bool {
    if matches!(
        value,
        "Password"
            | "Authentication code"
            | "Card details"
            | "Card number"
            | "Expiry"
            | "CVC"
            | "3-D Secure challenge"
            | "Challenge code"
    ) {
        return true;
    }
    let lower = value.to_ascii_lowercase();
    !unsafe_observation_text(value)
        && !((lower.contains("card")
            || lower.contains("cvc")
            || lower.contains("cvv")
            || lower.contains("otp")
            || lower.contains("expiry")
            || lower.contains("code"))
            && value.chars().filter(char::is_ascii_digit).count() >= 3)
        && value
            .split(|character: char| !character.is_ascii_alphanumeric() && character != '_')
            .all(|token| token.len() < 32)
        && value.chars().filter(char::is_ascii_digit).count() < 12
}

fn sensitive_frame_inspection_target(target: &TargetSpec, selector: &str) -> bool {
    let sensitive = |value: &str| {
        let lower = value.to_ascii_lowercase();
        names_credential_field(value)
            || [
                "authentication",
                "card",
                "cvc",
                "cvv",
                "otp",
                "expiry",
                "challenge code",
                "verification code",
                "security code",
            ]
            .iter()
            .any(|marker| lower.contains(marker))
    };
    [
        Some(selector),
        target.css.as_deref(),
        target.test_id.as_deref(),
        target.accessible_name.as_deref(),
        target.label.as_deref(),
    ]
    .into_iter()
    .flatten()
    .any(sensitive)
        || target
            .attributes
            .iter()
            .any(|(name, value)| sensitive(name) || sensitive(value))
}

fn is_framed_form_control_selector(selector: &str) -> bool {
    let last = selector.rsplit('>').next().unwrap_or(selector).trim_start();
    ["input", "textarea", "select"].into_iter().any(|tag| {
        last.strip_prefix(tag).is_some_and(|rest| {
            rest.is_empty() || matches!(rest.as_bytes()[0], b':' | b'[' | b'.' | b'#' | b' ')
        })
    })
}

fn nonempty_field(value: &Option<String>) -> Option<&str> {
    value
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn is_text_only_inspect_target(target: &types::TargetSpec) -> bool {
    target.text.is_some()
        && nonempty_field(&target.css).is_none()
        && nonempty_field(&target.test_id).is_none()
        && nonempty_field(&target.role).is_none()
        && nonempty_field(&target.accessible_name).is_none()
        && nonempty_field(&target.label).is_none()
        && target.attributes.is_empty()
        && target.frame_path.is_empty()
        && target.shadow_path.is_empty()
}

#[cfg(test)]
mod remote_frame_tests {
    use super::{splice_under_frame, stamp_frame_hop, tree_contexts};

    #[test]
    fn a_context_tree_lists_every_nested_context() {
        let tree = serde_json::json!({"contexts":[{"context":"top","children":[
            {"context":"frame","children":[{"context":"nested","children":[]}]},
            {"context":"sibling"}
        ]}]});
        let mut contexts: Vec<_> = tree_contexts(&tree).into_iter().collect();
        contexts.sort();
        assert_eq!(contexts, ["frame", "nested", "sibling", "top"]);
    }

    fn hop(name: &str, ordinal: Option<usize>) -> types::SemanticTargetSegment {
        types::SemanticTargetSegment {
            role: "iframe".into(),
            accessible_name: name.into(),
            ordinal,
        }
    }

    fn frame_tree() -> Vec<types::AccessibilityNode> {
        serde_json::from_value(serde_json::json!([
            {"role":"iframe","target":{"role":"iframe","accessibleName":"Widget","ordinal":0}},
            {"role":"main","children":[
                {"role":"iframe","target":{"role":"iframe","accessibleName":"Widget","ordinal":1}},
                {"role":"iframe"}
            ]}
        ]))
        .unwrap()
    }

    fn close_button() -> Vec<types::AccessibilityNode> {
        serde_json::from_value(serde_json::json!([
            {"role":"button","target":{"role":"button","accessibleName":"Close"}}
        ]))
        .unwrap()
    }

    #[test]
    fn a_frame_subtree_lands_under_the_iframe_its_hop_names() {
        let mut nodes = frame_tree();
        let mut inner = close_button();
        stamp_frame_hop(&mut inner, &hop("Widget", Some(1)));
        assert!(splice_under_frame(
            &mut nodes,
            &hop("Widget", Some(1)),
            &mut inner
        ));
        assert!(nodes[0].children.is_empty());
        let spliced = &nodes[1].children[0].children[0];
        let target = spliced.target.as_ref().unwrap();
        assert_eq!(target.frame_path, vec![hop("Widget", Some(1))]);
    }

    #[test]
    fn a_remote_sibling_does_not_replace_a_frame_in_another_document() {
        let mut nodes: Vec<types::AccessibilityNode> = serde_json::from_value(serde_json::json!([
            {"role":"iframe","name":"Outer","children":[
                {"role":"iframe","name":"Widget","children":[{"role":"button","name":"Keep"}]}
            ]},
            {"role":"iframe","name":"Widget"}
        ]))
        .unwrap();
        let mut inner = close_button();
        assert!(splice_under_frame(
            &mut nodes,
            &hop("Widget", None),
            &mut inner
        ));
        assert_eq!(
            nodes[0].children[0].children[0].name.as_deref(),
            Some("Keep")
        );
        assert_eq!(nodes[1].children.len(), 1);
    }

    #[test]
    fn an_unnamed_frame_uses_an_ordinal_across_all_frames() {
        let mut nodes = frame_tree();
        let mut inner = close_button();
        assert!(splice_under_frame(
            &mut nodes,
            &hop("", Some(2)),
            &mut inner
        ));
        assert_eq!(nodes[1].children[1].children.len(), 1);
    }

    #[test]
    fn a_hop_with_no_matching_iframe_is_reported() {
        let mut nodes = frame_tree();
        let mut inner = close_button();
        assert!(!splice_under_frame(
            &mut nodes,
            &hop("Advertisement", None),
            &mut inner
        ));
    }
}

#[cfg(test)]
mod wait_scope_contract {
    #[test]
    fn body_text_target_keeps_its_selected_frame() {
        let target: types::TargetSpec = serde_json::from_value(serde_json::json!({
            "css": "body", "framePath": [{"css": "iframe"}]
        }))
        .unwrap();
        assert!(worker_pool::wait::is_page_scoped_text_target(&target));
    }
}

fn pointer_action_sequence(shared_id: &str) -> Vec<Value> {
    vec![
        json!({
            "type": "pointerMove",
            "x": 0,
            "y": 0,
            "duration": 0,
            "origin": {"type": "element", "element": {"sharedId": shared_id}}
        }),
        json!({"type": "pointerDown", "button": 0}),
        json!({"type": "pointerUp", "button": 0}),
    ]
}

fn firefox_modifier_key(modifier: &types::ClickModifier) -> &'static str {
    match modifier {
        types::ClickModifier::Shift => "\u{e008}",
        types::ClickModifier::Ctrl => "\u{e009}",
        types::ClickModifier::Alt => "\u{e00a}",
        types::ClickModifier::Meta => "\u{e03d}",
    }
}

/// Renews the worker's attachment lease at half the remaining TTL, keeping
/// long-lived sessions usable past the original attachment expiry. A renewal
/// failure is retried shortly; once the lease actually expires the task stops
/// and operation-level lease validation reports the expiry.
async fn renew_lease_task(
    lease: Arc<std::sync::RwLock<AttachmentLease>>,
    observer: Arc<dyn ExtensionObserver>,
) {
    loop {
        let wait = {
            let current = lease
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            let remaining = current.expires_at.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return;
            }
            remaining.div_f64(2.0).max(Duration::from_millis(250))
        };
        tokio::time::sleep(wait).await;
        let current = lease
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        match observer.renew_lease(&current).await {
            Ok(renewed) => {
                *lease
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = renewed;
            }
            Err(_) => {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    }
}

fn validate_lease(lease: &AttachmentLease) -> Result<(), CommandError> {
    if lease.expires_at <= Instant::now() {
        return Err(lease_error());
    }
    if lease.identity.engine != BrowserEngine::Firefox {
        return Err(driver_error(
            ErrorCode::InvalidRequest,
            "Firefox companion worker requires a Firefox attachment lease",
            false,
        ));
    }
    Ok(())
}

fn deadline_unix_ms(timeout: Duration) -> i64 {
    let deadline = SystemTime::now()
        .checked_add(timeout)
        .unwrap_or(SystemTime::now());
    deadline
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}

fn session_error(error: CompanionSessionError) -> CommandError {
    let (code, retryable) = match &error {
        CompanionSessionError::DeadlineExceeded
        | CompanionSessionError::ResponseTimeout
        | CompanionSessionError::BindingExpired => (ErrorCode::DeadlineExceeded, true),
        CompanionSessionError::ConnectionClosed
        | CompanionSessionError::QueueClosed
        | CompanionSessionError::ProfileUnavailable
        | CompanionSessionError::DiscoveryUnavailable
        | CompanionSessionError::BindingRejected(_)
        | CompanionSessionError::Reconnecting => (ErrorCode::BrowserCommandFailed, true),
        // No reconnect is pending for this grant: retrying cannot restore it.
        CompanionSessionError::GrantUnavailable => (ErrorCode::BrowserCommandFailed, false),
        CompanionSessionError::AttachmentMismatch | CompanionSessionError::ProfileMismatch => {
            (ErrorCode::PolicyDenied, false)
        }
        CompanionSessionError::PageMismatch => (ErrorCode::NotFound, false),
        CompanionSessionError::InvalidEvent => (ErrorCode::BrowserCommandFailed, false),
        CompanionSessionError::PendingCapacity | CompanionSessionError::BindingCapacity => {
            (ErrorCode::ResourceExhausted, true)
        }
        CompanionSessionError::Registry(error) => registry_error_contract(error),
    };
    driver_error(code, error.to_string(), retryable)
}

fn registry_error_contract(error: &companion_core::RegistryError) -> (ErrorCode, bool) {
    match error {
        companion_core::RegistryError::PairingCodeInvalid
        | companion_core::RegistryError::ProfileMismatch
        | companion_core::RegistryError::Revoked
        | companion_core::RegistryError::AttachmentExpired
        | companion_core::RegistryError::CredentialInvalid => (ErrorCode::PolicyDenied, false),
        companion_core::RegistryError::ProfileNotFound => (ErrorCode::NotFound, false),
    }
}

/// Byte-index slicing a `String` panics mid-codepoint; back off to a char
/// boundary so non-ASCII content cannot kill the worker task.
fn truncate_utf8(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn page_missing() -> CommandError {
    driver_error(
        ErrorCode::NotFound,
        "page has no Firefox browsing context",
        false,
    )
}

fn lease_error() -> CommandError {
    driver_error(
        ErrorCode::PolicyDenied,
        "Firefox companion attachment lease is expired",
        false,
    )
}

fn capability_error(capability: &str) -> CommandError {
    driver_error(
        ErrorCode::PolicyDenied,
        format!("Firefox companion lease does not grant {capability}"),
        false,
    )
}

/// The error code for the reason a content action failed, as the extension
/// reports it in the failure code; `fallback` for codes that name no reason.
fn content_failure_code(code: &str, fallback: ErrorCode) -> ErrorCode {
    match code {
        "targetNotFound" => ErrorCode::TargetNotFound,
        "targetAmbiguous" => ErrorCode::TargetAmbiguous,
        "targetObscured" => ErrorCode::TargetObscured,
        "scopeUnresolvable" | "invalidInput" => ErrorCode::InvalidRequest,
        "budgetExhausted" => ErrorCode::ResourceExhausted,
        "scriptException" => ErrorCode::BrowserCommandFailed,
        _ => fallback,
    }
}

/// Prepends `hop` to the frame path of every target under `nodes`.
fn stamp_frame_hop(nodes: &mut [types::AccessibilityNode], hop: &types::SemanticTargetSegment) {
    for node in nodes {
        if let Some(target) = node.target.as_mut() {
            target.frame_path.insert(0, hop.clone());
        }
        stamp_frame_hop(&mut node.children, hop);
    }
}

/// Finds a frame owner in this document, without entering child documents.
/// An empty name matches any iframe; ordinals follow document order.
fn find_frame_node<'a>(
    nodes: &'a mut [types::AccessibilityNode],
    hop: &types::SemanticTargetSegment,
    seen: &mut usize,
) -> Option<&'a mut types::AccessibilityNode> {
    for node in nodes {
        if node.role.as_deref() == Some("iframe") {
            let name = node
                .name
                .as_deref()
                .or_else(|| {
                    node.target
                        .as_ref()
                        .map(|target| target.accessible_name.as_str())
                })
                .unwrap_or("");
            if hop.accessible_name.is_empty() || name == hop.accessible_name {
                if *seen == hop.ordinal.unwrap_or(0) {
                    return Some(node);
                }
                *seen += 1;
            }
            continue;
        }
        if let Some(found) = find_frame_node(&mut node.children, hop, seen) {
            return Some(found);
        }
    }
    None
}

#[cfg(test)]
fn splice_under_frame(
    nodes: &mut [types::AccessibilityNode],
    hop: &types::SemanticTargetSegment,
    frame_nodes: &mut Vec<types::AccessibilityNode>,
) -> bool {
    frame_node_at_path(nodes, std::slice::from_ref(hop))
        .map(|frame| frame.children = std::mem::take(frame_nodes))
        .is_some()
}

/// The frame owner `path` reaches, one document per hop.
fn frame_node_at_path<'a>(
    nodes: &'a mut [types::AccessibilityNode],
    path: &[types::SemanticTargetSegment],
) -> Option<&'a mut types::AccessibilityNode> {
    let (hop, rest) = path.split_first()?;
    let frame = find_frame_node(nodes, hop, &mut 0)?;
    if rest.is_empty() {
        Some(frame)
    } else {
        frame_node_at_path(&mut frame.children, rest)
    }
}

fn annotate_snapshot_targets(
    nodes: &mut [types::AccessibilityNode],
    target_counts: Option<Vec<worker_pool::AccessibilityTargetCount>>,
    max_nodes: u32,
) -> Result<(), CommandError> {
    let mut totals = worker_pool::accessibility_target_totals(nodes);
    let mut preceding = std::collections::BTreeMap::new();
    // Preserve targets stamped by companions that omit count metadata.
    if let Some(counts) = target_counts {
        if counts.len() > max_nodes as usize {
            return Err(driver_error(
                ErrorCode::BrowserCommandFailed,
                "extension target counts exceeded the snapshot node bound",
                false,
            ));
        }
        let mut keys = std::collections::BTreeSet::new();
        for count in counts {
            let key = (count.role, count.name);
            let local = totals.get(&key).copied().unwrap_or_default();
            if count.total == 0
                || count.preceding >= count.total
                || local == 0
                || local > (count.total - count.preceding) as usize
                || !keys.insert(key.clone())
            {
                return Err(driver_error(
                    ErrorCode::BrowserCommandFailed,
                    "extension accessibility target counts are invalid",
                    false,
                ));
            }
            totals.insert(key.clone(), count.total as usize);
            preceding.insert(key, count.preceding as usize);
        }
        if keys.len() != totals.len() {
            return Err(driver_error(
                ErrorCode::BrowserCommandFailed,
                "extension accessibility target counts are incomplete",
                false,
            ));
        }
    }
    worker_pool::annotate_accessibility_targets(nodes, &totals, preceding);
    Ok(())
}

fn stamp_frame_path(nodes: &mut [types::AccessibilityNode], path: &[types::SemanticTargetSegment]) {
    for hop in path.iter().rev() {
        stamp_frame_hop(nodes, hop);
    }
}

/// The scope the content script resolves for a scoped accessibility snapshot:
/// a landmark such as `main` carries no CSS identity in the control candidates
/// the click path resolves against, so the page-side walk that annotates
/// snapshot targets (same role + accessible-name + ordinal key) resolves it.
fn a11y_scope_input(target: &types::TargetSpec) -> Result<Value, CommandError> {
    if !target.shadow_path.is_empty() {
        return Err(driver_error(
            ErrorCode::InvalidRequest,
            "Firefox scoped accessibility snapshots do not support shadow paths",
            false,
        ));
    }
    worker_pool::validate_target_spec(target)?;
    if target.frame_path.is_empty()
        && dom_engine::exact_target_selector(target).is_none()
        && target.role.is_none()
    {
        return Err(driver_error(
            ErrorCode::InvalidRequest,
            "Firefox scoped accessibility snapshots need a role, CSS selector, or test ID target",
            false,
        ));
    }
    let mut input = json!({
        "css": target.css,
        "testId": target.test_id,
        "role": target.role,
        "accessibleName": target.accessible_name,
        "ordinal": target.ordinal,
    });
    if !target.frame_path.is_empty() {
        input["framePath"] = target
            .frame_path
            .iter()
            .map(|hop| a11y_scope_input(hop))
            .collect::<Result<Vec<_>, _>>()?
            .into();
    }
    Ok(input)
}

fn popup_context_from_event(event: &BidiEvent, opener: &str) -> Option<(String, String)> {
    if event.method != "browsingContext.contextCreated" {
        return None;
    }
    if event.params.get("originalOpener").and_then(Value::as_str) != Some(opener) {
        return None;
    }
    let id = event.params.get("context")?.as_str()?.to_owned();
    let url = event
        .params
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or("about:blank")
        .to_owned();
    Some((id, url))
}

fn driver_error(code: ErrorCode, message: impl Into<String>, retryable: bool) -> CommandError {
    CommandError {
        code,
        message: message.into(),
        layer: ErrorLayer::Driver,
        retryable,
    }
}

#[cfg(test)]
mod content_failure_tests {
    use super::*;

    #[test]
    fn content_failure_reasons_map_to_their_error_codes() {
        for (code, expected) in [
            ("targetNotFound", ErrorCode::TargetNotFound),
            ("targetAmbiguous", ErrorCode::TargetAmbiguous),
            ("targetObscured", ErrorCode::TargetObscured),
            ("scopeUnresolvable", ErrorCode::InvalidRequest),
            ("invalidInput", ErrorCode::InvalidRequest),
            ("budgetExhausted", ErrorCode::ResourceExhausted),
            ("scriptException", ErrorCode::BrowserCommandFailed),
            ("actionFailed", ErrorCode::FrameNotFound),
            ("deadlineExceeded", ErrorCode::FrameNotFound),
        ] {
            assert_eq!(
                content_failure_code(code, ErrorCode::FrameNotFound),
                expected,
                "{code}"
            );
        }
    }
}

#[cfg(test)]
mod session_error_tests {
    use super::*;
    use companion_core::RegistryError;

    fn assert_mapping(source: CompanionSessionError, code: ErrorCode, retryable: bool) {
        let message = source.to_string();
        let mapped = session_error(source);
        assert_eq!(mapped.code, code);
        assert_eq!(mapped.layer, ErrorLayer::Driver);
        assert_eq!(mapped.retryable, retryable);
        assert_eq!(mapped.message, message);
    }

    #[test]
    fn session_failures_have_stable_public_error_contracts() {
        for (source, code, retryable) in [
            (
                CompanionSessionError::ProfileUnavailable,
                ErrorCode::BrowserCommandFailed,
                true,
            ),
            (
                CompanionSessionError::DiscoveryUnavailable,
                ErrorCode::BrowserCommandFailed,
                true,
            ),
            (
                CompanionSessionError::GrantUnavailable,
                ErrorCode::BrowserCommandFailed,
                false,
            ),
            (
                CompanionSessionError::Reconnecting,
                ErrorCode::BrowserCommandFailed,
                true,
            ),
            (
                CompanionSessionError::AttachmentMismatch,
                ErrorCode::PolicyDenied,
                false,
            ),
            (
                CompanionSessionError::PageMismatch,
                ErrorCode::NotFound,
                false,
            ),
            (
                CompanionSessionError::ProfileMismatch,
                ErrorCode::PolicyDenied,
                false,
            ),
            (
                CompanionSessionError::InvalidEvent,
                ErrorCode::BrowserCommandFailed,
                false,
            ),
            (
                CompanionSessionError::ConnectionClosed,
                ErrorCode::BrowserCommandFailed,
                true,
            ),
            (
                CompanionSessionError::QueueClosed,
                ErrorCode::BrowserCommandFailed,
                true,
            ),
            (
                CompanionSessionError::DeadlineExceeded,
                ErrorCode::DeadlineExceeded,
                true,
            ),
            (
                CompanionSessionError::ResponseTimeout,
                ErrorCode::DeadlineExceeded,
                true,
            ),
            (
                CompanionSessionError::PendingCapacity,
                ErrorCode::ResourceExhausted,
                true,
            ),
            (
                CompanionSessionError::BindingCapacity,
                ErrorCode::ResourceExhausted,
                true,
            ),
            (
                CompanionSessionError::BindingExpired,
                ErrorCode::DeadlineExceeded,
                true,
            ),
        ] {
            assert_mapping(source, code, retryable);
        }
    }

    #[test]
    fn registry_failures_preserve_security_and_lifecycle_semantics() {
        for (source, code, retryable) in [
            (
                RegistryError::PairingCodeInvalid,
                ErrorCode::PolicyDenied,
                false,
            ),
            (RegistryError::ProfileNotFound, ErrorCode::NotFound, false),
            (
                RegistryError::ProfileMismatch,
                ErrorCode::PolicyDenied,
                false,
            ),
            (RegistryError::Revoked, ErrorCode::PolicyDenied, false),
            (
                RegistryError::AttachmentExpired,
                ErrorCode::PolicyDenied,
                false,
            ),
            (
                RegistryError::CredentialInvalid,
                ErrorCode::PolicyDenied,
                false,
            ),
        ] {
            assert_mapping(CompanionSessionError::Registry(source), code, retryable);
        }
    }
}

fn engine_name(engine: &BrowserEngine) -> &'static str {
    match engine {
        BrowserEngine::Firefox => "firefox",
        BrowserEngine::Chromium => "chromium",
        BrowserEngine::WebKit => "webkit",
    }
}

fn interaction_path_name(path: InteractionPath) -> &'static str {
    match path {
        InteractionPath::EngineNative => "engineNative",
        InteractionPath::ExtensionApi => "extensionApi",
        InteractionPath::HostNative => "hostNative",
    }
}

impl FirefoxCompanionWorker {
    /// Convert behavioral typing actions to BiDi keyboard actions.
    /// BiDi `input.performActions` params for a typing sequence. A typed
    /// line break becomes the Enter key.
    fn behavioral_typing_to_bidi(
        context: &str,
        actions: &[behavioral_engine::TypingAction],
    ) -> Value {
        let mut bidi_actions: Vec<Value> = Vec::new();
        let modifier = if cfg!(target_os = "macos") {
            "\u{e03d}"
        } else {
            "\u{e009}"
        };

        for action in actions {
            match action {
                behavioral_engine::TypingAction::KeyDown {
                    character,
                    delay_ms,
                } => {
                    bidi_actions.push(json!({
                        "type": "keyDown",
                        "value": character.chars().next().unwrap_or(' ').to_string(),
                    }));
                    if *delay_ms > 0 {
                        bidi_actions.push(json!({
                            "type": "pause",
                            "duration": *delay_ms,
                        }));
                    }
                }
                behavioral_engine::TypingAction::KeyUp {
                    character,
                    delay_ms,
                } => {
                    bidi_actions.push(json!({
                        "type": "keyUp",
                        "value": character.chars().next().unwrap_or(' ').to_string(),
                    }));
                    if *delay_ms > 0 {
                        bidi_actions.push(json!({
                            "type": "pause",
                            "duration": *delay_ms,
                        }));
                    }
                }
                behavioral_engine::TypingAction::SelectAll { delay_ms } => {
                    bidi_actions.push(json!({"type": "keyDown", "value": modifier}));
                    bidi_actions.push(json!({"type": "keyDown", "value": "a"}));
                    bidi_actions.push(json!({"type": "keyUp", "value": "a"}));
                    bidi_actions.push(json!({"type": "keyUp", "value": modifier}));
                    if *delay_ms > 0 {
                        bidi_actions.push(json!({
                            "type": "pause",
                            "duration": *delay_ms,
                        }));
                    }
                }
                behavioral_engine::TypingAction::Backspace { count, delay_ms } => {
                    for _ in 0..*count {
                        bidi_actions.push(json!({
                            "type": "keyDown",
                            "value": "\u{e003}",
                        }));
                        bidi_actions.push(json!({
                            "type": "keyUp",
                            "value": "\u{e003}",
                        }));
                    }
                    if *delay_ms > 0 {
                        bidi_actions.push(json!({
                            "type": "pause",
                            "duration": *delay_ms,
                        }));
                    }
                }
                behavioral_engine::TypingAction::CopyPaste { text, delay_ms } => {
                    // Insert paste text as a rapid key burst (never bare Ctrl+V
                    // against an empty clipboard).
                    if *delay_ms > 0 {
                        bidi_actions.push(json!({
                            "type": "pause",
                            "duration": *delay_ms,
                        }));
                    }
                    for character in text.chars() {
                        let character = character.to_string();
                        bidi_actions.push(json!({"type": "keyDown", "value": character}));
                        bidi_actions.push(json!({"type": "keyUp", "value": character}));
                    }
                }
                behavioral_engine::TypingAction::Pause { duration_ms } => {
                    bidi_actions.push(json!({
                        "type": "pause",
                        "duration": *duration_ms,
                    }));
                }
            }
        }

        // A typed line break is the Enter key: WebDriver key actions take the
        // normalized Enter code point, not a raw "\n".
        for action in &mut bidi_actions {
            if let Some(value) = action.get_mut("value") {
                if value == "\n" || value == "\r" {
                    *value = json!("\u{e007}");
                }
            }
        }

        json!({
            "context": context,
            "actions": [{
                "type": "key",
                "id": "automation-runtime-keyboard-behavioral",
                "actions": bidi_actions,
            }]
        })
    }

    /// Bounded, server-generated statement execution for operations Firefox
    /// BiDi does not cover on this build (cookie mutation). Statements must be
    /// built from validated parameters only, never from caller strings.
    async fn evaluate_page_script(
        &self,
        context: &str,
        expression: &str,
    ) -> Result<(), CommandError> {
        let response = self
            .transport
            .send(
                "script.evaluate",
                json!({
                    "expression": expression,
                    "target": {"context": context, "sandbox": COMPANION_SANDBOX},
                    "awaitPromise": false,
                    "resultOwnership": "none",
                }),
            )
            .await?;
        if let Some(exception) = response.get("exceptionDetails") {
            return Err(driver_error(
                ErrorCode::BrowserCommandFailed,
                format!("Firefox cookie statement failed: {exception}"),
                false,
            ));
        }
        Ok(())
    }
}

/// JSON string serialization is a complete JS string-literal escape: the
/// hand-rolled version escaped only `\` and `"`, so a cookie name/value with
/// `;` or a newline could inject attributes or break the statement.
fn js_string(value: &str) -> String {
    serde_json::to_string(value).expect("serializing a &str cannot fail")
}

fn now_unix_seconds() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}

#[cfg(test)]
mod cleanup_state_tests {
    use super::*;
    use companion_protocol::{BrowserIdentity, CompanionCapabilities};
    use tokio::sync::broadcast;
    use types::{AttachmentId, CompanionId, ProfileId};

    struct UnusedTransport;

    #[async_trait]
    impl BidiTransport for UnusedTransport {
        async fn send(&self, _method: &str, _params: Value) -> Result<Value, CommandError> {
            panic!("cleanup state-boundary test must not use the transport")
        }

        fn subscribe_events(&self) -> Option<broadcast::Receiver<crate::bidi::BidiEvent>> {
            None
        }
    }

    struct UnusedObserver;

    #[async_trait]
    impl ExtensionObserver for UnusedObserver {
        async fn begin_page_binding(
            &self,
            _lease: &AttachmentLease,
            _page_id: &PageId,
        ) -> Result<Box<dyn ExtensionPageBinding>, CommandError> {
            panic!("cleanup state-boundary test must not begin a binding")
        }

        async fn observe(
            &self,
            _lease: &AttachmentLease,
            _page_id: &PageId,
            _command: &InspectCommand,
        ) -> Result<ExtensionObservation, CommandError> {
            panic!("cleanup state-boundary test must not observe")
        }

        async fn release_page_binding(
            &self,
            _lease: &AttachmentLease,
            _page_id: &PageId,
        ) -> Result<(), CommandError> {
            panic!("cleanup state-boundary test must not release a binding")
        }
    }

    fn test_cleanup() -> OpenPageCleanup {
        let registry = Arc::new(RwLock::new(HashMap::new()));
        OpenPageCleanup::new(
            PageOpenResources {
                lease: AttachmentLease {
                    attachment_id: AttachmentId::new(),
                    companion_id: CompanionId::new(),
                    profile_id: ProfileId::new(),
                    identity: BrowserIdentity {
                        engine: BrowserEngine::Firefox,
                        browser_name: "Firefox".into(),
                        browser_version: "128.0".into(),
                        os: "test".into(),
                        profile_label: "default-release".into(),
                    },
                    capabilities: CompanionCapabilities {
                        observe: true,
                        navigate: true,
                        native_input: true,
                        tabs: true,
                        frames: true,
                        native_dialogs: false,
                    },
                    expires_at: Instant::now() + Duration::from_secs(30),
                },
                transport: Arc::new(UnusedTransport),
                observer: Arc::new(UnusedObserver),
                pages: Arc::new(RwLock::new(HashMap::new())),
                page_cleanups: Arc::downgrade(&registry),
                cleanup_timeout: Duration::from_millis(10),
            },
            PageId::new(),
            Arc::new(AtomicBool::new(false)),
        )
    }

    #[tokio::test]
    async fn resource_setters_wait_for_cleanup_boundary_before_clearing_completed_stages() {
        let cleanup = test_cleanup();
        cleanup.execution.stage.store(
            CLEANUP_RESTORE_DONE | CLEANUP_CLOSE_DONE | CLEANUP_BINDING_DONE,
            Ordering::Release,
        );
        let boundary = cleanup.execution.run.lock().await;
        let setter_cleanup = cleanup.clone();
        let setters = tokio::spawn(async move {
            setter_cleanup.binding_started().await;
            setter_cleanup.context_created("late-context".into()).await;
            setter_cleanup.title_captured("Late title".into()).await;
        });

        tokio::task::yield_now().await;
        assert!(!setters.is_finished());
        assert_eq!(cleanup.details().context, None);
        assert_eq!(
            cleanup.execution.stage.load(Ordering::Acquire),
            CLEANUP_RESTORE_DONE | CLEANUP_CLOSE_DONE | CLEANUP_BINDING_DONE
        );

        drop(boundary);
        setters.await.unwrap();
        let details = cleanup.details();
        assert!(details.binding_started);
        assert_eq!(details.context.as_deref(), Some("late-context"));
        assert_eq!(details.original_title.as_deref(), Some("Late title"));
        assert_eq!(
            cleanup.execution.stage.load(Ordering::Acquire)
                & (CLEANUP_RESTORE_DONE | CLEANUP_CLOSE_DONE | CLEANUP_BINDING_DONE),
            0
        );
    }
}

#[cfg(test)]
mod truncate_tests {
    use super::truncate_utf8;

    #[test]
    fn truncation_never_splits_a_codepoint() {
        let text = "é".repeat(100);
        let cut = truncate_utf8(&text, 51);
        assert_eq!(cut.len(), 50);

        let ascii = "a".repeat(100);
        assert_eq!(truncate_utf8(&ascii, 51).len(), 51);

        let short = "héllo";
        assert_eq!(truncate_utf8(short, 100), short);
    }
}

#[cfg(test)]
mod js_string_tests {
    use super::js_string;

    #[test]
    fn cookie_text_cannot_escape_its_string_literal() {
        assert_eq!(js_string("a;b\n"), "\"a;b\\n\"");
        assert_eq!(js_string("x\";alert(1);//"), "\"x\\\";alert(1);//\"");
        assert_eq!(js_string("back\\slash"), "\"back\\\\slash\"");
    }
}

#[cfg(test)]
mod enter_key_tests {
    use super::FirefoxCompanionWorker;
    use behavioral_engine::{SessionRandom, TextConfig, TypingSimulator};

    #[test]
    fn a_typed_line_break_is_dispatched_as_the_enter_key() {
        let simulator = TypingSimulator::new(TextConfig::default());
        let mut random = SessionRandom::new(7);
        let actions = simulator.generate_with_clear(&mut random, "widget\n", true);
        let params = FirefoxCompanionWorker::behavioral_typing_to_bidi("context-1", &actions);
        let keys = params["actions"][0]["actions"]
            .as_array()
            .expect("key actions");
        for kind in ["keyDown", "keyUp"] {
            assert!(
                keys.iter()
                    .any(|action| action["type"] == kind && action["value"] == "\u{e007}"),
                "no {kind} for Enter in {keys:?}"
            );
        }
        assert!(
            keys.iter()
                .all(|action| action["value"] != "\n" && action["value"] != "\r"),
            "a raw line break reached the BiDi key actions: {keys:?}"
        );
    }
}
