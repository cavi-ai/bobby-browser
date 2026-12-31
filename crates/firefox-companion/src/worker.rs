mod capture;
mod event_loop;
mod events;
mod input;
mod inspect;
mod lifecycle;
mod locate;
mod observer;
mod recovery;
mod tabs;
#[cfg(test)]
mod tests;
mod wait_observer;
mod web_state;

use event_loop::{session_subscribe_params, spawn_bidi_event_loop, BidiEventLoopResources};
use inspect::{safe_frame_candidate_metadata, unsafe_observation_text};
use lifecycle::{
    cleanup_failures_error, deadline_unix_ms, live_contexts, mark_all_contexts,
    mark_destroyed_context, reconcile_contexts, release_removed_pages, renew_lease_task,
    run_worker_shutdown, validate_lease, CallerCancellation, OpenPageCleanup,
    OpenPageCleanupDetails, OpenPageGuard, PageOpenOperation, PageOpenResources, WorkerShutdown,
    WorkerShutdownResources,
};
#[cfg(test)]
use lifecycle::{CLEANUP_BINDING_DONE, CLEANUP_CLOSE_DONE, CLEANUP_RESTORE_DONE};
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

pub use observer::{
    AccessibilitySnapshot, CompanionExtensionObserver, ExtensionControl, ExtensionObservation,
    ExtensionObserver, ExtensionPageBinding, FirefoxCompanionFactory, RemoteFrame, TargetLocation,
};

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

struct PendingHarRequest {
    context: Option<String>,
    top_context: Option<String>,
    extension_initiated: bool,
    entry: worker_pool::HarEntry,
}

