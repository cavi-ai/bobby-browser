mod auth;
mod authority_persist;
mod cdp;
mod gateway;
mod jobs;
mod mcp_http;
mod routes;

use std::{
    collections::HashMap,
    io,
    net::SocketAddr,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    task::{Context, Poll},
};

use axum::{extract::DefaultBodyLimit, middleware, routing::get, serve::Listener, Router};
use config::{AppConfig, InterfaceConfig};
use interface_core::{
    ArtifactContent, ArtifactReader, ArtifactReference, Authority, CapabilityHandle, EventStore,
    IdempotencyStore, InterfaceResult, RuntimeInterface, SessionOwnershipRegistry,
};
use sdk_core::{AuthenticatedRuntime, RuntimeService};
use task_scheduler::JobScheduler;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf},
    net::{TcpListener, TcpStream},
    sync::{OwnedSemaphorePermit, RwLock, Semaphore},
};
use types::{CommandEnvelope, CommandOutcome, Evidence, PrincipalId, SessionId};

pub use auth::{EnrolledAuthority, StartupCredential, StartupCredentialError};
pub use cdp::CdpListen;
use jobs::JobSubmitOutcome;
pub use jobs::BUILTIN_JOB_HANDLERS;

type RuntimeBinder = dyn Fn(CapabilityHandle) -> Arc<dyn RuntimeInterface> + Send + Sync + 'static;
type AuthenticatedBinder =
    dyn Fn(CapabilityHandle) -> Arc<AuthenticatedRuntime> + Send + Sync + 'static;

/// Caches one [`AuthenticatedRuntime`] per principal.
///
/// `AuthenticatedRuntime` owns an `IdempotencyStore`, so idempotency-key replay and
/// conflict detection only work while that store persists across the requests sharing a
/// key; a fresh runtime per call drops the idempotency memory.
///
/// An entry is reused only while it still matches what a fresh authentication would
/// produce: same capability set, and valid (unexpired, unrevoked) at time of use.
/// Reusing a stale handle would fail closed in `AuthorizationGuard::validate` once it
/// expires, and would intersect away newly granted capabilities in
/// `AuthorizationGuard::authorize`.
///
/// Bounded by `max_principals` in the steady state. Entries are not evicted on revoke,
/// so heavy principal-id churn grows this map without bound.
type RuntimeBindingEntry = (
    CapabilityHandle,
    Arc<AuthenticatedRuntime>,
    std::time::Instant,
);

struct RuntimeBindingCache {
    entries: Mutex<HashMap<PrincipalId, RuntimeBindingEntry>>,
    capacity: usize,
}

impl RuntimeBindingCache {
    fn new(capacity: usize) -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            capacity: capacity.max(1),
        }
    }

    /// Returns the cached runtime for `handle`'s principal, or builds and caches one via
    /// `build` if there is no entry yet, or the entry no longer reflects a live handle
    /// with the same capabilities as `handle`.
    fn bind(
        &self,
        handle: CapabilityHandle,
        build: impl FnOnce(CapabilityHandle) -> AuthenticatedRuntime,
    ) -> Arc<AuthenticatedRuntime> {
        let principal = handle.principal_id().clone();
        let mut entries =
            observability::locks::lock_recovering(&self.entries, "broker.runtime_binding_cache");
        if let Some((cached_handle, runtime, last_used)) = entries.get_mut(&principal) {
            if cached_handle.capabilities() == handle.capabilities()
                && cached_handle.is_valid_at(types::WireTimestamp::now())
            {
                *last_used = std::time::Instant::now();
                return runtime.clone();
            }
        }
        // Bound churn: dead entries (expired or revoked handles) are swept
        // first; a still-full map evicts the least-recently-used entry. The
        // steady-state bound is max_principals; this keeps it under churn.
        let now = std::time::Instant::now();
        entries.retain(|_, (cached_handle, _, _)| {
            cached_handle.is_valid_at(types::WireTimestamp::now())
        });
        if entries.len() >= self.capacity {
            if let Some(oldest) = entries
                .iter()
                .min_by_key(|(_, (_, _, last_used))| *last_used)
                .map(|(principal, _)| principal.clone())
            {
                entries.remove(&oldest);
            }
        }
        let runtime = Arc::new(build(handle.clone()));
        entries.insert(principal, (handle, runtime.clone(), now));
        runtime
    }
}

#[derive(Clone)]
pub struct ArtifactCatalog {
    reader: Option<ArtifactReader>,
    entries: Arc<RwLock<HashMap<String, (SessionId, ArtifactReference)>>>,
    max_entries: usize,
}

impl Default for ArtifactCatalog {
    fn default() -> Self {
        Self {
            reader: None,
            entries: Arc::new(RwLock::new(HashMap::new())),
            max_entries: 1,
        }
    }
}

impl ArtifactCatalog {
    pub fn new(reader: ArtifactReader, max_entries: usize) -> Self {
        assert!(max_entries > 0, "artifact catalog bound must be positive");
        Self {
            reader: Some(reader),
            entries: Arc::new(RwLock::new(HashMap::new())),
            max_entries,
        }
    }

    /// Registers only a reference already issued by the trusted artifact boundary.
    pub async fn register_trusted(
        &self,
        session_id: SessionId,
        reference: ArtifactReference,
    ) -> Result<(), ArtifactCatalogFull> {
        let mut entries = self.entries.write().await;
        let artifact_id = reference.artifact_id().to_owned();
        if !entries.contains_key(&artifact_id) && entries.len() >= self.max_entries {
            return Err(ArtifactCatalogFull);
        }
        entries.insert(artifact_id, (session_id, reference));
        Ok(())
    }

    pub async fn admit_outcome(
        &self,
        handle: &CapabilityHandle,
        context: &types::RequestContext,
        envelope: &CommandEnvelope,
        outcome: &CommandOutcome,
    ) -> Result<(), ArtifactCatalogFull> {
        let Some(reader) = &self.reader else {
            return Ok(());
        };
        let evidence = match outcome {
            CommandOutcome::Completed { evidence, .. }
            | CommandOutcome::NeedsReconciliation { evidence, .. } => evidence,
            _ => return Ok(()),
        };
        for item in evidence {
            let record = match item {
                Evidence::Screenshot {
                    artifact_id,
                    media_type,
                    width,
                    height,
                    bytes,
                    sha256,
                    ..
                } => artifact_store::ArtifactRecord {
                    artifact_id: artifact_id.clone(),
                    page_id: envelope.page_id.clone().ok_or(ArtifactCatalogFull)?,
                    media_type: media_type.clone(),
                    width: *width,
                    height: *height,
                    bytes: *bytes,
                    sha256: sha256.clone(),
                },
                _ => continue,
            };
            let reference = reader
                .register(handle, context, &envelope.session_id, &record)
                .await
                .map_err(|_| ArtifactCatalogFull)?;
            self.register_trusted(envelope.session_id.clone(), reference)
                .await?;
        }
        Ok(())
    }

