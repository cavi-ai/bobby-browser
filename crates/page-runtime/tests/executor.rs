use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration as StdDuration;

use async_trait::async_trait;
use checkpoint_store::CheckpointStore;
use jiff::SignedDuration as Duration;
use tokio::sync::Mutex;
use types::{
    AttemptId, CheckpointId, ClickCommand, ClickModifier, CommandClass, CommandEnvelope,
    CommandError, CommandId, CommandOutcome, CommandPhase, ControlAction, ControlActionCommand,
    ControlActionEvidence, DownloadUrlCommand, ErrorCode, ErrorLayer, Evidence, ExecutionPath,
    ExecutionReason, FollowIntent, FormControlOperation, FormControlState, FormControlTarget,
    FormControlValidity, InspectCommand, IntentCommand, IntentHints, NavigateCommand, PageEvidence,
    PageId, PrimitiveCommand, RuntimeCommand, SessionId, SubmitAndVerifyIntent, TargetSpec,
    TextMatch, TypeTextCommand, UploadAndConfirmCommand, UploadFilesCommand, WaitCondition,
    WaitForCommand, WaitUntil, WorkerId, WorkflowCheckpoint, WorkflowId,
};
use worker_pool::{BrowserWorker, WorkerFactory, WorkerPool};
use workflow_journal::{
    CommandJournal, JournalError, JournalRecord, JournalScan, JsonlJournal, PreparedResult,
};

const WAIT_TIMEOUT_CANARY: &str = "synthetic-wait-log-canary";

#[derive(Clone, Copy)]
enum DriverMode {
    CookieOnly,
    Succeed,
    FailInspect,
    SlowInspect,
    InspectMismatch,
    FailNavigate,
    FailClick,
    ClickTargetNotFound,
    WaitTimeout,
    TargetDetached,
    DeadOnOpen,
    StateConflict,
    StateConflictOnce,
    CommitFail,
    CommitPause,
    /// First launch's page commands fail with a dead-browser error;
    /// replacements are healthy. Exercises command-path revival.
    DeadWorkerCommands,
    /// First command fails with a dead-browser error, but the worker's
    /// process is still alive, so the reattach path reconnects and the
    /// replayed command succeeds without any relaunch.
    TransportResetReattaches,
    /// The command fails with the exact page-missing error a closed popup
    /// produces (not a transport-death message), and the worker's process
    /// is alive, so reattach succeeds trivially -- but `list_pages` reports
    /// the page gone, because it is: reattaching a live connection cannot
    /// resurrect a closed tab.
    TransportResetReattachesPageClosed,
    /// Inspect reports a prefilled value with the typed text appended,
    /// simulating `clear_first: false` into a non-empty field.
    AppendPrefill,
    /// Inspect reports a phone number an input mask reformatted.
    MaskedPhone,
    /// The first attempt at the exercised command fails with a
    /// closed-session-shaped message (matching
    /// `worker_pool::is_dead_worker_error`), but the browser process and the
    /// page are both still alive: `list_pages` on the CURRENT lease (no
    /// reconnect) lists the page, and a retried Replayable command succeeds
    /// on that same lease.
    TransientTargetLoss,
    /// Same closed-session-shaped first failure, but `list_pages` on the
    /// CURRENT lease (no reconnect) proves the page itself is gone: this
    /// must fail permanently without ever probing `reconnect_live_process`.
    TransientTargetLossPageClosed,
}

struct RecordingJournal {
    events: Arc<Mutex<Vec<String>>>,
    fail_on: Option<CommandPhase>,
    pause_on: Option<CommandPhase>,
    paused: Arc<tokio::sync::Notify>,
    resume: Arc<tokio::sync::Notify>,
}

struct RecordingPhaseObserver(Arc<Mutex<Vec<CommandPhase>>>);

#[async_trait]
impl page_runtime::ExecutionPhaseObserver for RecordingPhaseObserver {
    async fn durable_phase_reached(&self, phase: CommandPhase) {
        self.0.lock().await.push(phase);
    }
}

struct RecoveryJournal {
    records: Vec<JournalRecord>,
}

struct DurablePausingJournal {
    inner: JsonlJournal,
    paused: Arc<tokio::sync::Notify>,
    resume: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl CommandJournal for DurablePausingJournal {
    async fn append(&self, record: JournalRecord) -> Result<(), JournalError> {
        let phase = record.phase;
        self.inner.append(record).await?;
        if phase == CommandPhase::ResultPrepared {
            self.paused.notify_one();
            self.resume.notified().await;
        }
        Ok(())
    }

    async fn history(&self, id: CommandId) -> Result<JournalScan, JournalError> {
        self.inner.history(id).await
    }
}

#[async_trait]
impl CommandJournal for RecoveryJournal {
    async fn append(&self, _: JournalRecord) -> Result<(), JournalError> {
        Ok(())
    }
    async fn history(&self, _: CommandId) -> Result<JournalScan, JournalError> {
        Ok(JournalScan {
            records: self.records.clone(),
            torn_tail: false,
            incompatible_records: 0,
        })
    }
}

#[async_trait]
impl CommandJournal for RecordingJournal {
    async fn append(&self, record: JournalRecord) -> Result<(), JournalError> {
        if self.fail_on == Some(record.phase) {
            return Err(std::io::Error::other("injected journal failure").into());
        }
        self.events
            .lock()
            .await
            .push(format!("journal:{:?}", record.phase).to_lowercase());
        if self.pause_on == Some(record.phase) {
            self.paused.notify_one();
            self.resume.notified().await;
        }
        Ok(())
    }

    async fn history(&self, _: CommandId) -> Result<JournalScan, JournalError> {
        Ok(JournalScan::default())
    }
}

struct FakeWorker {
    id: WorkerId,
    profile: PathBuf,
    events: Arc<Mutex<Vec<String>>>,
    mode: DriverMode,
    reattached: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Page id captured from `open_page`, for `list_pages` to echo back as
    /// evidence that the page is still (or is no longer) listed.
    known_page: Arc<Mutex<Option<PageId>>>,
    /// One-shot "already failed once" marker for `TransientTargetLoss*`:
    /// distinct from `reattached` because these modes never call
    /// `reconnect_live_process`.
    probed_once: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

#[async_trait]
impl BrowserWorker for FakeWorker {
    fn worker_id(&self) -> WorkerId {
        self.id.clone()
    }

    fn profile_dir(&self) -> &Path {
        &self.profile
    }

    async fn reconnect_live_process(&self) -> Result<Vec<Evidence>, CommandError> {
        if !matches!(
            self.mode,
            DriverMode::TransportResetReattaches | DriverMode::TransportResetReattachesPageClosed
        ) {
            return Err(CommandError {
                code: ErrorCode::BrowserCommandFailed,
                message: "reattach failed: browser process exited (unknown)".into(),
                layer: ErrorLayer::Driver,
                retryable: false,
            });
        }
        self.reattached
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.events.lock().await.push("browser:reattach".into());
        Ok(Vec::new())
    }

    async fn close(&self) -> Result<(), CommandError> {
        Ok(())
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

    fn web_state(&self) -> Option<&dyn worker_pool::WebStateEngine> {
        Some(self)
    }

    fn wait_provider(&self) -> Option<&dyn worker_pool::WaitProvider> {
        Some(self)
    }
}

#[async_trait]
impl worker_pool::TabsEngine for FakeWorker {
    async fn list_pages(&self, _: &types::ListPagesCommand) -> Result<Vec<Evidence>, CommandError> {
        if matches!(self.mode, DriverMode::TransportResetReattachesPageClosed) {
            // Before reattach the transport is genuinely broken, same as
            // every other call below -- only a reattached connection can
            // truthfully report the page is gone.
            if !self.reattached.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(driver_failure());
            }
            return Ok(vec![Evidence::Pages { pages: Vec::new() }]);
        }
        if matches!(self.mode, DriverMode::TransientTargetLoss) {
            let known = self.known_page.lock().await.clone();
            return Ok(vec![Evidence::Pages {
                pages: known
                    .into_iter()
                    .map(|page_id| PageEvidence {
                        page_id,
                        url: "https://example.test/".into(),
                        title: "Fixture".into(),
                    })
                    .collect(),
            }]);
        }
        if matches!(self.mode, DriverMode::TransientTargetLossPageClosed) {
            return Ok(vec![Evidence::Pages { pages: Vec::new() }]);
        }
        Err(driver_failure())
    }

    async fn open_page(&self, page_id: PageId) -> Result<(), CommandError> {
        if matches!(self.mode, DriverMode::DeadOnOpen) {
            return Err(CommandError {
                code: ErrorCode::BrowserCommandFailed,
                message: "send failed because receiver is gone".into(),
                layer: ErrorLayer::Driver,
                retryable: true,
            });
        }
        *self.known_page.lock().await = Some(page_id);
        Ok(())
    }
}

#[async_trait]
impl worker_pool::NavigationEngine for FakeWorker {
    async fn navigate(
        &self,
        _: &PageId,
        command: &NavigateCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        self.events.lock().await.push("browser:navigate".into());
        if matches!(self.mode, DriverMode::FailNavigate) {
            return Err(driver_failure());
        }
        Ok(vec![Evidence::Navigation {
            url: command.url.clone(),
            title: "Fixture".into(),
        }])
    }
}

#[async_trait]
impl worker_pool::ObservationEngine for FakeWorker {
    async fn form_snapshot(
        &self,
        _: &PageId,
        _: Option<u32>,
    ) -> Result<Vec<Evidence>, CommandError> {
        if matches!(self.mode, DriverMode::FailInspect) {
            return Err(driver_failure());
        }
        Err(CommandError {
            code: ErrorCode::InvalidRequest,
            message: "fixture has no form snapshot".into(),
            layer: ErrorLayer::Driver,
            retryable: false,
        })
    }

    async fn inspect(
        &self,
        _: &PageId,
        command: &InspectCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        self.events.lock().await.push("browser:inspect".into());
        if matches!(self.mode, DriverMode::DeadWorkerCommands)
            || (matches!(self.mode, DriverMode::TransportResetReattaches)
                && !self.reattached.load(std::sync::atomic::Ordering::SeqCst))
        {
            return Err(CommandError {
                code: ErrorCode::BrowserCommandFailed,
                message: "send failed because receiver is gone".into(),
                layer: ErrorLayer::Driver,
                retryable: true,
            });
        }
        if matches!(self.mode, DriverMode::SlowInspect) {
            tokio::time::sleep(StdDuration::from_secs(30)).await;
        }
        if matches!(self.mode, DriverMode::InspectMismatch) {
            return Ok(vec![Evidence::Inspection {
                selector: command.selector.clone(),
                url: "https://example.test/".into(),
                title: "Fixture".into(),
                text: "not-the-typed-value".into(),
                html: None,
                truncated: false,
            }]);
        }
        if matches!(self.mode, DriverMode::AppendPrefill) {
            return Ok(vec![Evidence::Inspection {
                selector: command.selector.clone(),
                url: "https://example.test/".into(),
                title: "Fixture".into(),
                text: "prefilledx".into(),
                html: None,
                truncated: false,
            }]);
        }
        if matches!(self.mode, DriverMode::MaskedPhone) {
            return Ok(vec![Evidence::Inspection {
                selector: command.selector.clone(),
                url: "https://example.test/".into(),
                title: "Fixture".into(),
                text: "(555) 010-0199".into(),
                html: None,
                truncated: false,
            }]);
        }
        if matches!(self.mode, DriverMode::FailInspect) {
            return Err(driver_failure());
        }
        let text = if command.selector.as_deref() == Some("select[aria-label='Plan']")
            && self
                .events
                .lock()
                .await
                .iter()
                .any(|event| event == "browser:type_text")
        {
            "pro"
        } else {
            command.selector.as_deref().map_or("page", |_| "Ada")
        };
        Ok(vec![Evidence::Inspection {
            selector: command.selector.clone(),
            url: "https://example.test/".into(),
            title: "Fixture".into(),
            text: text.into(),
            html: None,
            truncated: false,
        }])
    }

    async fn collect_candidates(
        &self,
        _: &PageId,
        target: &TargetSpec,
    ) -> Result<Vec<dom_engine::Candidate>, CommandError> {
        self.events
            .lock()
            .await
            .push("browser:collect_candidates".into());
        let name = target
            .accessible_name
            .clone()
            .or_else(|| match &target.text {
                Some(TextMatch::Contains(text) | TextMatch::Exact(text)) => Some(text.clone()),
                _ => None,
            })
            .unwrap_or_else(|| "Submit".into());
        Ok(vec![dom_engine::Candidate {
            id: "submit".into(),
            css: Some("#submit".into()),
            tag: None,
            test_id: None,
            role: target.role.clone().or_else(|| Some("button".into())),
            name: Some(name.clone()),
            label: None,
            text: name,
            attributes: Default::default(),
            state: dom_engine::CandidateState {
                attached: true,
                visible: true,
                enabled: true,
            },
            frame_path: Vec::new(),
        }])
    }
}

#[async_trait]
impl worker_pool::InputEngine for FakeWorker {
    async fn click(
        &self,
        _: &PageId,
        command: &ClickCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        self.events.lock().await.push("browser:click".into());
        if matches!(self.mode, DriverMode::DeadWorkerCommands)
            || (matches!(self.mode, DriverMode::TransportResetReattaches)
                && !self.reattached.load(std::sync::atomic::Ordering::SeqCst))
        {
            return Err(CommandError {
                code: ErrorCode::BrowserCommandFailed,
                message: "send failed because receiver is gone".into(),
                layer: ErrorLayer::Driver,
                retryable: true,
            });
        }
        if matches!(self.mode, DriverMode::FailClick) {
            return Err(driver_failure());
        }
        if matches!(self.mode, DriverMode::ClickTargetNotFound) {
            return Err(CommandError {
                code: ErrorCode::TargetNotFound,
                message: "no target candidate matched".into(),
                layer: ErrorLayer::Driver,
                retryable: false,
            });
        }
        if matches!(self.mode, DriverMode::TargetDetached) {
            return Err(CommandError {
                code: ErrorCode::TargetDetached,
                message: "the browser target is gone (crashed or closed); re-list pages or recover the session before retrying".into(),
                layer: ErrorLayer::Driver,
                retryable: true,
            });
        }
        if matches!(self.mode, DriverMode::TransientTargetLoss) {
            // A mutating command never retries on this path, so this must
            // be the only call.
            return Err(CommandError {
                code: ErrorCode::BrowserCommandFailed,
                message: "receiver is gone".into(),
                layer: ErrorLayer::Driver,
                retryable: true,
            });
        }
        if matches!(self.mode, DriverMode::TransientTargetLossPageClosed) {
            return Err(CommandError {
                code: ErrorCode::BrowserCommandFailed,
                message: "receiver is gone".into(),
                layer: ErrorLayer::Driver,
                retryable: false,
            });
        }
        Ok(vec![Evidence::Element {
            selector: command.selector.clone(),
            text: None,
        }])
    }

    async fn type_text(
        &self,
        _: &PageId,
        command: &TypeTextCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        self.events.lock().await.push("browser:type_text".into());
        if matches!(self.mode, DriverMode::TransportResetReattachesPageClosed) {
            return Err(CommandError {
                code: ErrorCode::NotFound,
                message: "browser page is not open".into(),
                layer: ErrorLayer::Driver,
                retryable: false,
            });
        }
        if matches!(self.mode, DriverMode::DeadWorkerCommands)
            || (matches!(self.mode, DriverMode::TransportResetReattaches)
                && !self.reattached.load(std::sync::atomic::Ordering::SeqCst))
        {
            return Err(CommandError {
                code: ErrorCode::BrowserCommandFailed,
                message: "send failed because receiver is gone".into(),
                layer: ErrorLayer::Driver,
                retryable: true,
            });
        }
        Ok(vec![Evidence::Element {
            selector: command.selector.clone(),
            text: Some(command.value.clone()),
        }])
    }

    async fn control_action(
        &self,
        _: &PageId,
        command: &ControlActionCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        self.events
            .lock()
            .await
            .push("browser:control_action".into());
        if matches!(self.mode, DriverMode::DeadWorkerCommands)
            || (matches!(self.mode, DriverMode::TransportResetReattaches)
                && !self.reattached.load(std::sync::atomic::Ordering::SeqCst))
        {
            return Err(CommandError {
                code: ErrorCode::BrowserCommandFailed,
                message: "send failed because receiver is gone".into(),
                layer: ErrorLayer::Driver,
                retryable: true,
            });
        }
        let (operation, state) = match &command.action {
            ControlAction::SelectMany { values } => (
                FormControlOperation::SelectMany,
                FormControlState::Selection {
                    values: values.clone(),
                },
            ),
            ControlAction::Clear => (FormControlOperation::Clear, FormControlState::Empty),
            _ => return Err(driver_failure()),
        };
        Ok(vec![Evidence::ControlAction {
            action: ControlActionEvidence {
                operation,
                target: command.target.clone(),
                state,
                validity: FormControlValidity {
                    will_validate: true,
                    valid: true,
                    flags: Vec::new(),
                    message: None,
                    described_by: Vec::new(),
                },
                node_replaced: false,
                revealed_controls: Vec::new(),
            },
        }])
    }

    async fn upload_files(
        &self,
        _: &PageId,
        command: &UploadFilesCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        self.events.lock().await.push("browser:upload_files".into());
        Ok(vec![Evidence::Upload {
            selector: command.selector.clone(),
            paths: command.paths.clone(),
            sha256: Vec::new(),
        }])
    }
}

#[async_trait]
impl worker_pool::WebStateEngine for FakeWorker {
    async fn get_cookies(
        &self,
        _: &PageId,
        _: &types::GetCookiesCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        Ok(vec![])
    }

    fn supports_http_state(&self) -> bool {
        !matches!(self.mode, DriverMode::CookieOnly)
    }

