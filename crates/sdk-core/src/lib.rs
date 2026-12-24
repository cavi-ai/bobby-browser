//! Runtime service and authenticated interface adapter.
//!
//! [`RuntimeService`] is the unauthenticated application core: sessions, pages,
//! recovery, and command execution. [`AuthenticatedRuntime`] wraps it with
//! capability checks, idempotency, and session ownership — the type every
//! public adapter (HTTP, MCP, CDP, ACP) holds.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use config::AppConfig;
use jiff::SignedDuration as Duration;
use node_registry::NodeRegistry;
use observability::OperationalMetrics;
use page_runtime::{
    ExecutionPhaseObserver, NodeSelection, PageRuntime, SessionGate, VisionAssist, VisionGate,
};
use page_runtime::{RecoveryCoordinator, RecoveryError};
use session_manager::SessionManager;
use sha2::Digest;
use types::{
    AttemptId, CommandEnvelope, CommandError, CommandId, CommandOutcome, CreateSessionRequest,
    ErrorCode, ErrorLayer, Evidence, IntentCommand, NavigateCommand, NavigationRequest,
    NavigationResult, OpenPageRequest, PageState, PrimitiveCommand, RecoveryDecision,
    RuntimeCommand, RuntimeError, RuntimeInfo, SessionState, WaitUntil, WorkflowCheckpoint,
    WorkflowId,
};
use worker_pool::{ChromiumWorkerFactory, WorkerFactory, WorkerPool};
use workflow_journal::JsonlJournal;

mod command_trace;
mod impact;
mod interface;
mod request_trace;
mod snapshot_refs;
pub mod workflow;

pub use impact::{PageImpact, RestartImpact, SessionImpact};

pub use interface::AuthenticatedRuntime;

/// Per-tactic budget for the production ZigZagZig ladder. Sized for the
/// solve rung (the solver's own default timeout is 30s); the contract
/// clamps each tactic to the envelope's remaining deadline.
const ZIGZAGZIG_TACTIC_BUDGET_MS: u64 = 30_000;

/// The ladder failing to START is an internal runtime condition, never a
/// page fault: the caller sees a plain command failure, not a bypass.
fn zigzagzig_unavailable(reason: &str) -> CommandError {
    CommandError {
        code: ErrorCode::Internal,
        message: format!("zigzagzig ladder unavailable: {reason}"),
        layer: ErrorLayer::Workflow,
        retryable: false,
    }
}

/// Names the workflow on every screenshot an outcome carries.
fn name_screenshot_workflow(outcome: &mut CommandOutcome, workflow: &WorkflowId) {
    let evidence = match outcome {
        CommandOutcome::Completed { evidence, .. }
        | CommandOutcome::NeedsReconciliation { evidence, .. }
        | CommandOutcome::Restarted { evidence, .. }
        | CommandOutcome::Failed { evidence, .. } => evidence,
        _ => return,
    };
    for item in evidence {
        if let Evidence::Screenshot { origin, .. } = item {
            origin.workflow_id.get_or_insert_with(|| workflow.clone());
        }
    }
}

// Resolve the existing prefix and follow dangling symlinks: the storage
// files may be created only after this check.
fn storage_path_identity(path: &Path) -> std::io::Result<PathBuf> {
    let mut path = std::path::absolute(path)?;
    for _ in 0..40 {
        let mut redirect = None;
        for ancestor in path.ancestors() {
            let suffix = path.strip_prefix(ancestor).expect("ancestor prefix");
            if let Ok(canonical) = ancestor.canonicalize() {
                return Ok(canonical.join(suffix));
            }
            if let Ok(target) = ancestor.read_link() {
                redirect = Some(ancestor.with_file_name(target).join(suffix));
                break;
            }
        }
        match redirect {
            Some(target) => path = target,
            None => return Ok(path),
        }
    }
    Err(std::io::Error::other("too many symlinks in storage path"))
}

fn session_ledger_path(storage: &config::StorageConfig) -> Result<PathBuf, RuntimeError> {
    let path = storage.journal_path.with_added_extension("sessions.json");
    let identity = |path: &Path| {
        storage_path_identity(path).map_err(|error| RuntimeError::InvalidRequest(error.to_string()))
    };
    let ledger = identity(&path)?;
    let stores = [
        &storage.journal_path,
        &storage.authority_path,
        &storage.scheduler_journal_path,
        &storage.checkpoints_dir,
        &storage.journal_path.with_extension("idempotency.json"),
        &storage
            .journal_path
            .with_extension("lifecycle-idempotency.json"),
        &storage
            .scheduler_journal_path
            .with_extension("idempotency.json"),
    ];
    for store in stores.into_iter().chain(storage.journal_key_path.iter()) {
        if identity(store)? == ledger {
            return Err(RuntimeError::InvalidRequest(format!(
                "session ledger path {} conflicts with a configured store",
                path.display()
            )));
        }
    }
    Ok(path)
}

/// The unauthenticated application service is not a public interface adapter.
///
/// ```compile_fail
/// use interface_core::RuntimeInterface;
/// use sdk_core::RuntimeService;
///
/// fn requires_runtime_interface<T: RuntimeInterface>() {}
/// requires_runtime_interface::<RuntimeService>();
/// ```
#[derive(Clone)]
pub struct RuntimeService {
    pub sessions: SessionManager,
    pub pages: PageRuntime,
    idempotency: interface_core::IdempotencyStore,
    lifecycle_idempotency:
        interface_core::IdempotencyStore<interface_core::SessionCheckpointOutcome>,
    recovery: Option<RecoveryCoordinator>,
    /// Worker pool for the ZigZagZig recovery ladder. Present in every
    /// production build; `None` only for hand-built test services.
    workers: Option<Arc<worker_pool::WorkerPool>>,
    started_at: std::time::Instant,
    in_flight: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    page_actions: PageActionLocks,
    snapshot_refs: snapshot_refs::SnapshotRefs,
    serialized_response_bytes: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// Nodes this runtime can reach. Empty by default, so a `RuntimeService`
    /// built without configuration resolves no node for any session.
    nodes: Arc<NodeRegistry>,
    /// Feature flags reported on `runtime_info`'s capability list so a caller
    /// can tell "no vision provider configured" apart from a transient vision
    /// failure without shell access (`visionAssistDenied` vs
    /// `visionAssistFailed` repairs diverge on exactly this).
    vision_assist_configured: bool,
    vision_provider_configured: bool,
    /// The operator's `[vision].assist_profiles`.
    vision_assist_profiles: Arc<Vec<String>>,
    collect_training_data: bool,
    /// The operator's `[vision].propose_budget_ms`, echoed on `runtime_info`
    /// so a caller can judge the metrics latency histogram against the
    /// configured budget without config access.
    vision_propose_budget_ms: Option<u64>,
    operational_metrics: OperationalMetrics,
}