    async fn read(
        &self,
        handle: &CapabilityHandle,
        ctx: &types::RequestContext,
        artifact_id: &str,
    ) -> InterfaceResult<Option<ArtifactContent>> {
        let Some(reader) = &self.reader else {
            return Ok(None);
        };
        let Some((session_id, reference)) = self.entries.read().await.get(artifact_id).cloned()
        else {
            return Ok(None);
        };
        reader
            .read(handle, ctx, &session_id, &reference)
            .await
            .map(Some)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArtifactCatalogFull;

impl std::fmt::Display for ArtifactCatalogFull {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("artifact catalog capacity exhausted")
    }
}

impl std::error::Error for ArtifactCatalogFull {}

#[derive(Clone)]
pub struct AppState {
    authority: Arc<dyn Authority>,
    bind_runtime: Arc<RuntimeBinder>,
    bind_authenticated: Option<Arc<AuthenticatedBinder>>,
    events: EventStore,
    artifacts: ArtifactCatalog,
    interface: InterfaceConfig,
    in_flight_requests: Arc<Semaphore>,
    // One `Semaphore` per principal, created lazily on a principal's first request.
    // Bounded by `max_principals` in the steady state; entries are not evicted on revoke.
    principal_permits: Arc<RwLock<HashMap<PrincipalId, Arc<Semaphore>>>>,
    // Dedicated SSE stream permits per principal, separate from RPC permits so
    // an open stream does not block `POST /v1/mcp` or REST calls.
    principal_stream_permits: Arc<RwLock<HashMap<PrincipalId, Arc<Semaphore>>>>,
    mcp_servers: mcp_http::McpServers,
    mcp_resources: mcp_gateway::ArtifactResources,
    mcp_startup_toolset: Option<mcp_gateway::toolset::Toolset>,
    mcp_success_screenshots: bool,
    mcp_workflow_dirs: Vec<std::path::PathBuf>,
    mcp_operational_metrics: Option<observability::OperationalMetrics>,
    scheduler: Arc<JobScheduler>,
    gateway_lifecycle: gateway::Lifecycle,
    job_idempotency: Arc<IdempotencyStore<JobSubmitOutcome>>,
}

impl AppState {
    pub fn new<F>(
        authority: Arc<dyn Authority>,
        bind_runtime: F,
        interface: InterfaceConfig,
    ) -> Self
    where
        F: Fn(CapabilityHandle) -> Arc<dyn RuntimeInterface> + Send + Sync + 'static,
    {
        interface
            .validate()
            .expect("interface configuration must be validated before router construction");
        Self {
            authority,
            bind_runtime: Arc::new(bind_runtime),
            bind_authenticated: None,
            events: EventStore::new(interface.max_event_retention),
            artifacts: ArtifactCatalog::default(),
            in_flight_requests: Arc::new(Semaphore::new(interface.max_connections)),
            principal_permits: Arc::new(RwLock::new(HashMap::new())),
            principal_stream_permits: Arc::new(RwLock::new(HashMap::new())),
            mcp_servers: mcp_http::McpServers::default(),
            mcp_resources: mcp_gateway::ArtifactResources::default(),
            mcp_startup_toolset: None,
            mcp_success_screenshots: false,
            mcp_workflow_dirs: Vec::new(),
            mcp_operational_metrics: None,
            scheduler: Arc::new(jobs::memory_scheduler()),
            gateway_lifecycle: gateway::Lifecycle::default(),
            job_idempotency: Arc::new(jobs::job_idempotency_store()),
            interface,
        }
    }

    pub fn with_scheduler(mut self, scheduler: Arc<JobScheduler>) -> Self {
        if let Some(reason) = self.job_idempotency.integrity_issue() {
            scheduler.deny_admission(reason);
        }
        self.scheduler = scheduler;
        self
    }

    pub fn with_job_idempotency(mut self, store: IdempotencyStore<JobSubmitOutcome>) -> Self {
        if let Some(reason) = store.integrity_issue() {
            self.scheduler.deny_admission(reason);
        }
        self.job_idempotency = Arc::new(store);
        self
    }

    pub fn with_boundaries(mut self, events: EventStore, artifacts: ArtifactCatalog) -> Self {
        self.events = events;
        self.artifacts = artifacts;
        self
    }

    /// Gives `/v1/mcp` the same trusted artifact boundary `/v1/artifacts` uses. Without
    /// it the MCP surface falls back to `ArtifactResources::default()`, which carries no
    /// `ArtifactReader` and denies admission to every screenshot and download a tool
    /// call produces.
    pub fn with_mcp_resources(mut self, resources: mcp_gateway::ArtifactResources) -> Self {
        self.mcp_resources = resources;
        self
    }

    pub(crate) fn mcp_server(&self, handle: CapabilityHandle) -> mcp_gateway::Server {
        mcp_gateway::Server::for_interface(
            (self.bind_runtime)(handle.clone()),
            handle,
            self.events.clone(),
            self.mcp_resources.clone(),
        )
        .with_success_screenshots(self.mcp_success_screenshots)
        .with_workflow_dirs(self.mcp_workflow_dirs.clone())
        .with_operational_metrics(self.mcp_operational_metrics.clone())
        .with_jobs(Arc::new(mcp_gateway::InProcessJobPort::new(Arc::clone(
            &self.scheduler,
        ))))
    }
}

pub fn router(state: AppState) -> Router {
    let protected = routes::protected_router()
        .layer(DefaultBodyLimit::max(state.interface.max_request_bytes))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            auth::authenticate,
        ));
    // `/v1/mcp` is mounted outside `protected_router()`'s strict-header middleware and
    // does its own bearer-only auth (`mcp_http::post_mcp`): standard MCP clients can only
    // send a static `Authorization` header, not the fresh
    // `x-deadline`/`x-correlation-id`/`x-interface-version` the other routes require.
    let mcp = Router::new()
        .route("/v1/gateway/{protocol}", get(gateway::connect))
        .route(
            "/v1/mcp",
            axum::routing::post(mcp_http::post_mcp).get(mcp_http::get_mcp),
        )
        .layer(DefaultBodyLimit::max(state.interface.max_request_bytes));
    Router::new()
        .route("/healthz", get(routes::healthz))
        .merge(protected)
        .merge(mcp)
        .with_state(state)
}

struct ConnectionLimitedListener {
    inner: TcpListener,
    permits: Arc<Semaphore>,
    rejection_permits: Arc<Semaphore>,
    rejection_stats: RejectionWorkerStats,
}

impl ConnectionLimitedListener {
    fn new(
        inner: TcpListener,
        max_connections: usize,
        max_rejection_workers: usize,
        rejection_stats: RejectionWorkerStats,
    ) -> io::Result<Self> {
        if max_connections == 0 || max_rejection_workers == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "connection and rejection worker limits must be positive",
            ));
        }
        Ok(Self {
            inner,
            permits: Arc::new(Semaphore::new(max_connections)),
            rejection_permits: Arc::new(Semaphore::new(max_rejection_workers)),
            rejection_stats,
        })
    }
}

#[derive(Clone, Default)]
pub struct RejectionWorkerStats {
    active: Arc<AtomicUsize>,
    peak: Arc<AtomicUsize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RejectionWorkerSnapshot {
    pub active: usize,
    pub peak: usize,
}

impl RejectionWorkerStats {
    pub fn snapshot(&self) -> RejectionWorkerSnapshot {
        RejectionWorkerSnapshot {
            active: self.active.load(Ordering::Acquire),
            peak: self.peak.load(Ordering::Acquire),
        }
    }

    pub fn active(&self) -> usize {
        self.snapshot().active
    }

    pub fn peak(&self) -> usize {
        self.snapshot().peak
    }

    fn enter(&self) -> ActiveRejectionWorker {
        let active = self.active.fetch_add(1, Ordering::AcqRel) + 1;
        self.peak.fetch_max(active, Ordering::AcqRel);
        ActiveRejectionWorker(self.clone())
    }
}

struct ActiveRejectionWorker(RejectionWorkerStats);

impl Drop for ActiveRejectionWorker {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::AcqRel);
    }
}

struct PermittedTcpStream {
    inner: TcpStream,
    _permit: OwnedSemaphorePermit,
}

impl AsyncRead for PermittedTcpStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(context, buffer)
    }
}

impl AsyncWrite for PermittedTcpStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &[u8],
    ) -> Poll<Result<usize, io::Error>> {
        Pin::new(&mut self.inner).poll_write(context, buffer)
    }

    fn poll_flush(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Result<(), io::Error>> {
        Pin::new(&mut self.inner).poll_flush(context)
    }

    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Result<(), io::Error>> {
        Pin::new(&mut self.inner).poll_shutdown(context)
    }
}