    async fn http_state(
        &self,
        _: &PageId,
    ) -> Result<network_engine::state::HttpStateSnapshot, CommandError> {
        self.events.lock().await.push("http:state".into());
        Ok(network_engine::state::HttpStateSnapshot {
            version: 7,
            current_url: self
                .events
                .lock()
                .await
                .iter()
                .find_map(|event| event.strip_prefix("url:").map(str::to_owned))
                .unwrap_or_else(|| "https://example.test/".into()),
            cookies: Vec::new(),
            cache_validators: Default::default(),
            user_agent: "test".into(),
            language: "en".into(),
        })
    }

    async fn commit_http_state(
        &self,
        _: &PageId,
        _: u64,
        _: network_engine::state::ResponseStateDelta,
    ) -> Result<(), CommandError> {
        self.events.lock().await.push("http:commit".into());
        if matches!(self.mode, DriverMode::CommitPause) {
            std::future::pending::<()>().await;
        }
        if matches!(self.mode, DriverMode::CommitFail) {
            return Err(CommandError {
                code: ErrorCode::BrowserCommandFailed,
                message: "injected state commit failure".into(),
                layer: ErrorLayer::Driver,
                retryable: false,
            });
        }
        let commits = self
            .events
            .lock()
            .await
            .iter()
            .filter(|event| *event == "http:commit")
            .count();
        if matches!(self.mode, DriverMode::StateConflict)
            || (matches!(self.mode, DriverMode::StateConflictOnce) && commits == 1)
        {
            Err(CommandError {
                code: ErrorCode::HttpStateConflict,
                message: "injected conflict".into(),
                layer: ErrorLayer::Driver,
                retryable: true,
            })
        } else {
            Ok(())
        }
    }
}
impl FakeWorker {
    async fn observe_wait(
        &self,
        condition: &types::WaitCondition,
    ) -> Result<worker_pool::wait::WaitObservation, CommandError> {
        self.events.lock().await.push("browser:wait_for".into());
        if matches!(self.mode, DriverMode::DeadWorkerCommands)
            || (matches!(self.mode, DriverMode::TransportResetReattaches)
                && !self.reattached.load(std::sync::atomic::Ordering::SeqCst))
        {
            return Err(CommandError {
                code: ErrorCode::BrowserCommandFailed,
                message: "send failed because receiver is gone".into(),
                layer: ErrorLayer::Driver,
                retryable: true,
            });
        }
        if matches!(
            self.mode,
            DriverMode::TransientTargetLoss | DriverMode::TransientTargetLossPageClosed
        ) && !self
            .probed_once
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            // First attempt only: the same-lease retry (or, for
            // TransientTargetLossPageClosed, the permanent failure) must
            // never reach a second call.
            return Err(CommandError {
                code: ErrorCode::BrowserCommandFailed,
                message: "receiver is gone".into(),
                layer: ErrorLayer::Driver,
                retryable: true,
            });
        }
        if matches!(self.mode, DriverMode::WaitTimeout) {
            return Ok(worker_pool::wait::WaitObservation::Text(vec![
                WAIT_TIMEOUT_CANARY.into(),
            ]));
        }
        Ok(fake_wait_observation(condition))
    }
}

impl worker_pool::WaitProvider for FakeWorker {
    fn observer<'a>(
        &'a self,
        _page_id: &'a types::PageId,
    ) -> Box<dyn worker_pool::wait::WaitObserver + 'a> {
        Box::new(FakeWorkerWaitObserver(self))
    }
}
struct FakeWorkerWaitObserver<'a>(&'a FakeWorker);
#[async_trait]
impl worker_pool::wait::WaitObserver for FakeWorkerWaitObserver<'_> {
    async fn observe(
        &self,
        condition: &types::WaitCondition,
    ) -> Result<worker_pool::wait::WaitObservation, types::CommandError> {
        self.0.observe_wait(condition).await
    }
}

#[tokio::test]
async fn upload_and_confirm_returns_upload_and_confirmation_evidence() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let journal = Arc::new(RecordingJournal {
        events: events.clone(),
        fail_on: None,
        pause_on: None,
        paused: Arc::new(tokio::sync::Notify::new()),
        resume: Arc::new(tokio::sync::Notify::new()),
    });
    let workers = Arc::new(WorkerPool::new(
        1,
        Arc::new(FakeFactory {
            events: events.clone(),
            mode: DriverMode::Succeed,
            launches: Default::default(),
        }),
    ));
    let root = tempfile::tempdir().unwrap();
    let store = CheckpointStore::open(root.path()).await.unwrap();
    let runtime = page_runtime::PageRuntime::new_with_checkpoints(journal, workers, store.clone());
    let session = SessionId::new();
    let page = runtime.open_browser(session.clone()).await.unwrap();
    let request = envelope(
        session.clone(),
        page.id.clone(),
        PrimitiveCommand::UploadAndConfirm(UploadAndConfirmCommand {
            upload: UploadFilesCommand {
                selector: "#resume".into(),
                target: None,
                paths: vec!["/uploads/resume.pdf".into()],
            },
            expected_state: WaitForCommand {
                condition: WaitCondition::Text {
                    matcher: TextMatch::Contains("Upload complete".into()),
                    target: Box::new(TargetSpec::default()),
                },
                timeout_ms: 5_000,
            },
        }),
    );
    store
        .save(&WorkflowCheckpoint {
            schema_version: WorkflowCheckpoint::SCHEMA_VERSION,
            checkpoint_id: CheckpointId::new(),
            workflow_id: request.workflow_id.clone(),
            attempt_id: request.attempt_id.clone(),
            session_id: session,
            page_id: page.id,
            restart_url: "https://example.test/".into(),
            current_url: "https://example.test/".into(),
            cursor: None,
            boundary_command_id: Some(request.command_id.clone()),
            recovery_class: CommandClass::Boundary,
            invariants: Vec::new(),
            replayable_inputs: Vec::new(),
            evidence: Vec::new(),
            recovery_history: Vec::new(),
            recovery_receipts: Vec::new(),
            created_at: types::WireTimestamp::now(),
        })
        .await
        .unwrap();

    let outcome = runtime.execute(request).await;
    let CommandOutcome::Completed { evidence, .. } = outcome else {
        panic!("unexpected outcome: {outcome:?}");
    };
    assert!(evidence
        .iter()
        .any(|item| matches!(item, Evidence::Upload { .. })));
    assert!(evidence
        .iter()
        .any(|item| matches!(item, Evidence::Wait { .. })));
    let observed = events.lock().await.clone();
    let upload = observed
        .iter()
        .position(|event| event == "browser:upload_files")
        .unwrap();
    // The first wait is for the upload target to be on the page; the
    // confirmation wait is the last one and follows the upload.
    let target_wait = observed
        .iter()
        .position(|event| event == "browser:wait_for")
        .unwrap();
    let confirmation_wait = observed
        .iter()
        .rposition(|event| event == "browser:wait_for")
        .unwrap();
    assert!(target_wait < upload);
    assert!(upload < confirmation_wait);
}

async fn adaptive_runtime(
    mode: DriverMode,
) -> (
    page_runtime::PageRuntime,
    SessionId,
    PageId,
    Arc<Mutex<Vec<String>>>,
    tempfile::TempDir,
) {
    adaptive_runtime_with_failure(mode, None).await
}

async fn adaptive_runtime_with_failure(
    mode: DriverMode,
    fail_on: Option<CommandPhase>,
) -> (
    page_runtime::PageRuntime,
    SessionId,
    PageId,
    Arc<Mutex<Vec<String>>>,
    tempfile::TempDir,
) {
    let events = Arc::new(Mutex::new(Vec::new()));
    let journal = Arc::new(RecordingJournal {
        events: events.clone(),
        fail_on,
        pause_on: None,
        paused: Arc::new(tokio::sync::Notify::new()),
        resume: Arc::new(tokio::sync::Notify::new()),
    });
    let workers = Arc::new(WorkerPool::new(
        1,
        Arc::new(FakeFactory {
            events: events.clone(),
            mode,
            launches: Default::default(),
        }),
    ));
    let root = tempfile::tempdir().unwrap();
    let network = network_engine::NetworkPolicy {
        allow_loopback: true,
        ..Default::default()
    };
    let adaptive = page_runtime::AdaptivePageEngine::new(
        network_engine::EligibilityPolicy::new(network.clone()),
        network_engine::DirectHttpExecutor::new(network.clone()),
        artifact_store::ArtifactStore::new(root.path(), network.max_download_bytes, 16_384),
        network,
    )
    .with_downloads_root(root.path().join("downloads"));
    let runtime = page_runtime::PageRuntime::new_adaptive(journal, workers, None, adaptive);
    let session = SessionId::new();
    let page = runtime.open_browser(session.clone()).await.unwrap();
    (runtime, session, page.id, events, root)
}

async fn adaptive_runtime_paused(
    phase: CommandPhase,
) -> (
    page_runtime::PageRuntime,
    SessionId,
    PageId,
    Arc<Mutex<Vec<String>>>,
    tempfile::TempDir,
    Arc<tokio::sync::Notify>,
    Arc<tokio::sync::Notify>,
) {
    let events = Arc::new(Mutex::new(Vec::new()));
    let paused = Arc::new(tokio::sync::Notify::new());
    let resume = Arc::new(tokio::sync::Notify::new());
    let journal = Arc::new(RecordingJournal {
        events: events.clone(),
        fail_on: None,
        pause_on: Some(phase),
        paused: paused.clone(),
        resume: resume.clone(),
    });
    let workers = Arc::new(WorkerPool::new(
        1,
        Arc::new(FakeFactory {
            events: events.clone(),
            mode: DriverMode::Succeed,
            launches: Default::default(),
        }),
    ));
    let root = tempfile::tempdir().unwrap();
    let network = network_engine::NetworkPolicy {
        allow_loopback: true,
        ..Default::default()
    };
    let adaptive = page_runtime::AdaptivePageEngine::new(
        network_engine::EligibilityPolicy::new(network.clone()),
        network_engine::DirectHttpExecutor::new(network.clone()),
        artifact_store::ArtifactStore::new(root.path(), network.max_download_bytes, 16_384),
        network,
    )
    .with_downloads_root(root.path().join("downloads"));
    let runtime = page_runtime::PageRuntime::new_adaptive(journal, workers, None, adaptive);
    let session = SessionId::new();
    let page = runtime.open_browser(session.clone()).await.unwrap();
    (runtime, session, page.id, events, root, paused, resume)
}

async fn http_fixture(body: &'static str, content_type: &'static str) -> String {
    http_fixture_with_header(body, content_type, None).await
}

async fn http_fixture_with_header(
    body: &'static str,
    content_type: &'static str,
    header: Option<&'static str>,
) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        // Serve every connection: a test may fetch the fixture several times.
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let mut request = [0; 2048];
            if socket.read(&mut request).await.is_err() {
                continue;
            }
            let extra = header
                .map(|header| format!("{header}\r\n"))
                .unwrap_or_default();
            let response = format!("HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            if socket.write_all(response.as_bytes()).await.is_err() {
                continue;
            }
        }
    });
    format!("http://{address}/")
}

async fn counted_http_fixture() -> (String, Arc<std::sync::atomic::AtomicUsize>) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let requests = Arc::new(AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let observed = requests.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let mut request = [0; 2048];
            if socket.read(&mut request).await.is_err() {
                continue;
            }
            observed.fetch_add(1, Ordering::SeqCst);
            let response = "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 7\r\nConnection: close\r\n\r\nprivate";
            let _ = socket.write_all(response.as_bytes()).await;
        }
    });
    (format!("http://{address}/"), requests)
}

fn completed_evidence(outcome: CommandOutcome) -> Vec<Evidence> {
    match outcome {
        CommandOutcome::Completed { evidence, .. } => evidence,
        other => panic!("unexpected outcome: {other:?}"),
    }
}

fn assert_one_lifecycle(events: &[String]) {
    for phase in [
        "accepted",
        "prepared",
        "executing",
        "verifying",
        "completed",
    ] {
        assert_eq!(
            events
                .iter()
                .filter(|event| event.as_str() == format!("journal:{phase}"))
                .count(),
            1
        );
    }
}

async fn assert_single_download_readable(root: &Path, session: &SessionId, expected: &[u8]) {
    let mut entries = std::fs::read_dir(root.join(session.0.to_string())).unwrap();
    let entry = entries.next().expect("one durable artifact").unwrap();
    assert!(entries.next().is_none(), "expected exactly one artifact");
    let artifact_id = entry.file_name().to_string_lossy().into_owned();
    let store = artifact_store::ArtifactStore::new(root, 1024 * 1024, 16_384);
    assert_eq!(store.get(session, &artifact_id).await.unwrap(), expected);
}

struct FakeFactory {
    events: Arc<Mutex<Vec<String>>>,
    mode: DriverMode,
    launches: Arc<std::sync::atomic::AtomicUsize>,
}

struct DeadThenFailFactory {
    events: Arc<Mutex<Vec<String>>>,
    launches: std::sync::atomic::AtomicUsize,
}

#[async_trait]
impl WorkerFactory for DeadThenFailFactory {
    async fn launch(&self, _: &SessionId) -> Result<Arc<dyn BrowserWorker>, CommandError> {
        if self
            .launches
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            == 0
        {
            return Ok(Arc::new(FakeWorker {
                id: WorkerId::new(),
                profile: PathBuf::from("/tmp/dead-then-fail-profile"),
                events: self.events.clone(),
                mode: DriverMode::DeadOnOpen,
                reattached: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
                known_page: Arc::new(Mutex::new(None)),
                probed_once: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            }));
        }
        Err(CommandError {
            code: ErrorCode::BrowserLaunchFailed,
            message: "injected replacement launch failure".into(),
            layer: ErrorLayer::Driver,
            retryable: true,
        })
    }
}

#[async_trait]
impl WorkerFactory for FakeFactory {
    async fn launch(&self, _: &SessionId) -> Result<Arc<dyn BrowserWorker>, CommandError> {
        let launch = self
            .launches
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        // DeadOnOpen/DeadWorkerCommands: only the first launch is dead;
        // replacements are healthy, so a revived session can open pages again.
        let mode = if matches!(
            self.mode,
            DriverMode::DeadOnOpen | DriverMode::DeadWorkerCommands
        ) && launch > 0
        {
            DriverMode::Succeed
        } else {
            self.mode
        };
        Ok(Arc::new(FakeWorker {
            id: WorkerId::new(),
            profile: PathBuf::from("/tmp/fake-profile"),
            events: self.events.clone(),
            mode,
            reattached: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            known_page: Arc::new(Mutex::new(None)),
            probed_once: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }))
    }
}

async fn runtime(
    mode: DriverMode,
    fail_on: Option<CommandPhase>,
) -> (
    page_runtime::PageRuntime,
    SessionId,
    PageId,
    Arc<Mutex<Vec<String>>>,
) {
    let events = Arc::new(Mutex::new(Vec::new()));
    let journal = Arc::new(RecordingJournal {
        events: events.clone(),
        fail_on,
        pause_on: None,
        paused: Arc::new(tokio::sync::Notify::new()),
        resume: Arc::new(tokio::sync::Notify::new()),
    });
    let workers = Arc::new(WorkerPool::new(
        8,
        Arc::new(FakeFactory {
            events: events.clone(),
            mode,
            launches: Default::default(),
        }),
    ));
    let runtime = page_runtime::PageRuntime::new(journal, workers);
    let session = SessionId::new();
    let page = runtime.open_browser(session.clone()).await.unwrap();
    (runtime, session, page.id, events)
}

fn envelope(session: SessionId, page: PageId, command: PrimitiveCommand) -> CommandEnvelope {
    CommandEnvelope {
        schema_version: CommandEnvelope::SCHEMA_VERSION,
        command_id: CommandId::new(),
        workflow_id: WorkflowId::new(),
        attempt_id: AttemptId::new(),
        session_id: session,
        page_id: Some(page),
        deadline: types::WireTimestamp::now() + Duration::from_mins(1),
        command: RuntimeCommand::Primitive(command),
    }
}

fn intent_envelope(session: SessionId, page: PageId, command: IntentCommand) -> CommandEnvelope {
    CommandEnvelope {
        schema_version: CommandEnvelope::SCHEMA_VERSION,
        command_id: CommandId::new(),
        workflow_id: WorkflowId::new(),
        attempt_id: AttemptId::new(),
        session_id: session,
        page_id: Some(page),
        deadline: types::WireTimestamp::now() + Duration::from_mins(1),
        command: RuntimeCommand::Intent(command),
    }
}

#[tokio::test]
async fn complete_form_gathers_each_present_field_once_in_action_order() {
    let (runtime, session, page, events) = runtime(DriverMode::Succeed, None).await;
    let fields = ["Given name", "Family name"]
        .into_iter()
        .map(|name| types::CompleteFormField {
            name: name.into(),
            purpose: name.into(),
            hints: IntentHints {
                role: Some("textbox".into()),
                ..IntentHints::default()
            },
            value: ControlAction::Clear,
            revealed_by: None,
        })
        .collect();
    let request = intent_envelope(
        session,
        page,
        IntentCommand::CompleteForm(types::CompleteFormIntent {
            purpose: "Clear name fields".into(),
            fields,
        }),
    );
    let outcome = runtime.execute(request).await;
    assert!(
        matches!(outcome, CommandOutcome::Completed { .. }),
        "{outcome:?}"
    );

    let observed = events.lock().await;
    let actions: Vec<_> = observed
        .iter()
        .map(String::as_str)
        .filter(|event| {
            matches!(
                *event,
                "browser:collect_candidates" | "browser:control_action"
            )
        })
        .collect();
    assert_eq!(
        actions,
        [
            "browser:collect_candidates",
            "browser:control_action",
            "browser:collect_candidates",
            "browser:control_action",
        ],
    );
}

fn navigate() -> PrimitiveCommand {
    PrimitiveCommand::Navigate(NavigateCommand {
        url: "https://example.test/".into(),
        wait_until: WaitUntil::Interactive,
        timeout_ms: 1_000,
    })
}

