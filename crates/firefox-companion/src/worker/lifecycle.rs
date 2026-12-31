use super::*;

pub(super) struct WorkerShutdown {
    pub(super) started: AtomicBool,
    pub(super) result: watch::Sender<Option<Result<(), CommandError>>>,
    pub(super) runtime: Handle,
}

#[derive(Clone)]
pub(super) struct WorkerShutdownResources {
    pub(super) transport: Arc<dyn BidiTransport>,
    pub(super) observer: Arc<dyn ExtensionObserver>,
    pub(super) pages: Arc<RwLock<HashMap<PageId, PageContext>>>,
    pub(super) page_cleanups: Arc<RwLock<HashMap<PageId, OpenPageCleanup>>>,
    pub(super) cleanup_failure: Arc<TaskMutex<Option<CommandError>>>,
    pub(super) cleanup_task: Arc<TaskMutex<Option<JoinHandle<()>>>>,
    pub(super) renewal_task: Arc<TaskMutex<Option<JoinHandle<()>>>>,
    pub(super) upload_cache: Arc<AsyncMutex<worker_pool::upload::UploadCache>>,
}

#[derive(Clone)]
pub(super) struct PageOpenResources {
    pub(super) lease: AttachmentLease,
    pub(super) transport: Arc<dyn BidiTransport>,
    pub(super) observer: Arc<dyn ExtensionObserver>,
    pub(super) pages: Arc<RwLock<HashMap<PageId, PageContext>>>,
    pub(super) page_cleanups: Weak<RwLock<HashMap<PageId, OpenPageCleanup>>>,
    pub(super) har_recorder: Arc<worker_pool::HarRecorder>,
    pub(super) cleanup_timeout: Duration,
}

pub(super) struct CallerCancellation {
    pub(super) cancelled: Arc<AtomicBool>,
    pub(super) armed: bool,
}

impl CallerCancellation {
    pub(super) fn new(cancelled: Arc<AtomicBool>) -> Self {
        Self {
            cancelled,
            armed: true,
        }
    }