type PendingHarRequests = HashMap<String, PendingHarRequest>;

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
    har_pending: Arc<RwLock<PendingHarRequests>>,
    har_export: AsyncMutex<()>,
    page_health: Arc<worker_pool::PageHealthLogs<String>>,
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
        host.apply_emulation_overrides(&plan).await;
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
        host.apply_emulation_overrides(&plan).await;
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
        let events = transport.subscribe_events().ok_or_else(|| {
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
        let har_recorder = Arc::new(worker_pool::HarRecorder::default());
        let har_pending = Arc::new(RwLock::new(PendingHarRequests::new()));
        let page_health = Arc::new(worker_pool::PageHealthLogs::<String>::default());
        let network_quiet = Arc::new(AsyncMutex::new(FirefoxNetworkQuiet::default()));
        let cleanup_failure = Arc::new(TaskMutex::new(None));
        let cleanup_task = Arc::new(TaskMutex::new(Some(spawn_bidi_event_loop(
            BidiEventLoopResources {
                events,
                pending_prompts: Arc::clone(&pending_prompts),
                har_recorder: Arc::clone(&har_recorder),
                har_pending: Arc::clone(&har_pending),
                page_health: Arc::clone(&page_health),
                network_quiet: Arc::clone(&network_quiet),
                pages: Arc::clone(&pages),
                page_cleanups: Arc::clone(&page_cleanups),
                transport: Arc::clone(&transport),
                cleanup_failure: Arc::clone(&cleanup_failure),
            },
        ))));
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
            har_pending,
            har_export: AsyncMutex::new(()),
            page_health,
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
            har_recorder: Arc::clone(&self.har_recorder),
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
        if matches!(&resolution, Ok(ResolutionDecision::NotFound))
            || matches!(&resolution, Ok(ResolutionDecision::Resolved { candidate, .. }) if candidate.css.as_deref().is_none_or(str::is_empty))
        {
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
                .filter(|selector| !selector.is_empty())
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

    async fn read_form_projection(
        &self,
        page_id: &PageId,
        expression: String,
    ) -> Result<String, CommandError> {
        let context = self.context(page_id).await?;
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
        response
            .pointer("/result/value")
            .or_else(|| response.get("value"))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| {
                driver_error(
                    ErrorCode::BrowserCommandFailed,
                    "Firefox BiDi returned an invalid form projection",
                    false,
                )
            })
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

    /// Scrolls the target to the viewport center and checks that a press there
    /// reaches it. A background tab paints rarely, so nothing here waits for a frame.
    async fn preflight_pointer_target(
        &self,
        context: &str,
        shared_id: &str,
    ) -> Result<String, CommandError> {
        let function_declaration = format!(
            "async(element)=>{{if(!(element instanceof Element)||!element.isConnected)return 'detached';element.scrollIntoView({{block:'center',inline:'center',behavior:'instant'}});const verdict=({})(element);if(verdict!=='ok')return verdict;return element;}}",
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
        let point = json!({"x":bounds.cx,"y":bounds.cy,"width":viewport.0,"height":viewport.1});
        self.geometry_through_frames(point, owners, true).await?;
        Ok(())
    }

    async fn geometry_through_frames(
        &self,
        mut geometry: Value,
        owners: &[FramePointerOwner],
        check_hit: bool,
    ) -> Result<Value, CommandError> {
        for owner in owners.iter().rev() {
            if !check_hit {
                let invisible = || {
                    driver_error(
                        ErrorCode::ScreenshotCaptureFailed,
                        "resolved target has no visible screenshot bounds",
                        false,
                    )
                };
                let width = geometry["width"].as_f64().ok_or_else(invisible)?;
                let height = geometry["height"].as_f64().ok_or_else(invisible)?;
                let points =
                    serde_json::from_value(geometry["corners"].take()).map_err(|_| invisible())?;
                let viewport = [[0.0, 0.0], [width, 0.0], [width, height], [0.0, height]];
                let clipped = worker_pool::clip_screenshot_polygon(points, &viewport);
                if width <= 0.0 || height <= 0.0 || clipped.is_empty() {
                    return Err(invisible());
                }
                geometry["corners"] = json!(clipped);
            }
            let selector = serde_json::to_string(&owner.selector).map_err(|error| {
                driver_error(ErrorCode::InvalidRequest, error.to_string(), false)
            })?;
            let ordinal = serde_json::to_string(&owner.ordinal).map_err(|error| {
                driver_error(ErrorCode::InvalidRequest, error.to_string(), false)
            })?;
            let expression = format!(
                r#"(()=>{{
const frames={COMPOSED_QUERY_ALL}({selector}), ordinal={ordinal}, point={geometry};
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
const map=([childX,childY])=>{{
const lx=frame.clientLeft+px+childX/point.width*(frame.clientWidth-px-(parseFloat(style.paddingRight)||0));
const ly=frame.clientTop+py+childY/point.height*(frame.clientHeight-py-(parseFloat(style.paddingBottom)||0));
const x=rect.left+(matrix.a*lx+matrix.c*ly-Math.min(...xs))*rect.width/spanX;
const y=rect.top+(matrix.b*lx+matrix.d*ly-Math.min(...ys))*rect.height/spanY;
return [x,y];
}};
if(!{check_hit})return JSON.stringify({{verdict:'ok',corners:point.corners.map(map),width:window.innerWidth,height:window.innerHeight}});
const [x,y]=map([point.x,point.y]);
const root=frame.getRootNode(), hit=root.elementFromPoint(x,y);
return JSON.stringify({{verdict:hit===frame?'ok':'obscured',x,y,width:window.innerWidth,height:window.innerHeight}});
}})()"#
            );
            let response = self.transport.send("script.evaluate", json!({"expression":expression,
                "target":{"context":owner.context,"sandbox":COMPANION_SANDBOX},"awaitPromise":false,"resultOwnership":"none"})).await?;
            geometry = response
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
            match geometry.get("verdict").and_then(Value::as_str) {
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
        Ok(geometry)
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
                har_recorder: Arc::clone(&self.har_recorder),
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

    async fn element_at_point(
        &self,
        page_id: &PageId,
        x: f64,
        y: f64,
    ) -> Result<Option<(String, String)>, CommandError> {
        if !x.is_finite() || !y.is_finite() {
            return Err(driver_error(
                ErrorCode::InvalidRequest,
                "point coordinates must be finite",
                false,
            ));
        }
        let context = self.context(page_id).await?;
        let response = self
            .transport
            .send(
                "script.evaluate",
                json!({
                    "expression": format!(
                        "JSON.stringify({})",
                        worker_pool::element_at_point_expression(x, y)
                    ),
                    "target": {"context": context, "sandbox": COMPANION_SANDBOX},
                    "awaitPromise": false,
                    "resultOwnership": "none",
                }),
            )
            .await?;
        let encoded = response
            .pointer("/result/value")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                driver_error(
                    ErrorCode::BrowserCommandFailed,
                    "Firefox element at point was unavailable",
                    false,
                )
            })?;
        serde_json::from_str(encoded).map_err(|error| {
            driver_error(
                ErrorCode::BrowserCommandFailed,
                format!("Firefox element at point was malformed: {error}"),
                false,
            )
        })
    }

    async fn close_frame_overlay(&self, page_id: &PageId) -> Result<bool, CommandError> {
        let context = self.context(page_id).await?;
        if !self.frame_overlay_found(&context, true).await? {
            return Ok(false);
        }
        self.transport
            .send(
                "input.performActions",
                json!({
                    "context": context,
                    "actions": [{
                        "type": "key",
                        "id": "automation-runtime-overlay-escape",
                        "actions": [
                            {"type": "keyDown", "value": "\u{E00C}"},
                            {"type": "keyUp", "value": "\u{E00C}"}
                        ]
                    }]
                }),
            )
            .await?;
        tokio::time::sleep(worker_pool::FRAME_OVERLAY_CLOSE_WAIT).await;
        if self.frame_overlay_found(&context, false).await? {
            return Err(driver_error(
                ErrorCode::ObstructionSuspected,
                worker_pool::FRAME_OVERLAY_PERSISTED,
                false,
            ));
        }
        Ok(true)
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
        let encoded = self
            .read_form_projection(
                page_id,
                worker_pool::form_snapshot_expression_with_limit(page_id, max_controls),
            )
            .await?;
        let snapshot = worker_pool::decode_form_snapshot(page_id.clone(), &encoded, max_controls)?;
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
        self.inspect_page(page_id, command).await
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
        self.type_text_command(page_id, command).await
    }

    async fn press_key(
        &self,
        page_id: &PageId,
        command: &types::PressKeyCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        self.press_key_command(page_id, command).await
    }
}

pub struct FirefoxPreparedControl {
    context: String,
    selector: String,
    spec: TargetSpec,
}

/// [`worker_pool::combobox::ComboboxControl`] over a resolved Firefox control.
struct FirefoxCombobox<'a> {
    worker: &'a FirefoxCompanionWorker,
    page_id: &'a PageId,
    prepared: &'a FirefoxPreparedControl,
    top_level: bool,
}