fn form_control_target(role: &str, accessible_name: &str) -> FormControlTarget {
    FormControlTarget {
        attributes: Default::default(),
        role: role.into(),
        accessible_name: accessible_name.into(),
        ordinal: None,
        frame_path: Vec::new(),
        shadow_path: Vec::new(),
    }
}

fn driver_failure() -> CommandError {
    CommandError {
        code: ErrorCode::BrowserCommandFailed,
        message: "injected driver failure".into(),
        layer: ErrorLayer::Driver,
        retryable: true,
    }
}

#[tokio::test]
async fn missing_registered_page_is_not_found_while_other_page_validation_stays_invalid_request() {
    let (runtime, session, page, _) = runtime(DriverMode::Succeed, None).await;

    let missing = runtime
        .execute(envelope(session.clone(), PageId::new(), navigate()))
        .await;
    assert!(matches!(
        missing,
        CommandOutcome::Failed { error, .. }
            if error.code == ErrorCode::NotFound
                && error.layer == ErrorLayer::Workflow
                && !error.retryable
    ));

    let wrong_session = runtime
        .execute(envelope(SessionId::new(), page.clone(), navigate()))
        .await;
    assert!(matches!(
        wrong_session,
        CommandOutcome::Failed { error, .. }
            if error.code == ErrorCode::InvalidRequest
    ));

    let mut missing_page_id = envelope(session, page, navigate());
    missing_page_id.page_id = None;
    let missing_page_id = runtime.execute(missing_page_id).await;
    assert!(matches!(
        missing_page_id,
        CommandOutcome::Failed { error, .. }
            if error.code == ErrorCode::InvalidRequest
    ));
}

#[tokio::test]
async fn duplicate_click_modifiers_fail_before_browser_execution() {
    let (runtime, session, page, events) = runtime(DriverMode::Succeed, None).await;
    let outcome = runtime
        .execute(envelope(
            session,
            page,
            PrimitiveCommand::Click(ClickCommand {
                selector: "#range-end".into(),
                target: None,
                boundary: false,
                expected_url: None,
                modifiers: vec![ClickModifier::Shift, ClickModifier::Shift],
            }),
        ))
        .await;

    assert!(matches!(
        outcome,
        CommandOutcome::Failed { error, .. }
            if error.code == ErrorCode::InvalidRequest
                && error.message == "click modifiers must be unique"
    ));
    assert!(
        !events
            .lock()
            .await
            .iter()
            .any(|event| event == "browser:click"),
        "invalid modifiers must fail before browser execution"
    );
}

#[tokio::test]
async fn raw_css_select_type_text_verifies_the_exact_option_value() {
    let (runtime, session, page, events) = runtime(DriverMode::Succeed, None).await;
    let outcome = runtime
        .execute(envelope(
            session,
            page,
            PrimitiveCommand::TypeText(TypeTextCommand {
                selector: "select[aria-label='Plan']".into(),
                target: None,
                value: "pro".into(),
                clear_first: true,
                expected_url: None,
            }),
        ))
        .await;

    assert!(matches!(outcome, CommandOutcome::Completed { .. }));
    let events = events.lock().await;
    assert!(events.contains(&"browser:type_text".to_string()));
    assert!(events.contains(&"browser:inspect".to_string()));
}

#[tokio::test]
async fn prepares_durably_before_touching_browser() {
    let (runtime, session, page, events) = runtime(DriverMode::Succeed, None).await;
    let outcome = runtime.execute(envelope(session, page, navigate())).await;
    assert!(matches!(outcome, CommandOutcome::Completed { .. }));
    assert_eq!(
        &*events.lock().await,
        &[
            "journal:accepted",
            "journal:prepared",
            "journal:executing",
            "browser:navigate",
            "journal:verifying",
            "journal:completed",
        ]
    );
}

#[tokio::test]
async fn production_phase_observer_fires_only_after_each_durable_lifecycle_append() {
    let (runtime, session, page, events) = runtime(DriverMode::Succeed, None).await;
    let phases = Arc::new(Mutex::new(Vec::new()));
    let runtime =
        runtime.with_execution_phase_observer(Arc::new(RecordingPhaseObserver(phases.clone())));

    let outcome = runtime.execute(envelope(session, page, navigate())).await;

    assert!(matches!(outcome, CommandOutcome::Completed { .. }));
    assert_eq!(
        *phases.lock().await,
        [
            CommandPhase::Accepted,
            CommandPhase::Prepared,
            CommandPhase::Executing,
            CommandPhase::Verifying,
        ]
    );
    let events = events.lock().await;
    for phase in ["accepted", "prepared", "executing", "verifying"] {
        assert!(events
            .iter()
            .any(|event| event == &format!("journal:{phase}")));
    }
}

#[tokio::test]
async fn prepared_failure_never_touches_browser() {
    let (runtime, session, page, events) =
        runtime(DriverMode::Succeed, Some(CommandPhase::Prepared)).await;
    let outcome = runtime.execute(envelope(session, page, navigate())).await;
    assert!(matches!(outcome, CommandOutcome::RetryableFailure { .. }));
    assert!(!events
        .lock()
        .await
        .iter()
        .any(|event| event.starts_with("browser:")));
}

#[tokio::test]
async fn production_runtime_requires_matching_checkpoint_before_boundary_action() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let journal = Arc::new(RecordingJournal {
        events: events.clone(),
        fail_on: None,
        pause_on: None,
        paused: Arc::new(tokio::sync::Notify::new()),
        resume: Arc::new(tokio::sync::Notify::new()),
    });
    let workers = Arc::new(WorkerPool::new(
        1,
        Arc::new(FakeFactory {
            events: events.clone(),
            mode: DriverMode::Succeed,
            launches: Default::default(),
        }),
    ));
    let root = tempfile::tempdir().unwrap();
    let store = CheckpointStore::open(root.path()).await.unwrap();
    let runtime = page_runtime::PageRuntime::new_with_checkpoints(journal, workers, store.clone());
    let session = SessionId::new();
    let page = runtime.open_browser(session.clone()).await.unwrap();
    let boundary = PrimitiveCommand::Click(ClickCommand {
        selector: "#submit".into(),
        target: None,
        boundary: true,
        expected_url: None,
        modifiers: Vec::new(),
    });
    let request = envelope(session.clone(), page.id.clone(), boundary.clone());

    let rejected = runtime.execute(request.clone()).await;
    assert!(matches!(rejected, CommandOutcome::Failed { error, .. }
        if error.code == ErrorCode::InvalidRequest && error.message.contains("checkpoint")));
    assert!(!events.lock().await.contains(&"browser:click".to_string()));

    store
        .save(&WorkflowCheckpoint {
            schema_version: WorkflowCheckpoint::SCHEMA_VERSION,
            checkpoint_id: CheckpointId::new(),
            workflow_id: request.workflow_id.clone(),
            attempt_id: request.attempt_id.clone(),
            session_id: session,
            page_id: page.id,
            restart_url: "https://example.test/".into(),
            current_url: "https://example.test/".into(),
            cursor: None,
            boundary_command_id: Some(request.command_id.clone()),
            recovery_class: CommandClass::Boundary,
            invariants: Vec::new(),
            replayable_inputs: Vec::new(),
            evidence: Vec::new(),
            recovery_history: Vec::new(),
            recovery_receipts: Vec::new(),
            created_at: types::WireTimestamp::now(),
        })
        .await
        .unwrap();
    let mut reused_request = request.clone();
    reused_request.command_id = CommandId::new();
    let accepted = runtime.execute(request).await;
    assert!(matches!(accepted, CommandOutcome::Completed { .. }));

    let reused = runtime.execute(reused_request).await;
    assert!(matches!(reused, CommandOutcome::Failed { error, .. }
        if error.message.contains("does not match")));
}

#[tokio::test]
async fn submit_and_verify_requires_matching_checkpoint_before_boundary_act() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let journal = Arc::new(RecordingJournal {
        events: events.clone(),
        fail_on: None,
        pause_on: None,
        paused: Arc::new(tokio::sync::Notify::new()),
        resume: Arc::new(tokio::sync::Notify::new()),
    });
    let workers = Arc::new(WorkerPool::new(
        1,
        Arc::new(FakeFactory {
            events: events.clone(),
            mode: DriverMode::Succeed,
            launches: Default::default(),
        }),
    ));
    let root = tempfile::tempdir().unwrap();
    let store = CheckpointStore::open(root.path()).await.unwrap();
    let runtime = page_runtime::PageRuntime::new_with_checkpoints(journal, workers, store.clone());
    let session = SessionId::new();
    let page = runtime.open_browser(session.clone()).await.unwrap();
    let submit = IntentCommand::SubmitAndVerify(SubmitAndVerifyIntent {
        purpose: "Submit application".into(),
        hints: IntentHints {
            role: Some("button".into()),
            accessible_name: Some("Submit".into()),
            ..IntentHints::default()
        },
        expected_state: Some(WaitForCommand {
            condition: WaitCondition::Url {
                matcher: TextMatch::Contains("/thanks".into()),
            },
            timeout_ms: 5_000,
        }),
    });
    assert_eq!(submit.class(), CommandClass::Boundary);
    let request = intent_envelope(session.clone(), page.id.clone(), submit);

    let rejected = runtime.execute(request.clone()).await;
    assert!(matches!(rejected, CommandOutcome::Failed { error, .. }
        if error.code == ErrorCode::InvalidRequest && error.message.contains("checkpoint")));
    let observed = events.lock().await.clone();
    assert!(!observed.iter().any(|event| event.contains("browser:")));

    store
        .save(&WorkflowCheckpoint {
            schema_version: WorkflowCheckpoint::SCHEMA_VERSION,
            checkpoint_id: CheckpointId::new(),
            workflow_id: request.workflow_id.clone(),
            attempt_id: request.attempt_id.clone(),
            session_id: session,
            page_id: page.id,
            restart_url: "https://example.test/".into(),
            current_url: "https://example.test/".into(),
            cursor: None,
            boundary_command_id: Some(request.command_id.clone()),
            recovery_class: CommandClass::Boundary,
            invariants: Vec::new(),
            replayable_inputs: Vec::new(),
            evidence: Vec::new(),
            recovery_history: Vec::new(),
            recovery_receipts: Vec::new(),
            created_at: types::WireTimestamp::now(),
        })
        .await
        .unwrap();

    let accepted = runtime.execute(request).await;
    assert!(
        matches!(accepted, CommandOutcome::Completed { .. }),
        "{accepted:?}"
    );
    let accepted_json = serde_json::to_value(&accepted).expect("serialize outcome");
    assert!(accepted_json["evidence"]
        .as_array()
        .expect("completed evidence")
        .iter()
        .any(|item| item["kind"] == "pageGeneration" && item["generation"] == 1));
    let observed = events.lock().await.clone();
    assert!(observed
        .iter()
        .any(|event| event == "browser:collect_candidates"));
    assert!(observed.iter().any(|event| event == "browser:click"));
    assert!(observed.iter().any(|event| event == "browser:wait_for"));
}

fn follow(purpose: &str, boundary: bool) -> IntentCommand {
    IntentCommand::Follow(FollowIntent {
        target_wait_ms: None,
        purpose: purpose.into(),
        hints: IntentHints {
            role: Some("link".into()),
            ..IntentHints::default()
        },
        expected_destination: WaitForCommand {
            condition: WaitCondition::Url {
                matcher: TextMatch::Contains("/details".into()),
            },
            timeout_ms: 5_000,
        },
        boundary,
    })
}

#[tokio::test]
async fn follow_with_boundary_true_requires_matching_checkpoint_before_boundary_act() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let journal = Arc::new(RecordingJournal {
        events: events.clone(),
        fail_on: None,
        pause_on: None,
        paused: Arc::new(tokio::sync::Notify::new()),
        resume: Arc::new(tokio::sync::Notify::new()),
    });
    let workers = Arc::new(WorkerPool::new(
        1,
        Arc::new(FakeFactory {
            events: events.clone(),
            mode: DriverMode::Succeed,
            launches: Default::default(),
        }),
    ));
    let root = tempfile::tempdir().unwrap();
    let store = CheckpointStore::open(root.path()).await.unwrap();
    let runtime = page_runtime::PageRuntime::new_with_checkpoints(journal, workers, store.clone());
    let session = SessionId::new();
    let page = runtime.open_browser(session.clone()).await.unwrap();
    let intent = follow("Sign out", true);
    assert_eq!(intent.class(), CommandClass::Boundary);
    let request = intent_envelope(session.clone(), page.id.clone(), intent);

    let rejected = runtime.execute(request.clone()).await;
    assert!(matches!(rejected, CommandOutcome::Failed { error, .. }
        if error.code == ErrorCode::InvalidRequest && error.message.contains("checkpoint")));
    let observed = events.lock().await.clone();
    assert!(!observed.iter().any(|event| event.contains("browser:")));

    store
        .save(&WorkflowCheckpoint {
            schema_version: WorkflowCheckpoint::SCHEMA_VERSION,
            checkpoint_id: CheckpointId::new(),
            workflow_id: request.workflow_id.clone(),
            attempt_id: request.attempt_id.clone(),
            session_id: session,
            page_id: page.id,
            restart_url: "https://example.test/".into(),
            current_url: "https://example.test/".into(),
            cursor: None,
            boundary_command_id: Some(request.command_id.clone()),
            recovery_class: CommandClass::Boundary,
            invariants: Vec::new(),
            replayable_inputs: Vec::new(),
            evidence: Vec::new(),
            recovery_history: Vec::new(),
            recovery_receipts: Vec::new(),
            created_at: types::WireTimestamp::now(),
        })
        .await
        .unwrap();

    let accepted = runtime.execute(request).await;
    assert!(
        matches!(accepted, CommandOutcome::Completed { .. }),
        "{accepted:?}"
    );
    let observed = events.lock().await.clone();
    assert!(observed
        .iter()
        .any(|event| event == "browser:collect_candidates"));
    assert!(observed.iter().any(|event| event == "browser:click"));
    assert!(observed.iter().any(|event| event == "browser:wait_for"));
}

#[tokio::test]
async fn follow_with_boundary_false_runs_without_any_pre_established_checkpoint() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let journal = Arc::new(RecordingJournal {
        events: events.clone(),
        fail_on: None,
        pause_on: None,
        paused: Arc::new(tokio::sync::Notify::new()),
        resume: Arc::new(tokio::sync::Notify::new()),
    });
    let workers = Arc::new(WorkerPool::new(
        1,
        Arc::new(FakeFactory {
            events: events.clone(),
            mode: DriverMode::Succeed,
            launches: Default::default(),
        }),
    ));
    let root = tempfile::tempdir().unwrap();
    let store = CheckpointStore::open(root.path()).await.unwrap();
    let runtime = page_runtime::PageRuntime::new_with_checkpoints(journal, workers, store);
    let session = SessionId::new();
    let page = runtime.open_browser(session.clone()).await.unwrap();
    let intent = follow("Details", false);
    assert_eq!(intent.class(), CommandClass::Reconciliable);
    let request = intent_envelope(session, page.id, intent);

    let accepted = runtime.execute(request).await;
    assert!(
        matches!(accepted, CommandOutcome::Completed { .. }),
        "{accepted:?}"
    );
    let observed = events.lock().await.clone();
    assert!(observed
        .iter()
        .any(|event| event == "browser:collect_candidates"));
    assert!(observed.iter().any(|event| event == "browser:click"));
    assert!(observed.iter().any(|event| event == "browser:wait_for"));
}

#[tokio::test]
async fn boundary_prepare_failure_is_safe_to_retry() {
    let (runtime, session, page, events) =
        runtime(DriverMode::Succeed, Some(CommandPhase::Prepared)).await;
    let outcome = runtime
        .execute(envelope(
            session,
            page,
            PrimitiveCommand::Click(ClickCommand {
                selector: "#submit".into(),
                target: None,
                boundary: true,
                expected_url: None,
                modifiers: Vec::new(),
            }),
        ))
        .await;
    assert!(matches!(outcome, CommandOutcome::RetryableFailure { .. }));
    assert!(!events
        .lock()
        .await
        .iter()
        .any(|event| event.starts_with("browser:")));
}

#[tokio::test]
async fn replayable_driver_failure_is_retryable() {
    let (runtime, session, page, _) = runtime(DriverMode::FailInspect, None).await;
    let outcome = runtime
        .execute(envelope(
            session,
            page,
            PrimitiveCommand::Inspect(InspectCommand::default()),
        ))
        .await;
    assert!(matches!(outcome, CommandOutcome::RetryableFailure { .. }));
}

/// A failed form snapshot read returns the worker's code and retry hint, not
/// an opaque internal error.
#[tokio::test]
async fn form_snapshot_failure_keeps_the_worker_code_and_retry_hint() {
    let (runtime, session, page, _) = runtime(DriverMode::FailInspect, None).await;
    let error = runtime
        .form_snapshot(&session, &page, None)
        .await
        .unwrap_err();
    let types::RuntimeError::Command(error) = error else {
        panic!("worker failure lost its code: {error:?}");
    };
    assert_eq!(error.code, ErrorCode::BrowserCommandFailed);
    assert!(error.retryable, "{error:?}");
}

/// A dead browser must not wedge the session: open_browser invalidates the
/// dead worker and retries on a fresh one instead of returning `internal`.
#[tokio::test]
async fn open_browser_revives_a_dead_worker_once() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let journal = Arc::new(RecordingJournal {
        events: events.clone(),
        fail_on: None,
        pause_on: None,
        paused: Arc::new(tokio::sync::Notify::new()),
        resume: Arc::new(tokio::sync::Notify::new()),
    });
    let workers = Arc::new(WorkerPool::new(
        8,
        Arc::new(FakeFactory {
            events: events.clone(),
            mode: DriverMode::DeadOnOpen,
            launches: Default::default(),
        }),
    ));
    let runtime = page_runtime::PageRuntime::new(journal, workers);
    let session = SessionId::new();
    runtime
        .open_browser(session.clone())
        .await
        .expect("open_browser must revive a dead worker");
    runtime
        .open_browser(session)
        .await
        .expect("the revived worker keeps serving the session");
}