impl Listener for ConnectionLimitedListener {
    type Io = PermittedTcpStream;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            let (mut inner, address) = Listener::accept(&mut self.inner).await;
            if let Ok(permit) = self.permits.clone().try_acquire_owned() {
                return (
                    PermittedTcpStream {
                        inner,
                        _permit: permit,
                    },
                    address,
                );
            }
            let Ok(rejection_permit) = self.rejection_permits.clone().try_acquire_owned() else {
                drop(inner);
                continue;
            };
            let active_rejection = self.rejection_stats.enter();
            tokio::spawn(async move {
                let _rejection_permit = rejection_permit;
                let _active_rejection = active_rejection;
                let mut request_prefix = [0_u8; 1024];
                let _ = tokio::time::timeout(
                    std::time::Duration::from_millis(100),
                    inner.read(&mut request_prefix),
                )
                .await;
                let body = serde_json::to_string(&types::InterfaceError {
                    code: types::InterfaceErrorCode::ResourceExhausted,
                    layer: types::ErrorLayer::Interface,
                    message: "connection capacity exhausted".into(),
                    correlation_id: types::CorrelationId::new(),
                    command_id: None,
                    retryable: true,
                    retry_after_ms: Some(1_000),
                    reconciliation_required: false,
                    required_capability: None,
                })
                .expect("typed overload serializes");
                let response=format!("HTTP/1.1 429 Too Many Requests\r\ncontent-type: application/json\r\nretry-after: 1\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",body.len());
                let _ = inner.write_all(response.as_bytes()).await;
                let _ = inner.shutdown().await;
            });
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.inner.local_addr()
    }
}

pub async fn serve_listener(
    listener: TcpListener,
    app: Router,
    max_connections: usize,
) -> io::Result<()> {
    serve_listener_with_rejection_limit(
        listener,
        app,
        max_connections,
        16,
        RejectionWorkerStats::default(),
    )
    .await
}

pub async fn serve_listener_with_rejection_limit(
    listener: TcpListener,
    app: Router,
    max_connections: usize,
    max_rejection_workers: usize,
    rejection_stats: RejectionWorkerStats,
) -> io::Result<()> {
    serve_listener_graceful(
        listener,
        app,
        max_connections,
        max_rejection_workers,
        rejection_stats,
        std::future::pending(),
        std::future::pending(),
    )
    .await
}

/// Resolves on the first SIGINT/SIGTERM; a second signal force-exits with code
/// 130. Each call registers independent handlers, so two callers (the graceful
/// shutdown trigger and the drain deadline) both resolve on the same signal.
pub async fn shutdown_signal() {
    use tokio::signal;
    #[cfg(unix)]
    let terminate = async {
        signal::unix::signal(signal::unix::SignalKind::terminate())
            .expect("install SIGTERM handler")
            .recv()
            .await;
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = signal::ctrl_c() => {},
        _ = terminate => {},
    }
    tracing::info!("shutdown.signal_received");
    tokio::spawn(async {
        #[cfg(unix)]
        {
            let mut term = signal::unix::signal(signal::unix::SignalKind::terminate())
                .expect("install SIGTERM handler");
            tokio::select! {
                _ = signal::ctrl_c() => {},
                _ = term.recv() => {},
            }
        }
        #[cfg(not(unix))]
        {
            let _ = signal::ctrl_c().await;
        }
        tracing::warn!("shutdown.forced");
        std::process::exit(130);
    });
}

/// Waits for the shutdown signal, then for `drain_timeout`, the deadline by
/// which in-flight work must finish before the server gives up draining.
async fn drain_after_signal(drain_timeout: std::time::Duration) {
    shutdown_signal().await;
    tokio::time::sleep(drain_timeout).await;
}

/// Serves `app` on `listener`, stopping acceptance when `shutdown` resolves
/// and returning when `drain_deadline` resolves even if in-flight work is
/// still outstanding.
pub async fn serve_listener_graceful<Shutdown, Drain>(
    listener: TcpListener,
    app: Router,
    max_connections: usize,
    max_rejection_workers: usize,
    rejection_stats: RejectionWorkerStats,
    shutdown: Shutdown,
    drain_deadline: Drain,
) -> io::Result<()>
where
    Shutdown: std::future::Future<Output = ()> + Send + 'static,
    Drain: std::future::Future<Output = ()> + Send + 'static,
{
    let server = axum::serve(
        ConnectionLimitedListener::new(
            listener,
            max_connections,
            max_rejection_workers,
            rejection_stats,
        )?,
        app,
    )
    .with_graceful_shutdown(shutdown);
    tokio::select! {
        result = server => result,
        _ = drain_deadline => {
            tracing::warn!("shutdown.drain_timeout_expired");
            Ok(())
        }
    }
}

struct StartupGate {
    handle: CapabilityHandle,
}

struct CdpBootstrap {
    authority: Arc<authority_persist::PersistentAuthority>,
    bind_runtime: Arc<RuntimeBinder>,
    artifact_store: artifact_store::ArtifactStore,
    upload_staging_root: PathBuf,
}

impl StartupGate {
    fn validate_at(&self, now: types::WireTimestamp) -> anyhow::Result<()> {
        if !self.handle.is_valid_at(now) {
            return Err(StartupCredentialError::Expired.into());
        }
        Ok(())
    }

    async fn bind_if_valid_at<T, Bind, BindFuture>(
        &self,
        now: types::WireTimestamp,
        bind: Bind,
    ) -> anyhow::Result<T>
    where
        Bind: FnOnce() -> BindFuture,
        BindFuture: std::future::Future<Output = anyhow::Result<T>>,
    {
        self.validate_at(now)?;
        bind().await
    }
}