struct InFlightGuard {
    counter: Arc<std::sync::atomic::AtomicUsize>,
}

impl InFlightGuard {
    fn acquire(counter: Arc<std::sync::atomic::AtomicUsize>) -> Self {
        counter.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        Self { counter }
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.counter
            .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

/// Actions share a page's document, layout and focus, so run them one at a time.
#[derive(Clone, Default)]
struct PageActionLocks(
    Arc<
        std::sync::Mutex<
            std::collections::HashMap<types::PageId, std::sync::Weak<tokio::sync::Mutex<()>>>,
        >,
    >,
);

impl PageActionLocks {
    fn required(command: &RuntimeCommand) -> bool {
        // A dialog handler may wait for an action on this page to open it.
        !matches!(
            command,
            RuntimeCommand::Primitive(
                PrimitiveCommand::HandleDialog(_)
                    | PrimitiveCommand::Inspect(_)
                    | PrimitiveCommand::OpenPage(_)
                    | PrimitiveCommand::ListPages(_)
                    | PrimitiveCommand::WaitFor(_)
                    | PrimitiveCommand::NetworkLog(_)
                    | PrimitiveCommand::PageHealth(_)
                    | PrimitiveCommand::AccessibilitySnapshot(_)
                    | PrimitiveCommand::ExtractStructured(_)
                    | PrimitiveCommand::GetCookies(_)
                    | PrimitiveCommand::PrintToPdf(_)
                    | PrimitiveCommand::CaptureScreenshot(_)
            ) | RuntimeCommand::Intent(
                IntentCommand::Locate(_)
                    | IntentCommand::WaitForState(_)
                    | IntentCommand::Extract(_)
                    | IntentCommand::DetectChallenge(_)
            )
        )
    }

    async fn acquire(
        &self,
        page_id: &types::PageId,
        deadline: types::WireTimestamp,
    ) -> Option<tokio::sync::OwnedMutexGuard<()>> {
        let remaining =
            std::time::Duration::try_from(deadline.duration_since(types::WireTimestamp::now()))
                .ok()?;
        let lock = {
            let mut locks = self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            locks.retain(|_, lock| lock.strong_count() > 0);
            match locks.get(page_id).and_then(std::sync::Weak::upgrade) {
                Some(lock) => lock,
                None => {
                    let lock = Arc::new(tokio::sync::Mutex::new(()));
                    locks.insert(page_id.clone(), Arc::downgrade(&lock));
                    lock
                }
            }
        };
        tokio::time::timeout(remaining, lock.lock_owned())
            .await
            .ok()
    }
}

impl Default for RuntimeService {
    fn default() -> Self {
        Self::new(SessionManager::default(), PageRuntime::default())
    }
}

impl RuntimeService {
    pub fn new(sessions: SessionManager, pages: PageRuntime) -> Self {
        Self {
            sessions,
            pages,
            idempotency: interface_core::IdempotencyStore::default(),
            lifecycle_idempotency: interface_core::IdempotencyStore::default(),
            recovery: None,
            workers: None,
            nodes: Arc::new(NodeRegistry::default()),
            vision_assist_configured: false,
            vision_provider_configured: false,
            vision_assist_profiles: Arc::default(),
            collect_training_data: false,
            vision_propose_budget_ms: None,
            operational_metrics: OperationalMetrics::default(),
            started_at: std::time::Instant::now(),
            in_flight: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            page_actions: PageActionLocks::default(),
            snapshot_refs: snapshot_refs::SnapshotRefs::default(),
            serialized_response_bytes: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
        }
    }

    pub fn with_recovery(
        sessions: SessionManager,
        pages: PageRuntime,
        recovery: RecoveryCoordinator,
    ) -> Self {
        Self {
            sessions,
            pages,
            idempotency: interface_core::IdempotencyStore::default(),
            lifecycle_idempotency: interface_core::IdempotencyStore::default(),
            recovery: Some(recovery),
            workers: None,
            nodes: Arc::new(NodeRegistry::default()),
            vision_assist_configured: false,
            vision_provider_configured: false,
            vision_assist_profiles: Arc::default(),
            collect_training_data: false,
            vision_propose_budget_ms: None,
            operational_metrics: OperationalMetrics::default(),
            started_at: std::time::Instant::now(),
            in_flight: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            page_actions: PageActionLocks::default(),
            snapshot_refs: snapshot_refs::SnapshotRefs::default(),
            serialized_response_bytes: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
        }
    }

    /// The worker pool the ZigZagZig recovery ladder executes against.
    /// `None` keeps zigzagzig sessions on the plain command path — the
    /// ladder declines to run without a pool rather than guessing.
    pub fn with_workers(mut self, workers: Arc<worker_pool::WorkerPool>) -> Self {
        self.workers = Some(workers);
        self
    }

    fn with_vision_state(mut self, assist: bool, provider: bool) -> Self {
        self.vision_assist_configured = assist;
        self.vision_provider_configured = provider;
        self
    }

    /// Browser profiles whose sessions run with vision assist whatever the caller asked.
    pub fn with_vision_assist_profiles(mut self, profiles: Vec<String>) -> Self {
        self.vision_assist_profiles = Arc::new(profiles);
        self
    }

    fn with_vision_propose_budget(mut self, budget_ms: Option<u64>) -> Self {
        self.vision_propose_budget_ms = budget_ms;
        self
    }

    fn with_training_data_collection(mut self, enabled: bool) -> Self {
        self.collect_training_data = enabled;
        self
    }

    fn with_operational_metrics(mut self, metrics: OperationalMetrics) -> Self {
        self.operational_metrics = metrics;
        self
    }

    fn with_idempotency_stores(
        mut self,
        command: interface_core::IdempotencyStore,
        lifecycle: interface_core::IdempotencyStore<interface_core::SessionCheckpointOutcome>,
    ) -> Self {
        self.idempotency = command;
        self.lifecycle_idempotency = lifecycle;
        self
    }

    /// Installs the node registry a session's `visionNode` resolves against.
    pub fn with_nodes(mut self, nodes: Arc<NodeRegistry>) -> Self {
        self.vision_provider_configured = !nodes.is_empty();
        self.nodes = nodes;
        self
    }

    /// Names of the nodes this runtime can reach.
    pub fn node_names(&self) -> Vec<String> {
        self.nodes.names().map(str::to_owned).collect()
    }

    pub fn operational_metrics(&self) -> OperationalMetrics {
        self.operational_metrics.clone()
    }

    pub async fn build(config: &AppConfig) -> Result<Self, RuntimeError> {
        let factory = Arc::new(
            ChromiumWorkerFactory::new(config.browser.clone())
                .with_credentials(config.credentials.clone()),
        );
        Self::build_inner(config, factory, None, None, None).await
    }

    /// Build with an injected [`VisionAssist`] provider (test/harness use).
    pub async fn build_with_vision_assist(
        config: &AppConfig,
        assist: Arc<dyn VisionAssist>,
    ) -> Result<Self, RuntimeError> {
        let factory = Arc::new(
            ChromiumWorkerFactory::new(config.browser.clone())
                .with_credentials(config.credentials.clone()),
        );
        Self::build_inner(config, factory, None, Some(assist), None).await
    }

    pub async fn build_with_worker_factory(
        config: &AppConfig,
        factory: Arc<dyn WorkerFactory>,
    ) -> Result<Self, RuntimeError> {
        Self::build_inner(config, factory, None, None, None).await
    }

    /// Build with an explicit worker factory and an injected [`VisionAssist`]
    /// provider (Firefox-companion runtimes under test).
    pub async fn build_with_worker_factory_and_vision_assist(
        config: &AppConfig,
        factory: Arc<dyn WorkerFactory>,
        assist: Arc<dyn VisionAssist>,
    ) -> Result<Self, RuntimeError> {
        Self::build_inner(config, factory, None, Some(assist), None).await
    }

    /// Build with a durable profile identity (an enrolled Firefox profile or a
    /// Chromium selection): attaches context promotion so verified intent
    /// outcomes persist structural control memory under
    /// `<context.dir>/<profile-id>/`.
    /// Promotion is absent when `config.context.dir` is unset or the store
    /// cannot be opened — never a startup failure.
    pub async fn build_with_context_promotion(
        config: &AppConfig,
        factory: Arc<dyn WorkerFactory>,
        profile_id: &str,
    ) -> Result<Self, RuntimeError> {
        Self::build_with_profile_and_vision(config, factory, profile_id, None).await
    }

    /// A durable runtime with an optional in-process selector. Use the same
    /// trusted profile for control memory and opt-in structural capture.
    pub async fn build_with_profile_and_vision(
        config: &AppConfig,
        factory: Arc<dyn WorkerFactory>,
        profile_id: &str,
        assist: Option<Arc<dyn VisionAssist>>,
    ) -> Result<Self, RuntimeError> {
        let promotion = match &config.context.dir {
            Some(dir) => match context_store::ContextStore::open_with_limits_and_ttl(
                dir,
                profile_id,
                config.context.limits,
                config.context.ttl_days,
                context_store::day_since_epoch(jiff::Timestamp::now()),
            )
            .await
            {
                Ok((store, report)) => {
                    if report.skipped_total > 0 {
                        tracing::warn!(
                            skipped = report.skipped_total,
                            "context.store_opened_with_skipped_sites"
                        );
                    }
                    let usage = store.usage().await;
                    tracing::info!(
                        resident_sites = usage.resident_sites,
                        resident_bytes = usage.resident_bytes,
                        cache_evictions = usage.evictions,
                        "context.cache_opened"
                    );
                    Some(Arc::new(page_runtime::ContextPromotion::new(store)))
                }
                Err(error) => {
                    tracing::warn!(%error, "context.store_unavailable");
                    None
                }
            },
            None => None,
        };
        Self::build_inner(config, factory, None, assist, Some(profile_id))
            .await
            .map(|runtime| runtime.with_promotion(promotion))
    }

    fn with_promotion(mut self, promotion: Option<Arc<page_runtime::ContextPromotion>>) -> Self {
        if let Some(promotion) = promotion {
            self.pages = self.pages.with_context_promotion(promotion);
        }
        self
    }

    #[doc(hidden)]
    pub async fn build_with_execution_phase_observer(
        config: &AppConfig,
        observer: Arc<dyn ExecutionPhaseObserver>,
    ) -> Result<Self, RuntimeError> {
        let factory = Arc::new(
            ChromiumWorkerFactory::new(config.browser.clone())
                .with_credentials(config.credentials.clone()),
        );
        Self::build_inner(config, factory, Some(observer), None, None).await
    }

    async fn build_inner(
        config: &AppConfig,
        factory: Arc<dyn WorkerFactory>,
        observer: Option<Arc<dyn ExecutionPhaseObserver>>,
        vision_assist: Option<Arc<dyn VisionAssist>>,
        profile_id: Option<&str>,
    ) -> Result<Self, RuntimeError> {
        let ledger_path = session_ledger_path(&config.storage)?;
        let operational_metrics = OperationalMetrics::with_health_budget(
            config.vision.propose_budget_ms,
            config.vision.health_failure_threshold,
        );
        let journal = Arc::new(
            match &config.storage.journal_key_path {
                Some(key_path) => {
                    JsonlJournal::open_sealed(
                        &config.storage.journal_path,
                        workflow_journal::JournalKey::load_or_create(key_path)
                            .map_err(|error| RuntimeError::Internal(error.to_string()))?,
                    )
                    .await
                }
                None => JsonlJournal::open(&config.storage.journal_path).await,
            }
            .map_err(|error| RuntimeError::Internal(error.to_string()))?,
        );
        let command_journal = journal.clone();
        let command_idempotency = interface_core::IdempotencyStore::open_durable(
            config
                .storage
                .journal_path
                .with_extension("idempotency.json"),
            move |value| {
                let command_journal = command_journal.clone();
                async move {
                    let command_id: types::CommandId =
                        serde_json::from_value(value).map_err(std::io::Error::other)?;
                    let history =
                        workflow_journal::CommandJournal::history(&*command_journal, command_id)
                            .await
                            .map_err(std::io::Error::other)?;
                    if history.torn_tail || history.incompatible_records > 0 {
                        return Ok(None);
                    }
                    Ok(history
                        .records
                        .into_iter()
                        .filter_map(|record| record.outcome)
                        .next_back())
                }
            },
        )
        .await
        .map_err(|error| RuntimeError::Internal(format!("command idempotency ledger: {error}")))?;
        let lifecycle_idempotency = interface_core::IdempotencyStore::open_durable(
            config
                .storage
                .journal_path
                .with_extension("lifecycle-idempotency.json"),
            |value| async move {
                serde_json::from_value::<interface_core::SessionCheckpointOutcome>(value)
                    .map(Some)
                    .map_err(std::io::Error::other)
            },
        )
        .await
        .map_err(|error| {
            RuntimeError::Internal(format!("lifecycle idempotency ledger: {error}"))
        })?;
        let workers = Arc::new(WorkerPool::new(config.browser.max_active, factory));
        let checkpoints = checkpoint_store::CheckpointStore::open(&config.storage.checkpoints_dir)
            .await
            .map_err(|error| RuntimeError::Internal(error.to_string()))?;
        let recovery = RecoveryCoordinator::with_workers(checkpoints.clone(), workers.clone())
            .with_operational_metrics(operational_metrics.clone());
        let network = network_engine::NetworkPolicy {
            allow_loopback: config.http.allow_loopback,
            allow_private_network: config.http.allow_private_network,
            max_redirects: config.http.max_redirects,
            max_header_bytes: config.http.max_header_bytes,
            max_download_bytes: config.http.max_download_bytes,
            request_timeout_ms: config.http.request_timeout_ms,
            max_concurrent_requests: config.http.max_concurrent_requests,
        };
        let mut adaptive = page_runtime::AdaptivePageEngine::new(
            network_engine::EligibilityPolicy::new(network.clone()),
            network_engine::DirectHttpExecutor::new(network.clone()),
            artifact_store::ArtifactStore::new(
                &config.browser.artifacts_dir,
                config
                    .browser
                    .max_artifact_bytes
                    .max(network.max_download_bytes),
                config.browser.max_screenshot_dimension,
            ),
            network,
        )
        .with_downloads_root(&config.browser.downloads_dir)
        .with_operational_metrics(operational_metrics.clone());
        let nodes = Arc::new(NodeRegistry::from_config(config));
        let provider = nodes.http_structured_extractor();
        // A session that names no node escalates to this host's own vision node.
        let vision_assist = vision_assist.or_else(|| nodes.local_vision_assist());
        let vision_assist_present = vision_assist.is_some();
        let provider_present = vision_assist_present || provider.is_some() || !nodes.is_empty();
        if let Some(assist) = vision_assist {
            adaptive = adaptive.with_vision_assist(assist);
        }
        if let Some(extractor) = provider {
            adaptive = adaptive.with_structured_extractor(extractor);
        }
        if let Some(corpus_dir) = &config.vision.corpus_dir {
            match intent_engine::VisionCorpus::new(corpus_dir) {
                Ok(corpus) => {
                    let corpus = match config.vision.corpus_mode {
                        config::VisionCorpusMode::Masked => corpus,
                        config::VisionCorpusMode::Structural => corpus.structural(profile_id),
                    };
                    adaptive = adaptive.with_vision_corpus(corpus);
                }
                Err(error) => {
                    tracing::warn!(
                        %error,
                        dir = %corpus_dir.display(),
                        "vision corpus directory unavailable; collection disabled"
                    );
                }
            }
        }
        if let Some(model) = &config.vision.detector_model {
            match page_runtime::perception::ControlDetector::load(model) {
                Ok(detector) => adaptive = adaptive.with_control_detector(Arc::new(detector)),
                Err(error) => {
                    tracing::warn!(
                        %error,
                        model = %model.display(),
                        "control detector unavailable; vision windows offer no on-screen controls"
                    );
                }
            }
        }
        let mut pages =
            PageRuntime::new_adaptive(journal, workers.clone(), Some(checkpoints), adaptive);
        pages = pages.with_context_graph_attached();
        if config.http.allow_file_urls {
            pages = pages.with_file_urls_allowed();
        }
        if config.vision.prefill {
            pages = pages.with_vision_prefill_enabled();
        }
        if let Some(observer) = observer {
            pages = pages.with_execution_phase_observer(observer);
        }
        let sessions = SessionManager::new(workers.clone()).with_ledger(ledger_path);
        Ok(Self::with_recovery(sessions, pages, recovery)
            .with_idempotency_stores(command_idempotency, lifecycle_idempotency)
            .with_workers(workers)
            .with_nodes(nodes)
            .with_vision_state(vision_assist_present, provider_present)
            .with_vision_assist_profiles(config.vision.assist_profiles.clone())
            .with_training_data_collection(config.vision.collect_training_data)
            .with_vision_propose_budget(config.vision.propose_budget_ms)
            .with_operational_metrics(operational_metrics))
    }

    pub async fn runtime_info(&self) -> RuntimeInfo {
        let active_sessions = self.sessions.list().await.len();
        let mut capabilities = vec![
            "sdk".to_string(),
            "browser-primitives".to_string(),
            "session-capabilities".to_string(),
            "durable-journal".to_string(),
        ];
        if self.recovery.is_some() {
            capabilities.push("checkpoint-recovery".to_string());
        }
        if self.vision_assist_configured {
            capabilities.push("vision-assist".to_string());
        }
        if self.vision_provider_configured {
            capabilities.push("vision-provider".to_string());
        }
        if let Some(workers) = &self.workers {
            if workers.enforces_headless_chromium() {
                capabilities.push("headless-chromium".to_string());
            }
            if workers.enforces_background_firefox_attachment() {
                capabilities.push("firefox-background-attachment".to_string());
            }
            let features: std::collections::BTreeSet<_> = workers
                .engine_feature_support()
                .iter()
                .flat_map(|support| support.capabilities())
                .collect();
            capabilities.extend(features);
        }
        RuntimeInfo {
            engine_scope: None,
            lost_sessions: self.sessions.lost_sessions(None),
            storage_integrity: [
                ("commandIdempotency", self.idempotency.integrity_issue()),
                (
                    "lifecycleIdempotency",
                    self.lifecycle_idempotency.integrity_issue(),
                ),
            ]
            .into_iter()
            .filter_map(|(store, reason)| {
                reason.map(|reason| types::StorageIntegrityIssue {
                    store: store.into(),
                    reason: reason.into(),
                })
            })
            .collect(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            capabilities,
            active_sessions,
            queued_jobs: self.in_flight.load(std::sync::atomic::Ordering::Acquire),
            uptime_ms: self.started_at.elapsed().as_millis() as u64,
            vision_propose_budget_ms: self.vision_propose_budget_ms,
            operational_metrics: Some(self.operational_metrics.snapshot()),
            provider_health: (self.vision_assist_configured || self.vision_provider_configured)
                .then(|| self.operational_metrics.provider_health()),
        }
    }

    pub async fn create_session(
        &self,
        mut req: CreateSessionRequest,
    ) -> Result<SessionState, RuntimeError> {
        // A listed profile runs with vision assist, so its escalations reach the vision corpus.
        if self.vision_provider_configured && self.vision_assist_profiles.contains(&req.profile) {
            req.execution_policy.vision_assist = true;
        }
        if req.execution_policy.vision_assist && !self.vision_provider_configured {
            return Err(RuntimeError::InvalidRequest(
                "executionPolicy.visionAssist requires a configured vision provider; run `bobby vision connect` and start with managed vision enabled"
                    .into(),
            ));
        }
        self.sessions.create(req).await
    }

    pub async fn list_sessions(&self) -> Vec<SessionState> {
        self.sessions.list().await
    }

    pub async fn reap_idle_sessions(&self, max_idle: std::time::Duration) -> Vec<types::SessionId> {
        let reaped = self
            .sessions
            .reap_idle_at(max_idle, types::WireTimestamp::now())
            .await;
        let mut ids = Vec::with_capacity(reaped.len());
        let mut all_pages = Vec::new();
        for (session_id, pages) in reaped {
            ids.push(session_id);
            all_pages.extend(pages);
        }
        if !all_pages.is_empty() {
            self.pages.context().forget_all(&all_pages);
        }
        if !ids.is_empty() {
            if let Some(promotion) = self.pages.context_promotion() {
                promotion.flush().await;
            }
        }
        ids
    }

    pub async fn open_page(&self, req: OpenPageRequest) -> Result<PageState, RuntimeError> {
        let policy = self.sessions.get(&req.session_id).await?.execution_policy;
        let gate = SessionGate {
            fingerprint: policy.fingerprint,
            humanize: policy.humanize,
            extension_windows: policy.extension_windows,
            page_errors: policy.page_errors,
            ..SessionGate::default()
        };
        let page = self
            .pages
            .open_browser_with_gate(req.session_id, &gate)
            .await?;
        self.sync_live_page(&page.session_id, &page.id).await?;
        Ok(page)
    }

    async fn sync_live_page(
        &self,
        session_id: &types::SessionId,
        page_id: &types::PageId,
    ) -> Result<(), RuntimeError> {
        if !self
            .pages
            .get(page_id)
            .await
            .is_ok_and(|page| &page.session_id == session_id)
        {
            return Ok(());
        }
        self.sessions.add_page(session_id, page_id.clone()).await?;
        if !self
            .pages
            .get(page_id)
            .await
            .is_ok_and(|page| &page.session_id == session_id)
        {
            self.sessions.remove_page(session_id, page_id).await?;
        }
        Ok(())
    }

    pub async fn form_snapshot(
        &self,
        session_id: &types::SessionId,
        page_id: &types::PageId,
        max_controls: Option<u32>,
    ) -> Result<types::FormSnapshot, RuntimeError> {
        self.sessions.get(session_id).await?;
        self.pages
            .form_snapshot(session_id, page_id, max_controls)
            .await
    }

    pub async fn submit(&self, envelope: CommandEnvelope) -> CommandOutcome {
        self.submit_with_vision_capability(envelope, false).await
    }

    /// Submit with the authenticated principal's vision capability flag.
    /// Deny-by-default: this flag and the session's `executionPolicy.visionAssist`
    /// grant must both be true before the provider runs.
    pub async fn submit_with_vision_capability(
        &self,
        envelope: CommandEnvelope,
        vision_capability_ok: bool,
    ) -> CommandOutcome {
        self.submit_with_vision_grant(envelope, vision_capability_ok, false)
            .await
    }

    /// Mints the pre-action checkpoint a Boundary command requires, then runs it.
    ///
    /// The gateway cannot do this: a `WorkflowCheckpoint` needs `restart_url`
    /// and `current_url`, and nothing on `RuntimeInterface` exposes live page
    /// state. So pinning ids, saving a checkpoint naming them and submitting
    /// collapse here, where the page registry and the context graph are both
    /// reachable.
    ///
    /// This is sugar over `Executor::validate`, never a bypass. The gate still
    /// runs and still matches on all five fields; a checkpoint that fails to
    /// save refuses the submit rather than proceeding unprotected.
    pub async fn submit_with_auto_checkpoint(
        &self,
        envelope: CommandEnvelope,
        vision_capability_ok: bool,
        one_shot_session_ok: bool,
    ) -> Result<(CommandOutcome, types::CheckpointId), RuntimeError> {
        let recovery = self
            .recovery
            .as_ref()
            .ok_or_else(|| RuntimeError::Internal("recovery is unavailable".into()))?;
        let page_id = envelope
            .page_id
            .clone()
            .ok_or_else(|| RuntimeError::NotFound("page".into()))?;
        let page = self.pages.get(&page_id).await?;
        let url = page.url.clone().unwrap_or_default();

        // Ids only -- the journal stays the authority for the evidence itself.
        let mut evidence = Vec::new();
        for command_id in self.pages.context().commands_for(&page_id) {
            if let Ok(items) = self.pages.evidence_for_command(command_id).await {
                evidence.extend(items);
            }
        }

        let checkpoint = types::WorkflowCheckpoint {
            schema_version: types::WorkflowCheckpoint::SCHEMA_VERSION,
            checkpoint_id: types::CheckpointId::new(),
            workflow_id: envelope.workflow_id.clone(),
            attempt_id: envelope.attempt_id.clone(),
            session_id: envelope.session_id.clone(),
            page_id,
            restart_url: url.clone(),
            current_url: url,
            cursor: None,
            boundary_command_id: Some(envelope.command_id.clone()),
            recovery_class: types::CommandClass::Boundary,
            // Nothing is asserted that the collected evidence does not already
            // support, so the invariant evaluation inside `save_verified`
            // cannot fail on a checkpoint this function authored.
            invariants: Vec::new(),
            replayable_inputs: Vec::new(),
            evidence: Vec::new(),
            recovery_history: Vec::new(),
            recovery_receipts: Vec::new(),
            created_at: types::WireTimestamp::now(),
        };
        let saved = recovery
            .save_verified(checkpoint, evidence)
            .await
            .map_err(|error| RuntimeError::Internal(format!("checkpoint save failed: {error}")))?;
        let outcome = self
            .submit_with_vision_grant(envelope, vision_capability_ok, one_shot_session_ok)
            .await;
        Ok((outcome, saved.checkpoint_id))
    }

    /// Full serialized command outcomes returned by this service, including
    /// setup calls that bypass a particular test driver. This is a direct
    /// Rust response boundary, not an HTTP or MCP projection measurement.
    pub fn serialized_response_bytes(&self) -> u64 {
        self.serialized_response_bytes
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    async fn submit_with_vision_grant(
        &self,
        envelope: CommandEnvelope,
        vision_capability_ok: bool,
        one_shot_session_ok: bool,
    ) -> CommandOutcome {
        use tracing::Instrument;
        let mut trace = command_trace::CommandTrace::new(&envelope);
        let workflow_id = envelope.workflow_id.clone();
        let mut outcome = self
            .submit_with_vision_grant_inner(envelope, vision_capability_ok, one_shot_session_ok)
            .instrument(trace.span.clone())
            .await;
        name_screenshot_workflow(&mut outcome, &workflow_id);
        trace.finish(&outcome);
        let bytes = serde_json::to_vec(&outcome)
            .expect("command outcomes must serialize at the runtime boundary")
            .len() as u64;
        self.serialized_response_bytes
            .fetch_add(bytes, std::sync::atomic::Ordering::Relaxed);
        outcome
    }

    /// The vision node a session's policy names, resolved. Fails closed on
    /// every negative path: no name, an unknown name, or a name of the wrong
    /// kind all leave no provider. No branch substitutes a different node for
    /// the one the session asked for.
    pub(crate) fn vision_node_selection(&self, policy: &types::ExecutionPolicy) -> NodeSelection {
        match policy.vision_node.as_deref() {
            None => NodeSelection::NotRequested,
            Some(name) => match self.nodes.vision(name) {
                Ok(provider) => NodeSelection::Resolved(provider),
                Err(error) => {
                    tracing::warn!(node = %name, %error, "node.vision.unresolved");
                    NodeSelection::Unresolved
                }
            },
        }
    }

    async fn submit_with_vision_grant_inner(
        &self,
        envelope: CommandEnvelope,
        vision_capability_ok: bool,
        one_shot_session_ok: bool,
    ) -> CommandOutcome {
        let mut envelope = envelope;
        if let Err(error) = self
            .snapshot_refs
            .resolve_command(envelope.page_id.as_ref(), &mut envelope.command)
        {
            return CommandOutcome::Failed {
                command_id: envelope.command_id,
                error,
                evidence: Vec::new(),
            };
        }
        // Authoritative deny-by-default gate for `EvaluateJavaScript`.
        // The session must have opted in (`ExecutionPolicy.javascript_evaluation ==
        // true`) or the command is refused here, before reaching `self.pages.execute`
        // or a worker. Independent of, and after, the token capability gate in
        // `AuthenticatedRuntime::submit`; both must pass. Fails closed: an unknown or
        // absent session counts as `javascript_evaluation == false`. `self.pages.execute`
        // validates against its own page registry, not `SessionManager`, so it does not
        // perform this check.
        if matches!(
            &envelope.command,
            RuntimeCommand::Primitive(PrimitiveCommand::EvaluateJavaScript(_))
        ) {
            let allowed = self
                .sessions
                .get(&envelope.session_id)
                .await
                .map(|session| session.execution_policy.javascript_evaluation)
                .unwrap_or(false);
            if !allowed {
                tracing::warn!(session_id = %envelope.session_id.0, "policy.javascript_denied");
                return CommandOutcome::PolicyDenied {
                    command_id: envelope.command_id.clone(),
                    error: CommandError {
                        code: ErrorCode::PolicyDenied,
                        message: "javascript evaluation is not permitted for this session".into(),
                        layer: ErrorLayer::Workflow,
                        retryable: false,
                    },
                };
            }
        }

        // Deny-by-default gate for the browser's password manager, with the same
        // fail-closed session lookup as JavaScript evaluation.
        if envelope.command.uses_password_manager() {
            let allowed = self
                .sessions
                .get(&envelope.session_id)
                .await
                .map(|session| session.execution_policy.password_manager)
                .unwrap_or(false);
            if !allowed {
                tracing::warn!(session_id = %envelope.session_id.0, "policy.password_manager_denied");
                return CommandOutcome::PolicyDenied {
                    command_id: envelope.command_id.clone(),
                    error: CommandError {
                        code: ErrorCode::PolicyDenied,
                        message: "password manager fill is not permitted for this session; start it with executionPolicy.passwordManager".into(),
                        layer: ErrorLayer::Workflow,
                        retryable: false,
                    },
                };
            }
        }

        // One session lookup for the whole policy. An absent session means every
        // flag is false: no vision escalation, fingerprint spoofing, or
        // humanized input.
        let session = self.sessions.get(&envelope.session_id).await;
        if session.is_ok() {
            self.sessions.touch(&envelope.session_id).await;
        }
        let policy = session
            .as_ref()
            .map(|session| session.execution_policy.clone())
            .unwrap_or_default();
        let zigzagzig = session
            .as_ref()
            .map(|session| session.zigzagzig)
            .unwrap_or(false);
        let vision = match &envelope.command {
            RuntimeCommand::Intent(_) => VisionGate {
                session_ok: policy.vision_assist || one_shot_session_ok,
                capability_ok: vision_capability_ok,
            },
            // A godmode session's ladder issues intents internally (the
            // solve rung), so its primitives carry the session's vision
            // grants. Both grants are still required — policy AND caller
            // capability — the same deny-by-default contract as intents.
            RuntimeCommand::Primitive(_) if zigzagzig => VisionGate {
                session_ok: policy.vision_assist,
                capability_ok: vision_capability_ok,
            },
            RuntimeCommand::Primitive(_) => VisionGate::default(),
        };
        let vision_node = self.vision_node_selection(&policy);
        let gate = SessionGate {
            vision,
            fingerprint: policy.fingerprint,
            humanize: policy.humanize,
            collect_training_data: self.collect_training_data,
            extension_windows: policy.extension_windows,
            page_errors: policy.page_errors,
            vision_node,
        };
        enum PageLifecycleSync {
            OpenPage,
            ClickAndWaitForPopup,
            ListPages,
            ClosePage(types::PageId),
        }
        let session_id = envelope.session_id.clone();
        let page_sync = match &envelope.command {
            RuntimeCommand::Primitive(PrimitiveCommand::OpenPage(_)) => {
                Some(PageLifecycleSync::OpenPage)
            }
            RuntimeCommand::Primitive(PrimitiveCommand::ClickAndWaitForPopup(_)) => {
                Some(PageLifecycleSync::ClickAndWaitForPopup)
            }
            RuntimeCommand::Primitive(PrimitiveCommand::ListPages(_)) => {
                Some(PageLifecycleSync::ListPages)
            }
            RuntimeCommand::Primitive(PrimitiveCommand::ClosePage(command)) => {
                Some(PageLifecycleSync::ClosePage(command.page_id.clone()))
            }
            _ => None,
        };
        let _in_flight = InFlightGuard::acquire(Arc::clone(&self.in_flight));
        let _page_action = match envelope.page_id.as_ref() {
            Some(page_id) if PageActionLocks::required(&envelope.command) => {
                let Some(guard) = self.page_actions.acquire(page_id, envelope.deadline).await
                else {
                    return CommandOutcome::Failed {
                        command_id: envelope.command_id,
                        error: CommandError {
                            code: ErrorCode::DeadlineExceeded,
                            message: "command deadline has elapsed".into(),
                            layer: ErrorLayer::Workflow,
                            retryable: false,
                        },
                        evidence: Vec::new(),
                    };
                };
                Some(guard)
            }
            _ => None,
        };
        let ladder_ready = zigzagzig
            && envelope.page_id.is_some()
            && self.recovery.is_some()
            && self.workers.is_some();
        let mut outcome = if ladder_ready {
            // Godmode path: the command runs under the ZigZagZig recovery
            // ladder with the session's proven gate. A ladder-construction
            // failure is a plain command failure, never a silent bypass.
            // Boxed: the ladder future is huge (the whole climb lives in
            // one type), and inlining it would grow every submit's frame.
            match Box::pin(self.execute_with_zigzagzig(&envelope, gate)).await {
                Ok(execution) => execution.command_outcome,
                Err(error) => CommandOutcome::Failed {
                    command_id: envelope.command_id.clone(),
                    error,
                    evidence: Vec::new(),
                },
            }
        } else {
            self.pages.execute_with_session_gate(envelope, gate).await
        };
        if let CommandOutcome::Completed { ref evidence, .. } = outcome {
            match page_sync {
                Some(PageLifecycleSync::OpenPage) => {
                    for item in evidence {
                        if let Evidence::Page { page_id, .. } = item {
                            let _ = self.sync_live_page(&session_id, page_id).await;
                        }
                    }
                }
                Some(PageLifecycleSync::ClickAndWaitForPopup) => {
                    for item in evidence {
                        if let Evidence::Popup { page_id, .. } = item {
                            let _ = self.sync_live_page(&session_id, page_id).await;
                        }
                    }
                }
                Some(PageLifecycleSync::ListPages) => {
                    let candidates = evidence
                        .iter()
                        .filter_map(|item| match item {
                            Evidence::Pages { pages } => {
                                Some(pages.iter().map(|page| page.page_id.clone()))
                            }
                            _ => None,
                        })
                        .flatten()
                        .collect::<Vec<_>>();
                    let (live, closed) = self.pages.page_membership(&session_id, &candidates).await;
                    let _ = self.sessions.sync_pages(&session_id, &live, &closed).await;
                    // A close racing the first snapshot must win over this update.
                    let (_, closed) = self.pages.page_membership(&session_id, &[]).await;
                    let _ = self.sessions.sync_pages(&session_id, &[], &closed).await;
                }
                Some(PageLifecycleSync::ClosePage(page_id)) => {
                    let _ = self.sessions.remove_page(&session_id, &page_id).await;
                }
                None => {}
            }
        }
        if let CommandOutcome::Completed { evidence, .. }
        | CommandOutcome::NeedsReconciliation { evidence, .. }
        | CommandOutcome::Restarted { evidence, .. } = &mut outcome
        {
            snapshot_refs::remember_snapshot(&self.snapshot_refs, evidence);
        }
        outcome
    }

    /// Runs one command under the ZigZagZig recovery ladder.
    ///
    /// The ladder scopes per command: every stuck command gets a fresh
    /// full climb bounded by the envelope's own deadline, while durable
    /// receipts and checkpoints keep cross-attempt settlement exact. The
    /// workflow's durable checkpoint, when one exists, is minted into a
    /// fresh proof so the checkpoint-bearing rungs are eligible.
    async fn execute_with_zigzagzig(
        &self,
        envelope: &CommandEnvelope,
        gate: SessionGate,
    ) -> Result<page_runtime::SkillRecoveryExecution, CommandError> {
        let recovery = self
            .recovery
            .clone()
            .ok_or_else(|| zigzagzig_unavailable("the runtime has no recovery coordinator"))?;
        let workers = self
            .workers
            .clone()
            .ok_or_else(|| zigzagzig_unavailable("the runtime has no worker pool"))?;
        let page_id = envelope
            .page_id
            .clone()
            .ok_or_else(|| zigzagzig_unavailable("the command has no page identity"))?;
        let page =
            self.pages.get(&page_id).await.map_err(|error| {
                zigzagzig_unavailable(&format!("page state unreadable: {error}"))
            })?;

        // Mint a fresh proof from the workflow's durable checkpoint. Proofs
        // are decision-time artifacts by contract (max-age minutes), so the
        // ladder never trusts a caller-supplied one.
        let (last_checkpoint_id, verified_checkpoint) =
            match recovery.load_checkpoint(&envelope.workflow_id).await {
                Ok(checkpoint) => {
                    let digest = hex::encode(sha2::Sha256::digest(
                        serde_json::to_vec(&checkpoint).unwrap_or_default(),
                    ));
                    let proof = types::SkillEvidenceRef::new("workflow-checkpoint", digest)
                        .ok()
                        .and_then(|attestation| {
                            types::SkillCheckpointProof::new(
                                checkpoint.checkpoint_id.clone(),
                                envelope.session_id.clone(),
                                types::WireTimestamp::now(),
                                attestation,
                            )
                            .ok()
                        });
                    match proof {
                        Some(proof) => (Some(checkpoint.checkpoint_id.clone()), Some(proof)),
                        None => (None, None),
                    }
                }
                Err(_) => (None, None),
            };

        let state = types::SkillSessionState::new(
            envelope.session_id.clone(),
            std::collections::BTreeMap::from([(
                skill_runtime::SkillZigZagZig::NAME.to_string(),
                skill_runtime::SkillZigZagZig::VERSION.to_string(),
            )]),
            // No engine profile is plumbed into skill state yet, so the
            // engine-swap rung stays ineligible; every other rung works.
            None,
            last_checkpoint_id,
            verified_checkpoint,
            None,
            None,
            Vec::new(),
            Vec::new(),
            envelope.deadline,
        )
        .map_err(|error| zigzagzig_unavailable(&format!("invalid ladder state: {error}")))?;
        let strategy = skill_runtime::SkillZigZagZig::new(
            state,
            ZIGZAGZIG_TACTIC_BUDGET_MS,
            std::iter::empty(),
        )
        .map_err(|error| zigzagzig_unavailable(&format!("ladder strategy rejected: {error:?}")))?;
        let coordinator = page_runtime::SkillRecoveryCoordinator::new(
            self.pages.clone(),
            strategy,
            recovery,
            workers,
        )?
        .with_session_gate(gate);
        coordinator.execute_with_adaptation(envelope, page).await
    }

    /// Save a checkpoint whose evidence the caller has already verified.
    pub(crate) async fn checkpoint_with_evidence(
        &self,
        checkpoint: WorkflowCheckpoint,
        evidence: Vec<Evidence>,
    ) -> Result<WorkflowCheckpoint, RecoveryError> {
        self.recovery
            .as_ref()
            .ok_or(RecoveryError::WorkersUnavailable)?
            .save_verified(checkpoint, evidence)
            .await
    }

    /// Evidence for each named command, resolved from the journal the
    /// runtime itself wrote rather than authored by the caller.
    async fn resolve_evidence(
        &self,
        evidence_refs: Vec<CommandId>,
    ) -> Result<Vec<Evidence>, RecoveryError> {
        let mut evidence = Vec::new();
        for command_id in evidence_refs {
            evidence.extend(self.pages.evidence_for_command(command_id).await?);
        }
        Ok(evidence)
    }

    /// Save a checkpoint, resolving its evidence from the journal by command
    /// id rather than accepting `Evidence` from the caller: an id with no
    /// journal record, or one that never reached a terminal outcome, fails the
    /// checkpoint.
    ///
    /// **This method performs NO ownership check.** The journal is fleet-wide,
    /// so another principal's command id resolves here exactly like one of the
    /// caller's own. Ownership is checked one layer up, in
    /// `AuthenticatedRuntime::resolve_command_evidence` (`crate::interface`),
    /// which runs `require_owned_session` before any evidence is read.
    ///
    /// Authenticated surfaces must reach checkpointing through
    /// `AuthenticatedRuntime::checkpoint`, never by calling this method with
    /// caller-supplied command ids.
    pub async fn checkpoint(
        &self,
        checkpoint: WorkflowCheckpoint,
        evidence_refs: Vec<CommandId>,
    ) -> Result<WorkflowCheckpoint, RecoveryError> {
        let evidence = self.resolve_evidence(evidence_refs).await?;
        self.checkpoint_with_evidence(checkpoint, evidence).await
    }

    pub async fn recover(
        &self,
        workflow_id: &WorkflowId,
    ) -> Result<RecoveryDecision, RecoveryError> {
        self.recovery
            .as_ref()
            .ok_or(RecoveryError::WorkersUnavailable)?
            .recover(workflow_id)
            .await
    }

    pub async fn recovery_status(
        &self,
        workflow_id: &WorkflowId,
    ) -> Result<types::RecoveryStatus, RecoveryError> {
        let checkpoint = self
            .recovery
            .as_ref()
            .ok_or(RecoveryError::WorkersUnavailable)?
            .load_checkpoint(workflow_id)
            .await?;
        Ok(types::RecoveryStatus {
            workflow_id: workflow_id.clone(),
            receipts: checkpoint.recovery_receipts.clone(),
            checkpoint,
        })
    }

    pub async fn recovery_session(
        &self,
        workflow_id: &WorkflowId,
    ) -> Result<types::SessionId, RecoveryError> {
        self.recovery
            .as_ref()
            .ok_or(RecoveryError::WorkersUnavailable)?
            .checkpoint_session(workflow_id)
            .await
    }

    pub async fn workflows_for_session(
        &self,
        session_id: &types::SessionId,
        limit: usize,
    ) -> Result<Vec<WorkflowId>, RecoveryError> {
        self.recovery
            .as_ref()
            .ok_or(RecoveryError::WorkersUnavailable)?
            .workflows_for_session(session_id, limit)
            .await
    }

    pub async fn recover_for_session(
        &self,
        workflow_id: &WorkflowId,
        session_id: &types::SessionId,
    ) -> Result<RecoveryDecision, RecoveryError> {
        self.recovery
            .as_ref()
            .ok_or(RecoveryError::WorkersUnavailable)?
            .recover_for_session(workflow_id, session_id)
            .await
    }

    pub async fn navigate(&self, req: NavigationRequest) -> Result<NavigationResult, RuntimeError> {
        let page = self.pages.get(&req.page_id).await?;
        let wait_until = match req.wait_until.as_deref() {
            Some("commit") => WaitUntil::Commit,
            Some("domcontentloaded") => WaitUntil::DomContentLoaded,
            Some("networkidle") => WaitUntil::NetworkIdle,
            _ => WaitUntil::Interactive,
        };
        let timeout_ms = req.timeout_ms.unwrap_or(30_000);
        let timeout = i64::try_from(timeout_ms).map_err(|_| {
            RuntimeError::InvalidRequest("navigation timeout exceeds supported range".into())
        })?;
        let deadline = types::WireTimestamp::now()
            .checked_add(Duration::from_millis(timeout))
            .ok_or_else(|| {
                RuntimeError::InvalidRequest("navigation timeout exceeds supported range".into())
            })?;
        let envelope = CommandEnvelope {
            schema_version: CommandEnvelope::SCHEMA_VERSION,
            command_id: CommandId::new(),
            workflow_id: WorkflowId::new(),
            attempt_id: AttemptId::new(),
            session_id: page.session_id,
            page_id: Some(page.id.clone()),
            deadline,
            command: RuntimeCommand::Primitive(PrimitiveCommand::Navigate(NavigateCommand {
                url: req.url,
                wait_until,
                timeout_ms,
            })),
        };
        match self.submit(envelope).await {
            CommandOutcome::Completed { evidence, .. } => {
                let url = evidence
                    .iter()
                    .find_map(|item| match item {
                        types::Evidence::Navigation { url, .. } => Some(url.clone()),
                        _ => None,
                    })
                    .ok_or_else(|| RuntimeError::Internal("navigation evidence missing".into()))?;
                Ok(NavigationResult {
                    page_id: page.id,
                    url,
                    ready_state: "interactive".into(),
                })
            }
            outcome => Err(map_navigation_failure(outcome)),
        }
    }
}

fn map_navigation_failure(outcome: CommandOutcome) -> RuntimeError {
    match outcome {
        CommandOutcome::Completed { .. } => {
            RuntimeError::Internal("navigation evidence missing".into())
        }
        CommandOutcome::Failed { error, .. }
        | CommandOutcome::RetryableFailure { error, .. }
        | CommandOutcome::NeedsReconciliation { error, .. }
        | CommandOutcome::PolicyDenied { error, .. }
        | CommandOutcome::ResourceExhausted { error, .. } => {
            RuntimeError::Internal(format!("navigation command failed: {}", error.message))
        }
        CommandOutcome::Restarted { reason, .. } => {
            RuntimeError::Internal(format!("navigation command failed: {reason}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::map_navigation_failure;
    use types::{CommandError, CommandId, CommandOutcome, ErrorCode, ErrorLayer, RuntimeError};

    #[test]
    fn navigation_failure_uses_the_command_error_message_not_debug() {
        let outcome = CommandOutcome::Failed {
            command_id: CommandId::new(),
            error: CommandError {
                code: ErrorCode::WaitConditionTimedOut,
                message: "wait condition was not satisfied within 100ms".into(),
                layer: ErrorLayer::Page,
                retryable: true,
            },
            evidence: Vec::new(),
        };
        match map_navigation_failure(outcome) {
            RuntimeError::Internal(message) => {
                assert!(message.contains("wait condition was not satisfied within 100ms"));
                assert!(!message.contains("Failed {"));
            }
            other => panic!("expected Internal, got {other:?}"),
        }
    }
}