#[tokio::test]
async fn failed_replacement_launch_does_not_leave_a_registered_page() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let journal = Arc::new(RecordingJournal {
        events: events.clone(),
        fail_on: None,
        pause_on: None,
        paused: Arc::new(tokio::sync::Notify::new()),
        resume: Arc::new(tokio::sync::Notify::new()),
    });
    let workers = Arc::new(WorkerPool::new(
        8,
        Arc::new(DeadThenFailFactory {
            events,
            launches: std::sync::atomic::AtomicUsize::new(0),
        }),
    ));
    let runtime = page_runtime::PageRuntime::new(journal, workers);
    let session = SessionId::new();

    runtime
        .open_browser(session.clone())
        .await
        .expect_err("replacement launch must fail");

    assert!(
        runtime.remove_session_pages(&session).await.is_empty(),
        "a failed open must not remain registered"
    );
}

#[tokio::test]
async fn boundary_driver_failure_needs_reconciliation() {
    let (runtime, session, page, _) = runtime(DriverMode::FailClick, None).await;
    let outcome = runtime
        .execute(envelope(
            session,
            page,
            PrimitiveCommand::Click(ClickCommand {
                selector: "#submit".into(),
                target: None,
                boundary: true,
                expected_url: None,
                modifiers: Vec::new(),
            }),
        ))
        .await;
    assert!(matches!(
        outcome,
        CommandOutcome::NeedsReconciliation { .. }
    ));
}

/// A Boundary command whose target never resolved never reached the browser:
/// that is a plain failure, not a reconciliation stop.
#[tokio::test]
async fn boundary_pre_effect_resolution_failure_is_failed_not_needs_reconciliation() {
    let (runtime, session, page, _) = runtime(DriverMode::ClickTargetNotFound, None).await;
    let outcome = runtime
        .execute(envelope(
            session,
            page,
            PrimitiveCommand::Click(ClickCommand {
                selector: "#missing".into(),
                target: None,
                boundary: true,
                expected_url: None,
                modifiers: Vec::new(),
            }),
        ))
        .await;
    assert!(matches!(outcome, CommandOutcome::Failed { error, .. }
        if error.code == ErrorCode::TargetNotFound));
}

/// A Boundary act whose postcondition wait times out already reached the
/// browser; keep it as plain `failed` (inspect/retry guidance) instead of
/// the never-retry `needsReconciliation` path. The click landed, so the
/// error is rewrapped as a non-retryable verification failure that says so —
/// never the bare wait timeout that would invite a duplicate POST.
#[tokio::test]
async fn boundary_wait_timeout_is_failed_not_needs_reconciliation() {
    let capture = observability::test_support::CaptureSink::install();
    let events = Arc::new(Mutex::new(Vec::new()));
    let journal = Arc::new(RecordingJournal {
        events: events.clone(),
        fail_on: None,
        pause_on: None,
        paused: Arc::new(tokio::sync::Notify::new()),
        resume: Arc::new(tokio::sync::Notify::new()),
    });
    let workers = Arc::new(WorkerPool::new(
        1,
        Arc::new(FakeFactory {
            events: events.clone(),
            mode: DriverMode::WaitTimeout,
            launches: Default::default(),
        }),
    ));
    let root = tempfile::tempdir().unwrap();
    let store = CheckpointStore::open(root.path()).await.unwrap();
    let runtime = page_runtime::PageRuntime::new_with_checkpoints(journal, workers, store.clone());
    let session = SessionId::new();
    let page = runtime.open_browser(session.clone()).await.unwrap();
    let submit = IntentCommand::SubmitAndVerify(SubmitAndVerifyIntent {
        purpose: "Save priority".into(),
        hints: IntentHints {
            role: Some("button".into()),
            accessible_name: Some("Save".into()),
            ..IntentHints::default()
        },
        expected_state: Some(WaitForCommand {
            condition: WaitCondition::Text {
                target: Box::new(TargetSpec {
                    role: Some("main".into()),
                    ..TargetSpec::default()
                }),
                matcher: TextMatch::Contains("Priority saved".into()),
            },
            timeout_ms: 75,
        }),
    });
    let request = intent_envelope(session.clone(), page.id.clone(), submit);
    store
        .save(&WorkflowCheckpoint {
            schema_version: WorkflowCheckpoint::SCHEMA_VERSION,
            checkpoint_id: CheckpointId::new(),
            workflow_id: request.workflow_id.clone(),
            attempt_id: request.attempt_id.clone(),
            session_id: session,
            page_id: page.id,
            restart_url: "https://example.test/".into(),
            current_url: "https://example.test/".into(),
            cursor: None,
            boundary_command_id: Some(request.command_id.clone()),
            recovery_class: CommandClass::Boundary,
            invariants: Vec::new(),
            replayable_inputs: Vec::new(),
            evidence: Vec::new(),
            recovery_history: Vec::new(),
            recovery_receipts: Vec::new(),
            created_at: types::WireTimestamp::now(),
        })
        .await
        .unwrap();
    let request_session = request.session_id.0.to_string();
    let outcome = runtime.execute(request).await;
    let CommandOutcome::Failed { error, .. } = outcome else {
        panic!("expected Failed, got {outcome:?}");
    };
    assert_eq!(error.code, ErrorCode::VerificationFailed);
    assert!(!error.retryable);
    assert!(error.message.contains("click landed"), "{error:?}");
    assert!(error.message.contains(WAIT_TIMEOUT_CANARY), "{error:?}");

    let events = capture.events();
    assert!(
        events.iter().any(|event| {
            event["fields"]["session_id"] == request_session
                && event["fields"]["code"] == "VerificationFailed"
        }),
        "expected a failure diagnostic: {events:?}"
    );
    assert!(!serde_json::to_string(&events)
        .unwrap()
        .contains(WAIT_TIMEOUT_CANARY));
}

/// A pre-satisfied expected state means the matcher hit static page copy
/// before the submit ran; nothing was clicked, so the effect provably never
/// landed. Keep it a plain `failed` (fix expectedState, then resubmit)
/// instead of `needsReconciliation` (never-retry recovery), which would
/// force the caller into `recovery_status`/`workflow_recover` for an act
/// that never happened.
#[tokio::test]
async fn expected_state_pre_satisfied_is_failed_not_needs_reconciliation() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let journal = Arc::new(RecordingJournal {
        events: events.clone(),
        fail_on: None,
        pause_on: None,
        paused: Arc::new(tokio::sync::Notify::new()),
        resume: Arc::new(tokio::sync::Notify::new()),
    });
    let workers = Arc::new(WorkerPool::new(
        1,
        Arc::new(FakeFactory {
            events: events.clone(),
            mode: DriverMode::Succeed,
            launches: Default::default(),
        }),
    ));
    let root = tempfile::tempdir().unwrap();
    let store = CheckpointStore::open(root.path()).await.unwrap();
    let runtime = page_runtime::PageRuntime::new_with_checkpoints(journal, workers, store.clone());
    let session = SessionId::new();
    let page = runtime.open_browser(session.clone()).await.unwrap();
    let submit = IntentCommand::SubmitAndVerify(SubmitAndVerifyIntent {
        purpose: "Save priority".into(),
        hints: IntentHints {
            role: Some("button".into()),
            accessible_name: Some("Save".into()),
            ..IntentHints::default()
        },
        expected_state: Some(WaitForCommand {
            condition: WaitCondition::Text {
                target: Box::new(TargetSpec {
                    role: Some("main".into()),
                    ..TargetSpec::default()
                }),
                matcher: TextMatch::Contains("preview".into()),
            },
            timeout_ms: 1_000,
        }),
    });
    let request = intent_envelope(session.clone(), page.id.clone(), submit);
    store
        .save(&WorkflowCheckpoint {
            schema_version: WorkflowCheckpoint::SCHEMA_VERSION,
            checkpoint_id: CheckpointId::new(),
            workflow_id: request.workflow_id.clone(),
            attempt_id: request.attempt_id.clone(),
            session_id: session,
            page_id: page.id,
            restart_url: "https://example.test/".into(),
            current_url: "https://example.test/".into(),
            cursor: None,
            boundary_command_id: Some(request.command_id.clone()),
            recovery_class: CommandClass::Boundary,
            invariants: Vec::new(),
            replayable_inputs: Vec::new(),
            evidence: Vec::new(),
            recovery_history: Vec::new(),
            recovery_receipts: Vec::new(),
            created_at: types::WireTimestamp::now(),
        })
        .await
        .unwrap();
    let outcome = runtime.execute(request).await;
    let CommandOutcome::Failed { error, .. } = outcome else {
        panic!("expected Failed, got {outcome:?}");
    };
    assert_eq!(error.code, ErrorCode::ExpectedStatePreSatisfied);
    assert!(!error.retryable);
    let observed = events.lock().await.clone();
    assert!(
        !observed.iter().any(|event| event == "browser:click"),
        "nothing should be clicked when the expected state already holds: {observed:?}"
    );
}

// A dead target during a boundary click is transient target loss: the
// runtime revives the browser and reports a plain failed outcome that tells
// the agent to re-issue, never needsReconciliation (the double-save trap).
#[tokio::test]
async fn boundary_target_detached_revives_and_fails_not_needs_reconciliation() {
    let (runtime, session, page, _) = runtime(DriverMode::TargetDetached, None).await;
    let outcome = runtime
        .execute(envelope(
            session,
            page,
            PrimitiveCommand::Click(ClickCommand {
                selector: "#submit".into(),
                target: None,
                boundary: true,
                expected_url: None,
                modifiers: Vec::new(),
            }),
        ))
        .await;
    let CommandOutcome::Failed { error, .. } = outcome else {
        panic!("expected Failed after revival, got {outcome:?}");
    };
    assert_eq!(error.code, ErrorCode::TargetDetached);
    assert!(
        error.message.contains("fresh browser was launched"),
        "{error:?}"
    );
}

#[tokio::test]
async fn inspect_of_a_mutated_page_uses_the_browser_not_a_refetch() {
    let url = format!(
        "{}?private=value#section",
        http_fixture("<title>Fixture</title><p>Ada</p>", "text/html").await
    );
    let (runtime, session, page, events, _root) = adaptive_runtime(DriverMode::Succeed).await;
    runtime
        .set_url(&page, url.clone(), "interactive")
        .await
        .unwrap();
    // The fake worker's HTTP mirror reads its URL from this event.
    events.lock().await.push(format!("url:{url}"));
    // Untainted: the direct-HTTP read optimization applies.
    let first = runtime
        .execute(envelope(
            session.clone(),
            page.clone(),
            PrimitiveCommand::Inspect(InspectCommand::default()),
        ))
        .await;
    let evidence = completed_evidence(first);
    assert!(evidence.iter().any(|item| matches!(
        item,
        Evidence::ExecutionPath {
            path: ExecutionPath::DirectHttp,
            ..
        }
    )));
    assert_eq!(
        runtime.get(&page).await.unwrap().url.as_deref(),
        Some(url.as_str())
    );
    // A mutating command taints the page.
    let click = runtime
        .execute(envelope(
            session.clone(),
            page.clone(),
            PrimitiveCommand::Click(ClickCommand {
                selector: "#safe".into(),
                target: None,
                boundary: false,
                expected_url: None,
                modifiers: Vec::new(),
            }),
        ))
        .await;
    assert!(matches!(click, CommandOutcome::Completed { .. }));
    // The next whole-page inspect must read the live DOM, not a refetch.
    let evidence = completed_evidence(
        runtime
            .execute(envelope(
                session.clone(),
                page.clone(),
                PrimitiveCommand::Inspect(InspectCommand::default()),
            ))
            .await,
    );
    assert!(evidence.iter().any(|item| matches!(
        item,
        Evidence::ExecutionPath {
            path: ExecutionPath::Browser,
            reason: ExecutionReason::PageMutated,
            ..
        }
    )));
    // Navigation replaces the DOM: the taint clears and HTTP reads resume.
    runtime
        .set_url(&page, url.clone(), "interactive")
        .await
        .unwrap();
    let navigate = runtime
        .execute(envelope(
            session.clone(),
            page.clone(),
            PrimitiveCommand::Navigate(NavigateCommand {
                url: url.clone(),
                wait_until: types::WaitUntil::Interactive,
                timeout_ms: 30_000,
            }),
        ))
        .await;
    assert!(matches!(navigate, CommandOutcome::Completed { .. }));
    let evidence = completed_evidence(
        runtime
            .execute(envelope(
                session,
                page,
                PrimitiveCommand::Inspect(InspectCommand::default()),
            ))
            .await,
    );
    assert!(evidence.iter().any(|item| matches!(
        item,
        Evidence::ExecutionPath {
            path: ExecutionPath::DirectHttp,
            ..
        }
    )));
    let _ = events;
}

#[tokio::test]
async fn failed_mutation_taints_the_page_before_the_next_inspect() {
    let url = http_fixture(
        "<title>Fixture</title><p>stale server copy</p>",
        "text/html",
    )
    .await;
    let (runtime, session, page, events, _root) = adaptive_runtime(DriverMode::FailClick).await;
    runtime
        .set_url(&page, url.clone(), "interactive")
        .await
        .unwrap();
    events.lock().await.push(format!("url:{url}"));

    let click = runtime
        .execute(envelope(
            session.clone(),
            page.clone(),
            PrimitiveCommand::Click(ClickCommand {
                selector: "#may-have-fired".into(),
                target: None,
                boundary: false,
                expected_url: None,
                modifiers: Vec::new(),
            }),
        ))
        .await;
    assert!(!matches!(click, CommandOutcome::Completed { .. }));

    let evidence = completed_evidence(
        runtime
            .execute(envelope(
                session,
                page,
                PrimitiveCommand::Inspect(InspectCommand::default()),
            ))
            .await,
    );
    assert!(evidence.iter().any(|item| matches!(
        item,
        Evidence::ExecutionPath {
            path: ExecutionPath::Browser,
            reason: ExecutionReason::PageMutated,
            ..
        }
    )));
}

#[tokio::test]
async fn failed_navigation_taints_the_page_before_the_next_inspect() {
    let url = http_fixture("<title>Fixture</title><p>old document</p>", "text/html").await;
    let (runtime, session, page, events, _root) = adaptive_runtime(DriverMode::FailNavigate).await;
    runtime
        .set_url(&page, url.clone(), "interactive")
        .await
        .unwrap();
    events.lock().await.push(format!("url:{url}"));

    let navigate = runtime
        .execute(envelope(
            session.clone(),
            page.clone(),
            PrimitiveCommand::Navigate(NavigateCommand {
                url: url.clone(),
                wait_until: WaitUntil::Interactive,
                timeout_ms: 30_000,
            }),
        ))
        .await;
    assert!(!matches!(navigate, CommandOutcome::Completed { .. }));

    let evidence = completed_evidence(
        runtime
            .execute(envelope(
                session,
                page,
                PrimitiveCommand::Inspect(InspectCommand::default()),
            ))
            .await,
    );
    assert!(evidence.iter().any(|item| matches!(
        item,
        Evidence::ExecutionPath {
            path: ExecutionPath::Browser,
            reason: ExecutionReason::PageMutated,
            ..
        }
    )));
}

#[tokio::test]
async fn a_side_band_download_does_not_taint_the_page() {
    let page_url = http_fixture("<title>Fixture</title><p>Ada</p>", "text/html").await;
    let download_url = http_fixture("durable-download", "application/octet-stream").await;
    let (runtime, session, page, events, _root) = adaptive_runtime(DriverMode::Succeed).await;
    runtime
        .set_url(&page, page_url.clone(), "interactive")
        .await
        .unwrap();
    events.lock().await.push(format!("url:{page_url}"));
    // A download fetches beside the page; it leaves the document untouched.
    let download = runtime
        .execute(envelope(
            session.clone(),
            page.clone(),
            PrimitiveCommand::DownloadUrl(DownloadUrlCommand {
                url: download_url,
                expected_content_type: Some("application/octet-stream".into()),
                max_bytes: 1024,
                save_as: None,
            }),
        ))
        .await;
    assert!(matches!(download, CommandOutcome::Completed { .. }));
    let evidence = completed_evidence(
        runtime
            .execute(envelope(
                session,
                page,
                PrimitiveCommand::Inspect(InspectCommand::default()),
            ))
            .await,
    );
    assert!(
        evidence.iter().any(|item| matches!(
            item,
            Evidence::ExecutionPath {
                path: ExecutionPath::DirectHttp,
                ..
            }
        )),
        "a download must not push the next whole-page read onto a stale DOM"
    );
}

#[tokio::test]
async fn eligible_inspect_uses_http_without_browser_dispatch() {
    let url = http_fixture("<title>Fixture</title><p>Ada</p>", "text/html").await;
    let (runtime, session, page, events, _root) = adaptive_runtime(DriverMode::Succeed).await;
    runtime
        .set_url(&page, url.clone(), "interactive")
        .await
        .unwrap();
    events.lock().await.push(format!("url:{url}"));
    let evidence = completed_evidence(
        runtime
            .execute(envelope(
                session,
                page,
                PrimitiveCommand::Inspect(InspectCommand::default()),
            ))
            .await,
    );
    assert!(evidence.iter().any(|item| matches!(
        item,
        Evidence::ExecutionPath {
            path: ExecutionPath::DirectHttp,
            ..
        }
    )));
    let events = events.lock().await;
    assert!(!events.contains(&"browser:inspect".to_string()));
    let prepared = events
        .iter()
        .position(|event| event == "journal:resultprepared")
        .expect("direct inspection must durably prepare before state commit");
    let committed = events
        .iter()
        .position(|event| event == "http:commit")
        .expect("direct inspection must commit response state");
    assert!(prepared < committed);
    assert_one_lifecycle(&events);
}