async fn bootstrap_listener_with<T, Clock, Build, BuildFuture, Bind, BindFuture>(
    config: AppConfig,
    startup: StartupCredential,
    now: Clock,
    build_runtime: Build,
    bind_listener: Bind,
) -> anyhow::Result<(
    Router,
    T,
    Arc<JobScheduler>,
    Option<CdpBootstrap>,
    gateway::Lifecycle,
    RuntimeService,
    interface_core::SessionOwnershipRecorder,
)>
where
    Clock: Fn() -> types::WireTimestamp,
    Build: FnOnce(AppConfig) -> BuildFuture,
    BuildFuture: std::future::Future<Output = anyhow::Result<RuntimeService>>,
    Bind: FnOnce(SocketAddr) -> BindFuture,
    BindFuture: std::future::Future<Output = anyhow::Result<T>>,
{
    config.validate().map_err(anyhow::Error::msg)?;
    let authority =
        Arc::new(EnrolledAuthority::enroll(startup, config.interface.max_principals).await?);
    // `PersistentAuthority` wraps a clone of the enrolled authority; the clone shares the
    // same `AuthorityStore` records via `Arc`, so `AppState` authenticates and issues
    // through the persisted path while `StartupGate` keeps its own handle on the
    // un-wrapped `EnrolledAuthority`.
    let persistent_authority = Arc::new(
        authority_persist::PersistentAuthority::open(
            (*authority).clone(),
            config.storage.authority_path.clone(),
        )
        .await?,
    );
    let gate = StartupGate {
        handle: authority.startup_handle(),
    };
    gate.validate_at(now())?;
    let runtime = build_runtime(config.clone()).await?;
    let impact_runtime = runtime.clone();
    gate.validate_at(now())?;
    let (ownership, recorder) = SessionOwnershipRegistry::bounded(config.interface.max_sessions);
    let artifact_store = artifact_store::ArtifactStore::new(
        &config.browser.artifacts_dir,
        config.browser.max_artifact_bytes,
        config.browser.max_screenshot_dimension,
    );
    let upload_staging_root = config
        .browser
        .artifacts_dir
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("upload-staging");
    let bindings = Arc::new(RuntimeBindingCache::new(config.interface.max_principals));
    let bind_authenticated: Arc<AuthenticatedBinder> = {
        let bindings = Arc::clone(&bindings);
        let runtime = runtime.clone();
        let recorder = recorder.clone();
        Arc::new(move |handle| {
            bindings.bind(handle, |handle| {
                AuthenticatedRuntime::with_session_ownership(
                    runtime.clone(),
                    handle,
                    recorder.clone(),
                )
            })
        })
    };
    let bind_runtime: Arc<RuntimeBinder> = {
        let bind_authenticated = Arc::clone(&bind_authenticated);
        Arc::new(move |handle| bind_authenticated(handle) as Arc<dyn RuntimeInterface>)
    };
    let cdp_bootstrap = config.cdp.enabled.then(|| CdpBootstrap {
        authority: persistent_authority.clone(),
        bind_runtime: Arc::clone(&bind_runtime),
        artifact_store: artifact_store.clone(),
        upload_staging_root,
    });
    let artifact_reader = ArtifactReader::new(
        artifact_store.clone(),
        ownership,
        config.browser.max_artifact_bytes,
        interface_core::ArtifactOwnershipLimits {
            max_records: config.interface.max_event_retention,
            max_bytes: config.browser.max_artifact_bytes as u64,
        },
    )
    .map_err(anyhow::Error::new)?;
    let events = EventStore::new(config.interface.max_event_retention);
    let scheduler = Arc::new(
        jobs::journal_scheduler(&config)
            .await
            .map_err(|e| anyhow::anyhow!("scheduler bootstrap failed: {e}"))?,
    );
    let job_lookup = Arc::clone(&scheduler);
    let job_idempotency = IdempotencyStore::open_durable(
        config
            .storage
            .scheduler_journal_path
            .with_extension("idempotency.json"),
        move |value| {
            let scheduler = Arc::clone(&job_lookup);
            async move {
                let outcome: JobSubmitOutcome =
                    serde_json::from_value(value).map_err(io::Error::other)?;
                Ok(scheduler.get_job(&outcome.job_id).await.map(|_| outcome))
            }
        },
    )
    .await
    .map_err(|error| anyhow::anyhow!("job idempotency ledger: {error}"))?;
    let mut state = AppState::new(
        persistent_authority,
        move |handle| bind_runtime(handle),
        config.interface.clone(),
    )
    .with_scheduler(Arc::clone(&scheduler))
    .with_job_idempotency(job_idempotency)
    .with_boundaries(
        events,
        ArtifactCatalog::new(
            artifact_reader.clone(),
            config.interface.max_event_retention,
        ),
    )
    // The same `ArtifactReader` instance backs both surfaces, so one ownership
    // ledger accounts for artifacts however they were produced.
    .with_mcp_resources(mcp_gateway::ArtifactResources::production(
        artifact_reader,
        artifact_store,
        config.browser.downloads_dir.clone(),
        config.http.max_download_bytes,
        config.interface.max_event_retention,
    ));
    state.bind_authenticated = Some(bind_authenticated);
    state.mcp_startup_toolset = config
        .mcp
        .startup_toolset
        .as_deref()
        .and_then(mcp_gateway::toolset::Toolset::parse);
    state.mcp_success_screenshots = config.mcp.success_screenshots;
    state.mcp_workflow_dirs = config.mcp.workflow_search_dirs();
    state.mcp_operational_metrics = Some(runtime.operational_metrics());
    let gateway_lifecycle = state.gateway_lifecycle.clone();
    let app = router(state);
    let addr: SocketAddr = format!("{}:{}", config.server.host, config.server.port).parse()?;
    let listener = gate.bind_if_valid_at(now(), || bind_listener(addr)).await?;
    Ok((
        app,
        listener,
        scheduler,
        cdp_bootstrap,
        gateway_lifecycle,
        impact_runtime,
        recorder,
    ))
}

fn spawn_idle_session_reaper(
    runtime: RuntimeService,
    recorder: interface_core::SessionOwnershipRecorder,
    idle_ttl_secs: u64,
) -> Option<tokio::task::JoinHandle<()>> {
    if idle_ttl_secs == 0 {
        return None;
    }
    let ttl = std::time::Duration::from_secs(idle_ttl_secs);
    let interval = std::time::Duration::from_secs((idle_ttl_secs / 4).clamp(15, 60));
    Some(tokio::spawn(async move {
        let mut ticker = tokio::time::interval(interval);
        ticker.tick().await;
        loop {
            ticker.tick().await;
            for id in runtime.reap_idle_sessions(ttl).await {
                recorder.release_session(&id);
            }
        }
    }))
}

pub async fn serve(config: AppConfig, startup: StartupCredential) -> anyhow::Result<()> {
    let max_connections = config.interface.max_connections;
    let max_rejection_workers = config.interface.max_rejection_workers;
    let shutdown_timeout = std::time::Duration::from_millis(config.server.shutdown_timeout_ms);
    let idle_session_ttl_secs = config.interface.idle_session_ttl_secs;
    let cdp_config = config.cdp.clone();
    let (app, listener, scheduler, cdp_bootstrap, gateway_lifecycle, runtime, recorder) =
        bootstrap_listener_with(
            config,
            startup,
            types::WireTimestamp::now,
            |config| async move {
                RuntimeService::build(&config)
                    .await
                    .map_err(anyhow::Error::new)
            },
            |addr| async move {
                tokio::net::TcpListener::bind(addr)
                    .await
                    .map_err(anyhow::Error::new)
            },
        )
        .await?;
    let cdp_listen = spawn_configured_cdp(&cdp_config, cdp_bootstrap).await?;
    runtime.sessions.activate_ledger().await;
    let reaper_handle = spawn_idle_session_reaper(runtime, recorder, idle_session_ttl_secs);
    let run_handle = {
        let scheduler = Arc::clone(&scheduler);
        tokio::spawn(async move { scheduler.run().await })
    };
    let serve_result = serve_listener_graceful(
        listener,
        app,
        max_connections,
        max_rejection_workers,
        RejectionWorkerStats::default(),
        shutdown_signal(),
        drain_after_signal(shutdown_timeout),
    )
    .await;
    if let Some(handle) = reaper_handle {
        handle.abort();
    }
    gateway_lifecycle.drain(shutdown_timeout).await;
    jobs::shutdown_scheduler(&scheduler, run_handle, shutdown_timeout).await;
    if let Some(cdp) = cdp_listen {
        log_cdp_shutdown(cdp, shutdown_timeout).await;
    }
    serve_result?;
    Ok(())
}

async fn spawn_configured_cdp(
    config: &config::CdpConfig,
    bootstrap: Option<CdpBootstrap>,
) -> anyhow::Result<Option<CdpListen>> {
    if !config.enabled {
        return Ok(None);
    }
    let bootstrap = bootstrap
        .ok_or_else(|| anyhow::anyhow!("enabled CDP listener has no runtime bootstrap"))?;
    Ok(Some(
        cdp::spawn_cdp_listener_with_shutdown(
            config,
            bootstrap.authority,
            bootstrap.bind_runtime,
            bootstrap.artifact_store,
            bootstrap.upload_staging_root,
            shutdown_signal(),
        )
        .await?,
    ))
}

async fn log_cdp_shutdown(cdp: CdpListen, timeout: std::time::Duration) {
    match tokio::time::timeout(timeout, cdp.handle).await {
        Ok(Ok(Ok(()))) => tracing::info!("cdp.shutdown.complete"),
        Ok(Ok(Err(error))) => tracing::warn!(%error, "cdp.listener.failed"),
        Ok(Err(error)) => tracing::warn!(%error, "cdp.listener.join_failed"),
        Err(_) => tracing::warn!("cdp.shutdown.timeout"),
    }
}

/// Test-only helpers shared by broker integration tests. Not part of the public API.
#[doc(hidden)]
pub mod testing {
    use std::{
        cell::Cell,
        sync::{
            atomic::{AtomicU64, Ordering},
            Arc,
        },
    };

    use axum::{
        body::{to_bytes, Body},
        http::{request::Builder, StatusCode},
    };
    use config::{CdpConfig, InterfaceConfig};
    use interface_core::{Authority, RuntimeInterface, SessionOwnershipRegistry};
    use jiff::SignedDuration as Duration;
    use sdk_core::{AuthenticatedRuntime, RuntimeService};
    use tower::ServiceExt;
    use types::{Capability, PrincipalId, CURRENT_INTERFACE_VERSION};
    use uuid::Uuid;

    use crate::{
        authority_persist::PersistentAuthority, cdp, router, AppState, CdpListen,
        EnrolledAuthority, StartupCredential,
    };

    const ADMIN_BEARER: &str = "admin-bootstrap-bearer-0123456789abcdef01";