#[async_trait]
impl worker_pool::combobox::ComboboxControl for FirefoxCombobox<'_> {
    async fn eval_json(&self, body: &str) -> Result<Value, CommandError> {
        let selector = serde_json::to_string(&self.prepared.selector)
            .map_err(|error| driver_error(ErrorCode::InvalidRequest, error.to_string(), false))?;
        let response = self
            .worker
            .transport
            .send(
                "script.evaluate",
                json!({
                    "expression": format!(
                        "(async()=>{{const el={COMPOSED_QUERY}({selector});if(!el)throw new Error('the control is gone');const value=await (async()=>{{{body}\n}})();return JSON.stringify(value===undefined?null:value)}})()"
                    ),
                    "target": {"context": self.prepared.context, "sandbox": COMPANION_SANDBOX},
                    "awaitPromise": true,
                    "resultOwnership": "none",
                }),
            )
            .await?;
        if let Some(exception) = response.get("exceptionDetails") {
            let message = exception
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("Firefox option script failed");
            return Err(driver_error(
                ErrorCode::BrowserCommandFailed,
                message.to_owned(),
                false,
            ));
        }
        let encoded = response
            .pointer("/result/value")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                driver_error(
                    ErrorCode::BrowserCommandFailed,
                    "Firefox option script returned no value",
                    false,
                )
            })?;
        serde_json::from_str(encoded).map_err(|error| {
            driver_error(ErrorCode::BrowserCommandFailed, error.to_string(), false)
        })
    }

    async fn type_text(&self, text: &str, clear_first: bool) -> Result<(), CommandError> {
        worker_pool::InputEngine::type_text(
            self.worker,
            self.page_id,
            &TypeTextCommand {
                selector: String::new(),
                target: Some(self.prepared.spec.clone()),
                value: text.to_owned(),
                clear_first,
                expected_url: None,
            },
        )
        .await
        .map(|_| ())
    }

    async fn clear_editable(&self) -> Result<(), CommandError> {
        self.type_text("", true).await
    }

    async fn click(&self) -> Result<(), CommandError> {
        self.worker
            .click_target(
                self.page_id,
                &ClickCommand {
                    selector: String::new(),
                    target: Some(self.prepared.spec.clone()),
                    boundary: false,
                    expected_url: None,
                    modifiers: Vec::new(),
                },
                false,
            )
            .await
            .map(|_| ())
    }

    async fn click_point(&self, x: f64, y: f64) -> Result<(), CommandError> {
        worker_pool::InputEngine::click_xy(self.worker, self.page_id, x, y)
            .await
            .map(|_| ())
    }

    fn top_level(&self) -> bool {
        self.top_level
    }
}