#[tokio::test]
async fn semantic_inspect_routes_directly_to_chromium() {
    let (runtime, session, page, events, _root) = adaptive_runtime(DriverMode::Succeed).await;
    let evidence = completed_evidence(
        runtime
            .execute(envelope(
                session,
                page,
                PrimitiveCommand::Inspect(InspectCommand {
                    selector: None,
                    target: Some(TargetSpec {
                        role: Some("button".into()),
                        ..Default::default()
                    }),
                    include_html: false,
                }),
            ))
            .await,
    );
    assert!(evidence.iter().any(|item| matches!(
        item,
        Evidence::ExecutionPath {
            path: ExecutionPath::Browser,
            ..
        }
    )));
    let events = events.lock().await;
    assert_eq!(
        events
            .iter()
            .filter(|event| event.as_str() == "browser:inspect")
            .count(),
        1
    );
    assert!(!events.contains(&"http:state".to_string()));
    assert_one_lifecycle(&events);
}

#[tokio::test]
async fn inspect_reads_the_browser_when_response_cookies_cannot_be_mirrored() {
    let url = http_fixture_with_header(
        "<title>Fixture</title><p>Ada</p>",
        "text/html",
        Some("Set-Cookie: session=1; Domain=127.0.0.1"),
    )
    .await;
    let (runtime, session, page, events, _root) = adaptive_runtime(DriverMode::Succeed).await;
    runtime
        .set_url(&page, url.clone(), "interactive")
        .await
        .unwrap();
    events.lock().await.push(format!("url:{url}"));
    let evidence = completed_evidence(
        runtime
            .execute(envelope(
                session,
                page,
                PrimitiveCommand::Inspect(InspectCommand::default()),
            ))
            .await,
    );
    assert!(evidence.iter().any(|item| matches!(
        item,
        Evidence::ExecutionPath {
            path: ExecutionPath::BrowserFallback,
            reason: ExecutionReason::StateConflict,
            ..
        }
    )));
    let events = events.lock().await;
    assert_eq!(
        events
            .iter()
            .filter(|event| event.as_str() == "browser:inspect")
            .count(),
        1
    );
    assert_one_lifecycle(&events);
}

#[tokio::test]
async fn unproven_replayable_inspect_falls_back_once() {
    let url = http_fixture("<title>Fixture</title><p>Ada</p>", "text/html").await;
    let (runtime, session, page, events, _root) = adaptive_runtime(DriverMode::Succeed).await;
    runtime
        .set_url(&page, url.clone(), "interactive")
        .await
        .unwrap();
    events.lock().await.push(format!("url:{url}"));
    let evidence = completed_evidence(
        runtime
            .execute(envelope(
                session,
                page,
                PrimitiveCommand::Inspect(InspectCommand {
                    selector: Some(".missing".into()),
                    target: None,
                    include_html: false,
                }),
            ))
            .await,
    );
    assert!(evidence.iter().any(|item| matches!(
        item,
        Evidence::ExecutionPath {
            path: ExecutionPath::BrowserFallback,
            ..
        }
    )));
    let events = events.lock().await;
    assert_eq!(
        events
            .iter()
            .filter(|event| event.as_str() == "browser:inspect")
            .count(),
        1
    );
    assert_one_lifecycle(&events);
}

#[tokio::test]
async fn state_conflict_after_prepared_inspect_requires_reconciliation_without_replay() {
    let url = http_fixture("<title>Candidate</title><p>candidate-only</p>", "text/html").await;
    let (runtime, session, page, events, _root) = adaptive_runtime(DriverMode::StateConflict).await;
    runtime
        .set_url(&page, url.clone(), "interactive")
        .await
        .unwrap();
    events.lock().await.push(format!("url:{url}"));
    let outcome = runtime
        .execute(envelope(
            session,
            page,
            PrimitiveCommand::Inspect(InspectCommand::default()),
        ))
        .await;
    assert!(
        matches!(outcome, CommandOutcome::NeedsReconciliation { evidence, .. }
        if evidence.iter().any(|item| matches!(item, Evidence::Inspection { text, .. } if text.contains("candidate-only"))))
    );
    let events = events.lock().await;
    assert!(!events.contains(&"browser:inspect".to_string()));
    assert!(events.contains(&"journal:resultprepared".to_string()));
}

#[tokio::test]
async fn parallel_prepared_inspect_completes_after_one_state_conflict() {
    let url = http_fixture("<title>Candidate</title><p>candidate-only</p>", "text/html").await;
    let (runtime, session, page, events, _root) =
        adaptive_runtime(DriverMode::StateConflictOnce).await;
    runtime
        .set_url(&page, url.clone(), "interactive")
        .await
        .unwrap();
    events.lock().await.push(format!("url:{url}"));
    let evidence = completed_evidence(
        runtime
            .execute(envelope(
                session,
                page,
                PrimitiveCommand::Inspect(InspectCommand::default()),
            ))
            .await,
    );
    assert!(evidence.iter().any(
        |item| matches!(item, Evidence::Inspection { text, .. } if text.contains("candidate-only"))
    ));
    assert!(!events.lock().await.contains(&"browser:inspect".to_string()));
}

#[tokio::test]
async fn download_url_persists_then_returns_download_and_execution_evidence() {
    let url = http_fixture("durable-download", "application/octet-stream").await;
    let (runtime, session, page, events, root) = adaptive_runtime(DriverMode::Succeed).await;
    events.lock().await.push(format!("url:{url}"));
    let evidence = completed_evidence(
        runtime
            .execute(envelope(
                session.clone(),
                page,
                PrimitiveCommand::DownloadUrl(DownloadUrlCommand {
                    url,
                    expected_content_type: Some("application/octet-stream".into()),
                    max_bytes: 1024,
                    save_as: None,
                }),
            ))
            .await,
    );
    let (artifact_id, sha) = evidence
        .iter()
        .find_map(|item| match item {
            Evidence::Download { path, sha256, .. } => Some((path, sha256)),
            _ => None,
        })
        .unwrap();
    assert!(root
        .path()
        .join(session.0.to_string())
        .join(artifact_id)
        .is_dir());
    assert!(evidence.iter().any(|item| matches!(item, Evidence::ExecutionPath { path: ExecutionPath::DirectHttp, sha256: Some(execution_sha), .. } if execution_sha == sha)));
    let events = events.lock().await;
    assert!(!events.iter().any(|event| event.starts_with("browser:")));
    let prepared = events
        .iter()
        .position(|event| event == "journal:resultprepared")
        .unwrap();
    let committed = events
        .iter()
        .position(|event| event == "http:commit")
        .unwrap();
    let completed = events
        .iter()
        .position(|event| event == "journal:completed")
        .unwrap();
    assert!(prepared < committed && committed < completed);
    assert_one_lifecycle(&events);
}

#[tokio::test]
async fn download_url_materializes_requested_file_below_downloads_root() {
    let url = http_fixture("customer,priority\nAtlas Labs,high\n", "text/csv").await;
    let (runtime, session, page, _events, root) = adaptive_runtime(DriverMode::Succeed).await;
    let destination = root.path().join("downloads/atlas-operations.csv");

    let evidence = completed_evidence(
        runtime
            .execute(envelope(
                session,
                page,
                PrimitiveCommand::DownloadUrl(DownloadUrlCommand {
                    url,
                    expected_content_type: Some("text/csv".into()),
                    max_bytes: 1024,
                    save_as: Some(destination.to_string_lossy().into_owned()),
                }),
            ))
            .await,
    );
    let saved_to = evidence.iter().find_map(|item| match item {
        Evidence::Download { saved_to, .. } => saved_to.clone(),
        _ => None,
    });
    assert_eq!(
        saved_to.as_deref(),
        Some(destination.to_string_lossy().as_ref()),
        "savedTo must echo the exact validated saveAs destination"
    );

    assert_eq!(
        std::fs::read(destination).unwrap(),
        b"customer,priority\nAtlas Labs,high\n"
    );
    assert_eq!(
        std::fs::read_dir(root.path().join("downloads"))
            .unwrap()
            .count(),
        1
    );
}

#[cfg(unix)]
#[tokio::test]
async fn recovery_publishes_save_as_from_a_durable_prepared_result() {
    use std::os::unix::fs::symlink;

    let url = http_fixture("restart-safe", "application/octet-stream").await;
    let root = tempfile::tempdir().unwrap();
    let journal_path = root.path().join("journal.jsonl");
    let downloads_root = root.path().join("downloads");
    let destination = downloads_root.join("recovered.bin");
    let paused = Arc::new(tokio::sync::Notify::new());
    let resume = Arc::new(tokio::sync::Notify::new());
    let durable = JsonlJournal::open(&journal_path).await.unwrap();
    let journal = Arc::new(DurablePausingJournal {
        inner: durable,
        paused: paused.clone(),
        resume,
    });
    let events = Arc::new(Mutex::new(Vec::new()));
    let workers = Arc::new(WorkerPool::new(
        1,
        Arc::new(FakeFactory {
            events: events.clone(),
            mode: DriverMode::Succeed,
            launches: Default::default(),
        }),
    ));
    let network = network_engine::NetworkPolicy {
        allow_loopback: true,
        ..Default::default()
    };
    let store = artifact_store::ArtifactStore::new(root.path(), network.max_download_bytes, 16_384);
    let adaptive = page_runtime::AdaptivePageEngine::new(
        network_engine::EligibilityPolicy::new(network.clone()),
        network_engine::DirectHttpExecutor::new(network.clone()),
        store.clone(),
        network.clone(),
    )
    .with_downloads_root(&downloads_root);
    let runtime = page_runtime::PageRuntime::new_adaptive(journal, workers.clone(), None, adaptive);
    let session = SessionId::new();
    let page = runtime.open_browser(session.clone()).await.unwrap();
    let command = envelope(
        session,
        page.id,
        PrimitiveCommand::DownloadUrl(DownloadUrlCommand {
            url,
            expected_content_type: None,
            max_bytes: 1024,
            save_as: Some(destination.to_string_lossy().into_owned()),
        }),
    );
    let command_id = command.command_id.clone();
    let task = tokio::spawn(async move { runtime.execute(command).await });
    paused.notified().await;
    task.abort();
    let _ = task.await;

    assert!(!destination.exists());
    let durable_json = std::fs::read_to_string(&journal_path).unwrap();
    assert!(!durable_json.contains("recovered.bin"));
    assert!(!durable_json.contains(downloads_root.to_string_lossy().as_ref()));
    let recovered_journal = Arc::new(JsonlJournal::open(&journal_path).await.unwrap());
    let recovered_adaptive = page_runtime::AdaptivePageEngine::new(
        network_engine::EligibilityPolicy::new(network.clone()),
        network_engine::DirectHttpExecutor::new(network.clone()),
        store,
        network,
    )
    .with_downloads_root(&downloads_root);
    let recovered = page_runtime::PageRuntime::new_adaptive(
        recovered_journal,
        workers,
        None,
        recovered_adaptive,
    );

    let staging = std::fs::read_dir(&downloads_root)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|extension| extension == "tmp"))
        .unwrap();
    let original_staging = downloads_root.join("original-staging");
    std::fs::rename(&staging, &original_staging).unwrap();
    let attacker_file = root.path().join("attacker-controlled");
    std::fs::write(&attacker_file, b"wrong-bytes").unwrap();
    symlink(&attacker_file, &staging).unwrap();
    assert!(matches!(
        recovered.recover_command(command_id.clone()).await,
        CommandOutcome::NeedsReconciliation { .. }
    ));
    assert!(!destination.exists());
    std::fs::remove_file(&staging).unwrap();
    std::fs::rename(&original_staging, &staging).unwrap();

    assert!(matches!(
        recovered.recover_command(command_id.clone()).await,
        CommandOutcome::NeedsReconciliation { .. }
    ));
    assert_eq!(std::fs::read(destination).unwrap(), b"restart-safe");
    let remaining: Vec<_> = std::fs::read_dir(&downloads_root)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(remaining, [std::ffi::OsString::from("recovered.bin")]);
    assert!(matches!(
        recovered.recover_command(command_id).await,
        CommandOutcome::NeedsReconciliation { .. }
    ));
}

#[cfg(unix)]
#[tokio::test]
async fn save_as_publication_stays_bound_to_the_validated_directory() {
    use std::os::unix::fs::symlink;

    let url = http_fixture("directory-bound", "application/octet-stream").await;
    let (runtime, session, page, _events, root, paused, resume) =
        adaptive_runtime_paused(CommandPhase::ResultPrepared).await;
    let downloads_root = root.path().join("downloads");
    let original_root = root.path().join("original-downloads");
    let replacement_root = root.path().join("replacement-downloads");
    let destination = downloads_root.join("bound.bin");
    let task = tokio::spawn(async move {
        runtime
            .execute(envelope(
                session,
                page,
                PrimitiveCommand::DownloadUrl(DownloadUrlCommand {
                    url,
                    expected_content_type: None,
                    max_bytes: 1024,
                    save_as: Some(destination.to_string_lossy().into_owned()),
                }),
            ))
            .await
    });
    paused.notified().await;
    std::fs::rename(&downloads_root, &original_root).unwrap();
    std::fs::create_dir(&replacement_root).unwrap();
    symlink(&replacement_root, &downloads_root).unwrap();
    resume.notify_one();

    completed_evidence(task.await.unwrap());
    assert_eq!(
        std::fs::read(original_root.join("bound.bin")).unwrap(),
        b"directory-bound"
    );
    assert!(!replacement_root.join("bound.bin").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn save_as_rejects_a_staging_entry_swapped_before_publication() {
    use std::os::unix::fs::symlink;

    let url = http_fixture("verified-stage", "application/octet-stream").await;
    let (runtime, session, page, _events, root, paused, resume) =
        adaptive_runtime_paused(CommandPhase::ResultPrepared).await;
    let downloads_root = root.path().join("downloads");
    let destination = downloads_root.join("verified.bin");
    let task_destination = destination.clone();
    let task = tokio::spawn(async move {
        runtime
            .execute(envelope(
                session,
                page,
                PrimitiveCommand::DownloadUrl(DownloadUrlCommand {
                    url,
                    expected_content_type: None,
                    max_bytes: 1024,
                    save_as: Some(task_destination.to_string_lossy().into_owned()),
                }),
            ))
            .await
    });
    paused.notified().await;
    let staging = std::fs::read_dir(&downloads_root)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|extension| extension == "tmp"))
        .unwrap();
    let original_staging = downloads_root.join("original-staging");
    std::fs::rename(&staging, &original_staging).unwrap();
    let attacker_file = root.path().join("attacker-stage");
    std::fs::write(&attacker_file, b"verified-stage").unwrap();
    symlink(&attacker_file, &staging).unwrap();
    resume.notify_one();

    assert!(matches!(
        task.await.unwrap(),
        CommandOutcome::NeedsReconciliation { .. }
    ));
    assert!(!destination.exists());
}

#[tokio::test]
async fn download_url_denies_save_path_outside_downloads_root() {
    let url = http_fixture("private", "text/plain").await;
    let (runtime, session, page, _events, root) = adaptive_runtime(DriverMode::Succeed).await;
    let escaped = root.path().join("escaped.txt");

    let outcome = runtime
        .execute(envelope(
            session,
            page,
            PrimitiveCommand::DownloadUrl(DownloadUrlCommand {
                url,
                expected_content_type: Some("text/plain".into()),
                max_bytes: 1024,
                save_as: Some(escaped.to_string_lossy().into_owned()),
            }),
        ))
        .await;

    assert!(matches!(
        outcome,
        CommandOutcome::PolicyDenied { error, .. } if error.code == ErrorCode::PolicyDenied
    ));
    assert!(!escaped.exists());
}