    pub(super) fn disarm(&mut self) {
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
pub(super) struct OpenPageCleanup {
    pub(super) resources: PageOpenResources,
    pub(super) page_id: PageId,
    pub(super) details: Arc<TaskMutex<OpenPageCleanupDetails>>,
    pub(super) cancelled: Arc<AtomicBool>,
    pub(super) execution: Arc<OpenPageCleanupExecution>,
}

#[derive(Clone, Default)]
pub(super) struct OpenPageCleanupDetails {
    pub(super) context: Option<String>,
    pub(super) original_title: Option<String>,
    pub(super) binding_started: bool,
    pub(super) exposed: bool,
    pub(super) opening_settled: bool,
}

pub(super) struct OpenPageCleanupExecution {
    pub(super) run: AsyncMutex<()>,
    pub(super) stage: AtomicUsize,
    pub(super) failures: TaskMutex<Vec<String>>,
}

pub(super) const CLEANUP_RESTORE_DONE: usize = 1 << 0;
pub(super) const CLEANUP_CLOSE_DONE: usize = 1 << 1;
const CLEANUP_MAPPING_DONE: usize = 1 << 2;
pub(super) const CLEANUP_BINDING_DONE: usize = 1 << 3;
const CLEANUP_REGISTRY_DONE: usize = 1 << 4;
const CLEANUP_ACTIONS_DONE: usize =
    CLEANUP_RESTORE_DONE | CLEANUP_CLOSE_DONE | CLEANUP_MAPPING_DONE | CLEANUP_BINDING_DONE;

impl OpenPageCleanup {
    pub(super) fn new(
        resources: PageOpenResources,
        page_id: PageId,
        cancelled: Arc<AtomicBool>,
    ) -> Self {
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

    pub(super) async fn run(&self) -> Vec<String> {
        let _run = self.execution.run.lock().await;
        self.run_locked(true).await
    }

    pub(super) async fn run_destroyed(&self) -> Vec<String> {
        let _run = self.execution.run.lock().await;
        if self.details().exposed {
            self.execution
                .stage
                .fetch_or(CLEANUP_RESTORE_DONE | CLEANUP_CLOSE_DONE, Ordering::AcqRel);
        }
        self.run_locked(false).await
    }

    pub(super) async fn run_locked(&self, include_context: bool) -> Vec<String> {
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
            if let Some(context) = context {
                self.resources.har_recorder.remove_export_for(&context);
            }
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

    pub(super) async fn binding_started(&self) {
        let _run = self.execution.run.lock().await;
        self.details
            .lock()
            .expect("open-page cleanup details mutex poisoned")
            .binding_started = true;
        self.execution
            .stage
            .fetch_and(!CLEANUP_BINDING_DONE, Ordering::AcqRel);
    }

    pub(super) async fn context_created(&self, context: String) {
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

    pub(super) async fn title_captured(&self, title: String) {
        let _run = self.execution.run.lock().await;
        self.details
            .lock()
            .expect("open-page cleanup details mutex poisoned")
            .original_title = Some(title);
        self.execution
            .stage
            .fetch_and(!CLEANUP_RESTORE_DONE, Ordering::AcqRel);
    }

    pub(super) async fn commit_exposure(&self) -> Result<(), Vec<String>> {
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

    pub(super) fn settle_opening(&self) {
        self.details
            .lock()
            .expect("open-page cleanup details mutex poisoned")
            .opening_settled = true;
    }

    pub(super) fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    pub(super) fn details(&self) -> OpenPageCleanupDetails {
        self.details
            .lock()
            .expect("open-page cleanup details mutex poisoned")
            .clone()
    }

    pub(super) fn record_failure(&self, failure: String) {
        self.execution
            .failures
            .lock()
            .expect("open-page cleanup failure mutex poisoned")
            .push(failure);
    }

    pub(super) fn failures(&self) -> Vec<String> {
        self.execution
            .failures
            .lock()
            .expect("open-page cleanup failure mutex poisoned")
            .clone()
    }
}

pub(super) struct OpenPageGuard {
    pub(super) cleanup: Option<OpenPageCleanup>,
}

impl OpenPageGuard {
    pub(super) fn new(cleanup: OpenPageCleanup) -> Self {
        Self {
            cleanup: Some(cleanup),
        }
    }

    pub(super) async fn binding_started(&mut self) {
        self.cleanup
            .as_ref()
            .expect("open-page cleanup is armed")
            .binding_started()
            .await;
    }

    pub(super) async fn context_created(&mut self, context: String) {
        self.cleanup
            .as_ref()
            .expect("open-page cleanup is armed")
            .context_created(context)
            .await;
    }

    pub(super) async fn title_captured(&mut self, title: String) {
        self.cleanup
            .as_ref()
            .expect("open-page cleanup is armed")
            .title_captured(title)
            .await;
    }

    pub(super) async fn fail(mut self, mut primary: CommandError) -> CommandError {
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

    pub(super) async fn disarm(mut self) -> Result<(), CommandError> {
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

    pub(super) fn settle_opening(&self) {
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

pub(super) struct PageOpenOperation {
    pub(super) resources: PageOpenResources,
    pub(super) page_id: PageId,
    pub(super) cancelled: Arc<AtomicBool>,
    pub(super) guard: Option<OpenPageGuard>,
}

pub(super) async fn run_worker_shutdown(
    resources: WorkerShutdownResources,
) -> Result<(), CommandError> {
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

pub(super) async fn reconcile_contexts(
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
pub(super) struct PageRemoval {
    cleanup: OpenPageCleanup,
}

pub(super) async fn mark_destroyed_context(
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

pub(super) async fn mark_all_contexts(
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

pub(super) async fn release_removed_pages(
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

pub(super) async fn release_page_binding_with_retries(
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

pub(super) fn cleanup_deadline_error(operation: &str) -> CommandError {
    driver_error(
        ErrorCode::DeadlineExceeded,
        format!("Firefox lifecycle cleanup timed out while {operation}"),
        true,
    )
}

pub(super) fn cleanup_failures_error(failures: &[String]) -> CommandError {
    driver_error(
        ErrorCode::BrowserCommandFailed,
        format!(
            "Firefox lifecycle cleanup failed while {}",
            failures.join("; ")
        ),
        false,
    )
}

pub(super) fn live_contexts(response: &Value) -> Option<HashSet<String>> {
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

/// Renews the worker's attachment lease at half the remaining TTL, keeping
/// long-lived sessions usable past the original attachment expiry. A renewal
/// failure is retried shortly; once the lease actually expires the task stops
/// and operation-level lease validation reports the expiry.
pub(super) async fn renew_lease_task(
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

pub(super) fn validate_lease(lease: &AttachmentLease) -> Result<(), CommandError> {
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

pub(super) fn deadline_unix_ms(timeout: Duration) -> i64 {
    let deadline = SystemTime::now()
        .checked_add(timeout)
        .unwrap_or(SystemTime::now());
    deadline
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}