impl FirefoxCompanionWorker {
    /// The option driver's view of `prepared`.
    async fn combobox<'a>(
        &'a self,
        page_id: &'a PageId,
        prepared: &'a FirefoxPreparedControl,
    ) -> Result<FirefoxCombobox<'a>, CommandError> {
        let top_level = self.context(page_id).await? == prepared.context;
        Ok(FirefoxCombobox {
            worker: self,
            page_id,
            prepared,
            top_level,
        })
    }
}

impl FirefoxCompanionWorker {
    async fn element_screenshot_clip(
        &self,
        page_id: &PageId,
        top_context: &str,
        target: &TargetSpec,
    ) -> Result<Value, CommandError> {
        let (context, selector, owners) = self
            .resolve_input_target_with_frames(page_id, top_context, "", Some(target))
            .await?;
        let selector = serde_json::to_string(&selector)
            .map_err(|error| driver_error(ErrorCode::InvalidRequest, error.to_string(), false))?;
        let bounds = self.transport.send("script.evaluate", json!({
            "expression": format!("(()=>{{const el={COMPOSED_QUERY}({selector});if(!el)return null;el.scrollIntoView({{block:'nearest',inline:'nearest'}});const r=el.getBoundingClientRect();return JSON.stringify([r.left,r.top,r.right,r.bottom,window.innerWidth,window.innerHeight]);}})()"),
            "target": {"context":context,"sandbox":COMPANION_SANDBOX},
            "awaitPromise":false,"resultOwnership":"none",
        })).await?;
        let failure = || {
            driver_error(
                ErrorCode::ScreenshotCaptureFailed,
                "resolved target has no visible screenshot bounds",
                false,
            )
        };
        let [left, top, right, bottom, width, height]: [f64; 6] = bounds
            .pointer("/result/value")
            .and_then(Value::as_str)
            .and_then(|value| serde_json::from_str(value).ok())
            .ok_or_else(failure)?;
        if right <= left || bottom <= top {
            return Err(failure());
        }
        let corners = [[left, top], [right, top], [right, bottom], [left, bottom]];
        let mut mapped = self
            .geometry_through_frames(
                json!({"corners":corners,"width":width,"height":height}),
                &owners,
                false,
            )
            .await?;
        let corners: Vec<[f64; 2]> =
            serde_json::from_value(mapped["corners"].take()).map_err(|_| failure())?;
        let mut min_x = f64::INFINITY;
        let mut min_y = f64::INFINITY;
        let mut max_x = f64::NEG_INFINITY;
        let mut max_y = f64::NEG_INFINITY;
        for [x, y] in corners {
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x);
            max_y = max_y.max(y);
        }
        if min_x >= max_x || min_y >= max_y {
            return Err(failure());
        }
        let offset = self
            .transport
            .send(
                "script.evaluate",
                json!({
                    "expression":"JSON.stringify([window.scrollX,window.scrollY])",
                    "target":{"context":top_context,"sandbox":COMPANION_SANDBOX},
                    "awaitPromise":false,"resultOwnership":"none",
                }),
            )
            .await?;
        let [scroll_x, scroll_y]: [f64; 2] = offset
            .pointer("/result/value")
            .and_then(Value::as_str)
            .and_then(|value| serde_json::from_str(value).ok())
            .ok_or_else(failure)?;
        Ok(
            json!({"type":"box","x":min_x+scroll_x,"y":min_y+scroll_y,"width":max_x-min_x,"height":max_y-min_y}),
        )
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

    /// Whether a frame from another origin holds focus or covers a page
    /// control; with `focus`, an unfocused one is focused so a key reaches it.
    async fn frame_overlay_found(&self, context: &str, focus: bool) -> Result<bool, CommandError> {
        let response = self
            .transport
            .send(
                "script.evaluate",
                json!({
                    "expression": format!("({})({focus})", worker_pool::FRAME_OVERLAY_SCRIPT),
                    "target": {"context": context, "sandbox": COMPANION_SANDBOX},
                    "awaitPromise": false,
                    "resultOwnership": "none",
                }),
            )
            .await?;
        response
            .pointer("/result/value")
            .and_then(Value::as_bool)
            .ok_or_else(|| {
                driver_error(
                    ErrorCode::BrowserCommandFailed,
                    "Firefox frame overlay probe returned no result",
                    false,
                )
            })
    }
}

/// JSON string serialization is a complete JS string-literal escape: the
/// hand-rolled version escaped only `\` and `"`, so a cookie name/value with
/// `;` or a newline could inject attributes or break the statement.
#[cfg_attr(not(test), allow(dead_code))]
fn js_string(value: &str) -> String {
    serde_json::to_string(value).expect("serializing a &str cannot fail")
}

fn now_unix_seconds() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}