#[tokio::test]
async fn download_url_denies_invalid_save_path_before_network_fetch() {
    use std::sync::atomic::Ordering;
    let (url, requests) = counted_http_fixture().await;
    let (runtime, session, page, _events, root) = adaptive_runtime(DriverMode::Succeed).await;

    let outcome = runtime
        .execute(envelope(
            session,
            page,
            PrimitiveCommand::DownloadUrl(DownloadUrlCommand {
                url,
                expected_content_type: Some("text/plain".into()),
                max_bytes: 1024,
                save_as: Some(
                    root.path()
                        .join("escaped.txt")
                        .to_string_lossy()
                        .into_owned(),
                ),
            }),
        ))
        .await;

    assert!(matches!(outcome, CommandOutcome::PolicyDenied { .. }));
    assert_eq!(requests.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn download_url_does_not_overwrite_existing_destination() {
    let url = http_fixture("replacement", "text/plain").await;
    let (runtime, session, page, _events, root) = adaptive_runtime(DriverMode::Succeed).await;
    let destination = root.path().join("downloads/existing.txt");
    std::fs::create_dir_all(destination.parent().unwrap()).unwrap();
    std::fs::write(&destination, b"original").unwrap();

    let outcome = runtime
        .execute(envelope(
            session,
            page,
            PrimitiveCommand::DownloadUrl(DownloadUrlCommand {
                url,
                expected_content_type: Some("text/plain".into()),
                max_bytes: 1024,
                save_as: Some(destination.to_string_lossy().into_owned()),
            }),
        ))
        .await;

    assert!(matches!(
        outcome,
        CommandOutcome::PolicyDenied { error, .. } if error.code == ErrorCode::PolicyDenied
    ));
    assert_eq!(std::fs::read(destination).unwrap(), b"original");
}

#[tokio::test]
async fn download_url_content_type_mismatch_fails_closed_without_browser_dispatch() {
    let url = http_fixture("not-the-expected-type", "text/plain").await;
    let (runtime, session, page, events, _root) = adaptive_runtime(DriverMode::Succeed).await;
    events.lock().await.push(format!("url:{url}"));
    let outcome = runtime
        .execute(envelope(
            session,
            page,
            PrimitiveCommand::DownloadUrl(DownloadUrlCommand {
                url,
                expected_content_type: Some("application/octet-stream".into()),
                max_bytes: 1024,
                save_as: None,
            }),
        ))
        .await;
    assert!(
        matches!(outcome, CommandOutcome::NeedsReconciliation { error, .. } if error.code == ErrorCode::HttpEquivalenceUnproven)
    );
    let events = events.lock().await;
    assert!(!events.iter().any(|event| event.starts_with("browser:")));
    assert!(!events.contains(&"http:commit".to_string()));
}

#[tokio::test]
async fn download_url_rejects_unproven_response_cookies_without_browser_fetch() {
    for (case, set_cookie, expected_code) in [
        (
            "domain",
            "Set-Cookie: sid=1; Domain=127.0.0.1; Path=/",
            ErrorCode::HttpEquivalenceUnproven,
        ),
        (
            "partitioned",
            "Set-Cookie: sid=1; Secure; Partitioned; Path=/",
            ErrorCode::NetworkPolicyDenied,
        ),
    ] {
        let url = http_fixture_with_header("direct-bytes", "text/csv", Some(set_cookie)).await;
        let (runtime, session, page, events, root) = adaptive_runtime(DriverMode::Succeed).await;
        events.lock().await.push(format!("url:{url}"));
        let outcome = runtime
            .execute(envelope(
                session,
                page,
                PrimitiveCommand::DownloadUrl(DownloadUrlCommand {
                    url,
                    expected_content_type: Some("text/csv".into()),
                    max_bytes: 1024,
                    save_as: Some(format!("{case}.csv")),
                }),
            ))
            .await;
        let error = match &outcome {
            CommandOutcome::NeedsReconciliation { error, .. }
            | CommandOutcome::PolicyDenied { error, .. } => error,
            _ => panic!("{case}: unexpected outcome: {outcome:?}"),
        };
        assert_eq!(error.code, expected_code, "{case}");
        assert!(!root.path().join(format!("downloads/{case}.csv")).exists());
        let events = events.lock().await;
        assert!(
            !events.iter().any(|event| event.starts_with("browser:")),
            "{case}"
        );
        assert!(!events.contains(&"http:commit".to_string()), "{case}");
    }
}

#[tokio::test]
async fn download_url_over_max_bytes_reports_failed_not_needs_reconciliation() {
    let url = http_fixture(
        "this response body is well over the configured byte cap",
        "text/plain",
    )
    .await;
    let (runtime, session, page, events, _root) = adaptive_runtime(DriverMode::Succeed).await;
    events.lock().await.push(format!("url:{url}"));
    let outcome = runtime
        .execute(envelope(
            session,
            page,
            PrimitiveCommand::DownloadUrl(DownloadUrlCommand {
                url,
                expected_content_type: None,
                max_bytes: 8,
                save_as: None,
            }),
        ))
        .await;
    assert!(
        matches!(outcome, CommandOutcome::Failed { error, .. } if error.code == ErrorCode::HttpResponseTooLarge)
    );
}

#[tokio::test]
async fn download_state_commit_failure_keeps_prepared_artifact_recoverable() {
    let url = http_fixture("guarded-download", "application/octet-stream").await;
    let (runtime, session, page, events, root) = adaptive_runtime(DriverMode::CommitFail).await;
    let destination = root.path().join("downloads/commit-failed.bin");
    events.lock().await.push(format!("url:{url}"));
    let outcome = runtime
        .execute(envelope(
            session.clone(),
            page,
            PrimitiveCommand::DownloadUrl(DownloadUrlCommand {
                url,
                expected_content_type: None,
                max_bytes: 1024,
                save_as: Some(destination.to_string_lossy().into_owned()),
            }),
        ))
        .await;
    assert!(matches!(
        outcome,
        CommandOutcome::NeedsReconciliation { .. }
    ));
    assert_single_download_readable(root.path(), &session, b"guarded-download").await;
    assert_eq!(std::fs::read(destination).unwrap(), b"guarded-download");
    assert_eq!(
        std::fs::read_dir(root.path().join("downloads"))
            .unwrap()
            .count(),
        1
    );
    assert!(
        matches!(outcome, CommandOutcome::NeedsReconciliation { evidence, .. }
        if evidence.iter().any(|item| matches!(item, Evidence::Download { .. })))
    );
}

#[tokio::test]
async fn failed_terminal_journal_append_keeps_save_as_recovery_sidecar() {
    let url = http_fixture("journal-recovery", "application/octet-stream").await;
    let (runtime, session, page, _events, root) =
        adaptive_runtime_with_failure(DriverMode::CommitFail, Some(CommandPhase::Failed)).await;
    let downloads_root = root.path().join("downloads");
    let destination = downloads_root.join("journal-failed.bin");

    let outcome = runtime
        .execute(envelope(
            session,
            page,
            PrimitiveCommand::DownloadUrl(DownloadUrlCommand {
                url,
                expected_content_type: None,
                max_bytes: 1024,
                save_as: Some(destination.to_string_lossy().into_owned()),
            }),
        ))
        .await;

    assert!(matches!(
        outcome,
        CommandOutcome::RetryableFailure { error, .. }
            | CommandOutcome::NeedsReconciliation { error, .. }
            if error.code == ErrorCode::JournalFailed
    ));
    assert_eq!(std::fs::read(destination).unwrap(), b"journal-recovery");
    assert!(std::fs::read_dir(downloads_root).unwrap().any(|entry| {
        entry
            .unwrap()
            .path()
            .extension()
            .is_some_and(|extension| extension == "meta")
    }));
}

#[tokio::test]
async fn download_state_commit_cancellation_keeps_prepared_artifact_recoverable() {
    let url = http_fixture("cancelled-download", "application/octet-stream").await;
    let (runtime, session, page, events, root) = adaptive_runtime(DriverMode::CommitPause).await;
    events.lock().await.push(format!("url:{url}"));
    let runtime_for_task = runtime.clone();
    let session_for_task = session.clone();
    let handle = tokio::spawn(async move {
        runtime_for_task
            .execute(envelope(
                session_for_task,
                page,
                PrimitiveCommand::DownloadUrl(DownloadUrlCommand {
                    url,
                    expected_content_type: None,
                    max_bytes: 1024,
                    save_as: None,
                }),
            ))
            .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            if events.lock().await.contains(&"http:commit".to_string()) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("state commit was not reached");
    assert!(events.lock().await.contains(&"http:commit".to_string()));
    handle.abort();
    let _ = handle.await;
    assert_single_download_readable(root.path(), &session, b"cancelled-download").await;
}

#[tokio::test]
async fn prepared_result_journal_failure_prevents_state_commit_without_deleting_bytes() {
    let url = http_fixture("prepared-failure", "application/octet-stream").await;
    let (runtime, session, page, events, root) =
        adaptive_runtime_with_failure(DriverMode::Succeed, Some(CommandPhase::ResultPrepared))
            .await;
    let destination = root.path().join("downloads/prepared-failure.bin");
    let outcome = runtime
        .execute(envelope(
            session.clone(),
            page,
            PrimitiveCommand::DownloadUrl(DownloadUrlCommand {
                url,
                expected_content_type: None,
                max_bytes: 1024,
                save_as: Some(destination.to_string_lossy().into_owned()),
            }),
        ))
        .await;
    assert!(matches!(
        outcome,
        CommandOutcome::NeedsReconciliation { .. }
    ));
    assert!(!events.lock().await.contains(&"http:commit".to_string()));
    let directory = root.path().join(session.0.to_string());
    assert!(!directory.exists() || std::fs::read_dir(directory).unwrap().next().is_none());
    assert!(
        !destination.exists(),
        "saveAs must not publish before ResultPrepared is durable"
    );
}

#[tokio::test]
async fn inspect_prepared_append_failure_is_never_replayable() {
    let url = http_fixture("<title>Prepared</title><p>inspect-result</p>", "text/html").await;
    let (runtime, session, page, events, _root) =
        adaptive_runtime_with_failure(DriverMode::Succeed, Some(CommandPhase::ResultPrepared))
            .await;
    runtime
        .set_url(&page, url.clone(), "interactive")
        .await
        .unwrap();
    events.lock().await.push(format!("url:{url}"));
    let outcome = runtime
        .execute(envelope(
            session,
            page,
            PrimitiveCommand::Inspect(InspectCommand::default()),
        ))
        .await;
    assert!(
        matches!(outcome, CommandOutcome::NeedsReconciliation { evidence, .. }
        if evidence.iter().any(|item| matches!(item, Evidence::Inspection { text, .. } if text.contains("inspect-result"))))
    );
    assert!(!events.lock().await.contains(&"http:commit".to_string()));
}

#[tokio::test]
async fn completed_journal_failure_keeps_prepared_state_and_artifact_reconcilable() {
    let url = http_fixture("completion-failure", "application/octet-stream").await;
    let (runtime, session, page, events, root) =
        adaptive_runtime_with_failure(DriverMode::Succeed, Some(CommandPhase::Completed)).await;
    let destination = root.path().join("downloads/completion-failure.bin");
    let outcome = runtime
        .execute(envelope(
            session.clone(),
            page,
            PrimitiveCommand::DownloadUrl(DownloadUrlCommand {
                url,
                expected_content_type: None,
                max_bytes: 1024,
                save_as: Some(destination.to_string_lossy().into_owned()),
            }),
        ))
        .await;
    assert!(matches!(
        outcome,
        CommandOutcome::NeedsReconciliation { .. }
    ));
    assert!(events.lock().await.contains(&"http:commit".to_string()));
    assert_single_download_readable(root.path(), &session, b"completion-failure").await;
    assert_eq!(std::fs::read(destination).unwrap(), b"completion-failure");
}

#[tokio::test]
async fn recovery_never_replays_a_durable_prepared_download() {
    let command_id = CommandId::new();
    let attempt_id = AttemptId::new();
    let evidence = vec![Evidence::Download {
        filename: "x.bin".into(),
        path: "abc".into(),
        bytes: 1,
        sha256: "abc".into(),
        saved_to: None,
    }];
    let journal = Arc::new(RecoveryJournal {
        records: vec![JournalRecord {
            sequence: 0,
            recorded_at: types::WireTimestamp::now(),
            command_id: command_id.clone(),
            phase: CommandPhase::ResultPrepared,
            envelope: None,
            outcome: None,
            prepared_result: Some(PreparedResult {
                command_id: command_id.clone(),
                attempt_id,
                state_version: 1,
                state_delta: serde_json::json!({}),
                evidence: evidence.clone(),
                artifact_id: Some("abc".into()),
                artifact_sha256: Some("abc".into()),
                artifact_bytes: Some(1),
                artifact_staging_id: None,
                download: None,
            }),
        }],
    });
    let workers = Arc::new(WorkerPool::new(
        1,
        Arc::new(FakeFactory {
            events: Arc::new(Mutex::new(Vec::new())),
            mode: DriverMode::Succeed,
            launches: Default::default(),
        }),
    ));
    let runtime = page_runtime::PageRuntime::new(journal, workers);
    let outcome = runtime.recover_command(command_id).await;
    assert!(
        matches!(outcome, CommandOutcome::NeedsReconciliation { evidence: actual, .. } if actual == evidence)
    );
}

#[tokio::test]
async fn recovery_finalizes_a_durable_staged_download_before_reconciliation() {
    let root = tempfile::tempdir().unwrap();
    let store = artifact_store::ArtifactStore::new(root.path(), 1024, 16_384);
    let session = SessionId::new();
    let page = PageId::new();
    let pending = store
        .put_pending(
            &session,
            &page,
            "application/octet-stream",
            "bin",
            b"restart-finalize",
            1024,
        )
        .await
        .unwrap();
    let artifact_id = pending.record().artifact_id.clone();
    let sha256 = pending.record().sha256.clone();
    let staging_id = pending.staging_id().unwrap().to_owned();
    std::mem::forget(pending);

    let command = envelope(
        session.clone(),
        page,
        PrimitiveCommand::DownloadUrl(DownloadUrlCommand {
            url: "https://example.test/recover.bin".into(),
            expected_content_type: None,
            max_bytes: 1024,
            save_as: None,
        }),
    );
    let command_id = command.command_id.clone();
    let prepared = PreparedResult {
        command_id: command_id.clone(),
        attempt_id: command.attempt_id.clone(),
        state_version: 1,
        state_delta: serde_json::Value::Null,
        evidence: vec![Evidence::Download {
            filename: "recover.bin".into(),
            path: artifact_id.clone(),
            bytes: 16,
            sha256: sha256.clone(),
            saved_to: None,
        }],
        artifact_id: Some(artifact_id.clone()),
        artifact_sha256: Some(sha256),
        artifact_bytes: Some(16),
        artifact_staging_id: Some(staging_id),
        download: None,
    };
    let records = vec![
        JournalRecord {
            sequence: 0,
            recorded_at: types::WireTimestamp::now(),
            command_id: command_id.clone(),
            phase: CommandPhase::Accepted,
            envelope: Some(command.journal_safe()),
            outcome: None,
            prepared_result: None,
        },
        JournalRecord {
            sequence: 1,
            recorded_at: types::WireTimestamp::now(),
            command_id: command_id.clone(),
            phase: CommandPhase::ResultPrepared,
            envelope: None,
            outcome: None,
            prepared_result: Some(prepared),
        },
    ];
    let workers = Arc::new(WorkerPool::new(
        1,
        Arc::new(FakeFactory {
            events: Arc::new(Mutex::new(Vec::new())),
            mode: DriverMode::Succeed,
            launches: Default::default(),
        }),
    ));
    let network = network_engine::NetworkPolicy {
        allow_loopback: true,
        ..Default::default()
    };
    let adaptive = page_runtime::AdaptivePageEngine::new(
        network_engine::EligibilityPolicy::new(network.clone()),
        network_engine::DirectHttpExecutor::new(network.clone()),
        store.clone(),
        network,
    );
    let runtime = page_runtime::PageRuntime::new_adaptive(
        Arc::new(RecoveryJournal { records }),
        workers,
        None,
        adaptive,
    );

    assert!(matches!(
        runtime.recover_command(command_id).await,
        CommandOutcome::NeedsReconciliation { .. }
    ));
    assert_eq!(
        store.get(&session, &artifact_id).await.unwrap(),
        b"restart-finalize"
    );
}

#[tokio::test]
async fn cancellation_at_each_post_response_journal_await_preserves_durable_artifact() {
    for phase in [
        CommandPhase::ResultPrepared,
        CommandPhase::Verifying,
        CommandPhase::Completed,
    ] {
        let url = http_fixture("cancel-boundary", "application/octet-stream").await;
        let (runtime, session, page, events, root, paused, resume) =
            adaptive_runtime_paused(phase).await;
        let task_session = session.clone();
        let task = tokio::spawn(async move {
            runtime
                .execute(envelope(
                    task_session,
                    page,
                    PrimitiveCommand::DownloadUrl(DownloadUrlCommand {
                        url,
                        expected_content_type: None,
                        max_bytes: 1024,
                        save_as: None,
                    }),
                ))
                .await
        });
        tokio::time::timeout(StdDuration::from_secs(10), paused.notified())
            .await
            .expect("journal boundary not reached");
        let committed = events.lock().await.contains(&"http:commit".to_string());
        assert_eq!(committed, phase != CommandPhase::ResultPrepared);
        task.abort();
        let _ = task.await;
        if phase == CommandPhase::ResultPrepared {
            resume.notify_one();
            tokio::time::timeout(StdDuration::from_secs(10), async {
                loop {
                    let visible = std::fs::read_dir(root.path().join(session.0.to_string()))
                        .ok()
                        .and_then(|mut entries| entries.find_map(Result::ok))
                        .map(|entry| !entry.file_name().to_string_lossy().starts_with('.'))
                        .unwrap_or(false);
                    if visible {
                        break;
                    }
                    tokio::time::sleep(StdDuration::from_millis(5)).await;
                }
            })
            .await
            .expect("detached durable prepare did not publish artifact");
            assert_single_download_readable(root.path(), &session, b"cancel-boundary").await;
        } else {
            assert_single_download_readable(root.path(), &session, b"cancel-boundary").await;
        }
    }
}

#[tokio::test]
async fn mutating_and_boundary_commands_never_call_http() {
    let (runtime, session, page, events, _root) = adaptive_runtime(DriverMode::Succeed).await;
    let outcome = runtime
        .execute(envelope(
            session,
            page,
            PrimitiveCommand::Click(ClickCommand {
                selector: "#safe".into(),
                target: None,
                boundary: false,
                expected_url: None,
                modifiers: Vec::new(),
            }),
        ))
        .await;
    assert!(matches!(outcome, CommandOutcome::Completed { .. }));
    let events = events.lock().await;
    assert!(!events.contains(&"http:state".to_string()));
    assert_one_lifecycle(&events);
}

#[tokio::test]
async fn terminal_policy_denial_never_calls_chromium() {
    let (runtime, session, page, events, _root) = adaptive_runtime(DriverMode::Succeed).await;
    runtime
        .set_url(&page, "file:///secret".into(), "interactive")
        .await
        .unwrap();
    // Downloads keep the hard terminal denial: the policy boundary exists to
    // stop the runtime's own HTTP client fetching out-of-policy destinations.
    let outcome = runtime
        .execute(envelope(
            session.clone(),
            page.clone(),
            PrimitiveCommand::DownloadUrl(DownloadUrlCommand {
                url: "file:///secret".into(),
                expected_content_type: None,
                max_bytes: 1024,
                save_as: None,
            }),
        ))
        .await;
    assert!(matches!(outcome, CommandOutcome::PolicyDenied { .. }));
    // An inspect of a page the browser already has open is not a fetch: it
    // degrades to the browser instead of failing a DOM read with a network
    // error code. The direct-HTTP path is never consulted either way.
    let outcome = runtime
        .execute(envelope(
            session,
            page,
            PrimitiveCommand::Inspect(InspectCommand::default()),
        ))
        .await;
    assert!(matches!(outcome, CommandOutcome::Completed { .. }));
    let events = events.lock().await;
    assert!(!events.contains(&"http:state".to_string()));
}

#[tokio::test]
async fn a_dead_browser_revives_and_replays_a_replayable_command() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let journal = Arc::new(RecordingJournal {
        events: events.clone(),
        fail_on: None,
        pause_on: None,
        paused: Arc::new(tokio::sync::Notify::new()),
        resume: Arc::new(tokio::sync::Notify::new()),
    });
    let launches = std::sync::atomic::AtomicUsize::new(0);
    let workers = Arc::new(WorkerPool::new(
        8,
        Arc::new(FakeFactory {
            events: events.clone(),
            mode: DriverMode::DeadWorkerCommands,
            launches: launches.into(),
        }),
    ));
    let runtime = page_runtime::PageRuntime::new(journal, workers);
    let session = SessionId::new();
    let page = runtime
        .open_browser(session.clone())
        .await
        .expect("open_browser");

    let outcome = runtime
        .execute(envelope(
            session,
            page.id.clone(),
            PrimitiveCommand::WaitFor(WaitForCommand {
                condition: WaitCondition::NetworkQuiet {
                    idle_ms: 100,
                    max_in_flight: 0,
                    ignore_url_substrings: Vec::new(),
                    ignore_resource_types: Vec::new(),
                    ignore_long_lived: false,
                },
                timeout_ms: 5_000,
            }),
        ))
        .await;
    assert!(
        matches!(outcome, CommandOutcome::Completed { .. }),
        "replayable command must retry transparently after revival: {outcome:?}"
    );
}

/// A websocket reset with the browser process still alive must reattach to
/// the SAME worker (no relaunch, no page reload, no state loss) and replay
/// the replayable command on the reattached connection.
#[tokio::test]
async fn a_transport_reset_reattaches_without_relaunching_the_browser() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let journal = Arc::new(RecordingJournal {
        events: events.clone(),
        fail_on: None,
        pause_on: None,
        paused: Arc::new(tokio::sync::Notify::new()),
        resume: Arc::new(tokio::sync::Notify::new()),
    });
    let launches = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let workers = Arc::new(WorkerPool::new(
        8,
        Arc::new(FakeFactory {
            events: events.clone(),
            mode: DriverMode::TransportResetReattaches,
            launches: Arc::clone(&launches),
        }),
    ));
    let runtime = page_runtime::PageRuntime::new(journal, workers);
    let session = SessionId::new();
    let page = runtime
        .open_browser(session.clone())
        .await
        .expect("open_browser");

    let outcome = runtime
        .execute(envelope(
            session,
            page.id.clone(),
            PrimitiveCommand::WaitFor(WaitForCommand {
                condition: WaitCondition::NetworkQuiet {
                    idle_ms: 100,
                    max_in_flight: 0,
                    ignore_url_substrings: Vec::new(),
                    ignore_resource_types: Vec::new(),
                    ignore_long_lived: false,
                },
                timeout_ms: 5_000,
            }),
        ))
        .await;
    assert!(
        matches!(outcome, CommandOutcome::Completed { .. }),
        "replayable command must succeed after a reattach: {outcome:?}"
    );
    let events = events.lock().await;
    assert!(
        events.contains(&"browser:reattach".to_string()),
        "reattach path must run: {events:?}"
    );
    assert_eq!(
        launches.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "a reattach must never relaunch the browser"
    );
}

/// A closed popup fails with the exact page-missing message, not a
/// transport-death one -- but the browser process is alive, so reattach
/// still succeeds trivially. That must not be mistaken for a transport
/// story: the page itself is gone, `list_pages` says so, and the command
/// fails permanently on its first and only attempt instead of retrying (or,
/// for a mutating command, being reported as a retryable transport reset).
#[tokio::test]
async fn a_reattach_that_finds_the_page_gone_fails_permanently_without_retrying() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let journal = Arc::new(RecordingJournal {
        events: events.clone(),
        fail_on: None,
        pause_on: None,
        paused: Arc::new(tokio::sync::Notify::new()),
        resume: Arc::new(tokio::sync::Notify::new()),
    });
    let launches = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let workers = Arc::new(WorkerPool::new(
        8,
        Arc::new(FakeFactory {
            events: events.clone(),
            mode: DriverMode::TransportResetReattachesPageClosed,
            launches: Arc::clone(&launches),
        }),
    ));
    let runtime = page_runtime::PageRuntime::new(journal, workers);
    let session = SessionId::new();
    let page = runtime
        .open_browser(session.clone())
        .await
        .expect("open_browser");

    let outcome = runtime
        .execute(envelope(
            session,
            page.id.clone(),
            PrimitiveCommand::TypeText(TypeTextCommand {
                selector: "#field".into(),
                target: None,
                value: "hello".into(),
                clear_first: false,
                expected_url: None,
            }),
        ))
        .await;
    let CommandOutcome::Failed { error, .. } = outcome else {
        panic!("expected Failed, got {outcome:?}");
    };
    assert_eq!(error.code, ErrorCode::NotFound);
    assert_eq!(
        error.message, "browser page is not open",
        "no reattach suffix -- the page is gone, not the transport"
    );
    assert!(!error.retryable);
    let events = events.lock().await;
    assert_eq!(
        events
            .iter()
            .filter(|event| *event == "browser:type_text")
            .count(),
        1,
        "a mutating call on a page that closed must be attempted exactly once: {events:?}"
    );
    assert!(
        events.contains(&"browser:reattach".to_string()),
        "the browser process is alive, so reattach must still run: {events:?}"
    );
    assert_eq!(
        launches.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "a page that merely closed must never trigger a full relaunch"
    );
}

#[tokio::test]
async fn a_dead_browser_revive_reports_state_loss_for_mutating_commands() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let journal = Arc::new(RecordingJournal {
        events: events.clone(),
        fail_on: None,
        pause_on: None,
        paused: Arc::new(tokio::sync::Notify::new()),
        resume: Arc::new(tokio::sync::Notify::new()),
    });
    let workers = Arc::new(WorkerPool::new(
        8,
        Arc::new(FakeFactory {
            events: events.clone(),
            mode: DriverMode::DeadWorkerCommands,
            launches: Default::default(),
        }),
    ));
    let runtime = page_runtime::PageRuntime::new(journal, workers);
    let session = SessionId::new();
    let page = runtime
        .open_browser(session.clone())
        .await
        .expect("open_browser");

    // The mutating command hits the dead worker, and the revival must say
    // so instead of pretending the act happened.
    let outcome = runtime
        .execute(envelope(
            session.clone(),
            page.id.clone(),
            PrimitiveCommand::TypeText(TypeTextCommand {
                selector: "#field".into(),
                target: None,
                value: "hello".into(),
                clear_first: false,
                expected_url: None,
            }),
        ))
        .await;
    let CommandOutcome::Failed {
        error, evidence, ..
    } = outcome
    else {
        panic!("expected Failed, got {outcome:?}");
    };
    assert_eq!(error.code, ErrorCode::TargetDetached);
    assert!(
        error
            .message
            .contains("the browser transport was lost and could not be reattached"),
        "{error:?}"
    );
    assert!(
        evidence.iter().any(|item| matches!(
            item,
            Evidence::Configuration { name, value }
                if name == "browserRevived"
                    && value
                        == "probe: err: injected driver failure \
                            | reattach: reattach failed: browser process exited (unknown) \
                            | original: send failed because receiver is gone"
        )),
        "the probe, reattach, and original messages must all survive as evidence: {evidence:?}"
    );

    // The session is not wedged: the next command lands on the revived page.
    let outcome = runtime
        .execute(envelope(
            session,
            page.id.clone(),
            PrimitiveCommand::WaitFor(WaitForCommand {
                condition: WaitCondition::NetworkQuiet {
                    idle_ms: 100,
                    max_in_flight: 0,
                    ignore_url_substrings: Vec::new(),
                    ignore_resource_types: Vec::new(),
                    ignore_long_lived: false,
                },
                timeout_ms: 5_000,
            }),
        ))
        .await;
    assert!(
        matches!(outcome, CommandOutcome::Completed { .. }),
        "the revived session must keep serving commands: {outcome:?}"
    );
}