    // `testing` compiles into the production lib so integration test crates under
    // `tests/` can depend on it, which rules out `tempfile` (a dev-dependency). Each
    // call gets its own path under the OS temp dir, disambiguated by process id plus an
    // atomic counter (tests in one binary run on separate threads).
    static AUTHORITY_PATH_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn unique_authority_path() -> std::path::PathBuf {
        let counter = AUTHORITY_PATH_COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "bobby-broker-test-authority-{}-{counter}.json",
            std::process::id()
        ))
    }

    // Thread-local rather than a process-wide static: each #[tokio::test] runs on its
    // own OS thread, so a shared static would let concurrent sibling tests clobber one
    // test's observation between its own bind calls.
    thread_local! {
        static LAST_BOUND_PRINCIPAL: Cell<Option<Uuid>> = const { Cell::new(None) };
    }

    /// Returns the principal UUID recorded by the most recent test runtime binding made
    /// on the calling thread, if any.
    pub fn last_bound_principal() -> Option<Uuid> {
        LAST_BOUND_PRINCIPAL.with(Cell::get)
    }

    fn record_bound_principal(principal: &PrincipalId) {
        LAST_BOUND_PRINCIPAL.with(|cell| cell.set(Some(*principal.as_uuid())));
    }

    /// Builds a router with an admin bearer that holds every capability
    /// ([`Capability::ALL`]), so issued tenants can receive the full agent /
    /// openshell floors in CLI e2e tests.
    pub async fn app_with_unrestricted_admin(
        max_principals: usize,
    ) -> (axum::Router, Arc<EnrolledAuthority>, String) {
        let startup = StartupCredential::new(
            ADMIN_BEARER.to_owned(),
            PrincipalId::from_uuid(Uuid::nil()),
            Capability::ALL.to_vec(),
            types::WireTimestamp::now() + Duration::from_mins(30),
        )
        .expect("fixed unrestricted admin startup credential is valid");
        let authority = Arc::new(
            EnrolledAuthority::enroll(startup, max_principals)
                .await
                .expect("admin authority enrolls"),
        );
        let persistent_authority = Arc::new(
            PersistentAuthority::open((*authority).clone(), unique_authority_path())
                .await
                .expect("test authority persistence path opens"),
        );
        let (_ownership, recorder) = SessionOwnershipRegistry::bounded(64);
        let runtime = RuntimeService::default();
        let interface = InterfaceConfig {
            max_principals,
            ..InterfaceConfig::default()
        };

        let bindings = crate::RuntimeBindingCache::new(max_principals);
        let state = AppState::new(
            persistent_authority as Arc<dyn Authority>,
            move |handle| {
                record_bound_principal(handle.principal_id());
                bindings.bind(handle, |handle| {
                    AuthenticatedRuntime::with_session_ownership(
                        runtime.clone(),
                        handle,
                        recorder.clone(),
                    )
                }) as Arc<dyn RuntimeInterface>
            },
            interface,
        );
        let scheduler = Arc::clone(&state.scheduler);
        tokio::spawn(async move {
            let _ = scheduler.run().await;
        });
        let app = router(state);
        (app, authority, ADMIN_BEARER.to_owned())
    }

    /// Builds a router wired to an [`EnrolledAuthority`] with a fixed admin bearer that
    /// holds `authority:admin` plus the core session/page capabilities. Returns the
    /// router, the enrolled authority (for direct assertions), and the admin bearer.
    ///
    /// Delegates to [`app_with_admin_and_quota`] with the default per-principal
    /// in-flight quota.
    pub async fn app_with_admin(
        max_principals: usize,
    ) -> (axum::Router, Arc<EnrolledAuthority>, String) {
        app_with_admin_and_quota(
            max_principals,
            InterfaceConfig::default().max_in_flight_per_principal,
        )
        .await
    }

    /// Same as [`app_with_admin`], but overrides `max_in_flight_per_principal` so tests
    /// can exercise the per-principal in-flight quota under a tight bound.
    pub async fn app_with_admin_and_quota(
        max_principals: usize,
        max_in_flight_per_principal: usize,
    ) -> (axum::Router, Arc<EnrolledAuthority>, String) {
        app_with_admin_and_quota_at(
            max_principals,
            max_in_flight_per_principal,
            unique_authority_path(),
        )
        .await
    }

    /// Same as [`app_with_admin_and_quota`], but pins the on-disk authority persistence
    /// path so a test can drop the router and rebuild a fresh one over the *same* file.
    pub async fn app_with_admin_and_quota_at(
        max_principals: usize,
        max_in_flight_per_principal: usize,
        authority_path: std::path::PathBuf,
    ) -> (axum::Router, Arc<EnrolledAuthority>, String) {
        admin_app(
            max_principals,
            max_in_flight_per_principal,
            InterfaceConfig::default().max_connections,
            authority_path,
            RuntimeService::default(),
            None,
        )
        .await
    }

    /// Same as [`app_with_admin_and_quota`], but also overrides `max_connections`, the
    /// runtime-wide bound that in-flight HTTP requests and gateway connections share.
    pub async fn app_with_admin_and_limits(
        max_principals: usize,
        max_in_flight_per_principal: usize,
        max_connections: usize,
    ) -> (axum::Router, Arc<EnrolledAuthority>, String) {
        admin_app(
            max_principals,
            max_in_flight_per_principal,
            max_connections,
            unique_authority_path(),
            RuntimeService::default(),
            None,
        )
        .await
    }

    /// Serves the shared-runtime control routes next to the gateway routes over
    /// `runtime`, wired the way `serve_shared_runtime` wires them.
    pub async fn app_with_shared_control(
        max_principals: usize,
        runtime: RuntimeService,
        control: &crate::SharedRuntimeControl,
    ) -> (axum::Router, Arc<EnrolledAuthority>, String) {
        admin_app(
            max_principals,
            InterfaceConfig::default().max_in_flight_per_principal,
            InterfaceConfig::default().max_connections,
            unique_authority_path(),
            runtime,
            Some(control),
        )
        .await
    }

    async fn admin_app(
        max_principals: usize,
        max_in_flight_per_principal: usize,
        max_connections: usize,
        authority_path: std::path::PathBuf,
        runtime: RuntimeService,
        control: Option<&crate::SharedRuntimeControl>,
    ) -> (axum::Router, Arc<EnrolledAuthority>, String) {
        let startup = StartupCredential::new(
            ADMIN_BEARER.to_owned(),
            PrincipalId::from_uuid(Uuid::nil()),
            vec![
                Capability::AuthorityAdmin,
                Capability::SessionRead,
                Capability::SessionWrite,
                Capability::PageRead,
                Capability::PageWrite,
                Capability::BrowserMutate,
                Capability::NetworkEgress,
                Capability::RecoveryRead,
                Capability::RecoveryWrite,
                Capability::JobSubmit,
                Capability::JobRead,
                Capability::JobCancel,
            ],
            types::WireTimestamp::now() + Duration::from_mins(30),
        )
        .expect("fixed admin startup credential is valid");
        let authority = Arc::new(
            EnrolledAuthority::enroll(startup, max_principals)
                .await
                .expect("admin authority enrolls"),
        );
        // Wraps a clone of `authority` the same way `bootstrap_listener_with` does: the
        // clone shares the underlying `AuthorityStore` records via `Arc`.
        let persistent_authority = Arc::new(
            PersistentAuthority::open((*authority).clone(), authority_path)
                .await
                .expect("test authority persistence path opens"),
        );
        let (_ownership, recorder) = SessionOwnershipRegistry::bounded(64);
        let served_runtime = runtime.clone();
        let interface = InterfaceConfig {
            max_principals,
            max_in_flight_per_principal,
            max_connections,
            ..InterfaceConfig::default()
        };

        // Mirrors the production binder in `bootstrap_listener_with`: one
        // `AuthenticatedRuntime` (and thus one `IdempotencyStore`) per principal for the
        // life of this router. The observation hook fires on every bind *request*, cache
        // hit or not, so `last_bound_principal` tracks the most recent caller.
        let bindings = crate::RuntimeBindingCache::new(max_principals);
        let mut state = AppState::new(
            persistent_authority as Arc<dyn Authority>,
            move |handle| {
                record_bound_principal(handle.principal_id());
                bindings.bind(handle, |handle| {
                    AuthenticatedRuntime::with_session_ownership(
                        runtime.clone(),
                        handle,
                        recorder.clone(),
                    )
                }) as Arc<dyn RuntimeInterface>
            },
            interface,
        );
        state.mcp_operational_metrics = Some(served_runtime.operational_metrics());
        let scheduler = Arc::clone(&state.scheduler);
        let gateways = state.gateway_lifecycle.clone();
        let state_for_router = state;
        tokio::spawn(async move {
            let _ = scheduler.run().await;
        });
        let mut app = router(state_for_router);
        if let Some(control) = control {
            control.attach(served_runtime, gateways);
            app = app.merge(control.router());
        }
        (app, authority, ADMIN_BEARER.to_owned())
    }

    /// Adds the standard authenticated-context headers (authorization, interface
    /// version, correlation id, deadline) shared by broker integration tests.
    pub fn context_headers(builder: Builder, bearer: &str) -> Builder {
        builder
            .header("authorization", format!("Bearer {bearer}"))
            .header("x-interface-version", CURRENT_INTERFACE_VERSION)
            .header("x-correlation-id", Uuid::new_v4().to_string())
            .header(
                "x-deadline",
                (types::WireTimestamp::now() + Duration::from_mins(2)).rfc3339_millis(),
            )
    }

    /// Issues a bearer for `principal` with `capabilities` via `POST /v1/principals`,
    /// using `admin_bearer` for authorization. Panics with context on failure.
    pub async fn issue_bearer(
        app: &axum::Router,
        admin_bearer: &str,
        principal: Uuid,
        capabilities: &[&str],
    ) -> String {
        let body = serde_json::json!({
            "principalId": principal,
            "capabilities": capabilities,
            "expiresAt": (types::WireTimestamp::now() + Duration::from_mins(10))
                .rfc3339_millis(),
        });
        let request = context_headers(axum::http::Request::post("/v1/principals"), admin_bearer)
            .header("idempotency-key", format!("issue-{principal}"))
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::to_vec(&body).expect("issue body serializes"),
            ))
            .expect("issue request builds");
        let response = app
            .clone()
            .oneshot(request)
            .await
            .expect("router accepts issuance request");
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 64 * 1024)
            .await
            .expect("issuance response body reads");
        assert_eq!(
            status,
            StatusCode::CREATED,
            "principal issuance failed: {}",
            String::from_utf8_lossy(&bytes)
        );
        let json: serde_json::Value =
            serde_json::from_slice(&bytes).expect("issuance response is valid JSON");
        json["bearer"]
            .as_str()
            .expect("issuance response carries a bearer")
            .to_owned()
    }

    fn unique_test_data_dir(label: &str) -> std::path::PathBuf {
        let counter = AUTHORITY_PATH_COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "bobby-broker-test-{label}-{}-{counter}",
            std::process::id()
        ))
    }

    /// Boots a dedicated CDP listener with the same startup bearer used by
    /// [`app_with_admin`], for integration tests that exercise discovery over TCP.
    pub async fn spawn_test_cdp_listener(
        cdp_config: CdpConfig,
    ) -> (CdpListen, Arc<EnrolledAuthority>, String) {
        let (listen, authority, bearer) = try_spawn_test_cdp_listener(cdp_config).await;
        (listen.expect("cdp listener binds"), authority, bearer)
    }

    /// Same fixture, but hands back the bind result so a test can assert on a
    /// failure (an occupied port) instead of panicking on it.
    pub async fn try_spawn_test_cdp_listener(
        cdp_config: CdpConfig,
    ) -> (anyhow::Result<CdpListen>, Arc<EnrolledAuthority>, String) {
        let startup = StartupCredential::new(
            ADMIN_BEARER.to_owned(),
            PrincipalId::from_uuid(Uuid::nil()),
            vec![
                Capability::AuthorityAdmin,
                Capability::SessionRead,
                Capability::SessionWrite,
                Capability::PageRead,
                Capability::PageWrite,
                Capability::BrowserMutate,
                Capability::NetworkEgress,
                Capability::RecoveryRead,
                Capability::RecoveryWrite,
                Capability::JobSubmit,
                Capability::JobRead,
                Capability::JobCancel,
            ],
            types::WireTimestamp::now() + Duration::from_mins(30),
        )
        .expect("fixed admin startup credential is valid");
        let authority = Arc::new(
            EnrolledAuthority::enroll(startup, 4)
                .await
                .expect("admin authority enrolls"),
        );
        let persistent_authority = Arc::new(
            PersistentAuthority::open((*authority).clone(), unique_authority_path())
                .await
                .expect("test authority persistence path opens"),
        );
        let (_ownership, recorder) = SessionOwnershipRegistry::bounded(64);
        let runtime = RuntimeService::default();
        let data_root = unique_test_data_dir("cdp");
        let artifacts_dir = data_root.join("artifacts");
        let upload_root = data_root.join("uploads");
        std::fs::create_dir_all(&artifacts_dir).expect("artifact dir creates");
        std::fs::create_dir_all(&upload_root).expect("upload dir creates");
        let artifact_store =
            artifact_store::ArtifactStore::new(&artifacts_dir, 8 * 1024 * 1024, 16_384);
        let bindings = Arc::new(crate::RuntimeBindingCache::new(4));
        let bind_runtime: Arc<crate::RuntimeBinder> = Arc::new(move |handle| {
            bindings.bind(handle, |handle| {
                AuthenticatedRuntime::with_session_ownership(
                    runtime.clone(),
                    handle,
                    recorder.clone(),
                )
            }) as Arc<dyn RuntimeInterface>
        });
        let listen = cdp::spawn_cdp_listener(
            &cdp_config,
            persistent_authority,
            bind_runtime,
            artifact_store,
            upload_root,
        )
        .await;
        (listen, authority, ADMIN_BEARER.to_owned())
    }
}