/// A closed-session-shaped CDP error does not always mean the browser died:
/// `list_pages` on the CURRENT lease (no reconnect) proves the page is still
/// there, so a Replayable command retries once on that same lease -- no
/// reconnect, no new lease, no relaunch.
#[tokio::test]
async fn a_transient_target_loss_retries_a_replayable_command_on_the_same_lease() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let journal = Arc::new(RecordingJournal {
        events: events.clone(),
        fail_on: None,
        pause_on: None,
        paused: Arc::new(tokio::sync::Notify::new()),
        resume: Arc::new(tokio::sync::Notify::new()),
    });
    let launches = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let workers = Arc::new(WorkerPool::new(
        8,
        Arc::new(FakeFactory {
            events: events.clone(),
            mode: DriverMode::TransientTargetLoss,
            launches: Arc::clone(&launches),
        }),
    ));
    let runtime = page_runtime::PageRuntime::new(journal, workers);
    let session = SessionId::new();
    let page = runtime
        .open_browser(session.clone())
        .await
        .expect("open_browser");

    let outcome = runtime
        .execute(envelope(
            session,
            page.id.clone(),
            PrimitiveCommand::WaitFor(WaitForCommand {
                condition: WaitCondition::NetworkQuiet {
                    idle_ms: 100,
                    max_in_flight: 0,
                    ignore_url_substrings: Vec::new(),
                    ignore_resource_types: Vec::new(),
                    ignore_long_lived: false,
                },
                timeout_ms: 5_000,
            }),
        ))
        .await;
    assert!(
        matches!(outcome, CommandOutcome::Completed { .. }),
        "a same-lease retry must complete once list_pages proves the page is intact: {outcome:?}"
    );
    let events = events.lock().await;
    assert!(
        !events.contains(&"browser:reattach".to_string()),
        "a transient target/session loss must never call reconnect_live_process: {events:?}"
    );
    assert_eq!(
        launches.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "a transient target/session loss must never relaunch the browser"
    );
}

/// The same probe, but for a mutating command: instead of retrying, the
/// original error is recoded as a retryable `targetDetached` with the
/// original diagnostic preserved as evidence -- no reattach, no relaunch.
#[tokio::test]
async fn a_transient_target_loss_recodes_a_mutating_command_as_retryable_target_detached() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let journal = Arc::new(RecordingJournal {
        events: events.clone(),
        fail_on: None,
        pause_on: None,
        paused: Arc::new(tokio::sync::Notify::new()),
        resume: Arc::new(tokio::sync::Notify::new()),
    });
    let launches = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let workers = Arc::new(WorkerPool::new(
        8,
        Arc::new(FakeFactory {
            events: events.clone(),
            mode: DriverMode::TransientTargetLoss,
            launches: Arc::clone(&launches),
        }),
    ));
    let runtime = page_runtime::PageRuntime::new(journal, workers);
    let session = SessionId::new();
    let page = runtime
        .open_browser(session.clone())
        .await
        .expect("open_browser");

    let outcome = runtime
        .execute(envelope(
            session,
            page.id.clone(),
            PrimitiveCommand::Click(ClickCommand {
                selector: "#submit".into(),
                target: None,
                boundary: false,
                expected_url: None,
                modifiers: Vec::new(),
            }),
        ))
        .await;
    let CommandOutcome::Failed {
        error, evidence, ..
    } = outcome
    else {
        panic!("expected Failed, got {outcome:?}");
    };
    assert_eq!(error.code, ErrorCode::TargetDetached);
    assert!(error.retryable);
    assert_eq!(
        error.message,
        "transient target loss; the browser and page are intact -- re-resolve the target and re-issue the command"
    );
    assert!(
        evidence.iter().any(|item| matches!(
            item,
            Evidence::Configuration { name, value }
                if name == "transientTargetLoss" && value == "receiver is gone"
        )),
        "the original diagnostic must survive as evidence: {evidence:?}"
    );
    let events = events.lock().await;
    assert!(
        !events.contains(&"browser:reattach".to_string()),
        "a transient target/session loss must never call reconnect_live_process: {events:?}"
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| *event == "browser:click")
            .count(),
        1,
        "a mutating command must never retry on this path: {events:?}"
    );
    assert_eq!(
        launches.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "a transient target/session loss must never relaunch the browser"
    );
}

/// `list_pages` on the CURRENT lease (no reconnect) proves the page itself
/// is gone: this must fail permanently on the original error, without ever
/// probing `reconnect_live_process` -- the pre-reattach twin of
/// `a_reattach_that_finds_the_page_gone_fails_permanently_without_retrying`.
#[tokio::test]
async fn a_transient_probe_with_the_page_gone_fails_permanently_without_reattach() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let journal = Arc::new(RecordingJournal {
        events: events.clone(),
        fail_on: None,
        pause_on: None,
        paused: Arc::new(tokio::sync::Notify::new()),
        resume: Arc::new(tokio::sync::Notify::new()),
    });
    let launches = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let workers = Arc::new(WorkerPool::new(
        8,
        Arc::new(FakeFactory {
            events: events.clone(),
            mode: DriverMode::TransientTargetLossPageClosed,
            launches: Arc::clone(&launches),
        }),
    ));
    let runtime = page_runtime::PageRuntime::new(journal, workers);
    let session = SessionId::new();
    let page = runtime
        .open_browser(session.clone())
        .await
        .expect("open_browser");

    let outcome = runtime
        .execute(envelope(
            session,
            page.id.clone(),
            PrimitiveCommand::Click(ClickCommand {
                selector: "#submit".into(),
                target: None,
                boundary: false,
                expected_url: None,
                modifiers: Vec::new(),
            }),
        ))
        .await;
    let CommandOutcome::Failed { error, .. } = outcome else {
        panic!("expected Failed, got {outcome:?}");
    };
    assert_eq!(error.code, ErrorCode::BrowserCommandFailed);
    assert_eq!(
        error.message, "receiver is gone",
        "the original message must pass through unchanged"
    );
    assert!(!error.retryable);
    let events = events.lock().await;
    assert!(
        !events.contains(&"browser:reattach".to_string()),
        "a probe that proves the page is gone must never call reconnect_live_process: {events:?}"
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| *event == "browser:click")
            .count(),
        1,
        "a page that is provably gone must be attempted exactly once: {events:?}"
    );
    assert_eq!(
        launches.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "a page that merely closed must never trigger a full relaunch"
    );
}

#[tokio::test]
async fn a_command_that_outlives_its_deadline_fails_instead_of_hanging() {
    let (runtime, session, page, events) = runtime(DriverMode::SlowInspect, None).await;
    let mut request = envelope(
        session,
        page,
        PrimitiveCommand::Inspect(InspectCommand {
            selector: Some("#slow".into()),
            target: None,
            include_html: false,
        }),
    );
    request.deadline = types::WireTimestamp::now() + Duration::from_millis(200);

    let outcome = tokio::time::timeout(StdDuration::from_secs(2), runtime.execute(request))
        .await
        .expect("execute() did not return promptly; envelope deadline may not be enforced");

    assert!(events.lock().await.contains(&"browser:inspect".to_string()));

    let error = match outcome {
        CommandOutcome::Failed { error, .. } | CommandOutcome::RetryableFailure { error, .. } => {
            error
        }
        other => panic!("hung command must fail at its deadline: {other:?}"),
    };
    assert_eq!(error.code, ErrorCode::DeadlineExceeded, "{error:?}");
}

#[tokio::test]
async fn a_typed_value_that_never_lands_fails_verification() {
    // The positive case above only proves the happy path because the fake
    // echoes the typed value back. This one returns a different page state:
    // the runtime's post-type verification must fail the command, or the
    // whole "verify every effect" contract is decorative.
    let (runtime, session, page, _) = runtime(DriverMode::InspectMismatch, None).await;
    let outcome = runtime
        .execute(envelope(
            session,
            page,
            PrimitiveCommand::TypeText(TypeTextCommand {
                selector: "input[name='email']".into(),
                target: None,
                value: "ada@example.test".into(),
                clear_first: true,
                expected_url: None,
            }),
        ))
        .await;
    let error = match outcome {
        CommandOutcome::Failed { error, .. } | CommandOutcome::RetryableFailure { error, .. } => {
            error
        }
        other => panic!("mismatched page state must fail verification: {other:?}"),
    };
    assert_eq!(error.code, ErrorCode::VerificationFailed, "{error:?}");
}

#[tokio::test]
async fn a_phone_number_an_input_mask_reformats_verifies_by_its_digits() {
    for (typed, verified) in [("555-010-0199", true), ("555-010-0198", false)] {
        let (runtime, session, page, _) = runtime(DriverMode::MaskedPhone, None).await;
        let outcome = runtime
            .execute(envelope(
                session,
                page,
                PrimitiveCommand::TypeText(TypeTextCommand {
                    selector: "input[name='phone']".into(),
                    target: None,
                    value: typed.into(),
                    clear_first: true,
                    expected_url: None,
                }),
            ))
            .await;
        assert_eq!(
            matches!(outcome, CommandOutcome::Completed { .. }),
            verified,
            "{typed}: {outcome:?}"
        );
    }
}

#[tokio::test]
async fn append_without_clear_verifies_when_inspected_text_ends_with_typed_value() {
    // clear_first: false into a non-empty field leaves the independent
    // inspect reading prefilled-plus-typed, not the typed value alone; that
    // must still verify instead of being treated as a mismatch.
    let (runtime, session, page, _) = runtime(DriverMode::AppendPrefill, None).await;
    let outcome = runtime
        .execute(envelope(
            session,
            page,
            PrimitiveCommand::TypeText(TypeTextCommand {
                selector: "input[name='email']".into(),
                target: None,
                value: "x".into(),
                clear_first: false,
                expected_url: None,
            }),
        ))
        .await;
    assert!(
        matches!(outcome, CommandOutcome::Completed { .. }),
        "{outcome:?}"
    );
}