pub async fn serve_with_worker_factory(
    config: AppConfig,
    startup: StartupCredential,
    factory: Arc<dyn worker_pool::WorkerFactory>,
) -> anyhow::Result<()> {
    serve_with_runtime(config, startup, None, move |config| async move {
        RuntimeService::build_with_worker_factory(&config, factory)
            .await
            .map_err(anyhow::Error::new)
    })
    .await
}

/// Local owner discovery and graceful control; the stop secret stays in the
/// owner-only registry, never in gateway responses or URLs.
#[derive(Clone)]
pub struct SharedRuntimeControl {
    id: uuid::Uuid,
    stop_secret: String,
    stop: tokio::sync::watch::Sender<bool>,
    ready: Arc<dyn Fn(SocketAddr) -> anyhow::Result<()> + Send + Sync>,
    impact: Arc<std::sync::OnceLock<ImpactSource>>,
}

struct ImpactSource {
    runtime: RuntimeService,
    gateways: gateway::Lifecycle,
}

impl SharedRuntimeControl {
    pub fn new(
        id: uuid::Uuid,
        stop_secret: String,
        ready: impl Fn(SocketAddr) -> anyhow::Result<()> + Send + Sync + 'static,
    ) -> Self {
        Self {
            id,
            stop_secret,
            stop: tokio::sync::watch::channel(false).0,
            ready: Arc::new(ready),
            impact: Arc::default(),
        }
    }
    fn attach(&self, runtime: RuntimeService, gateways: gateway::Lifecycle) {
        let _ = self.impact.set(ImpactSource { runtime, gateways });
    }
    fn router(&self) -> Router {
        Router::new()
            .route(
                "/_bobby/runtime",
                get(shared_runtime_identity).post(shared_runtime_stop),
            )
            .route("/_bobby/runtime/impact", get(shared_runtime_impact))
            .with_state(self.clone())
    }
}

async fn shared_runtime_identity(
    axum::extract::State(control): axum::extract::State<SharedRuntimeControl>,
) -> axum::Json<serde_json::Value> {
    axum::Json(serde_json::json!({"ownerId": control.id}))
}