#[tokio::test]
async fn control_action_select_many_completes_with_typed_selection_evidence() {
    let (runtime, session, page, _) = runtime(DriverMode::Succeed, None).await;
    let outcome = runtime
        .execute(envelope(
            session,
            page,
            PrimitiveCommand::ControlAction(ControlActionCommand {
                target: form_control_target("listbox", "Toppings"),
                action: ControlAction::SelectMany {
                    values: vec!["ham".into(), "olives".into()],
                },
            }),
        ))
        .await;
    let CommandOutcome::Completed { evidence, .. } = outcome else {
        panic!("expected Completed, got {outcome:?}");
    };
    assert!(evidence.iter().any(|item| matches!(
        item,
        Evidence::ControlAction { action }
            if action.operation == FormControlOperation::SelectMany
                && action.state
                    == FormControlState::Selection {
                        values: vec!["ham".into(), "olives".into()],
                    }
    )));
}

#[tokio::test]
async fn control_action_clear_completes_with_typed_empty_evidence() {
    let (runtime, session, page, _) = runtime(DriverMode::Succeed, None).await;
    let outcome = runtime
        .execute(envelope(
            session,
            page,
            PrimitiveCommand::ControlAction(ControlActionCommand {
                target: form_control_target("textbox", "Email"),
                action: ControlAction::Clear,
            }),
        ))
        .await;
    let CommandOutcome::Completed { evidence, .. } = outcome else {
        panic!("expected Completed, got {outcome:?}");
    };
    assert!(evidence.iter().any(|item| matches!(
        item,
        Evidence::ControlAction { action }
            if action.operation == FormControlOperation::Clear
                && action.state == FormControlState::Empty
    )));
}

#[tokio::test]
async fn archived_history_never_authorizes_recovery_evidence_or_session_ownership() {
    for (damage, completed) in [
        (b"damaged executing transition\n".as_slice(), false),
        (b"unfinished".as_slice(), false),
        (b"damaged terminal transition\n".as_slice(), true),
    ] {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("commands.jsonl");
        let command = envelope(
            SessionId::new(),
            PageId::new(),
            PrimitiveCommand::Navigate(NavigateCommand {
                url: "https://example.test".into(),
                wait_until: WaitUntil::Interactive,
                timeout_ms: 1000,
            }),
        );
        let id = command.command_id.clone();
        let journal = JsonlJournal::open(&path).await.unwrap();
        journal
            .append(JournalRecord {
                sequence: 0,
                recorded_at: types::WireTimestamp::now(),
                command_id: id.clone(),
                phase: if completed {
                    CommandPhase::Completed
                } else {
                    CommandPhase::Accepted
                },
                envelope: Some(command),
                outcome: completed.then(|| CommandOutcome::Completed {
                    command_id: id.clone(),
                    evidence: vec![],
                }),
                prepared_result: None,
            })
            .await
            .unwrap();
        drop(journal);
        use std::io::Write;
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(damage)
            .unwrap();
        let journal = Arc::new(JsonlJournal::open(&path).await.unwrap());
        let events = Arc::new(Mutex::new(Vec::new()));
        let workers = Arc::new(WorkerPool::new(
            1,
            Arc::new(FakeFactory {
                events: events.clone(),
                mode: DriverMode::Succeed,
                launches: Default::default(),
            }),
        ));
        let runtime = page_runtime::PageRuntime::new(journal.clone(), workers);
        assert!(matches!(
            runtime.recover_command(id.clone()).await,
            CommandOutcome::NeedsReconciliation { .. }
        ));
        assert!(runtime.command_session(&id).await.is_err());
        assert!(runtime.evidence_for_command(id).await.is_err());
        assert!(
            events.lock().await.is_empty(),
            "uncertain history must not dispatch a browser command"
        );
        let fresh = CommandId::new();
        journal
            .append(JournalRecord {
                sequence: 0,
                recorded_at: types::WireTimestamp::now(),
                command_id: fresh.clone(),
                phase: CommandPhase::Accepted,
                envelope: None,
                outcome: None,
                prepared_result: None,
            })
            .await
            .unwrap();
        assert_eq!(
            journal.history(fresh).await.unwrap().incompatible_records,
            0
        );
    }
}

fn fake_wait_observation(condition: &types::WaitCondition) -> worker_pool::wait::WaitObservation {
    use worker_pool::wait::WaitObservation;
    let text = |matcher: &types::TextMatch| match matcher {
        types::TextMatch::Exact(value) | types::TextMatch::Contains(value) => value.clone(),
        types::TextMatch::Regex(_) => panic!("regex fixture needs an explicit observed value"),
    };
    match condition {
        types::WaitCondition::Element { .. } => WaitObservation::Element(true),
        types::WaitCondition::Text { matcher, .. }
        | types::WaitCondition::Value { matcher, .. } => WaitObservation::Text(vec![text(matcher)]),
        types::WaitCondition::Url { matcher } => WaitObservation::Url(text(matcher)),
        types::WaitCondition::Document { .. } => WaitObservation::Document("complete".into()),
        types::WaitCondition::NetworkQuiet { .. } => WaitObservation::Network {
            in_flight: 0,
            excluded_classes: vec![],
        },
    }
}

#[tokio::test]
async fn cookie_support_does_not_enable_http_routing() {
    let (url, requests) = counted_http_fixture().await;
    let (runtime, session, page, events, _root) = adaptive_runtime(DriverMode::CookieOnly).await;
    runtime
        .set_url(&page, url.clone(), "interactive")
        .await
        .unwrap();
    events.lock().await.push(format!("url:{url}"));
    let evidence = completed_evidence(
        runtime
            .execute(envelope(
                session,
                page,
                PrimitiveCommand::Inspect(InspectCommand::default()),
            ))
            .await,
    );
    assert!(evidence.iter().any(|item| matches!(
        item,
        Evidence::ExecutionPath {
            path: ExecutionPath::Browser,
            ..
        }
    )));
    assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 0);
    let events = events.lock().await;
    assert!(events.contains(&"browser:inspect".to_string()));
    assert!(!events.contains(&"http:state".to_string()));
}

struct LifecycleTestWorker {
    id: WorkerId,
    profile: PathBuf,
    listed_pages: Arc<Mutex<Vec<PageEvidence>>>,
    current_url_value: Arc<Mutex<Option<String>>>,
    current_url_calls: Arc<std::sync::atomic::AtomicUsize>,
    click_opens_dialog: Arc<std::sync::atomic::AtomicBool>,
}

#[async_trait]
impl BrowserWorker for LifecycleTestWorker {
    fn worker_id(&self) -> WorkerId {
        self.id.clone()
    }
    fn profile_dir(&self) -> &Path {
        &self.profile
    }
    async fn close(&self) -> Result<(), CommandError> {
        Ok(())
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
}

#[async_trait]
impl worker_pool::TabsEngine for LifecycleTestWorker {
    async fn open_page(&self, _page_id: PageId) -> Result<(), CommandError> {
        Ok(())
    }
    async fn list_pages(&self, _: &types::ListPagesCommand) -> Result<Vec<Evidence>, CommandError> {
        Ok(vec![Evidence::Pages {
            pages: self.listed_pages.lock().await.clone(),
        }])
    }
    async fn close_page_command(
        &self,
        cmd: &types::ClosePageCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        Ok(vec![Evidence::Page {
            page_id: cmd.page_id.clone(),
            url: String::new(),
            title: String::new(),
        }])
    }
}

#[async_trait]
impl worker_pool::NavigationEngine for LifecycleTestWorker {
    async fn navigate(
        &self,
        _: &PageId,
        command: &NavigateCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        Ok(vec![Evidence::Navigation {
            url: command.url.clone(),
            title: "Navigated".into(),
        }])
    }
}

#[async_trait]
impl worker_pool::ObservationEngine for LifecycleTestWorker {
    async fn inspect(&self, _: &PageId, _: &InspectCommand) -> Result<Vec<Evidence>, CommandError> {
        Ok(vec![Evidence::Inspection {
            selector: None,
            url: "https://app.example.test/inspected".into(),
            title: "Inspected".into(),
            text: "ok".into(),
            html: None,
            truncated: false,
        }])
    }

    async fn current_url(&self, _: &PageId) -> Option<String> {
        self.current_url_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.current_url_value.lock().await.clone()
    }
}

#[async_trait]
impl worker_pool::InputEngine for LifecycleTestWorker {
    async fn click(
        &self,
        _: &PageId,
        cmd: &types::ClickCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        let mut evidence = vec![Evidence::Element {
            selector: cmd.selector.clone(),
            text: None,
        }];
        if self
            .click_opens_dialog
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            evidence.push(Evidence::Configuration {
                name: "dialogOpened".into(),
                value: "alert".into(),
            });
        }
        Ok(evidence)
    }
    async fn type_text(
        &self,
        _: &PageId,
        _: &types::TypeTextCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        Ok(Vec::new())
    }
}

#[async_trait]
impl worker_pool::EventsEngine for LifecycleTestWorker {
    async fn click_and_wait_for_popup(
        &self,
        opener: &PageId,
        _: &types::ClickAndWaitForPopupCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        Ok(vec![Evidence::Popup {
            opener_page_id: opener.clone(),
            page_id: PageId::new(),
            url: "https://popup.example.test/auth".into(),
            title: "Popup".into(),
        }])
    }
}

struct LifecycleTestFactory {
    worker: Arc<LifecycleTestWorker>,
}

#[async_trait]
impl worker_pool::WorkerFactory for LifecycleTestFactory {
    async fn launch(&self, _: &SessionId) -> Result<Arc<dyn BrowserWorker>, CommandError> {
        Ok(self.worker.clone())
    }
}

#[tokio::test]
async fn list_pages_registers_discovered_pages_without_pruning_or_resurrecting_closed() {
    let root = tempfile::tempdir().unwrap();
    let listed_pages = Arc::new(Mutex::new(Vec::<PageEvidence>::new()));
    let worker = Arc::new(LifecycleTestWorker {
        id: WorkerId::new(),
        profile: root.path().to_path_buf(),
        listed_pages: listed_pages.clone(),
        current_url_value: Arc::new(Mutex::new(None)),
        current_url_calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        click_opens_dialog: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    });
    let pool = Arc::new(WorkerPool::new(
        4,
        Arc::new(LifecycleTestFactory { worker }),
    ));
    let journal = Arc::new(
        workflow_journal::JsonlJournal::open(root.path().join("journal.jsonl"))
            .await
            .unwrap(),
    );
    let runtime = page_runtime::PageRuntime::new(journal, pool);

    let session_a = SessionId::new();
    let session_b = SessionId::new();
    let page_a = runtime.open_browser(session_a.clone()).await.unwrap();
    let other_page_a = runtime.open_browser(session_a.clone()).await.unwrap();
    let popup_id = PageId::new();

    runtime
        .set_url(
            &page_a.id,
            "https://app.example.test/fresh".into(),
            "complete",
        )
        .await
        .unwrap();
    // ListPages returns popup_id (new) and omits other_page_a (must NOT prune).
    *listed_pages.lock().await = vec![
        PageEvidence {
            page_id: page_a.id.clone(),
            url: "https://app.example.test/opener".into(),
            title: "Opener".into(),
        },
        PageEvidence {
            page_id: popup_id.clone(),
            url: "https://app.example.test/popup".into(),
            title: "Popup".into(),
        },
    ];
    let outcome = runtime
        .execute(envelope(
            session_a.clone(),
            page_a.id.clone(),
            PrimitiveCommand::ListPages(types::ListPagesCommand),
        ))
        .await;
    assert!(matches!(outcome, CommandOutcome::Completed { .. }));
    let existing = runtime.get(&page_a.id).await.unwrap();
    assert_eq!(
        existing.url.as_deref(),
        Some("https://app.example.test/fresh")
    );
    assert_eq!(existing.ready_state, "complete");
    let discovered = runtime.get(&popup_id).await.unwrap();
    assert_eq!(discovered.session_id, session_a);
    assert_eq!(
        discovered.url.as_deref(),
        Some("https://app.example.test/popup")
    );
    assert!(
        runtime.get(&other_page_a.id).await.is_ok(),
        "absent page must not be pruned on ListPages"
    );

    // Session B listing page_a must NOT steal ownership from Session A.
    let _page_b = runtime.open_browser(session_b.clone()).await.unwrap();
    let outcome = runtime
        .execute(CommandEnvelope {
            schema_version: CommandEnvelope::SCHEMA_VERSION,
            command_id: CommandId::new(),
            workflow_id: WorkflowId::new(),
            attempt_id: AttemptId::new(),
            session_id: session_b.clone(),
            page_id: None,
            deadline: types::WireTimestamp::now() + jiff::SignedDuration::from_secs(30),
            command: RuntimeCommand::Primitive(PrimitiveCommand::ListPages(
                types::ListPagesCommand,
            )),
        })
        .await;
    assert!(matches!(outcome, CommandOutcome::Completed { .. }));
    assert_eq!(runtime.get(&page_a.id).await.unwrap().session_id, session_a);

    // Close popup_id; a subsequent stale ListPages must NOT resurrect it.
    let outcome = runtime
        .execute(envelope(
            session_a.clone(),
            popup_id.clone(),
            PrimitiveCommand::ClosePage(types::ClosePageCommand {
                page_id: popup_id.clone(),
            }),
        ))
        .await;
    assert!(matches!(outcome, CommandOutcome::Completed { .. }));
    assert!(runtime.get(&popup_id).await.is_err());

    let outcome = runtime
        .execute(envelope(
            session_a.clone(),
            page_a.id.clone(),
            PrimitiveCommand::ListPages(types::ListPagesCommand),
        ))
        .await;
    assert!(matches!(outcome, CommandOutcome::Completed { .. }));
    assert!(
        runtime.get(&popup_id).await.is_err(),
        "closed page must not be resurrected by stale ListPages"
    );
}

#[tokio::test]
async fn url_syncs_from_evidence_and_current_url_while_ignoring_popup_and_dialog() {
    let root = tempfile::tempdir().unwrap();
    let current_url_value = Arc::new(Mutex::new(Some(
        "https://app.example.test/after-click".to_string(),
    )));
    let current_url_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let click_opens_dialog = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let worker = Arc::new(LifecycleTestWorker {
        id: WorkerId::new(),
        profile: root.path().to_path_buf(),
        listed_pages: Arc::new(Mutex::new(Vec::new())),
        current_url_value: current_url_value.clone(),
        current_url_calls: current_url_calls.clone(),
        click_opens_dialog: click_opens_dialog.clone(),
    });
    let pool = Arc::new(WorkerPool::new(
        4,
        Arc::new(LifecycleTestFactory { worker }),
    ));
    let journal = Arc::new(
        workflow_journal::JsonlJournal::open(root.path().join("journal.jsonl"))
            .await
            .unwrap(),
    );
    let runtime = page_runtime::PageRuntime::new(journal, pool);

    let session = SessionId::new();
    let page = runtime.open_browser(session.clone()).await.unwrap();
    runtime
        .set_url(
            &page.id,
            "https://app.example.test/start".into(),
            "interactive",
        )
        .await
        .unwrap();

    // Non-replayable Click with no URL in evidence queries current_url().
    let outcome = runtime
        .execute(envelope(
            session.clone(),
            page.id.clone(),
            PrimitiveCommand::Click(types::ClickCommand {
                selector: "#go".into(),
                target: None,
                boundary: false,
                expected_url: None,
                modifiers: Vec::new(),
            }),
        ))
        .await;
    assert!(matches!(outcome, CommandOutcome::Completed { .. }));
    assert_eq!(
        runtime.get(&page.id).await.unwrap().url.as_deref(),
        Some("https://app.example.test/after-click")
    );
    assert_eq!(
        current_url_calls.load(std::sync::atomic::Ordering::SeqCst),
        1
    );

    // Click that opens a dialog must NOT call current_url().
    click_opens_dialog.store(true, std::sync::atomic::Ordering::SeqCst);
    *current_url_value.lock().await = Some("https://app.example.test/should-not-read".into());
    let outcome = runtime
        .execute(envelope(
            session.clone(),
            page.id.clone(),
            PrimitiveCommand::Click(types::ClickCommand {
                selector: "#alert".into(),
                target: None,
                boundary: false,
                expected_url: None,
                modifiers: Vec::new(),
            }),
        ))
        .await;
    assert!(matches!(outcome, CommandOutcome::Completed { .. }));
    assert_eq!(
        runtime.get(&page.id).await.unwrap().url.as_deref(),
        Some("https://app.example.test/after-click")
    );
    assert_eq!(
        current_url_calls.load(std::sync::atomic::Ordering::SeqCst),
        1
    );

    // ClickAndWaitForPopup must NOT overwrite opener URL with popup URL.
    let outcome = runtime
        .execute(envelope(
            session.clone(),
            page.id.clone(),
            PrimitiveCommand::ClickAndWaitForPopup(types::ClickAndWaitForPopupCommand {
                selector: "#popup".into(),
                target: None,
                timeout_ms: 5_000,
            }),
        ))
        .await;
    assert!(matches!(outcome, CommandOutcome::Completed { .. }));
    assert_eq!(
        runtime.get(&page.id).await.unwrap().url.as_deref(),
        Some("https://app.example.test/after-click")
    );

    // Replayable Inspect updates URL from Evidence::Inspection without calling current_url().
    let outcome = runtime
        .execute(envelope(
            session.clone(),
            page.id.clone(),
            PrimitiveCommand::Inspect(InspectCommand::default()),
        ))
        .await;
    assert!(matches!(outcome, CommandOutcome::Completed { .. }));
    assert_eq!(
        runtime.get(&page.id).await.unwrap().url.as_deref(),
        Some("https://app.example.test/inspected")
    );
    assert_eq!(
        current_url_calls.load(std::sync::atomic::Ordering::SeqCst),
        1
    );
}