fn owner_stop_authorized(control: &SharedRuntimeControl, headers: &axum::http::HeaderMap) -> bool {
    let supplied = headers
        .get("x-bobby-owner-stop")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    use sha2::Digest;
    sha2::Sha256::digest(supplied.as_bytes())
        == sha2::Sha256::digest(control.stop_secret.as_bytes())
}

/// What a restart would affect; read-only and answered from runtime memory and
/// the checkpoint listing, so a hung browser cannot stall it.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct RuntimeImpact {
    owner_id: uuid::Uuid,
    taken_at: types::WireTimestamp,
    connections: usize,
    #[serde(flatten)]
    runtime: sdk_core::RestartImpact,
}

async fn shared_runtime_impact(
    axum::extract::State(control): axum::extract::State<SharedRuntimeControl>,
    headers: axum::http::HeaderMap,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    if !owner_stop_authorized(&control, &headers) {
        return axum::http::StatusCode::UNAUTHORIZED.into_response();
    }
    let Some(source) = control.impact.get() else {
        return axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    axum::Json(RuntimeImpact {
        owner_id: control.id,
        taken_at: types::WireTimestamp::now(),
        connections: source.gateways.live_connections(),
        runtime: source.runtime.restart_impact().await,
    })
    .into_response()
}

async fn shared_runtime_stop(
    axum::extract::State(control): axum::extract::State<SharedRuntimeControl>,
    headers: axum::http::HeaderMap,
) -> axum::http::StatusCode {
    if !owner_stop_authorized(&control, &headers) {
        return axum::http::StatusCode::UNAUTHORIZED;
    }
    control.stop.send_replace(true);
    axum::http::StatusCode::ACCEPTED
}

pub async fn serve_shared_runtime(
    config: AppConfig,
    startup: StartupCredential,
    factory: Arc<dyn worker_pool::WorkerFactory>,
    profile_id: Option<String>,
    control: SharedRuntimeControl,
) -> anyhow::Result<()> {
    serve_with_runtime(config, startup, Some(control), move |config| async move {
        match profile_id {
            Some(profile) => {
                RuntimeService::build_with_context_promotion(&config, factory, &profile).await
            }
            None => RuntimeService::build_with_worker_factory(&config, factory).await,
        }
        .map_err(anyhow::Error::new)
    })
    .await
}

/// Serve with a durable profile identity: verified intent outcomes promote
/// structural control memory into the per-profile context store (Spec C).
/// `None` behaves exactly like [`serve_with_worker_factory`].
pub async fn serve_with_context_promotion(
    config: AppConfig,
    startup: StartupCredential,
    factory: Arc<dyn worker_pool::WorkerFactory>,
    durable_profile_id: String,
) -> anyhow::Result<()> {
    serve_with_runtime(config, startup, None, move |config| async move {
        RuntimeService::build_with_context_promotion(&config, factory, &durable_profile_id)
            .await
            .map_err(anyhow::Error::new)
    })
    .await
}

async fn serve_with_runtime<B, F>(
    config: AppConfig,
    startup: StartupCredential,
    shared: Option<SharedRuntimeControl>,
    build: B,
) -> anyhow::Result<()>
where
    B: FnOnce(AppConfig) -> F,
    F: std::future::Future<Output = anyhow::Result<RuntimeService>>,
{
    let max_connections = config.interface.max_connections;
    let max_rejection_workers = config.interface.max_rejection_workers;
    let shutdown_timeout = std::time::Duration::from_millis(config.server.shutdown_timeout_ms);
    let idle_session_ttl_secs = config.interface.idle_session_ttl_secs;
    let cdp_config = config.cdp.clone();
    let (mut app, listener, scheduler, cdp_bootstrap, gateway_lifecycle, impact_runtime, recorder) =
        bootstrap_listener_with(
            config,
            startup,
            types::WireTimestamp::now,
            build,
            |addr| async move {
                tokio::net::TcpListener::bind(addr)
                    .await
                    .map_err(anyhow::Error::new)
            },
        )
        .await?;
    if let Some(control) = &shared {
        control.attach(impact_runtime.clone(), gateway_lifecycle.clone());
        app = app.merge(control.router());
        (control.ready)(listener.local_addr()?)?;
    }
    let cdp_listen = spawn_configured_cdp(&cdp_config, cdp_bootstrap).await?;
    impact_runtime.sessions.activate_ledger().await;
    let reaper_handle = spawn_idle_session_reaper(impact_runtime, recorder, idle_session_ttl_secs);
    let run_handle = {
        let scheduler = Arc::clone(&scheduler);
        tokio::spawn(async move { scheduler.run().await })
    };
    let (draining, mut drain_waiter) = tokio::sync::watch::channel(false);
    let stopping_gateways = gateway_lifecycle.clone();
    let serve_result = serve_listener_graceful(
        listener,
        app,
        max_connections,
        max_rejection_workers,
        RejectionWorkerStats::default(),
        async move {
            if let Some(control) = shared {
                let mut stopped = control.stop.subscribe();
                tokio::select! {
                    _ = shutdown_signal() => {},
                    _ = async { if !*stopped.borrow() { let _ = stopped.changed().await; } } => {},
                }
            } else {
                shutdown_signal().await;
            }
            stopping_gateways.stop();
            draining.send_replace(true);
        },
        async move {
            if !*drain_waiter.borrow() {
                let _ = drain_waiter.changed().await;
            }
            tokio::time::sleep(shutdown_timeout).await;
        },
    )
    .await;
    if let Some(handle) = reaper_handle {
        handle.abort();
    }
    gateway_lifecycle.drain(shutdown_timeout).await;
    jobs::shutdown_scheduler(&scheduler, run_handle, shutdown_timeout).await;
    if let Some(cdp) = cdp_listen {
        log_cdp_shutdown(cdp, shutdown_timeout).await;
    }
    serve_result?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    };

    use jiff::SignedDuration as Duration;
    use types::{Capability, PrincipalId};
    use uuid::uuid;

    use super::*;

    #[tokio::test]
    async fn degraded_job_ledger_refuses_unkeyed_http_and_shared_scheduler_admission() {
        use axum::{
            body::{to_bytes, Body},
            http::{Request, StatusCode},
        };
        use tower::ServiceExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("job-ledger.json");
        std::fs::write(&path, "damaged job admission history").unwrap();
        let ledger = IdempotencyStore::open_durable(&path, |_| async { Ok(None) })
            .await
            .unwrap();
        let startup = StartupCredential::new(
            "recovery-test-bearer-0000000000000001".into(),
            PrincipalId::from_uuid(uuid::Uuid::new_v4()),
            Capability::ALL.to_vec(),
            types::WireTimestamp::now() + Duration::from_mins(10),
        )
        .unwrap();
        let authority = Arc::new(EnrolledAuthority::enroll(startup, 4).await.unwrap());
        let handle = authority
            .authenticate(
                "recovery-test-bearer-0000000000000001",
                types::WireTimestamp::now(),
            )
            .await
            .unwrap();
        let runtime = Arc::new(AuthenticatedRuntime::new(RuntimeService::default(), handle));
        let state = AppState::new(
            authority,
            move |_| runtime.clone(),
            InterfaceConfig::default(),
        )
        .with_job_idempotency(ledger);
        let scheduler = state.scheduler.clone();
        let app = router(state);
        let request = testing::context_headers(
            Request::post("/v1/jobs"),
            "recovery-test-bearer-0000000000000001",
        )
        .header("content-type", "application/json")
        .body(Body::from(r#"{"name":"echo"}"#))
        .unwrap();
        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 8192).await.unwrap()).unwrap();
        assert_eq!(body["error"]["reconciliationRequired"], true);
        assert_eq!(body["error"]["retryable"], false);
        assert_eq!(
            scheduler
                .submit(task_scheduler::JobConfig::new(
                    "echo".into(),
                    serde_json::json!({})
                ))
                .await
                .unwrap_err(),
            task_scheduler::JobError::Integrity
        );
        assert_eq!(
            std::fs::read_to_string(path).unwrap(),
            "damaged job admission history"
        );
    }

    #[tokio::test]
    async fn credential_expiring_during_runtime_construction_prevents_listener_bind() {
        let initial = types::WireTimestamp::now();
        let expires_at = initial + Duration::from_mins(1);
        let clock = Arc::new(Mutex::new(initial));
        let construction_clock = clock.clone();
        let bind_calls = Arc::new(AtomicUsize::new(0));
        let observed_bind_calls = bind_calls.clone();
        let startup = StartupCredential::new(
            "startup-expiry-race-bearer-000001".to_owned(),
            PrincipalId::from_uuid(uuid!("10000000-0000-0000-0000-000000000088")),
            vec![Capability::SessionRead],
            expires_at,
        )
        .unwrap();

        let result = bootstrap_listener_with(
            AppConfig::default(),
            startup,
            move || *clock.lock().unwrap(),
            move |_| async move {
                *construction_clock.lock().unwrap() = expires_at + Duration::from_secs(1);
                Ok(RuntimeService::default())
            },
            move |_| async move {
                observed_bind_calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
        )
        .await;

        assert!(result.is_err());
        assert_eq!(bind_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn open_sessions_are_not_capped_by_the_active_worker_limit() {
        use axum::{
            body::{to_bytes, Body},
            http::{Request, StatusCode},
        };
        use tower::ServiceExt;
        let root = tempfile::tempdir().unwrap();
        let mut config = AppConfig::default();
        config.storage.journal_path = root.path().join("commands.jsonl");
        config.storage.checkpoints_dir = root.path().join("checkpoints");
        config.storage.authority_path = root.path().join("authority.json");
        config.storage.scheduler_journal_path = root.path().join("jobs.jsonl");
        config.interface.token_records_path = root.path().join("tokens.json");
        config.browser.artifacts_dir = root.path().join("artifacts");
        config.browser.downloads_dir = root.path().join("downloads");
        config.browser.max_active = 1;
        config.interface.max_sessions = 2;
        let bearer = "session-cap-test-bearer-0000000001";
        let startup = StartupCredential::new(
            bearer.into(),
            PrincipalId::from_uuid(uuid::Uuid::new_v4()),
            Capability::ALL.to_vec(),
            types::WireTimestamp::now() + Duration::from_mins(10),
        )
        .unwrap();
        let (app, (), _scheduler, _cdp, _gateways, _runtime, _recorder) = bootstrap_listener_with(
            config,
            startup,
            types::WireTimestamp::now,
            |_| async { Ok(RuntimeService::default()) },
            |_| async { Ok(()) },
        )
        .await
        .unwrap();

        // One active worker still lets two idle agents each hold a session;
        // `interface.max_sessions` alone bounds how many stay open.
        for index in 0..3 {
            let request = testing::context_headers(Request::post("/v1/sessions"), bearer)
                .header("content-type", "application/json")
                .body(Body::from(format!(
                    r#"{{"profile":"agent-{index}","proxy":null}}"#
                )))
                .unwrap();
            let response = app.clone().oneshot(request).await.unwrap();
            let status = response.status();
            let body =
                String::from_utf8_lossy(&to_bytes(response.into_body(), 8192).await.unwrap())
                    .into_owned();
            if index < 2 {
                assert_eq!(status, StatusCode::OK, "session {index}: {body}");
            } else {
                assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
                assert!(body.contains("resourceExhausted"), "{body}");
                assert!(body.contains("interface.max_sessions"), "{body}");
            }
        }
    }

    async fn issued_handle(
        store: &interface_core::AuthorityStore,
        principal: PrincipalId,
        capabilities: Vec<Capability>,
    ) -> CapabilityHandle {
        let bearer = store
            .issue(
                principal,
                capabilities,
                types::WireTimestamp::now() + Duration::from_mins(10),
            )
            .await
            .expect("token issues")
            .expose_once();
        store.verify(&bearer).await.expect("issued token verifies")
    }

    #[tokio::test]
    async fn runtime_binding_cache_reuses_one_runtime_per_principal() {
        let store = interface_core::AuthorityStore::in_memory();
        let principal = PrincipalId::from_uuid(uuid!("20000000-0000-0000-0000-000000000001"));
        let handle_one =
            issued_handle(&store, principal.clone(), vec![Capability::SessionRead]).await;
        let handle_two = issued_handle(&store, principal, vec![Capability::SessionRead]).await;

        let cache = RuntimeBindingCache::new(64);
        let build_calls = Arc::new(AtomicUsize::new(0));
        let counted_build = |calls: Arc<AtomicUsize>| {
            move |handle: CapabilityHandle| {
                calls.fetch_add(1, Ordering::SeqCst);
                AuthenticatedRuntime::new(RuntimeService::default(), handle)
            }
        };

        let runtime_one = cache.bind(handle_one, counted_build(build_calls.clone()));
        let runtime_two = cache.bind(handle_two, counted_build(build_calls.clone()));

        assert!(
            Arc::ptr_eq(&runtime_one, &runtime_two),
            "repeat calls for the same still-valid, same-capability principal must reuse \
             one runtime (and therefore one IdempotencyStore)"
        );
        assert_eq!(build_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn runtime_binding_cache_rebuilds_when_capabilities_change() {
        let store = interface_core::AuthorityStore::in_memory();
        let principal = PrincipalId::from_uuid(uuid!("20000000-0000-0000-0000-000000000002"));
        let handle_one =
            issued_handle(&store, principal.clone(), vec![Capability::SessionRead]).await;
        // Simulates a token rotation that grants an additional capability: same
        // principal, different capability set.
        let handle_two = issued_handle(
            &store,
            principal,
            vec![Capability::SessionRead, Capability::SessionWrite],
        )
        .await;

        let cache = RuntimeBindingCache::new(64);
        let build_calls = Arc::new(AtomicUsize::new(0));
        let counted_build = |calls: Arc<AtomicUsize>| {
            move |handle: CapabilityHandle| {
                calls.fetch_add(1, Ordering::SeqCst);
                AuthenticatedRuntime::new(RuntimeService::default(), handle)
            }
        };

        cache.bind(handle_one, counted_build(build_calls.clone()));
        cache.bind(handle_two, counted_build(build_calls.clone()));

        assert_eq!(
            build_calls.load(Ordering::SeqCst),
            2,
            "a principal presenting a handle with a different capability set must rebuild \
             the cached binding rather than keep authorizing against the stale set"
        );
    }

    #[tokio::test]
    async fn runtime_binding_cache_rebuilds_after_the_cached_handle_expires() {
        let store = interface_core::AuthorityStore::in_memory();
        let principal = PrincipalId::from_uuid(uuid!("20000000-0000-0000-0000-000000000003"));
        let short_lived_bearer = store
            .issue(
                principal.clone(),
                vec![Capability::SessionRead],
                types::WireTimestamp::now() + Duration::from_millis(250),
            )
            .await
            .expect("token issues")
            .expose_once();
        let expiring_handle = store
            .verify(&short_lived_bearer)
            .await
            .expect("issued token verifies before it expires");

        let cache = RuntimeBindingCache::new(64);
        let build_calls = Arc::new(AtomicUsize::new(0));
        let counted_build = |calls: Arc<AtomicUsize>| {
            move |handle: CapabilityHandle| {
                calls.fetch_add(1, Ordering::SeqCst);
                AuthenticatedRuntime::new(RuntimeService::default(), handle)
            }
        };
        cache.bind(expiring_handle, counted_build(build_calls.clone()));

        tokio::time::sleep(std::time::Duration::from_millis(300)).await;

        // A fresh, currently-valid handle for the same principal (as a rotated token
        // would produce) must not be blocked by the now-expired cached entry.
        let fresh_handle = issued_handle(&store, principal, vec![Capability::SessionRead]).await;
        cache.bind(fresh_handle, counted_build(build_calls.clone()));

        assert_eq!(
            build_calls.load(Ordering::SeqCst),
            2,
            "a cached binding that is no longer valid_at(now) must not be reused for a \
             fresh, currently-valid handle from the same principal"
        );
    }
}
