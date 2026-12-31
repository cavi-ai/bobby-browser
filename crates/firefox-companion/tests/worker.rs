use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use worker_pool::TabsEngine;

use artifact_store::ArtifactStore;
use async_trait::async_trait;
use companion_core::AttachmentLease;
use companion_protocol::{BrowserEngine, BrowserIdentity, CompanionCapabilities, InteractionPath};
use firefox_companion::{
    BidiEvent, BidiTransport, ExtensionControl, ExtensionObservation, ExtensionObserver,
    ExtensionPageBinding, FingerprintApplyPlan, FingerprintConfig, FirefoxBidiHost,
    FirefoxCompanionWorker, TargetLocation, MAX_TRACKED_PAGES,
};
use serde_json::{json, Value};
use tokio::sync::{broadcast, Mutex, Notify};
use types::{
    AttachmentId, ClickAndWaitForDownloadCommand, ClickAndWaitForPopupCommand, ClickCommand,
    ClickModifier, ClosePageCommand, CommandError, CompanionId, ControlAction,
    ControlActionCommand, ErrorCode, ErrorLayer, Evidence, FormControlTarget, InspectCommand,
    ListPagesCommand, NavigateCommand, OpenPageCommand, PageId, ProfileId, SemanticTargetSegment,
    SessionId, TargetSpec, TextMatch, TypeTextCommand, UploadFilesCommand, WaitCondition,
    WaitForCommand, WaitUntil, WorkerId,
};
use worker_pool::BrowserWorker;

#[derive(Debug, Clone, PartialEq)]
struct BidiCall {
    method: String,
    params: Value,
}

struct FakeBidi {
    calls: Mutex<Vec<BidiCall>>,
    scripted: Mutex<VecDeque<Result<Value, CommandError>>>,
    preflight: Mutex<VecDeque<Result<Value, CommandError>>>,
    blocked: Mutex<Option<BlockedSend>>,
    subscribe_error: Mutex<Option<CommandError>>,
    refused: Mutex<Option<(&'static str, CommandError)>>,
    subscribe_response: Mutex<Value>,
    tree: Mutex<Value>,
    titles: Mutex<HashMap<String, String>>,
    closed_titles: Mutex<Vec<String>>,
    transport_closes: AtomicUsize,
    dead: AtomicBool,
    events: broadcast::Sender<BidiEvent>,
}

struct BlockedSend {
    method: &'static str,
    expression_contains: Option<&'static str>,
    matches_to_skip: usize,
    started: Arc<Notify>,
    release: Arc<Notify>,
}

struct BlockControl {
    started: Arc<Notify>,
    release: Arc<Notify>,
}

impl FakeBidi {
    fn new(scripted: Vec<Result<Value, CommandError>>) -> Arc<Self> {
        let (events, _) = broadcast::channel(2);
        Arc::new(Self {
            calls: Mutex::new(Vec::new()),
            scripted: Mutex::new(scripted.into()),
            preflight: Mutex::new(VecDeque::new()),
            blocked: Mutex::new(None),
            subscribe_error: Mutex::new(None),
            refused: Mutex::new(None),
            subscribe_response: Mutex::new(json!({})),
            tree: Mutex::new(json!({"contexts": []})),
            titles: Mutex::new(HashMap::new()),
            closed_titles: Mutex::new(Vec::new()),
            transport_closes: AtomicUsize::new(0),
            dead: AtomicBool::new(false),
            events,
        })
    }

    async fn block_once(
        &self,
        method: &'static str,
        expression_contains: Option<&'static str>,
    ) -> BlockControl {
        self.block_after_matches(method, expression_contains, 0)
            .await
    }

    async fn block_after_matches(
        &self,
        method: &'static str,
        expression_contains: Option<&'static str>,
        matches_to_skip: usize,
    ) -> BlockControl {
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        *self.blocked.lock().await = Some(BlockedSend {
            method,
            expression_contains,
            matches_to_skip,
            started: Arc::clone(&started),
            release: Arc::clone(&release),
        });
        BlockControl { started, release }
    }

    async fn fail_subscribe(&self, error: CommandError) {
        *self.subscribe_error.lock().await = Some(error);
    }

    /// Every later send of `method` is recorded and then answered with `error`.
    async fn refuse(&self, method: &'static str, error: CommandError) {
        *self.refused.lock().await = Some((method, error));
    }

    async fn set_subscribe_response(&self, response: Value) {
        *self.subscribe_response.lock().await = response;
    }

    async fn set_tree(&self, tree: Value) {
        *self.tree.lock().await = tree;
    }

    async fn calls(&self) -> Vec<BidiCall> {
        self.calls.lock().await.clone()
    }

    async fn set_preflight(&self, responses: Vec<Result<Value, CommandError>>) {
        *self.preflight.lock().await = responses.into();
    }

    async fn title(&self, context: &str) -> Option<String> {
        self.titles.lock().await.get(context).cloned()
    }

    async fn closed_titles(&self) -> Vec<String> {
        self.closed_titles.lock().await.clone()
    }

    fn transport_close_count(&self) -> usize {
        self.transport_closes.load(Ordering::SeqCst)
    }

    fn kill(&self) {
        self.dead.store(true, Ordering::Release);
    }

    fn emit(&self, method: &str, params: Value) {
        self.events
            .send(BidiEvent {
                method: method.into(),
                params,
            })
            .unwrap();
    }
}

#[async_trait]
impl BidiTransport for FakeBidi {
    async fn send(&self, method: &str, params: Value) -> Result<Value, CommandError> {
        if self.dead.load(Ordering::Acquire) {
            return Err(CommandError {
                code: ErrorCode::BrowserCommandFailed,
                message: "Firefox BiDi connection closed".into(),
                layer: ErrorLayer::Driver,
                retryable: true,
            });
        }
        let mut calls = self.calls.lock().await;
        calls.push(BidiCall {
            method: method.into(),
            params: params.clone(),
        });
        let call_number = calls.len();
        drop(calls);
        let blocked = {
            let mut blocked = self.blocked.lock().await;
            let matches = blocked.as_ref().is_some_and(|blocked| {
                blocked.method == method
                    && blocked.expression_contains.is_none_or(|needle| {
                        params["expression"]
                            .as_str()
                            .is_some_and(|expression| expression.contains(needle))
                    })
            });
            if !matches {
                None
            } else if blocked
                .as_ref()
                .expect("matching blocked send exists")
                .matches_to_skip
                > 0
            {
                blocked
                    .as_mut()
                    .expect("matching blocked send exists")
                    .matches_to_skip -= 1;
                None
            } else {
                blocked.take()
            }
        };
        if let Some(blocked) = blocked {
            blocked.started.notify_one();
            blocked.release.notified().await;
        }
        if let Some((refused, error)) = self.refused.lock().await.as_ref() {
            if *refused == method {
                return Err(error.clone());
            }
        }
        if method == "session.subscribe" {
            assert!(
                self.events.receiver_count() > 0,
                "event receiver must exist before the remote subscription is enabled"
            );
            if let Some(error) = self.subscribe_error.lock().await.take() {
                return Err(error);
            }
            return Ok(self.subscribe_response.lock().await.clone());
        }
        if method == "script.addPreloadScript" {
            return Ok(json!({"script": format!("preload-{call_number}")}));
        }
        if method == "script.removePreloadScript" {
            return Ok(json!({}));
        }
        if matches!(
            method,
            "emulation.setUserAgentOverride"
                | "emulation.setLocaleOverride"
                | "emulation.setTimezoneOverride"
                | "browsingContext.setViewport"
        ) {
            return Ok(json!({}));
        }
        if method == "script.evaluate" && params["expression"] == "document.title" {
            let context = params["target"]["context"].as_str().unwrap();
            let title = self
                .titles
                .lock()
                .await
                .get(context)
                .cloned()
                .unwrap_or_else(|| "Original tab title".into());
            return Ok(json!({"result": {"type": "string", "value": title}}));
        }
        if method == "script.evaluate" && params["expression"] == "globalThis.location.href" {
            // Queued responses win (wait_for tests script exact URLs); the
            // canned URL covers close_page's pre-teardown capture, which
            // older test queues never accounted for.
            if let Some(response) = self.scripted.lock().await.pop_front() {
                return response;
            }
            return Ok(
                json!({"result": {"type": "string", "value": "https://example.test/closed"}}),
            );
        }
        if method == "script.evaluate"
            && params["expression"]
                .as_str()
                .is_some_and(|expression| expression.contains("document.title="))
        {
            let context = params["target"]["context"].as_str().unwrap();
            let expression = params["expression"].as_str().unwrap();
            if let Some(title) = assigned_title(expression) {
                self.titles.lock().await.insert(context.into(), title);
            }
            return Ok(json!({"result": {"type": "boolean", "value": true}}));
        }
        if method == "browsingContext.getTree" {
            let tree = self.tree.lock().await.clone();
            if let Some(root) = params.get("root").and_then(Value::as_str) {
                if let Some(matched) =
                    tree.get("contexts")
                        .and_then(Value::as_array)
                        .and_then(|contexts| {
                            contexts.iter().find(|ctx| {
                                ctx.get("context").and_then(Value::as_str) == Some(root)
                            })
                        })
                {
                    return Ok(json!({"contexts": [matched.clone()]}));
                }
            }
            return Ok(tree);
        }
        if method == "script.evaluate"
            && params["expression"]
                .as_str()
                .is_some_and(|expression| expression.contains("JSON.stringify({valid:"))
        {
            return Ok(
                json!({"result": {"type": "string", "value": "{\"valid\":true,\"message\":\"\"}"}}),
            );
        }
        if method == "script.evaluate"
            && params["expression"]
                .as_str()
                .is_some_and(|expression| expression.contains("automationTypedControlValue"))
        {
            return Ok(json!({
                "result": {
                    "type": "string",
                    "value": "{\"automationTypedControlValue\":\"Hi\"}"
                }
            }));
        }
        if method == "script.callFunction" {
            if params["functionDeclaration"]
                .as_str()
                .is_some_and(|declaration| declaration.contains("automationDownloadLink"))
            {
                return Ok(json!({"result":{"type":"boolean","value":false}}));
            }
            if params["functionDeclaration"]
                .as_str()
                .is_some_and(|declaration| declaration.starts_with("function(el){return Boolean("))
            {
                return self
                    .scripted
                    .lock()
                    .await
                    .pop_front()
                    .unwrap_or_else(|| Ok(json!({})));
            }
            if params["functionDeclaration"]
                .as_str()
                .is_some_and(|declaration| declaration.contains("automationScrollMetrics"))
            {
                return Ok(json!({
                    "result": {
                        "type": "string",
                        "value": "{\"needed\":false,\"currentY\":0,\"targetY\":0,\"viewportHeight\":800,\"pageHeight\":800}"
                    }
                }));
            }
            if params["functionDeclaration"]
                .as_str()
                .is_some_and(|declaration| declaration.contains("automationPointerBounds"))
            {
                return Ok(json!({
                    "result": {
                        "type": "string",
                        "value": "{\"cx\":960,\"cy\":540,\"width\":1920,\"height\":1080}"
                    }
                }));
            }
            if let Some(response) = self.preflight.lock().await.pop_front() {
                return response;
            }
            let shared_id = params["arguments"][0]["sharedId"]
                .as_str()
                .unwrap_or("preflight-element");
            return Ok(json!({"result": {"type": "node", "sharedId": shared_id}}));
        }
        if let Some(response) = self.scripted.lock().await.pop_front() {
            if method == "browsingContext.create" {
                if let Ok(response) = &response {
                    if let Some(context) = response.get("context").and_then(Value::as_str) {
                        self.titles
                            .lock()
                            .await
                            .insert(context.into(), "Original tab title".into());
                    }
                }
            }
            return response;
        }
        if method == "browsingContext.create" {
            let context = format!("context-{call_number}");
            self.titles
                .lock()
                .await
                .insert(context.clone(), "Original tab title".into());
            return Ok(json!({"context": context}));
        }
        if method == "browsingContext.close" {
            let context = params["context"].as_str().unwrap();
            if let Some(title) = self.titles.lock().await.remove(context) {
                self.closed_titles.lock().await.push(title);
            }
        }
        Ok(json!({}))
    }

    fn subscribe_events(&self) -> Option<broadcast::Receiver<BidiEvent>> {
        Some(self.events.subscribe())
    }

    async fn reconnect_live(&self) -> Result<(), CommandError> {
        self.dead.store(false, Ordering::Release);
        Ok(())
    }

    async fn close(&self) -> Result<(), CommandError> {
        self.transport_closes.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

fn assigned_title(expression: &str) -> Option<String> {
    let encoded = expression
        .split_once("document.title=")?
        .1
        .split_once(";return")?
        .0;
    serde_json::from_str(encoded).ok()
}

struct FakeObserver {
    calls: AtomicUsize,
    bindings: Mutex<Vec<PageId>>,
    releases: Arc<AtomicUsize>,
    release_error: Option<CommandError>,
    observation: ExtensionObservation,
}

struct CandidateObserver;

#[async_trait]
impl ExtensionObserver for CandidateObserver {
    async fn begin_page_binding(
        &self,
        _lease: &AttachmentLease,
        _page_id: &PageId,
    ) -> Result<Box<dyn ExtensionPageBinding>, CommandError> {
        Ok(Box::new(FakePageBinding {
            nonce: "c9506f20-3021-4c15-b389-0ca762f89415".into(),
        }))
    }

    async fn observe(
        &self,
        _lease: &AttachmentLease,
        _page_id: &PageId,
        _command: &InspectCommand,
    ) -> Result<ExtensionObservation, CommandError> {
        panic!("candidate collection must use the bounded accessibility snapshot")
    }

    async fn release_page_binding(
        &self,
        _lease: &AttachmentLease,
        _page_id: &PageId,
    ) -> Result<(), CommandError> {
        Ok(())
    }

    async fn a11y_snapshot(
        &self,
        _lease: &AttachmentLease,
        _page_id: &PageId,
        max_nodes: u32,
        _target: Option<&TargetSpec>,
        include_text: bool,
    ) -> Result<firefox_companion::AccessibilitySnapshot, CommandError> {
        if include_text {
            return Ok((
                vec![types::AccessibilityNode {
                    role: Some("StaticText".into()),
                    name: Some("hidden-file=hidden-bytes-7731;".into()),
                    ..types::AccessibilityNode::default()
                }],
                false,
            )
                .into());
        }
        assert_eq!(max_nodes, 1024);
        Ok((
            vec![types::AccessibilityNode {
                role: Some("main".into()),
                name: Some("Example".into()),
                children: vec![types::AccessibilityNode {
                    role: Some("link".into()),
                    name: Some("Learn more".into()),
                    description: Some("Documentation".into()),
                    children: Vec::new(),
                    ..types::AccessibilityNode::default()
                }],
                ..types::AccessibilityNode::default()
            }],
            false,
        )
            .into())
    }
}

impl FakeObserver {
    fn new(observation: ExtensionObservation) -> Arc<Self> {
        Arc::new(Self {
            calls: AtomicUsize::new(0),
            bindings: Mutex::new(Vec::new()),
            releases: Arc::new(AtomicUsize::new(0)),
            release_error: None,
            observation,
        })
    }

    fn with_release_counter(
        observation: ExtensionObservation,
        releases: Arc<AtomicUsize>,
    ) -> Arc<Self> {
        Arc::new(Self {
            calls: AtomicUsize::new(0),
            bindings: Mutex::new(Vec::new()),
            releases,
            release_error: None,
            observation,
        })
    }

    fn with_release_error(
        observation: ExtensionObservation,
        releases: Arc<AtomicUsize>,
        release_error: CommandError,
    ) -> Arc<Self> {
        Arc::new(Self {
            calls: AtomicUsize::new(0),
            bindings: Mutex::new(Vec::new()),
            releases,
            release_error: Some(release_error),
            observation,
        })
    }
}

struct FakePageBinding {
    nonce: String,
}

struct BlockingPageBinding {
    nonce: String,
    started: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait]
impl ExtensionPageBinding for BlockingPageBinding {
    fn nonce(&self) -> &str {
        &self.nonce
    }

    async fn complete(self: Box<Self>) -> Result<(), CommandError> {
        self.started.notify_one();
        self.release.notified().await;
        Ok(())
    }
}

struct BlockingObserver {
    started: Arc<Notify>,
    release: Arc<Notify>,
}

struct BlockingOnceObserver {
    calls: AtomicUsize,
    started: Arc<Notify>,
    release: Arc<Notify>,
    releases: Arc<AtomicUsize>,
}

struct BlockingCleanupObserver {
    started: Arc<Notify>,
    release: Arc<Notify>,
    releases: Arc<AtomicUsize>,
}

struct HangingFirstReleaseObserver {
    first_page: Mutex<Option<PageId>>,
    attempts: Arc<AtomicUsize>,
    successful_releases: Arc<AtomicUsize>,
    timeout: Duration,
}

#[async_trait]
impl ExtensionObserver for BlockingObserver {
    async fn begin_page_binding(
        &self,
        _lease: &AttachmentLease,
        _page_id: &PageId,
    ) -> Result<Box<dyn ExtensionPageBinding>, CommandError> {
        Ok(Box::new(BlockingPageBinding {
            nonce: "b5f6319a-6b36-43cb-9464-d337fc9d8201".into(),
            started: Arc::clone(&self.started),
            release: Arc::clone(&self.release),
        }))
    }

    async fn observe(
        &self,
        _lease: &AttachmentLease,
        _page_id: &PageId,
        _command: &InspectCommand,
    ) -> Result<ExtensionObservation, CommandError> {
        Ok(observation())
    }

    async fn release_page_binding(
        &self,
        _lease: &AttachmentLease,
        _page_id: &PageId,
    ) -> Result<(), CommandError> {
        Ok(())
    }
}

#[async_trait]
impl ExtensionObserver for BlockingOnceObserver {
    async fn begin_page_binding(
        &self,
        _lease: &AttachmentLease,
        _page_id: &PageId,
    ) -> Result<Box<dyn ExtensionPageBinding>, CommandError> {
        let first = self.calls.fetch_add(1, Ordering::SeqCst) == 0;
        if first {
            Ok(Box::new(BlockingPageBinding {
                nonce: "b5f6319a-6b36-43cb-9464-d337fc9d8201".into(),
                started: Arc::clone(&self.started),
                release: Arc::clone(&self.release),
            }))
        } else {
            Ok(Box::new(FakePageBinding {
                nonce: "b5f6319a-6b36-43cb-9464-d337fc9d8201".into(),
            }))
        }
    }

    async fn observe(
        &self,
        _lease: &AttachmentLease,
        _page_id: &PageId,
        _command: &InspectCommand,
    ) -> Result<ExtensionObservation, CommandError> {
        Ok(observation())
    }

    async fn release_page_binding(
        &self,
        _lease: &AttachmentLease,
        _page_id: &PageId,
    ) -> Result<(), CommandError> {
        self.releases.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

#[async_trait]
impl ExtensionObserver for BlockingCleanupObserver {
    async fn begin_page_binding(
        &self,
        _lease: &AttachmentLease,
        _page_id: &PageId,
    ) -> Result<Box<dyn ExtensionPageBinding>, CommandError> {
        Ok(Box::new(FakePageBinding {
            nonce: "b5f6319a-6b36-43cb-9464-d337fc9d8201".into(),
        }))
    }

    async fn observe(
        &self,
        _lease: &AttachmentLease,
        _page_id: &PageId,
        _command: &InspectCommand,
    ) -> Result<ExtensionObservation, CommandError> {
        Ok(observation())
    }

    async fn release_page_binding(
        &self,
        _lease: &AttachmentLease,
        _page_id: &PageId,
    ) -> Result<(), CommandError> {
        self.started.notify_one();
        self.release.notified().await;
        self.releases.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

#[async_trait]
impl ExtensionObserver for HangingFirstReleaseObserver {
    fn operation_timeout(&self) -> Duration {
        self.timeout
    }

    async fn begin_page_binding(
        &self,
        _lease: &AttachmentLease,
        page_id: &PageId,
    ) -> Result<Box<dyn ExtensionPageBinding>, CommandError> {
        let mut first_page = self.first_page.lock().await;
        if first_page.is_none() {
            *first_page = Some(page_id.clone());
        }
        Ok(Box::new(FakePageBinding {
            nonce: "b5f6319a-6b36-43cb-9464-d337fc9d8201".into(),
        }))
    }

    async fn observe(
        &self,
        _lease: &AttachmentLease,
        _page_id: &PageId,
        _command: &InspectCommand,
    ) -> Result<ExtensionObservation, CommandError> {
        Ok(observation())
    }

    async fn release_page_binding(
        &self,
        _lease: &AttachmentLease,
        page_id: &PageId,
    ) -> Result<(), CommandError> {
        self.attempts.fetch_add(1, Ordering::SeqCst);
        if self.first_page.lock().await.as_ref() == Some(page_id) {
            std::future::pending().await
        } else {
            self.successful_releases.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }
}

#[async_trait]
impl ExtensionPageBinding for FakePageBinding {
    fn nonce(&self) -> &str {
        &self.nonce
    }

    async fn complete(self: Box<Self>) -> Result<(), CommandError> {
        Ok(())
    }
}

#[async_trait]
impl ExtensionObserver for FakeObserver {
    async fn begin_page_binding(
        &self,
        _lease: &AttachmentLease,
        page_id: &PageId,
    ) -> Result<Box<dyn ExtensionPageBinding>, CommandError> {
        self.bindings.lock().await.push(page_id.clone());
        Ok(Box::new(FakePageBinding {
            nonce: "b5f6319a-6b36-43cb-9464-d337fc9d8201".into(),
        }))
    }

    async fn observe(
        &self,
        _lease: &AttachmentLease,
        _page_id: &PageId,
        _command: &InspectCommand,
    ) -> Result<ExtensionObservation, CommandError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.observation.clone())
    }

    async fn release_page_binding(
        &self,
        _lease: &AttachmentLease,
        _page_id: &PageId,
    ) -> Result<(), CommandError> {
        self.releases.fetch_add(1, Ordering::SeqCst);
        match &self.release_error {
            Some(error) => Err(error.clone()),
            None => Ok(()),
        }
    }
}

fn lease() -> AttachmentLease {
    AttachmentLease {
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
            native_input: false,
            tabs: true,
            frames: true,
            native_dialogs: false,
        },
        expires_at: Instant::now() + Duration::from_secs(300),
    }
}

fn observation() -> ExtensionObservation {
    ExtensionObservation {
        url: "https://example.test/page".into(),
        title: "Example".into(),
        visible_text: "Observed text".into(),
        controls: vec![ExtensionControl {
            css_path: "#confirm".into(),
            test_id: Some("confirm".into()),
            role: Some("button".into()),
            name: Some("Confirm".into()),
            label: None,
            value: None,
            attributes: BTreeMap::new(),
            disabled: false,
        }],
        html: Some("<main>Observed text</main>".into()),
        controls_truncated: false,
        visible_text_truncated: false,
        redacted_fields: Vec::new(),
    }
}

async fn worker(bidi: Arc<FakeBidi>, observer: Arc<FakeObserver>) -> FirefoxCompanionWorker {
    FirefoxCompanionWorker::new(
        WorkerId::new(),
        PathBuf::from("/profiles/firefox"),
        lease(),
        bidi,
        observer,
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn firefox_focus_emulation_fails_without_changing_the_page() {
    let bidi = FakeBidi::new(vec![Ok(json!({"context": "context-1"}))]);
    let worker = worker(bidi.clone(), FakeObserver::new(observation())).await;
    let page = PageId::new();
    worker.open_page(page.clone()).await.unwrap();
    let before = bidi.calls().await.len();
    let focus = worker_pool::PageConfigurationEngine::set_focus_emulation(
        &worker,
        &page,
        &types::SetFocusEmulationCommand { enabled: true },
    )
    .await
    .unwrap_err();
    assert_eq!(focus.code, ErrorCode::BrowserCommandFailed);
    assert!(!focus.retryable);
    let expected =
        worker_pool::EngineFeatureSupport::for_engine(companion_protocol::BrowserEngine::Firefox)
            .incompatibility(worker_pool::EngineFeature::FocusEmulation)
            .expect("Firefox FocusEmulation incompatibility")
            .reason;
    assert_eq!(focus.message, expected);
    assert_eq!(bidi.calls().await.len(), before);
}

#[tokio::test]
async fn firefox_media_emulation_overrides_prefers_color_scheme() {
    let bidi = FakeBidi::new(vec![
        Ok(json!({"context": "context-1"})),
        Ok(json!({})),
        Ok(json!({})),
    ]);
    let worker = worker(bidi.clone(), FakeObserver::new(observation())).await;
    let page = PageId::new();
    worker.open_page(page.clone()).await.unwrap();
    let command = types::SetEmulatedMediaCommand {
        media: "screen".into(),
        features: BTreeMap::from([("prefers-color-scheme".into(), "dark".into())]),
    };
    let evidence =
        worker_pool::PageConfigurationEngine::set_emulated_media(&worker, &page, &command)
            .await
            .unwrap();
    let override_call = bidi
        .calls()
        .await
        .into_iter()
        .find(|call| call.method == "emulation.setMediaFeaturesOverride")
        .expect("media emulation must call BiDi");
    assert_eq!(
        override_call.params,
        json!({
            "contexts": ["context-1"],
            "features": {"prefers-color-scheme": "dark"},
        })
    );
    match &evidence[0] {
        Evidence::Configuration { name, value } => {
            assert_eq!(name, "emulatedMedia");
            assert_eq!(value, &serde_json::to_string(&command).unwrap());
        }
        other => panic!("unexpected evidence: {other:?}"),
    }

    worker_pool::PageConfigurationEngine::set_emulated_media(
        &worker,
        &page,
        &types::SetEmulatedMediaCommand {
            media: "screen".into(),
            features: BTreeMap::new(),
        },
    )
    .await
    .unwrap();
    let reset = bidi
        .calls()
        .await
        .into_iter()
        .rfind(|call| call.method == "emulation.setMediaFeaturesOverride")
        .unwrap();
    assert_eq!(
        reset.params,
        json!({"contexts": ["context-1"], "features": null})
    );
}

#[tokio::test]
async fn firefox_media_emulation_rejects_print_and_unsupported_features() {
    let bidi = FakeBidi::new(vec![Ok(json!({"context": "context-1"}))]);
    let worker = worker(bidi.clone(), FakeObserver::new(observation())).await;
    let page = PageId::new();
    worker.open_page(page.clone()).await.unwrap();
    let before = bidi.calls().await.len();
    let print = worker_pool::PageConfigurationEngine::set_emulated_media(
        &worker,
        &page,
        &types::SetEmulatedMediaCommand {
            media: "print".into(),
            features: BTreeMap::new(),
        },
    )
    .await
    .unwrap_err();
    let motion = worker_pool::PageConfigurationEngine::set_emulated_media(
        &worker,
        &page,
        &types::SetEmulatedMediaCommand {
            media: "screen".into(),
            features: BTreeMap::from([("prefers-reduced-motion".into(), "reduce".into())]),
        },
    )
    .await
    .unwrap_err();
    assert_eq!(print.code, ErrorCode::InvalidRequest);
    assert_eq!(motion.code, ErrorCode::InvalidRequest);
    assert_eq!(bidi.calls().await.len(), before);
}

#[tokio::test]
async fn firefox_element_screenshot_requires_an_owned_page() {
    let bidi = FakeBidi::new(vec![]);
    let worker = worker(bidi.clone(), FakeObserver::new(observation())).await;
    let before = bidi.calls.lock().await.len();
    let error = worker_pool::CaptureEngine::capture_screenshot(
        &worker,
        &PageId::new(),
        &types::CaptureScreenshotCommand {
            mode: types::ScreenshotMode::Element {
                target: Box::new(types::TargetSpec {
                    css: Some("#go".into()),
                    ..Default::default()
                }),
            },
            max_edge: None,
        },
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, ErrorCode::NotFound);
    assert_eq!(error.layer, ErrorLayer::Driver);
    assert!(!error.retryable);
    assert_eq!(
        bidi.calls.lock().await.len(),
        before,
        "capture must not contact an unowned page"
    );
}

#[tokio::test]
async fn firefox_full_page_screenshot_returns_a_png_artifact() {
    const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC";
    let root = tempfile::tempdir().unwrap();
    let artifacts = ArtifactStore::new(root.path().join("artifacts"), 1024 * 1024, 4096);
    let session = SessionId::new();
    let bidi = FakeBidi::new(vec![
        Ok(json!({"context": "context-1"})),
        Ok(json!({"result": {"type": "string", "value": "https://example.test/"}})),
        Ok(json!({"data": PNG})),
    ]);
    let worker = worker(bidi.clone(), FakeObserver::new(observation()))
        .await
        .with_runtime_storage(session.clone(), artifacts, root.path().join("downloads"));
    let page = PageId::new();
    worker.open_page(page.clone()).await.unwrap();

    let evidence = worker_pool::CaptureEngine::capture_screenshot(
        &worker,
        &page,
        &types::CaptureScreenshotCommand {
            mode: types::ScreenshotMode::FullPage,
            max_edge: None,
        },
    )
    .await
    .unwrap();

    let capture = bidi
        .calls()
        .await
        .into_iter()
        .find(|call| call.method == "browsingContext.captureScreenshot")
        .expect("full-page capture must call BiDi");
    assert_eq!(capture.params["origin"], "document");
    assert_eq!(capture.params["context"], "context-1");
    assert!(capture.params.get("clip").is_none());

    match &evidence[0] {
        Evidence::Screenshot {
            artifact_id,
            media_type,
            width,
            height,
            bytes,
            sha256,
            origin,
        } => {
            assert_eq!(media_type, "image/png");
            assert_eq!(*width, 1);
            assert_eq!(*height, 1);
            assert_eq!(*bytes, 69);
            assert_eq!(sha256.len(), 64);
            assert_eq!(origin.session_id.as_ref(), Some(&session));
            assert_eq!(origin.page_id.as_ref(), Some(&page));
            assert_eq!(origin.url.as_deref(), Some("https://example.test/"));
            let stored = root
                .path()
                .join("artifacts")
                .join(session.0.to_string())
                .join(artifact_id)
                .join(format!("{artifact_id}.png"));
            let png = std::fs::read(&stored).unwrap_or_else(|error| {
                panic!("PNG artifact missing at {}: {error}", stored.display())
            });
            assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        }
        other => panic!("unexpected evidence: {other:?}"),
    }
}

#[tokio::test]
async fn firefox_http_only_cookie_deletion_uses_storage_delete() {
    let cookies = json!({"cookies":[
        {"name":"normal","domain":"example.test","path":"/","value":{"type":"string","value":"public"}},
        {"name":"session","domain":"example.test","path":"/","httpOnly":true,"value":{"type":"string","value":"private"}}
    ]});
    let bidi = FakeBidi::new(vec![
        Ok(json!({"context":"cookies"})),
        Ok(cookies.clone()),
        Ok(json!({})),
        Ok(json!({"cookies":[cookies["cookies"][0].clone()]})),
    ]);
    let worker = worker(bidi.clone(), FakeObserver::new(observation())).await;
    let page = PageId::new();
    worker.open_page(page.clone()).await.unwrap();
    let evidence = worker_pool::WebStateEngine::delete_cookies(
        &worker,
        &page,
        &types::DeleteCookiesCommand {
            urls: vec![],
            names: vec!["session".into()],
        },
    )
    .await
    .unwrap();
    let deletes: Vec<_> = bidi
        .calls()
        .await
        .into_iter()
        .filter(|call| call.method == "storage.deleteCookies")
        .collect();
    assert_eq!(deletes.len(), 1);
    assert_eq!(
        deletes[0].params,
        json!({
            "filter": {"name":"session", "domain":"example.test", "path":"/"},
            "partition": {"type":"context", "context":"cookies"},
        })
    );
    assert!(
        matches!(&evidence[..], [Evidence::CookieState { cookies, .. }] if cookies.len() == 1 && cookies[0].name == "normal")
    );
}

#[tokio::test]
async fn firefox_cookie_writes_send_one_bidi_command_per_cookie() {
    let bidi = FakeBidi::new(vec![
        Ok(json!({"context":"cookies"})),
        Ok(json!({})),
        Ok(json!({})),
        Ok(json!({"cookies":[]})),
    ]);
    let worker = worker(bidi.clone(), FakeObserver::new(observation())).await;
    let page = PageId::new();
    worker.open_page(page.clone()).await.unwrap();
    let command = serde_json::from_value(json!({"cookies": [
        {"name":"theme", "value":"blue", "url":"https://example.test/"},
        {"name":"session", "value":"example", "url":"https://example.test/", "httpOnly":true}
    ]}))
    .unwrap();
    worker_pool::WebStateEngine::set_cookies(&worker, &page, &command)
        .await
        .unwrap();
    let calls = bidi.calls().await;
    let writes: Vec<_> = calls
        .iter()
        .filter(|call| call.method == "storage.setCookie")
        .collect();
    assert_eq!(writes.len(), 2);
    assert_eq!(writes[0].params["cookie"]["name"], "theme");
    assert_eq!(writes[1].params["cookie"]["httpOnly"], true);
    assert_eq!(writes[1].params["partition"]["context"], "cookies");
}

#[tokio::test]
async fn firefox_cookie_reads_refuse_truncation_and_filter_before_the_output_bound() {
    let mut cookies = vec![json!({"name":"other","domain":"other.test","path":"/"}); 2048];
    cookies.push(json!({"name":"wanted","domain":"example.test","path":"/"}));
    let response = json!({"cookies":cookies});
    let bidi = FakeBidi::new(vec![
        Ok(json!({"context":"cookies"})),
        Ok(response.clone()),
        Ok(response),
    ]);
    let worker = worker(bidi, FakeObserver::new(observation())).await;
    let page = PageId::new();
    worker.open_page(page.clone()).await.unwrap();
    let error = worker_pool::WebStateEngine::get_cookies(
        &worker,
        &page,
        &types::GetCookiesCommand { urls: vec![] },
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidRequest);
    let evidence = worker_pool::WebStateEngine::get_cookies(
        &worker,
        &page,
        &types::GetCookiesCommand {
            urls: vec!["https://example.test/".into()],
        },
    )
    .await
    .unwrap();
    assert!(
        matches!(&evidence[0], Evidence::CookieState {cookies,..} if cookies.len()==1 && cookies[0].name=="wanted")
    );
}

#[tokio::test]
async fn semantic_candidate_collection_uses_firefox_accessibility_snapshot() {
    let worker = FirefoxCompanionWorker::new(
        WorkerId::new(),
        PathBuf::from("/profiles/firefox"),
        lease(),
        FakeBidi::new(Vec::new()),
        Arc::new(CandidateObserver),
    )
    .await
    .unwrap();
    let page_id = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page_id.clone())
        .await
        .unwrap();

    let candidates = worker_pool::observation_or_default(worker.observation())
        .collect_candidates(
            &page_id,
            &TargetSpec {
                role: Some("link".into()),
                accessible_name: Some("Learn more".into()),
                ..TargetSpec::default()
            },
        )
        .await
        .unwrap();

    assert_eq!(candidates.len(), 2);
    assert_eq!(candidates[1].role.as_deref(), Some("link"));
    assert_eq!(candidates[1].name.as_deref(), Some("Learn more"));
    assert_eq!(candidates[1].text, "Learn more Documentation");
    assert!(candidates[1].state.attached);
    assert!(candidates[1].state.visible);
    assert!(candidates[1].state.enabled);
}

#[tokio::test]
async fn accessibility_snapshot_asks_the_extension_for_page_text() {
    let worker = FirefoxCompanionWorker::new(
        WorkerId::new(),
        PathBuf::from("/profiles/firefox"),
        lease(),
        FakeBidi::new(Vec::new()),
        Arc::new(CandidateObserver),
    )
    .await
    .unwrap();
    let page_id = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page_id.clone())
        .await
        .unwrap();

    let evidence = worker_pool::observation_or_default(worker.observation())
        .a11y_snapshot(
            &page_id,
            &types::AccessibilitySnapshotCommand {
                max_nodes: None,
                target: None,
            },
        )
        .await
        .unwrap();

    let Some(Evidence::AccessibilitySnapshot { nodes, .. }) = evidence.first() else {
        panic!("no accessibility snapshot: {evidence:?}");
    };
    assert_eq!(nodes[0].role.as_deref(), Some("StaticText"));
    assert_eq!(
        nodes[0].name.as_deref(),
        Some("hidden-file=hidden-bytes-7731;")
    );
}

struct CountObserver(firefox_companion::AccessibilitySnapshot);

struct FrameObserver {
    snapshot: firefox_companion::AccessibilitySnapshot,
    frames: BTreeMap<u64, firefox_companion::AccessibilitySnapshot>,
    scope: Option<TargetSpec>,
}

#[async_trait]
impl ExtensionObserver for FrameObserver {
    async fn begin_page_binding(
        &self,
        lease: &AttachmentLease,
        page: &PageId,
    ) -> Result<Box<dyn ExtensionPageBinding>, CommandError> {
        CandidateObserver.begin_page_binding(lease, page).await
    }
    async fn observe(
        &self,
        lease: &AttachmentLease,
        page: &PageId,
        command: &InspectCommand,
    ) -> Result<ExtensionObservation, CommandError> {
        CandidateObserver.observe(lease, page, command).await
    }
    async fn release_page_binding(
        &self,
        lease: &AttachmentLease,
        page: &PageId,
    ) -> Result<(), CommandError> {
        CandidateObserver.release_page_binding(lease, page).await
    }
    async fn a11y_snapshot(
        &self,
        _: &AttachmentLease,
        _: &PageId,
        _: u32,
        target: Option<&TargetSpec>,
        _: bool,
    ) -> Result<firefox_companion::AccessibilitySnapshot, CommandError> {
        assert_eq!(
            target,
            self.scope.as_ref(),
            "snapshot scope must reach the content resolver unchanged"
        );
        Ok(self.snapshot.clone())
    }
    async fn frame_a11y_snapshot(
        &self,
        _: &AttachmentLease,
        _: &PageId,
        frame_id: u64,
        max_nodes: u32,
        _: bool,
    ) -> Result<firefox_companion::AccessibilitySnapshot, CommandError> {
        assert!(max_nodes > 0);
        Ok(self
            .frames
            .get(&frame_id)
            .expect("unexpected frame route")
            .clone())
    }
}

#[tokio::test]
async fn nested_remote_frame_snapshots_keep_all_ancestor_hops() {
    let observer = FrameObserver {
        snapshot: serde_json::from_value(json!({
            "nodes":[{"role":"iframe","name":"Widget"}], "truncated":false,
            "remoteFrames":[{"frameId":7,"hop":{"role":"iframe","accessibleName":"Widget"}}]
        }))
        .unwrap(),
        frames: BTreeMap::from([
            (
                7,
                serde_json::from_value(json!({
                    "nodes":[{"role":"iframe","name":"Widget"}], "truncated":false,
                    "remoteFrames":[{"frameId":8,"hop":{"role":"iframe","accessibleName":"Widget"}}]
                }))
                .unwrap(),
            ),
            (
                8,
                serde_json::from_value(json!({
                    "nodes":[{"role":"button","name":"Close"}], "truncated":false
                }))
                .unwrap(),
            ),
        ]),
        scope: None,
    };
    let worker = FirefoxCompanionWorker::new(
        WorkerId::new(),
        PathBuf::from("/profiles/firefox"),
        lease(),
        FakeBidi::new(Vec::new()),
        Arc::new(observer),
    )
    .await
    .unwrap();
    let page = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page.clone())
        .await
        .unwrap();
    let evidence = worker_pool::observation_or_default(worker.observation())
        .a11y_snapshot(
            &page,
            &types::AccessibilitySnapshotCommand {
                target: None,
                max_nodes: Some(16),
            },
        )
        .await
        .unwrap();
    let Evidence::AccessibilitySnapshot {
        nodes, truncated, ..
    } = &evidence[0]
    else {
        panic!("snapshot missing");
    };
    assert!(!truncated);
    let button = &nodes[0].children[0].children[0];
    assert_eq!(button.name.as_deref(), Some("Close"));
    assert_eq!(
        button.target.as_ref().unwrap().frame_path,
        vec![
            SemanticTargetSegment {
                role: "iframe".into(),
                accessible_name: "Widget".into(),
                ordinal: None
            },
            SemanticTargetSegment {
                role: "iframe".into(),
                accessible_name: "Widget".into(),
                ordinal: None
            },
        ]
    );
}

async fn unscoped_frame_snapshot(
    observer: FrameObserver,
    max_nodes: u32,
) -> (Vec<types::AccessibilityNode>, bool) {
    let worker = FirefoxCompanionWorker::new(
        WorkerId::new(),
        PathBuf::from("/profiles/firefox"),
        lease(),
        FakeBidi::new(Vec::new()),
        Arc::new(observer),
    )
    .await
    .unwrap();
    let page = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page.clone())
        .await
        .unwrap();
    let evidence = worker_pool::observation_or_default(worker.observation())
        .a11y_snapshot(
            &page,
            &types::AccessibilitySnapshotCommand {
                target: None,
                max_nodes: Some(max_nodes),
            },
        )
        .await
        .unwrap();
    let Evidence::AccessibilitySnapshot {
        nodes, truncated, ..
    } = &evidence[0]
    else {
        panic!("snapshot missing");
    };
    (nodes.clone(), *truncated)
}

fn hop(name: &str) -> SemanticTargetSegment {
    SemanticTargetSegment {
        role: "iframe".into(),
        accessible_name: name.into(),
        ordinal: None,
    }
}

#[tokio::test]
async fn a_full_snapshot_lists_the_frame_of_a_kept_owner() {
    let observer = FrameObserver {
        snapshot: serde_json::from_value(json!({
            "nodes":[{"role":"iframe","name":"Top"},{"role":"link","name":"First"},{"role":"link","name":"Second"}],
            "truncated":true,
            "remoteFrames":[{"frameId":1,"hop":{"role":"iframe","accessibleName":"Top"}}]
        }))
        .unwrap(),
        frames: BTreeMap::from([(
            1,
            serde_json::from_value(json!({"nodes":[{"role":"button","name":"Go"}],"truncated":false}))
                .unwrap(),
        )]),
        scope: None,
    };
    let (nodes, truncated) = unscoped_frame_snapshot(observer, 3).await;
    assert!(truncated);
    assert_eq!(nodes.len(), 2, "{nodes:?}");
    let button = &nodes[0].children[0];
    assert_eq!(button.name.as_deref(), Some("Go"));
    assert_eq!(button.target.as_ref().unwrap().frame_path, vec![hop("Top")]);
    assert_eq!(nodes[1].name.as_deref(), Some("First"));
}

#[tokio::test]
async fn a_cut_frame_owner_skips_only_its_own_frame() {
    // Frame 2's owner falls past the cut once frame 1 is spliced: reading it
    // panics. Frame 3, nested in the kept frame 1, is still read.
    let observer = FrameObserver {
        snapshot: serde_json::from_value(json!({
            "nodes":[{"role":"iframe","name":"First"},{"role":"iframe","name":"Second"}],
            "truncated":false,
            "remoteFrames":[
                {"frameId":1,"hop":{"role":"iframe","accessibleName":"First"}},
                {"frameId":2,"hop":{"role":"iframe","accessibleName":"Second"}}
            ]
        }))
        .unwrap(),
        frames: BTreeMap::from([
            (
                1,
                serde_json::from_value(json!({
                    "nodes":[{"role":"iframe","name":"Inner"},{"role":"button","name":"One"},{"role":"button","name":"Two"}],
                    "truncated":false,
                    "remoteFrames":[{"frameId":3,"hop":{"role":"iframe","accessibleName":"Inner"}}]
                }))
                .unwrap(),
            ),
            (
                3,
                serde_json::from_value(json!({"nodes":[{"role":"button","name":"Deep"}],"truncated":false}))
                    .unwrap(),
            ),
        ]),
        scope: None,
    };
    let (nodes, truncated) = unscoped_frame_snapshot(observer, 4).await;
    assert!(truncated);
    assert_eq!(nodes.len(), 1, "the cut owner stayed: {nodes:?}");
    let first = &nodes[0].children;
    assert_eq!(first[0].name.as_deref(), Some("Inner"));
    let deep = &first[0].children[0];
    assert_eq!(deep.name.as_deref(), Some("Deep"));
    assert_eq!(
        deep.target.as_ref().unwrap().frame_path,
        vec![hop("First"), hop("Inner")]
    );
    assert_eq!(first[1].name.as_deref(), Some("One"));
    assert_eq!(first.len(), 2, "{nodes:?}");
}

#[tokio::test]
async fn framed_css_snapshot_uses_the_content_scope_and_preserves_its_hops() {
    let target = TargetSpec {
        css: Some("#close".into()),
        frame_path: vec![Box::new(TargetSpec {
            css: Some("#widget".into()),
            ..Default::default()
        })],
        ..Default::default()
    };
    let observer = FrameObserver {
        snapshot: serde_json::from_value(json!({
            "nodes":[{"role":"button","name":"Close"}], "truncated":false,
            "framePath":[{"role":"iframe","accessibleName":"Widget"}]
        }))
        .unwrap(),
        frames: BTreeMap::new(),
        scope: Some(target.clone()),
    };
    let worker = FirefoxCompanionWorker::new(
        WorkerId::new(),
        PathBuf::from("/profiles/firefox"),
        lease(),
        FakeBidi::new(Vec::new()),
        Arc::new(observer),
    )
    .await
    .unwrap();
    let page = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page.clone())
        .await
        .unwrap();
    let evidence = worker_pool::observation_or_default(worker.observation())
        .a11y_snapshot(
            &page,
            &types::AccessibilitySnapshotCommand {
                target: Some(target),
                max_nodes: Some(1),
            },
        )
        .await
        .unwrap();
    let Evidence::AccessibilitySnapshot { nodes, .. } = &evidence[0] else {
        panic!("snapshot missing");
    };
    assert_eq!(nodes.len(), 1);
    assert_eq!(
        nodes[0].target.as_ref().unwrap().frame_path,
        vec![SemanticTargetSegment {
            role: "iframe".into(),
            accessible_name: "Widget".into(),
            ordinal: None
        }]
    );
}

#[async_trait]
impl ExtensionObserver for CountObserver {
    async fn begin_page_binding(
        &self,
        lease: &AttachmentLease,
        page: &PageId,
    ) -> Result<Box<dyn ExtensionPageBinding>, CommandError> {
        CandidateObserver.begin_page_binding(lease, page).await
    }
    async fn observe(
        &self,
        lease: &AttachmentLease,
        page: &PageId,
        command: &InspectCommand,
    ) -> Result<ExtensionObservation, CommandError> {
        CandidateObserver.observe(lease, page, command).await
    }
    async fn release_page_binding(
        &self,
        lease: &AttachmentLease,
        page: &PageId,
    ) -> Result<(), CommandError> {
        CandidateObserver.release_page_binding(lease, page).await
    }
    async fn a11y_snapshot(
        &self,
        _: &AttachmentLease,
        _: &PageId,
        _: u32,
        _: Option<&TargetSpec>,
        _: bool,
    ) -> Result<firefox_companion::AccessibilitySnapshot, CommandError> {
        Ok(self.0.clone())
    }
}

#[tokio::test]
async fn candidates_read_a_bounded_number_of_frames() {
    // Only the frames within the bound are served: reading one more panics.
    let bound = worker_pool::MAX_DESCENDED_FRAMES as u64;
    let name = |id: u64| format!("Frame {id}");
    let observer = FrameObserver {
        snapshot: serde_json::from_value(json!({
            "nodes": (1..=bound + 5).map(|id| json!({"role":"iframe","name":name(id)})).collect::<Vec<_>>(),
            "truncated": false,
            "remoteFrames": (1..=bound + 5).map(|id| json!(
                {"frameId": id, "hop": {"role":"iframe","accessibleName":name(id)}}
            )).collect::<Vec<_>>(),
        }))
        .unwrap(),
        frames: (1..=bound)
            .map(|id| {
                let frame = json!({"nodes":[{"role":"textbox","name":"Code"}],"truncated":false});
                (id, serde_json::from_value(frame).unwrap())
            })
            .collect(),
        scope: None,
    };
    let worker = FirefoxCompanionWorker::new(
        WorkerId::new(),
        PathBuf::from("/profiles/firefox"),
        lease(),
        FakeBidi::new(Vec::new()),
        Arc::new(observer),
    )
    .await
    .unwrap();
    let page = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page.clone())
        .await
        .unwrap();
    // A target absent from the frames read is absent, not a truncated census.
    for name in ["Code", "Missing"] {
        let target: TargetSpec =
            serde_json::from_value(json!({"role":"textbox","accessibleName":name})).unwrap();
        worker_pool::observation_or_default(worker.observation())
            .collect_candidates(&page, &target)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn scoped_snapshot_consumes_page_counts_and_rejects_invalid_counts() {
    for (counts, expected) in [
        (json!([]), None),
        (
            json!([{ "role":"button", "name":"Save", "total":3, "preceding":1 }]),
            Some(1),
        ),
        (
            json!([{ "role":"button", "name":"Save", "total":0, "preceding":0 }]),
            None,
        ),
        (
            json!([{ "role":"button", "name":"Save", "total":2, "preceding":2 }]),
            None,
        ),
        (
            json!([{ "role":"button", "name":"Save", "total":3, "preceding":2 }]),
            None,
        ),
        (
            json!([{ "role":"button", "name":"Other", "total":2, "preceding":1 }]),
            None,
        ),
        (
            json!([{ "role":"button", "name":"Save", "total":3, "preceding":1 },
               { "role":"button", "name":"Save", "total":3, "preceding":1 }]),
            None,
        ),
    ] {
        let snapshot = serde_json::from_value(json!({
            "nodes":[{"role":"button", "name":"Save"}, {"role":"button", "name":"Save"}],
            "truncated":false, "targetCounts":counts,
        }))
        .unwrap();
        let worker = FirefoxCompanionWorker::new(
            WorkerId::new(),
            PathBuf::from("/profiles/firefox"),
            lease(),
            FakeBidi::new(Vec::new()),
            Arc::new(CountObserver(snapshot)),
        )
        .await
        .unwrap();
        let page = PageId::new();
        worker_pool::tabs_or_default(worker.tabs())
            .open_page(page.clone())
            .await
            .unwrap();
        let result = worker_pool::observation_or_default(worker.observation())
            .a11y_snapshot(
                &page,
                &types::AccessibilitySnapshotCommand {
                    target: Some(TargetSpec {
                        css: Some("#scope".into()),
                        ..Default::default()
                    }),
                    max_nodes: Some(16),
                },
            )
            .await;
        match expected {
            Some(index) => {
                let evidence = result.unwrap();
                let Evidence::AccessibilitySnapshot { nodes, .. } = &evidence[0] else {
                    panic!("missing snapshot")
                };
                assert_eq!(nodes[0].target.as_ref().unwrap().ordinal, Some(index));
            }
            None => assert_eq!(result.unwrap_err().code, ErrorCode::BrowserCommandFailed),
        }
    }
}

#[tokio::test]
async fn semantic_candidate_collection_rejects_shadow_paths_and_scopes_frame_paths() {
    let worker = FirefoxCompanionWorker::new(
        WorkerId::new(),
        PathBuf::from("/profiles/firefox"),
        lease(),
        FakeBidi::new(Vec::new()),
        Arc::new(CandidateObserver),
    )
    .await
    .unwrap();
    let page_id = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page_id.clone())
        .await
        .unwrap();

    for target in [TargetSpec {
        shadow_path: vec![Box::new(TargetSpec {
            css: Some("custom-element".into()),
            ..TargetSpec::default()
        })],
        ..TargetSpec::default()
    }] {
        let error = worker_pool::observation_or_default(worker.observation())
            .collect_candidates(&page_id, &target)
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidRequest);
        assert_eq!(
            error.message,
            "Firefox candidate collection does not support shadow paths"
        );
        assert!(!error.retryable);
    }

    // An observer that ignores the requested frame scope must not return main-page candidates.
    let framed = worker_pool::observation_or_default(worker.observation())
        .collect_candidates(
            &page_id,
            &TargetSpec {
                frame_path: vec![Box::new(TargetSpec {
                    role: Some("iframe".into()),
                    accessible_name: Some("Widget".into()),
                    ..TargetSpec::default()
                })],
                ..TargetSpec::default()
            },
        )
        .await
        .unwrap_err();
    assert_eq!(framed.code, ErrorCode::BrowserCommandFailed);
}

#[tokio::test]
async fn vision_coordinate_click_uses_firefox_viewport_pointer_actions() {
    let bidi = FakeBidi::new(Vec::new());
    let worker = worker(bidi.clone(), FakeObserver::new(observation())).await;
    let page_id = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page_id.clone())
        .await
        .unwrap();

    let evidence = worker_pool::input_or_default(worker.input())
        .click_xy(&page_id, 245.5, 171.25)
        .await
        .unwrap();

    let calls = bidi.calls().await;
    let pointer = calls
        .iter()
        .find(|call| call.method == "input.performActions")
        .expect("vision click must emit native pointer actions");
    assert_eq!(
        pointer.params["actions"][0]["actions"][0]["origin"],
        "viewport"
    );
    assert_eq!(pointer.params["actions"][0]["actions"][0]["x"], 245.5);
    assert_eq!(pointer.params["actions"][0]["actions"][0]["y"], 171.25);
    assert_eq!(
        pointer.params["actions"][0]["actions"][1]["type"],
        "pointerDown"
    );
    assert_eq!(
        pointer.params["actions"][0]["actions"][2]["type"],
        "pointerUp"
    );
    assert!(evidence.iter().any(|item| matches!(
        item,
        Evidence::Configuration { name, value }
            if name == "visionClick" && value == "245.5,171.25"
    )));
    assert_engine_native(&evidence);
}

async fn wait_for_release_count(releases: &AtomicUsize, expected: usize) {
    tokio::time::timeout(Duration::from_secs(1), async {
        while releases.load(Ordering::SeqCst) < expected {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("expected {expected} page-binding releases"));
}

fn assert_engine_native(evidence: &[Evidence]) {
    let expected = serde_json::to_value(InteractionPath::EngineNative)
        .unwrap()
        .as_str()
        .unwrap()
        .to_owned();
    assert!(evidence.iter().any(|item| matches!(
        item,
        Evidence::BrowserExecution { interaction_path, .. } if interaction_path == &expected
    )));
}

fn is_fingerprint_setup_method(method: &str) -> bool {
    matches!(
        method,
        "script.addPreloadScript"
            | "emulation.setUserAgentOverride"
            | "emulation.setLocaleOverride"
            | "emulation.setTimezoneOverride"
            | "browsingContext.setViewport"
    )
}

#[tokio::test]
async fn worker_subscribes_to_context_destruction_before_exposure_and_propagates_failure() {
    let subscribe_error = CommandError {
        code: ErrorCode::BrowserCommandFailed,
        message: "subscription rejected".into(),
        layer: ErrorLayer::Driver,
        retryable: false,
    };
    let bidi = FakeBidi::new(vec![]);
    bidi.fail_subscribe(subscribe_error.clone()).await;

    let result = FirefoxCompanionWorker::new(
        WorkerId::new(),
        PathBuf::from("/profiles/firefox"),
        lease(),
        bidi.clone(),
        FakeObserver::new(observation()),
    )
    .await;

    let error = match result {
        Ok(_) => panic!("worker must not be exposed after subscription failure"),
        Err(error) => error,
    };
    assert_eq!(error.message, subscribe_error.message);
    assert_eq!(
        bidi.calls().await,
        vec![BidiCall {
            method: "session.subscribe".into(),
            params: json!({"events": ["browsingContext.contextCreated", "browsingContext.contextDestroyed", "browsingContext.downloadWillBegin", "browsingContext.downloadEnd", "browsingContext.userPromptOpened", "browsingContext.domContentLoaded", "network.beforeRequestSent", "network.responseStarted", "network.responseCompleted", "network.fetchError", "log.entryAdded"]}),
        }]
    );
}

#[tokio::test]
async fn worker_rejects_non_object_subscribe_results_before_exposure() {
    for response in [Value::Null, json!("not-a-map"), json!([])] {
        let bidi = FakeBidi::new(vec![]);
        bidi.set_subscribe_response(response).await;
        let result = FirefoxCompanionWorker::new(
            WorkerId::new(),
            PathBuf::from("/profiles/firefox"),
            lease(),
            bidi,
            FakeObserver::new(observation()),
        )
        .await;
        let error = match result {
            Ok(_) => panic!("worker must not be exposed after a malformed subscribe result"),
            Err(error) => error,
        };
        assert_eq!(error.code, ErrorCode::BrowserCommandFailed);
        assert_eq!(error.layer, ErrorLayer::Driver);
        assert!(!error.retryable);
    }
}

#[tokio::test]
async fn context_destroyed_while_binding_cannot_be_exposed_as_ready() {
    let bidi = FakeBidi::new(vec![Ok(json!({"context": "context-doomed"}))]);
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let worker = Arc::new(
        FirefoxCompanionWorker::new(
            WorkerId::new(),
            PathBuf::from("/profiles/firefox"),
            lease(),
            bidi.clone(),
            Arc::new(BlockingObserver {
                started: Arc::clone(&started),
                release: Arc::clone(&release),
            }),
        )
        .await
        .unwrap(),
    );
    let page_id = PageId::new();
    let opening_worker = Arc::clone(&worker);
    let opening_page = page_id.clone();
    let opening = tokio::spawn(async move { opening_worker.open_page(opening_page).await });

    started.notified().await;
    bidi.emit(
        "browsingContext.contextDestroyed",
        json!({"context": "context-doomed"}),
    );
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    release.notify_one();

    let error = opening.await.unwrap().unwrap_err();
    assert_eq!(error.code, ErrorCode::BrowserCommandFailed);
    assert!(bidi.calls().await.iter().any(|call| {
        call.method == "browsingContext.close" && call.params["context"] == "context-doomed"
    }));
    assert_eq!(bidi.closed_titles().await, vec!["Original tab title"]);
    assert_eq!(
        worker_pool::navigation_or_default(worker.navigation())
            .navigate(
                &page_id,
                &NavigateCommand {
                    url: "https://example.test/should-not-run".into(),
                    wait_until: WaitUntil::Interactive,
                    timeout_ms: 100,
                },
            )
            .await
            .unwrap_err()
            .code,
        ErrorCode::NotFound
    );
}

#[tokio::test]
async fn destruction_after_ready_but_before_exposure_fails_open_and_finishes_cleanup() {
    let bidi = FakeBidi::new(vec![
        Ok(json!({"context": "context-destroyed-before-exposure"})),
        Ok(json!({"url": "https://example.test/final"})),
    ]);
    let navigation = bidi.block_once("browsingContext.navigate", None).await;
    let releases = Arc::new(AtomicUsize::new(0));
    let observer = FakeObserver::with_release_counter(observation(), Arc::clone(&releases));
    let worker = Arc::new(worker(bidi.clone(), observer).await);
    let opening_worker = Arc::clone(&worker);
    let opening = tokio::spawn(async move {
        opening_worker
            .open_page_command(&OpenPageCommand {
                url: Some("https://example.test/final".into()),
            })
            .await
    });

    navigation.started.notified().await;
    bidi.emit(
        "browsingContext.contextDestroyed",
        json!({"context": "context-destroyed-before-exposure"}),
    );
    wait_for_release_count(&releases, 1).await;
    navigation.release.notify_one();

    let error = opening
        .await
        .unwrap()
        .expect_err("a page destroyed before exposure commit must never be returned");
    assert_eq!(error.code, ErrorCode::BrowserCommandFailed);
    assert!(bidi.calls().await.iter().any(|call| {
        call.method == "browsingContext.close"
            && call.params["context"] == "context-destroyed-before-exposure"
    }));
    assert_eq!(bidi.closed_titles().await, vec!["Original tab title"]);
}

#[tokio::test]
async fn a_slow_page_release_does_not_drop_later_events() {
    let bidi = FakeBidi::new(vec![Ok(json!({"context": "context-released"}))]);
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let releases = Arc::new(AtomicUsize::new(0));
    let worker = FirefoxCompanionWorker::new(
        WorkerId::new(),
        PathBuf::from("/profiles/firefox"),
        lease(),
        bidi.clone(),
        Arc::new(BlockingCleanupObserver {
            started: Arc::clone(&started),
            release: Arc::clone(&release),
            releases: Arc::clone(&releases),
        }),
    )
    .await
    .unwrap();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(PageId::new())
        .await
        .unwrap();

    bidi.emit(
        "browsingContext.contextDestroyed",
        json!({"context": "context-released"}),
    );
    started.notified().await;
    for index in 0..8 {
        bidi.emit(
            "network.beforeRequestSent",
            json!({
                "context": "context-other",
                "request": {"request": format!("request-{index}"), "url": "https://example.test/", "method": "GET"},
            }),
        );
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
    }
    release.notify_one();
    wait_for_release_count(&releases, 1).await;
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }

    assert!(
        !bidi
            .calls()
            .await
            .iter()
            .any(|call| call.method == "browsingContext.getTree"),
        "the event stream lagged while a page release was pending"
    );
}

#[tokio::test]
async fn open_page_uses_a_transient_binding_title_and_restores_the_exact_original() {
    let bidi = FakeBidi::new(vec![Ok(json!({"context": "context-bound"}))]);
    let observer = FakeObserver::new(observation());
    let worker = worker(bidi.clone(), observer.clone()).await;

    let evidence = worker_pool::tabs_or_default(worker.tabs())
        .open_page_command(&OpenPageCommand { url: None })
        .await
        .unwrap();

    assert_eq!(observer.bindings.lock().await.len(), 1);
    let calls = bidi.calls().await;
    assert_eq!(calls[0].method, "session.subscribe");
    let create_idx = calls
        .iter()
        .position(|call| call.method == "browsingContext.create")
        .expect("open_page must create a browsing context");
    assert_eq!(calls[create_idx].method, "browsingContext.create");
    assert_eq!(calls[create_idx + 1].method, "script.evaluate");
    assert_eq!(calls[create_idx + 1].params["expression"], "document.title");
    assert_eq!(calls[create_idx + 2].method, "script.evaluate");
    assert_eq!(
        calls[create_idx + 2].params["target"]["context"],
        "context-bound"
    );
    assert_eq!(
        calls[create_idx + 2].params["target"]["sandbox"],
        "automation-runtime-companion"
    );
    let marker = calls[create_idx + 2].params["expression"].as_str().unwrap();
    assert!(!marker.contains("data-automation-runtime-binding"));
    assert!(marker.contains("automation-runtime-binding:"));
    assert!(marker.contains("b5f6319a-6b36-43cb-9464-d337fc9d8201"));
    assert_eq!(calls[create_idx + 3].method, "script.evaluate");
    let restore = calls[create_idx + 3].params["expression"].as_str().unwrap();
    assert!(restore.contains("Original tab title"));
    assert!(!restore.contains("automation-runtime-binding:"));
    assert!(evidence.iter().any(|item| matches!(
        item,
        Evidence::Page { title, .. } if title == "Original tab title"
    )));
    assert!(!serde_json::to_string(&evidence)
        .unwrap()
        .contains("automation-runtime-binding:"));
    assert_eq!(
        bidi.title("context-bound").await.as_deref(),
        Some("Original tab title")
    );
}

#[tokio::test]
async fn form_snapshot_deserializes_the_shared_projection_over_bidi() {
    let page_id = PageId::new();
    let encoded = serde_json::to_string(&json!({
        "forms": [],
        "groups": [],
        "controls": [{
            "key": "raw-control-1",
            "formKey": null,
            "groupKey": null,
            "tag": "input",
            "inputType": "password",
            "contentEditable": false,
            "explicitRole": null,
            "accessibleName": "Secret",
            "label": "Secret",
            "description": null,
            "placeholder": null,
            "autocomplete": "current-password",
            "value": null,
            "valuePresent": true,
            "checked": false,
            "fileCount": 0,
            "required": true,
            "readOnly": false,
            "disabled": false,
            "pattern": null,
            "minLength": 8,
            "maxLength": 64,
            "min": null,
            "max": null,
            "step": null,
            "multiple": false,
            "accept": [],
            "willValidate": true,
            "valid": false,
            "validityFlags": ["valueMissing"],
            "validationMessage": null,
            "describedBy": [],
            "options": [],
            "framePath": [],
            "shadowPath": []
        }],
        "truncated": false
    }))
    .unwrap();
    let bidi = FakeBidi::new(vec![
        Ok(json!({"context": "context-form-snapshot"})),
        Ok(json!({"result": {"type": "string", "value": encoded}})),
    ]);
    let worker = worker(bidi.clone(), FakeObserver::new(observation())).await;
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page_id.clone())
        .await
        .unwrap();

    let evidence = worker_pool::observation_or_default(worker.observation())
        .form_snapshot(&page_id, None)
        .await
        .unwrap();
    assert!(evidence.iter().any(|item| matches!(
        item,
        Evidence::FormSnapshot { snapshot }
            if snapshot.page_id == page_id
                && snapshot.forms.is_empty()
                && matches!(
                    snapshot.unowned_controls.as_slice(),
                    [control]
                        if control.control_kind == types::FormControlKind::Password
                            && control.state == types::FormControlState::Redacted { present: true }
                            && control.supported_operations
                                == vec![
                                    types::FormControlOperation::SetText,
                                    types::FormControlOperation::Clear,
                                    types::FormControlOperation::PasswordManagerFill,
                                ]
                )
    )));
    let calls = bidi.calls().await;
    let snapshot_call = calls
        .iter()
        .find(|call| {
            call.method == "script.evaluate"
                && call.params["target"]["context"] == "context-form-snapshot"
        })
        .expect("shared form projection evaluated through Firefox BiDi");
    assert_eq!(
        snapshot_call.params["target"]["context"],
        "context-form-snapshot"
    );
}

#[derive(Debug, Clone, Copy)]
enum AbortStage {
    Create,
    BindingMarker,
    Grant,
}

#[tokio::test]
async fn aborting_open_at_each_remote_stage_cleans_context_and_preserves_full_capacity() {
    for stage in [
        AbortStage::Create,
        AbortStage::BindingMarker,
        AbortStage::Grant,
    ] {
        let bidi = FakeBidi::new(vec![]);
        let transport_block = match stage {
            AbortStage::Create => Some(bidi.block_once("browsingContext.create", None).await),
            AbortStage::BindingMarker => Some(
                bidi.block_once("script.evaluate", Some("automation-runtime-binding:"))
                    .await,
            ),
            AbortStage::Grant => None,
        };
        let grant_started = Arc::new(Notify::new());
        let grant_release = Arc::new(Notify::new());
        let release_count = Arc::new(AtomicUsize::new(0));
        let observer: Arc<dyn ExtensionObserver> = match stage {
            AbortStage::Grant => Arc::new(BlockingOnceObserver {
                calls: AtomicUsize::new(0),
                started: Arc::clone(&grant_started),
                release: Arc::clone(&grant_release),
                releases: Arc::clone(&release_count),
            }),
            _ => FakeObserver::with_release_counter(observation(), Arc::clone(&release_count)),
        };
        let worker = Arc::new(
            FirefoxCompanionWorker::new(
                WorkerId::new(),
                PathBuf::from("/profiles/firefox"),
                lease(),
                bidi.clone(),
                observer,
            )
            .await
            .unwrap(),
        );
        let opening_worker = Arc::clone(&worker);
        let opening = tokio::spawn(async move { opening_worker.open_page(PageId::new()).await });

        match stage {
            AbortStage::Grant => grant_started.notified().await,
            _ => {
                transport_block
                    .as_ref()
                    .expect("transport block exists")
                    .started
                    .notified()
                    .await
            }
        }
        opening.abort();
        let _ = opening.await;
        match stage {
            AbortStage::Grant => grant_release.notify_one(),
            _ => transport_block
                .as_ref()
                .expect("transport block exists")
                .release
                .notify_one(),
        }

        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if bidi
                    .calls()
                    .await
                    .iter()
                    .any(|call| call.method == "browsingContext.close")
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{stage:?} cancellation did not close its context"));
        let closed_titles = bidi.closed_titles().await;
        assert_eq!(closed_titles, vec!["Original tab title"]);
        assert!(!closed_titles
            .iter()
            .any(|title| title.contains("automation-runtime-binding:")));
        assert_eq!(release_count.load(Ordering::SeqCst), 1);

        for _ in 0..MAX_TRACKED_PAGES {
            worker_pool::tabs_or_default(worker.tabs())
                .open_page(PageId::new())
                .await
                .unwrap();
        }
        assert_eq!(
            worker_pool::tabs_or_default(worker.tabs())
                .open_page(PageId::new())
                .await
                .unwrap_err()
                .code,
            ErrorCode::ResourceExhausted,
            "{stage:?} cancellation consumed one of the 256 page slots"
        );
    }
}

#[tokio::test]
async fn aborting_open_page_command_during_navigation_cleans_owned_page_and_capacity() {
    let bidi = FakeBidi::new(vec![]);
    let navigation = bidi.block_once("browsingContext.navigate", None).await;
    let releases = Arc::new(AtomicUsize::new(0));
    let observer = FakeObserver::with_release_counter(observation(), Arc::clone(&releases));
    let worker = Arc::new(worker(bidi.clone(), observer).await);
    let opening_worker = Arc::clone(&worker);
    let opening = tokio::spawn(async move {
        opening_worker
            .open_page_command(&OpenPageCommand {
                url: Some("https://example.test/post-open".into()),
            })
            .await
    });

    navigation.started.notified().await;
    opening.abort();
    let _ = opening.await;
    navigation.release.notify_one();

    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if bidi
                .calls()
                .await
                .iter()
                .any(|call| call.method == "browsingContext.close")
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("post-open cancellation must close its context");
    wait_for_release_count(&releases, 1).await;
    assert_eq!(bidi.closed_titles().await, vec!["Original tab title"]);

    for _ in 0..MAX_TRACKED_PAGES {
        worker_pool::tabs_or_default(worker.tabs())
            .open_page(PageId::new())
            .await
            .unwrap();
    }
    assert_eq!(
        worker_pool::tabs_or_default(worker.tabs())
            .open_page(PageId::new())
            .await
            .unwrap_err()
            .code,
        ErrorCode::ResourceExhausted
    );
}

#[derive(Debug, Clone, Copy)]
enum CleanupAbortStage {
    RestoreTitle,
    CloseContext,
    ReleaseBinding,
}

#[tokio::test]
async fn cancelling_error_rollback_at_each_cleanup_await_restarts_the_same_cleanup() {
    for stage in [
        CleanupAbortStage::RestoreTitle,
        CleanupAbortStage::CloseContext,
        CleanupAbortStage::ReleaseBinding,
    ] {
        let primary = CommandError {
            code: ErrorCode::DeadlineExceeded,
            message: "navigation failed before rollback".into(),
            layer: ErrorLayer::Driver,
            retryable: true,
        };
        let bidi = FakeBidi::new(vec![
            Ok(json!({"context": format!("cleanup-{stage:?}")})),
            Err(primary),
        ]);
        let transport_block = match stage {
            CleanupAbortStage::RestoreTitle => Some(
                bidi.block_after_matches("script.evaluate", Some("Original tab title"), 1)
                    .await,
            ),
            CleanupAbortStage::CloseContext => {
                Some(bidi.block_once("browsingContext.close", None).await)
            }
            CleanupAbortStage::ReleaseBinding => None,
        };
        let release_started = Arc::new(Notify::new());
        let release_gate = Arc::new(Notify::new());
        let releases = Arc::new(AtomicUsize::new(0));
        let observer: Arc<dyn ExtensionObserver> = match stage {
            CleanupAbortStage::ReleaseBinding => Arc::new(BlockingCleanupObserver {
                started: Arc::clone(&release_started),
                release: Arc::clone(&release_gate),
                releases: Arc::clone(&releases),
            }),
            _ => FakeObserver::with_release_counter(observation(), Arc::clone(&releases)),
        };
        let worker = Arc::new(
            FirefoxCompanionWorker::new(
                WorkerId::new(),
                PathBuf::from("/profiles/firefox"),
                lease(),
                bidi.clone(),
                observer,
            )
            .await
            .unwrap(),
        );
        let opening_worker = Arc::clone(&worker);
        let rollback = tokio::spawn(async move {
            opening_worker
                .open_page_command(&OpenPageCommand {
                    url: Some("https://example.test/fail-before-cleanup".into()),
                })
                .await
        });

        match stage {
            CleanupAbortStage::ReleaseBinding => release_started.notified().await,
            _ => {
                transport_block
                    .as_ref()
                    .expect("transport cleanup block exists")
                    .started
                    .notified()
                    .await
            }
        }
        rollback.abort();
        let _ = rollback.await;
        match stage {
            CleanupAbortStage::ReleaseBinding => release_gate.notify_one(),
            _ => transport_block
                .as_ref()
                .expect("transport cleanup block exists")
                .release
                .notify_one(),
        }

        tokio::time::timeout(Duration::from_millis(100), async {
            while releases.load(Ordering::SeqCst) != 1
                || bidi.closed_titles().await != vec!["Original tab title"]
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{stage:?} cancellation abandoned rollback ownership"));
    }
}

#[tokio::test]
async fn open_page_and_navigate_map_to_bidi_context_commands() {
    let settled = |url: &str| {
        let page = json!({"url": url, "title": "Original tab title"});
        let probe = json!({
            "url": url, "title": "Original tab title", "quiet": true, "begin": page
        });
        Ok(json!({"result": {"type": "string", "value": probe.to_string()}}))
    };
    let bidi = FakeBidi::new(vec![
        Ok(json!({"context": "context-1"})),
        Ok(json!({"url": "https://example.test/final", "navigation": "nav-1"})),
        settled("https://example.test/final"),
        Ok(json!({"url": "https://example.test/interactive", "navigation": "nav-2"})),
        settled("https://example.test/interactive"),
    ]);
    let worker = worker(bidi.clone(), FakeObserver::new(observation())).await;
    let page = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page.clone())
        .await
        .unwrap();

    let complete = worker_pool::navigation_or_default(worker.navigation())
        .navigate(
            &page,
            &NavigateCommand {
                url: "https://example.test/final".into(),
                wait_until: WaitUntil::NetworkIdle,
                timeout_ms: 1_000,
            },
        )
        .await
        .unwrap();
    let interactive = worker_pool::navigation_or_default(worker.navigation())
        .navigate(
            &page,
            &NavigateCommand {
                url: "https://example.test/interactive".into(),
                wait_until: WaitUntil::Interactive,
                timeout_ms: 1_000,
            },
        )
        .await
        .unwrap();

    let calls = bidi.calls().await;
    assert!(calls.iter().any(|call| {
        call.method == "browsingContext.create"
            && call.params == json!({"type": "tab", "background": true})
    }));
    assert!(calls.iter().any(|call| {
        call.method == "browsingContext.navigate"
            && call.params
                == json!({
                    "context": "context-1",
                    "url": "https://example.test/final",
                    "wait": "complete"
                })
    }));
    assert!(calls.iter().any(|call| {
        call.method == "browsingContext.navigate" && call.params["wait"] == "interactive"
    }));
    assert!(complete.iter().any(|item| matches!(
        item,
        Evidence::Navigation { url, title }
            if url == "https://example.test/final" && title == "Original tab title"
    )));
    assert!(interactive.iter().any(|item| matches!(
        item,
        Evidence::Navigation { url, title }
            if url == "https://example.test/interactive" && title == "Original tab title"
    )));
    assert_engine_native(&complete);
    assert_engine_native(&interactive);
}

#[tokio::test]
async fn open_page_command_returns_page_and_browser_execution_evidence() {
    let bidi = FakeBidi::new(vec![
        Ok(json!({"context": "context-1"})),
        Ok(json!({"url": "https://example.test/", "navigation": "nav-1"})),
    ]);
    let worker = worker(bidi, FakeObserver::new(observation())).await;

    let evidence = worker_pool::tabs_or_default(worker.tabs())
        .open_page_command(&OpenPageCommand {
            url: Some("https://example.test/".into()),
        })
        .await
        .unwrap();

    assert!(evidence.iter().any(|item| matches!(
        item,
        Evidence::Page { url, .. } if url == "https://example.test/"
    )));
    assert_engine_native(&evidence);
}

#[tokio::test]
async fn inspect_evaluates_in_isolated_realm_and_uses_extension_observation() {
    let bidi = FakeBidi::new(vec![
        Ok(json!({"context": "context-1"})),
        Ok(json!({"realm": "realm-1", "result": {"type": "boolean", "value": true}})),
    ]);
    let observer = FakeObserver::new(observation());
    let worker = worker(bidi.clone(), observer.clone()).await;
    let page = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page.clone())
        .await
        .unwrap();

    let evidence = worker_pool::observation_or_default(worker.observation())
        .inspect(
            &page,
            &InspectCommand {
                selector: Some("main".into()),
                target: None,
                include_html: true,
            },
        )
        .await
        .unwrap();

    let calls = bidi.calls().await;
    let isolated_evaluation = calls
        .iter()
        .find(|call| {
            call.method == "script.evaluate"
                && call.params["target"]["sandbox"] == "automation-runtime-companion"
        })
        .expect("isolated inspection evaluation");
    assert_eq!(isolated_evaluation.params["target"]["context"], "context-1");
    assert_eq!(
        isolated_evaluation.params["target"]["sandbox"],
        "automation-runtime-companion"
    );
    assert_eq!(observer.calls.load(Ordering::SeqCst), 1);
    assert!(evidence.iter().any(|item| matches!(
        item,
        Evidence::Inspection { text, html, .. }
            if text == "Observed text" && html.as_deref() == Some("<main>Observed text</main>")
    )));
}

#[tokio::test]
async fn inspect_reads_only_bounded_inert_json_script_receipts() {
    let receipt = r#"{"manifestDigest":"abc","stations":[]}"#;
    let bidi = FakeBidi::new(vec![
        Ok(json!({"context": "context-1"})),
        Ok(json!({"result": {"type": "boolean", "value": true}})),
        Ok(json!({"result": {"type": "string", "value": receipt}})),
    ]);
    let observer = FakeObserver::new(observation());
    let worker = worker(bidi, observer.clone()).await;
    let page = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page.clone())
        .await
        .unwrap();

    let evidence = worker_pool::observation_or_default(worker.observation())
        .inspect(
            &page,
            &InspectCommand {
                selector: Some("script[data-testid=station-scorecard]".into()),
                target: None,
                include_html: false,
            },
        )
        .await
        .unwrap();

    assert!(evidence
        .iter()
        .any(|item| matches!(item, Evidence::Inspection { text, .. } if text == receipt)));
    assert_eq!(observer.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn click_uses_native_pointer_actions_and_engine_native_evidence() {
    let bidi = FakeBidi::new(vec![
        Ok(json!({"context": "context-1"})),
        Ok(json!({"result": {"type": "node", "sharedId": "element-1"}})),
        Ok(json!({})),
    ]);
    let worker = worker(bidi.clone(), FakeObserver::new(observation())).await;
    let page = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page.clone())
        .await
        .unwrap();

    let evidence = worker_pool::input_or_default(worker.input())
        .click(
            &page,
            &ClickCommand {
                selector: "button.submit".into(),
                target: None,
                boundary: false,
                expected_url: None,
                modifiers: vec![ClickModifier::Shift],
            },
        )
        .await
        .unwrap();

    let calls = bidi.calls().await;
    let preflight = calls
        .iter()
        .find(|call| {
            call.method == "script.callFunction"
                && call.params["functionDeclaration"]
                    .as_str()
                    .is_some_and(|declaration| declaration.contains("scrollIntoView"))
        })
        .expect("native click must preflight the live element");
    assert_eq!(
        calls
            .iter()
            .find(|call| {
                call.method == "script.callFunction"
                    && call.params["functionDeclaration"]
                        .as_str()
                        .is_some_and(|declaration| declaration.contains("automationScrollMetrics"))
            })
            .expect("native click must measure scroll before pointer input")
            .params["arguments"][0]["sharedId"],
        "element-1"
    );
    assert_eq!(preflight.params["arguments"][0]["sharedId"], "element-1");
    let pointer = calls
        .iter()
        .find(|call| call.method == "input.performActions")
        .expect("native click must emit pointer actions");
    assert_eq!(pointer.params["context"], "context-1");
    assert_eq!(pointer.params["actions"][0]["type"], "pointer");
    let pointer_actions = pointer.params["actions"][0]["actions"]
        .as_array()
        .expect("pointer action sequence");
    let pointer_move = pointer_actions
        .iter()
        .find(|action| action["type"] == "pointerMove")
        .expect("modifier click retains a native pointer move");
    assert_eq!(pointer_move["origin"]["element"]["sharedId"], "element-1");
    assert_eq!(pointer.params["actions"][1]["type"], "key");
    let key_actions = pointer.params["actions"][1]["actions"]
        .as_array()
        .expect("modifier click emits a BiDi key action sequence");
    assert_eq!(key_actions.first().unwrap()["type"], "keyDown");
    assert_eq!(key_actions.first().unwrap()["value"], "\u{e008}");
    assert_eq!(key_actions.last().unwrap()["type"], "keyUp");
    assert_eq!(key_actions.last().unwrap()["value"], "\u{e008}");
    assert_eq!(key_actions.len(), pointer_actions.len());
    assert_engine_native(&evidence);
}

#[tokio::test]
async fn native_click_scrolls_and_revalidates_a_below_fold_element_before_pointer_input() {
    let bidi = FakeBidi::new(vec![
        Ok(json!({"context": "context-1"})),
        Ok(json!({"result": {"type": "node", "sharedId": "below-fold"}})),
        Ok(json!({})),
    ]);
    bidi.set_preflight(vec![Ok(json!({"result": {
        "type": "node",
        "sharedId": "below-fold-after-scroll"
    }}))])
    .await;
    let worker = worker(bidi.clone(), FakeObserver::new(observation())).await;
    let page = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page.clone())
        .await
        .unwrap();

    worker_pool::input_or_default(worker.input())
        .click(
            &page,
            &ClickCommand {
                selector: "#below-fold".into(),
                target: None,
                boundary: false,
                expected_url: None,
                modifiers: Vec::new(),
            },
        )
        .await
        .unwrap();

    let calls = bidi.calls().await;
    let preflight = calls
        .iter()
        .find(|call| {
            call.method == "script.callFunction"
                && call.params["functionDeclaration"]
                    .as_str()
                    .is_some_and(|declaration| declaration.contains("scrollIntoView"))
        })
        .expect("native click must preflight the live element");
    assert_eq!(preflight.params["arguments"][0]["sharedId"], "below-fold");
    assert!(calls.iter().any(|call| {
        call.method == "script.callFunction"
            && call.params["functionDeclaration"]
                .as_str()
                .is_some_and(|declaration| declaration.contains("automationScrollMetrics"))
    }));
    let pointer = calls
        .iter()
        .find(|call| call.method == "input.performActions")
        .unwrap();
    assert_eq!(
        pointer.params["actions"][0]["actions"][0]["origin"]["element"]["sharedId"],
        "below-fold-after-scroll"
    );
}

fn pointer_preflights(calls: &[BidiCall]) -> Vec<&BidiCall> {
    calls
        .iter()
        .filter(|call| {
            call.method == "script.callFunction"
                && call.params["functionDeclaration"]
                    .as_str()
                    .is_some_and(|declaration| declaration.contains("scrollIntoView"))
        })
        .collect()
}

fn native_element_lookups(calls: &[BidiCall]) -> usize {
    calls
        .iter()
        .filter(|call| {
            call.method == "script.evaluate"
                && call.params["expression"]
                    .as_str()
                    .is_some_and(|expression| expression.starts_with("((selector)=>"))
        })
        .count()
}

/// A target the page re-rendered away between resolution and the viewport
/// preflight is re-resolved once, and the click lands exactly once on the
/// fresh node instead of failing `TargetDetached`.
#[tokio::test]
async fn native_click_re_resolves_a_target_detached_before_pointer_input() {
    let bidi = FakeBidi::new(vec![
        Ok(json!({"context": "context-1"})),
        Ok(json!({"result": {"type": "node", "sharedId": "stale-option"}})),
        Ok(json!({"result": {"type": "node", "sharedId": "fresh-option"}})),
    ]);
    bidi.set_preflight(vec![Ok(json!({"result": {
        "type": "string",
        "value": "detached"
    }}))])
    .await;
    let worker = worker(bidi.clone(), FakeObserver::new(observation())).await;
    let page = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page.clone())
        .await
        .unwrap();

    worker_pool::input_or_default(worker.input())
        .click(
            &page,
            &ClickCommand {
                selector: "li[role=option]".into(),
                target: None,
                boundary: false,
                expected_url: None,
                modifiers: Vec::new(),
            },
        )
        .await
        .unwrap();

    let calls = bidi.calls().await;
    assert_eq!(native_element_lookups(&calls), 2);
    let preflights = pointer_preflights(&calls);
    assert_eq!(preflights.len(), 2);
    assert_eq!(
        preflights[0].params["arguments"][0]["sharedId"],
        "stale-option"
    );
    assert_eq!(
        preflights[1].params["arguments"][0]["sharedId"],
        "fresh-option"
    );
    let pointer: Vec<_> = calls
        .iter()
        .filter(|call| call.method == "input.performActions")
        .collect();
    assert_eq!(pointer.len(), 1, "a re-resolved click dispatches once");
    assert_eq!(
        pointer[0].params["actions"][0]["actions"][0]["origin"]["element"]["sharedId"],
        "fresh-option"
    );
}

/// Pointer input that fails after dispatch is never retried, even when the
/// failure reads like a detach: the click may already have landed.
#[tokio::test]
async fn native_click_never_repeats_pointer_input_that_failed_after_dispatch() {
    let bidi = FakeBidi::new(vec![
        Ok(json!({"context": "context-1"})),
        Ok(json!({"result": {"type": "node", "sharedId": "option"}})),
        Err(detached_error()),
    ]);
    let worker = worker(bidi.clone(), FakeObserver::new(observation())).await;
    let page = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page.clone())
        .await
        .unwrap();

    let error = worker_pool::input_or_default(worker.input())
        .click(
            &page,
            &ClickCommand {
                selector: "li[role=option]".into(),
                target: None,
                boundary: false,
                expected_url: None,
                modifiers: Vec::new(),
            },
        )
        .await
        .unwrap_err();

    assert_eq!(error, detached_error());
    let calls = bidi.calls().await;
    assert_eq!(native_element_lookups(&calls), 1);
    assert_eq!(
        calls
            .iter()
            .filter(|call| call.method == "input.performActions")
            .count(),
        1
    );
}

/// The re-resolve is spent once: a target that detaches again during the
/// second preflight fails typed, with no pointer input to either node.
#[tokio::test]
async fn native_click_fails_typed_without_pointer_input_when_target_detaches_after_scroll() {
    let bidi = FakeBidi::new(vec![
        Ok(json!({"context": "context-1"})),
        Ok(json!({"result": {"type": "node", "sharedId": "detaching"}})),
        Ok(json!({"result": {"type": "node", "sharedId": "detaching-again"}})),
    ]);
    let detached = || {
        Ok(json!({"result": {
            "type": "string",
            "value": "detached"
        }}))
    };
    bidi.set_preflight(vec![detached(), detached()]).await;
    let worker = worker(bidi.clone(), FakeObserver::new(observation())).await;
    let page = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page.clone())
        .await
        .unwrap();

    let error = worker_pool::input_or_default(worker.input())
        .click(
            &page,
            &ClickCommand {
                selector: "#detaching".into(),
                target: None,
                boundary: false,
                expected_url: None,
                modifiers: Vec::new(),
            },
        )
        .await
        .unwrap_err();

    assert_eq!(error.code, ErrorCode::TargetDetached);
    let calls = bidi.calls().await;
    assert_eq!(pointer_preflights(&calls).len(), 2);
    assert!(!calls
        .iter()
        .any(|call| call.method == "input.performActions"));
}

#[tokio::test]
async fn native_click_fails_typed_for_obscured_and_out_of_bounds_targets() {
    for (status, expected) in [
        ("obscured", ErrorCode::TargetObscured),
        ("out-of-bounds", ErrorCode::TargetOutOfBounds),
    ] {
        let bidi = FakeBidi::new(vec![
            Ok(json!({"context": "context-1"})),
            Ok(json!({"result": {"type": "node", "sharedId": "blocked"}})),
        ]);
        bidi.set_preflight(vec![Ok(json!({"result": {
            "type": "string",
            "value": status
        }}))])
        .await;
        let worker = worker(bidi.clone(), FakeObserver::new(observation())).await;
        let page = PageId::new();
        worker_pool::tabs_or_default(worker.tabs())
            .open_page(page.clone())
            .await
            .unwrap();

        let error = worker_pool::input_or_default(worker.input())
            .click(
                &page,
                &ClickCommand {
                    selector: "#blocked".into(),
                    target: None,
                    boundary: false,
                    expected_url: None,
                    modifiers: Vec::new(),
                },
            )
            .await
            .unwrap_err();

        assert_eq!(error.code, expected, "preflight status: {status}");
        assert!(!bidi
            .calls()
            .await
            .iter()
            .any(|call| call.method == "input.performActions"));
    }
}

#[tokio::test]
async fn semantic_click_resolves_test_id_to_verified_css_before_native_input() {
    let bidi = FakeBidi::new(vec![
        Ok(json!({"context": "context-1"})),
        Ok(json!({"result": {"type": "node", "sharedId": "element-1"}})),
        Ok(json!({})),
    ]);
    let worker = worker(bidi.clone(), FakeObserver::new(observation())).await;
    let page = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page.clone())
        .await
        .unwrap();

    worker_pool::input_or_default(worker.input())
        .click(
            &page,
            &ClickCommand {
                selector: String::new(),
                target: Some(types::TargetSpec {
                    test_id: Some("confirm".into()),
                    ..Default::default()
                }),
                boundary: false,
                expected_url: None,
                modifiers: Vec::new(),
            },
        )
        .await
        .unwrap();

    let calls = bidi.calls().await;
    assert!(calls.iter().any(|call| {
        call.method == "script.evaluate"
            && call.params["expression"]
                .as_str()
                .is_some_and(|expression| expression.contains("[data-testid=\\\"confirm\\\"]"))
    }));
    assert!(calls.iter().any(|call| {
        call.method == "script.callFunction"
            && call.params["functionDeclaration"]
                .as_str()
                .is_some_and(|declaration| declaration.contains("automationScrollMetrics"))
    }));
    assert!(calls.iter().any(|call| {
        call.method == "script.callFunction"
            && call.params["functionDeclaration"]
                .as_str()
                .is_some_and(|declaration| declaration.contains("scrollIntoView"))
    }));
    assert!(calls
        .iter()
        .any(|call| call.method == "input.performActions"));
}

#[tokio::test]
async fn semantic_click_missing_live_node_is_typed_as_target_drift_input() {
    let bidi = FakeBidi::new(vec![
        Ok(json!({"context": "context-1"})),
        Ok(json!({"result": {"type": "null"}})),
    ]);
    let worker = worker(bidi, FakeObserver::new(observation())).await;
    let page = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page.clone())
        .await
        .unwrap();

    let error = worker_pool::input_or_default(worker.input())
        .click(
            &page,
            &ClickCommand {
                selector: String::new(),
                target: Some(types::TargetSpec {
                    test_id: Some("initial-target".into()),
                    ..Default::default()
                }),
                boundary: false,
                expected_url: None,
                modifiers: Vec::new(),
            },
        )
        .await
        .unwrap_err();

    assert_eq!(error.code, ErrorCode::TargetNotFound);
}

#[tokio::test]
async fn semantic_click_descends_exact_test_id_frame_before_native_input() {
    for obstructed in [false, true] {
        let bidi = FakeBidi::new(vec![
            Ok(json!({"context": "context-1"})),
            Ok(json!({"result": {"type": "string", "value": "index:0"}})),
            Ok(json!({"result": {"type": "node", "sharedId": "frame-button"}})),
            Ok(json!({"result":{"type":"string","value":"[640,480]"}})),
            Ok(
                json!({"result":{"type":"string","value":serde_json::to_string(&json!({"verdict":if obstructed {"obscured"} else {"ok"},"x":100,"y":100,"width":640,"height":480})).unwrap()}}),
            ),
            Ok(json!({})),
        ]);
        bidi.set_tree(json!({"contexts": [{
            "context": "context-1",
            "children": [{"context": "frame-context", "children": []}]
        }]}))
        .await;
        bidi.set_preflight(vec![Ok(json!({"result": {
            "type": "node",
            "sharedId": "frame-button-after-scroll"
        }}))])
        .await;
        let worker = worker(bidi.clone(), FakeObserver::new(observation())).await;
        let page = PageId::new();
        worker_pool::tabs_or_default(worker.tabs())
            .open_page(page.clone())
            .await
            .unwrap();

        let result = worker_pool::input_or_default(worker.input())
            .click(
                &page,
                &ClickCommand {
                    selector: String::new(),
                    target: Some(types::TargetSpec {
                        test_id: Some("iframe-submit".into()),
                        frame_path: vec![Box::new(types::TargetSpec {
                            test_id: Some("iframe-challenge".into()),
                            ..Default::default()
                        })],
                        ..Default::default()
                    }),
                    boundary: false,
                    expected_url: None,
                    modifiers: Vec::new(),
                },
            )
            .await;

        let calls = bidi.calls().await;
        if obstructed {
            assert_eq!(result.unwrap_err().code, ErrorCode::TargetObscured);
            assert!(!calls
                .iter()
                .any(|call| call.method == "input.performActions"));
            continue;
        }
        result.unwrap();
        assert!(calls
            .iter()
            .any(|call| call.method == "browsingContext.getTree"));
        let preflight = calls
            .iter()
            .find(|call| call.method == "script.callFunction")
            .expect("frame click must preflight in the child context");
        assert_eq!(preflight.params["target"]["context"], "frame-context");
        let click = calls
            .iter()
            .find(|call| call.method == "input.performActions")
            .unwrap();
        assert_eq!(click.params["context"], "frame-context");
        assert_eq!(
            click.params["actions"][0]["actions"][0]["origin"]["element"]["sharedId"],
            "frame-button-after-scroll"
        );
    }
}

#[tokio::test]
async fn semantic_frame_path_rejects_missing_ambiguous_and_non_frame_segments() {
    for (probe, expected) in [
        ("missing", ErrorCode::FrameNotFound),
        ("ambiguous", ErrorCode::TargetAmbiguous),
        ("non-frame", ErrorCode::FrameNotFound),
    ] {
        let bidi = FakeBidi::new(vec![
            Ok(json!({"context": "context-1"})),
            Ok(json!({"result": {"type": "string", "value": probe}})),
        ]);
        let worker = worker(bidi.clone(), FakeObserver::new(observation())).await;
        let page = PageId::new();
        worker_pool::tabs_or_default(worker.tabs())
            .open_page(page.clone())
            .await
            .unwrap();

        let error = worker_pool::input_or_default(worker.input())
            .click(
                &page,
                &ClickCommand {
                    selector: String::new(),
                    target: Some(types::TargetSpec {
                        test_id: Some("iframe-submit".into()),
                        frame_path: vec![Box::new(types::TargetSpec {
                            test_id: Some("iframe-challenge".into()),
                            ..Default::default()
                        })],
                        ..Default::default()
                    }),
                    boundary: false,
                    expected_url: None,
                    modifiers: Vec::new(),
                },
            )
            .await
            .unwrap_err();

        assert_eq!(error.code, expected, "frame probe result: {probe}");
        assert!(!bidi
            .calls()
            .await
            .iter()
            .any(|call| call.method == "input.performActions"));
    }
}

#[tokio::test]
async fn semantic_frame_path_rejects_ambiguous_live_frame_candidates() {
    let controls = json!({
        "truncated": false,
        "controls": [
            {"css":"html:nth-of-type(1) > body:nth-of-type(1) > iframe:nth-of-type(1)","role":"iframe","name":"Checkout","label":"","disabled":false},
            {"css":"html:nth-of-type(1) > body:nth-of-type(1) > iframe:nth-of-type(2)","role":"iframe","name":"Checkout","label":"","disabled":false}
        ]
    });
    let bidi = FakeBidi::new(vec![
        Ok(json!({"context": "context-1"})),
        Ok(json!({"result": {"type": "string", "value": controls.to_string()}})),
    ]);
    let worker = worker(bidi.clone(), FakeObserver::new(observation())).await;
    let page = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page.clone())
        .await
        .unwrap();

    let error = worker_pool::input_or_default(worker.input())
        .click(
            &page,
            &ClickCommand {
                selector: String::new(),
                target: Some(TargetSpec {
                    role: Some("button".into()),
                    accessible_name: Some("Continue".into()),
                    frame_path: vec![Box::new(TargetSpec {
                        role: Some("iframe".into()),
                        accessible_name: Some("Checkout".into()),
                        ..Default::default()
                    })],
                    ..Default::default()
                }),
                boundary: false,
                expected_url: None,
                modifiers: Vec::new(),
            },
        )
        .await
        .unwrap_err();

    assert_eq!(error.code, ErrorCode::TargetAmbiguous);
    assert!(!bidi
        .calls()
        .await
        .iter()
        .any(|call| call.method == "input.performActions"));
}

#[tokio::test]
async fn frame_candidate_boundary_rejects_unsanitized_credential_metadata() {
    for name in [
        "Password: hunter2",
        "Authentication code 391726",
        "Card number 4242424242424242",
    ] {
        let controls = json!({
            "truncated": false,
            "controls": [{
                "css": "html:nth-of-type(1) > body:nth-of-type(1) > iframe:nth-of-type(1)",
                "role": "iframe",
                "name": name,
                "label": "",
                "disabled": false
            }]
        });
        let bidi = FakeBidi::new(vec![
            Ok(json!({"context": "context-1"})),
            Ok(json!({"result": {"type": "string", "value": controls.to_string()}})),
        ]);
        let worker = worker(bidi.clone(), FakeObserver::new(observation())).await;
        let page = PageId::new();
        worker_pool::tabs_or_default(worker.tabs())
            .open_page(page.clone())
            .await
            .unwrap();

        let error = worker_pool::input_or_default(worker.input())
            .click(
                &page,
                &ClickCommand {
                    selector: String::new(),
                    target: Some(TargetSpec {
                        role: Some("button".into()),
                        accessible_name: Some("Continue".into()),
                        frame_path: vec![Box::new(TargetSpec {
                            role: Some("iframe".into()),
                            accessible_name: Some("Checkout".into()),
                            ..Default::default()
                        })],
                        ..Default::default()
                    }),
                    boundary: false,
                    expected_url: None,
                    modifiers: Vec::new(),
                },
            )
            .await
            .unwrap_err();

        assert_eq!(error.code, ErrorCode::BrowserCommandFailed, "{name}");
        assert!(!bidi
            .calls()
            .await
            .iter()
            .any(|call| call.method == "input.performActions"));
    }
}

#[tokio::test]
async fn unnamed_semantic_frame_hop_reaches_the_child_context() {
    let controls = json!({"truncated": false, "controls": [{
        "css": "iframe", "role": "iframe", "name": "", "label": "", "disabled": false
    }]});
    let bidi = FakeBidi::new(vec![
        Ok(json!({"context": "context-1"})),
        Ok(json!({"result": {"type": "string", "value": controls.to_string()}})),
        Ok(json!({"result": {"type": "string", "value": "index:0"}})),
        Ok(json!({"result": {"type": "boolean", "value": true}})),
    ]);
    bidi.set_tree(json!({"contexts": [{
        "context": "context-1",
        "children": [{"context": "frame-context", "children": []}]
    }]}))
    .await;
    let worker = worker(bidi.clone(), FakeObserver::new(observation())).await;
    let page = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page.clone())
        .await
        .unwrap();
    worker_pool::input_or_default(worker.input())
        .verify_framed_typed_value(
            &page,
            &TypeTextCommand {
                selector: String::new(),
                target: Some(TargetSpec {
                    css: Some("input".into()),
                    frame_path: vec![Box::new(TargetSpec {
                        role: Some("iframe".into()),
                        accessible_name: Some(String::new()),
                        ..Default::default()
                    })],
                    ..Default::default()
                }),
                value: "test".into(),
                clear_first: true,
                expected_url: None,
            },
            None,
            "text",
        )
        .await
        .expect("unnamed frame must resolve")
        .expect("framed verification");
    assert!(bidi.calls().await.iter().any(|call| {
        call.method == "script.evaluate"
            && call.params["target"]["context"] == "frame-context"
            && call.params["expression"]
                .as_str()
                .is_some_and(|s| s.contains("actual===expected"))
    }));
}

#[tokio::test]
async fn invalid_nested_target_fields_fail_before_frame_probes_or_input() {
    for target in [
        TargetSpec {
            frame_path: vec![Box::new(TargetSpec {
                css: Some(" ".into()),
                ..Default::default()
            })],
            ..Default::default()
        },
        TargetSpec {
            frame_path: vec![Box::new(TargetSpec {
                role: Some("iframe".into()),
                accessible_name: Some(" ".into()),
                ..Default::default()
            })],
            ..Default::default()
        },
        TargetSpec {
            shadow_path: vec![Box::new(TargetSpec {
                role: Some("group".into()),
                accessible_name: Some(String::new()),
                ..Default::default()
            })],
            ..Default::default()
        },
    ] {
        let bidi = FakeBidi::new(vec![Ok(json!({"context": "context-1"}))]);
        let worker = worker(bidi.clone(), FakeObserver::new(observation())).await;
        let page = PageId::new();
        worker_pool::tabs_or_default(worker.tabs())
            .open_page(page.clone())
            .await
            .unwrap();
        let before = bidi.calls().await.len();
        let error = worker_pool::input_or_default(worker.input())
            .click(
                &page,
                &ClickCommand {
                    selector: String::new(),
                    target: Some(target),
                    boundary: false,
                    expected_url: None,
                    modifiers: Vec::new(),
                },
            )
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidRequest);
        assert_eq!(
            bidi.calls().await.len(),
            before,
            "invalid target dispatched a protocol request"
        );
    }
}

#[tokio::test]
async fn framed_typed_value_is_verified_without_returning_payment_value() {
    let bidi = FakeBidi::new(vec![
        Ok(json!({"context": "context-1"})),
        Ok(json!({"result": {"type": "string", "value": "index:0"}})),
        Ok(json!({"result": {"type": "boolean", "value": true}})),
    ]);
    bidi.set_tree(json!({"contexts": [{
        "context": "context-1",
        "children": [{"context": "frame-context", "children": []}]
    }]}))
    .await;
    let worker = worker(bidi.clone(), FakeObserver::new(observation())).await;
    let page = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page.clone())
        .await
        .unwrap();

    let evidence = worker_pool::input_or_default(worker.input())
        .verify_framed_typed_value(
            &page,
            &TypeTextCommand {
                selector: String::new(),
                target: Some(TargetSpec {
                    css: Some("input[name=card]".into()),
                    frame_path: vec![Box::new(TargetSpec {
                        css: Some("iframe[name=payment]".into()),
                        ..Default::default()
                    })],
                    ..Default::default()
                }),
                value: "4242424242424242".into(),
                clear_first: true,
                expected_url: None,
            },
            None,
            "text",
        )
        .await
        .unwrap()
        .unwrap();

    assert!(evidence.iter().any(|item| matches!(
        item,
        Evidence::Inspection { text, .. } if text == "[redacted]"
    )));
    assert!(!serde_json::to_string(&evidence)
        .unwrap()
        .contains("4242424242424242"));
    let verification = bidi
        .calls()
        .await
        .into_iter()
        .find(|call| {
            call.method == "script.evaluate"
                && call.params["expression"]
                    .as_str()
                    .is_some_and(|expression| expression.contains("actual===expected"))
        })
        .unwrap();
    assert_eq!(verification.params["target"]["context"], "frame-context");
}

#[tokio::test]
async fn framed_select_label_is_verified_privately_when_option_value_differs() {
    let bidi = FakeBidi::new(vec![
        Ok(json!({"context": "context-1"})),
        Ok(json!({"result": {"type": "string", "value": "index:0"}})),
        Ok(json!({"result": {"type": "boolean", "value": true}})),
    ]);
    bidi.set_tree(json!({"contexts": [{
        "context": "context-1",
        "children": [{"context": "frame-context", "children": []}]
    }]}))
    .await;
    let worker = worker(bidi.clone(), FakeObserver::new(observation())).await;
    let page = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page.clone())
        .await
        .unwrap();
    let command = TypeTextCommand {
        selector: String::new(),
        target: Some(TargetSpec {
            css: Some("select[name=country]".into()),
            frame_path: vec![Box::new(TargetSpec {
                css: Some("iframe".into()),
                ..Default::default()
            })],
            ..Default::default()
        }),
        value: "United States".into(),
        clear_first: true,
        expected_url: None,
    };
    let evidence = worker_pool::input_or_default(worker.input())
        .verify_framed_typed_value(&page, &command, Some("[redacted]"), "select")
        .await
        .unwrap()
        .unwrap();
    assert!(evidence.iter().any(|item| matches!(
        item,
        Evidence::Inspection { text, .. } if text == "[redacted]"
    )));
    let calls = bidi.calls().await;
    let expression = calls
        .iter()
        .find(|call| {
            call.method == "script.evaluate"
                && call.params["expression"]
                    .as_str()
                    .is_some_and(|expression| expression.contains("selectedOptions[0]"))
        })
        .unwrap()
        .params["expression"]
        .as_str()
        .unwrap();
    assert!(expression.contains("norm(selected.label)===norm(expected)"));
    assert!(!expression.contains("observed===actual"));
}

#[tokio::test]
async fn framed_select_control_action_is_denied_before_dispatch() {
    let bidi = FakeBidi::new(vec![Ok(json!({"context": "context-1"}))]);
    let worker = worker(bidi.clone(), FakeObserver::new(observation())).await;
    let page = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page.clone())
        .await
        .unwrap();
    let before = bidi.calls().await.len();
    let error = worker_pool::input_or_default(worker.input())
        .control_action(
            &page,
            &ControlActionCommand {
                target: FormControlTarget {
                    attributes: Default::default(),
                    role: "combobox".into(),
                    accessible_name: "Country".into(),
                    ordinal: None,
                    frame_path: vec![SemanticTargetSegment {
                        role: "iframe".into(),
                        accessible_name: "Checkout".into(),
                        ordinal: None,
                    }],
                    shadow_path: Vec::new(),
                    snapshot_ref: None,
                },
                action: ControlAction::SelectOne {
                    value: "United States".into(),
                },
            },
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::PolicyDenied);
    assert_eq!(bidi.calls().await.len(), before);
}

#[tokio::test]
async fn framed_inspection_redacts_all_form_values_including_short_unlabelled_secrets() {
    for (name, value) in [
        ("Password", "hunter2"),
        ("Challenge code", "391726"),
        ("Card number", "4242424242424242"),
        ("Notes", "391726"),
    ] {
        let bidi = FakeBidi::new(vec![
            Ok(json!({"context": "context-1"})),
            Ok(json!({"result": {"type": "boolean", "value": true}})),
            Ok(json!({"result": {"type": "string", "value": "index:0"}})),
            Ok(json!({"result": {"type": "string", "value": value}})),
        ]);
        bidi.set_tree(json!({"contexts": [{
            "context": "context-1",
            "children": [{"context": "frame-context", "children": []}]
        }]}))
        .await;
        let worker = worker(bidi.clone(), FakeObserver::new(observation())).await;
        let page = PageId::new();
        worker_pool::tabs_or_default(worker.tabs())
            .open_page(page.clone())
            .await
            .unwrap();

        let evidence = worker_pool::observation_or_default(worker.observation())
            .inspect(
                &page,
                &InspectCommand {
                    selector: None,
                    target: Some(TargetSpec {
                        css: Some("input".into()),
                        accessible_name: Some(name.into()),
                        frame_path: vec![Box::new(TargetSpec {
                            css: Some("iframe".into()),
                            ..Default::default()
                        })],
                        ..Default::default()
                    }),
                    include_html: false,
                },
            )
            .await
            .unwrap();
        assert!(
            evidence.iter().any(|item| matches!(
                item,
                Evidence::Inspection { text, .. } if text == "[redacted]"
            )),
            "{name}"
        );
        assert!(!serde_json::to_string(&evidence).unwrap().contains(value));
        let calls = bidi.calls().await;
        let probe = calls
            .iter()
            .find(|call| {
                call.method == "script.evaluate"
                    && call.params["expression"]
                        .as_str()
                        .is_some_and(|expression| expression.contains("el.innerText"))
            })
            .expect("frame inspection must use the bounded browser-side probe");
        let expression = probe.params["expression"].as_str().unwrap();
        assert!(expression.contains("HTMLSelectElement)return '[redacted]';const value="));
    }
}

#[tokio::test]
async fn framed_typing_never_reads_the_control_value_over_bidi() {
    let bidi = FakeBidi::new(vec![
        Ok(json!({"context": "context-1"})),
        Ok(json!({"result": {"type": "string", "value": "index:0"}})),
        Ok(json!({"result": {"type": "string", "value": "not-select"}})),
        Ok(json!({"result": {"type": "node", "sharedId": "field"}})),
        Ok(json!({})),
        Ok(json!({})),
    ]);
    bidi.set_tree(json!({"contexts": [{
        "context": "context-1",
        "children": [{"context": "frame-context", "children": []}]
    }]}))
    .await;
    let worker = worker(bidi.clone(), FakeObserver::new(observation())).await;
    let page = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page.clone())
        .await
        .unwrap();

    let evidence = worker_pool::input_or_default(worker.input())
        .type_text(
            &page,
            &TypeTextCommand {
                selector: String::new(),
                target: Some(TargetSpec {
                    css: Some("input[type=text]".into()),
                    frame_path: vec![Box::new(TargetSpec {
                        css: Some("iframe".into()),
                        ..Default::default()
                    })],
                    ..Default::default()
                }),
                value: "391726".into(),
                clear_first: true,
                expected_url: None,
            },
        )
        .await
        .unwrap();
    assert!(evidence.iter().any(|item| matches!(
        item,
        Evidence::Element { text: Some(text), .. } if text == "[redacted]"
    )));
    assert!(!bidi.calls().await.iter().any(|call| {
        call.method == "script.evaluate"
            && call.params["expression"]
                .as_str()
                .is_some_and(|expression| expression.contains("automationTypedControlValue"))
    }));
}

#[tokio::test]
async fn semantic_click_descends_exact_open_shadow_root_before_native_input() {
    let bidi = FakeBidi::new(vec![
        Ok(json!({"context": "context-1"})),
        Ok(json!({"result": {"type": "node", "sharedId": "shadow-button"}})),
        Ok(json!({})),
    ]);
    bidi.set_preflight(vec![Ok(json!({"result": {
        "type": "node",
        "sharedId": "shadow-button-after-scroll"
    }}))])
    .await;
    let worker = worker(bidi.clone(), FakeObserver::new(observation())).await;
    let page = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page.clone())
        .await
        .unwrap();

    worker_pool::input_or_default(worker.input())
        .click(
            &page,
            &ClickCommand {
                selector: String::new(),
                target: Some(types::TargetSpec {
                    test_id: Some("shadow-submit".into()),
                    shadow_path: vec![Box::new(types::TargetSpec {
                        test_id: Some("shadow-host".into()),
                        ..Default::default()
                    })],
                    ..Default::default()
                }),
                boundary: false,
                expected_url: None,
                modifiers: Vec::new(),
            },
        )
        .await
        .unwrap();

    let calls = bidi.calls().await;
    let probe = calls
        .iter()
        .find(|call| {
            call.method == "script.evaluate"
                && call.params["expression"]
                    .as_str()
                    .is_some_and(|expression| expression.contains("shadowRoot"))
        })
        .unwrap();
    let expression = probe.params["expression"].as_str().unwrap();
    assert!(expression.contains("shadow-host"));
    assert!(expression.contains("shadow-submit"));
    let click = calls
        .iter()
        .find(|call| call.method == "input.performActions")
        .unwrap();
    assert_eq!(
        click.params["actions"][0]["actions"][0]["origin"]["element"]["sharedId"],
        "shadow-button-after-scroll"
    );
}

#[tokio::test]
async fn semantic_shadow_path_rejects_missing_closed_and_ambiguous_roots() {
    for (probe, expected) in [
        ("host-missing", ErrorCode::ShadowRootUnavailable),
        ("shadow-unavailable", ErrorCode::ShadowRootUnavailable),
        ("host-ambiguous", ErrorCode::TargetAmbiguous),
        ("target-missing", ErrorCode::TargetNotFound),
        ("target-ambiguous", ErrorCode::TargetAmbiguous),
    ] {
        let bidi = FakeBidi::new(vec![
            Ok(json!({"context": "context-1"})),
            Ok(json!({"result": {"type": "string", "value": probe}})),
        ]);
        let worker = worker(bidi.clone(), FakeObserver::new(observation())).await;
        let page = PageId::new();
        worker_pool::tabs_or_default(worker.tabs())
            .open_page(page.clone())
            .await
            .unwrap();
        let error = worker_pool::input_or_default(worker.input())
            .click(
                &page,
                &ClickCommand {
                    selector: String::new(),
                    target: Some(types::TargetSpec {
                        test_id: Some("shadow-submit".into()),
                        shadow_path: vec![Box::new(types::TargetSpec {
                            test_id: Some("shadow-host".into()),
                            ..Default::default()
                        })],
                        ..Default::default()
                    }),
                    boundary: false,
                    expected_url: None,
                    modifiers: Vec::new(),
                },
            )
            .await
            .unwrap_err();
        assert_eq!(error.code, expected, "shadow probe result: {probe}");
        assert!(!bidi
            .calls()
            .await
            .iter()
            .any(|call| call.method == "input.performActions"));
    }
}

#[tokio::test]
async fn semantic_shadow_path_resolves_exact_role_and_name_for_wait_and_click() {
    let target = TargetSpec {
        role: Some("button".into()),
        accessible_name: Some("Confirm document preview".into()),
        shadow_path: vec![Box::new(TargetSpec {
            role: Some("group".into()),
            accessible_name: Some("Document preview widget".into()),
            ..Default::default()
        })],
        ..Default::default()
    };
    let bidi = FakeBidi::new(vec![
        Ok(json!({"context": "context-1"})),
        Ok(json!({"result": {"type": "node", "sharedId": "shadow-button"}})),
        Ok(json!({"result": {"type": "boolean", "value": true}})),
        Ok(json!({"result": {"type": "node", "sharedId": "shadow-button"}})),
        Ok(json!({})),
    ]);
    bidi.set_preflight(vec![Ok(json!({"result": {
        "type": "node", "sharedId": "shadow-button-after-scroll"
    }}))])
    .await;
    let worker = worker(bidi.clone(), FakeObserver::new(observation())).await;
    let page = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page.clone())
        .await
        .unwrap();

    worker_pool::PageBehavior::wait_for(
        worker.wait_provider(),
        &page,
        &WaitForCommand {
            condition: WaitCondition::Element {
                target: Box::new(target.clone()),
                state: types::ElementState::Visible,
            },
            timeout_ms: 100,
        },
    )
    .await
    .unwrap();
    worker_pool::input_or_default(worker.input())
        .click(
            &page,
            &ClickCommand {
                selector: String::new(),
                target: Some(target),
                boundary: false,
                expected_url: None,
                modifiers: Vec::new(),
            },
        )
        .await
        .unwrap();

    let calls = bidi.calls().await;
    let probes: Vec<_> = calls
        .iter()
        .filter(|call| {
            call.method == "script.evaluate"
                && call.params["expression"]
                    .as_str()
                    .is_some_and(|expression| expression.contains("shadowRoot"))
        })
        .collect();
    assert_eq!(probes.len(), 2);
    for probe in probes {
        let expression = probe.params["expression"].as_str().unwrap();
        assert!(expression.contains("Document preview widget"));
        assert!(expression.contains("Confirm document preview"));
    }
    assert!(calls
        .iter()
        .any(|call| call.method == "input.performActions"));
}

#[tokio::test]
async fn popup_subscription_precedes_one_native_click_and_registers_the_new_page() {
    let bidi = FakeBidi::new(vec![
        Ok(json!({"context": "context-1"})),
        Ok(json!({"result": {"type": "node", "sharedId": "popup-button"}})),
        Ok(json!({})),
    ]);
    let worker = Arc::new(worker(bidi.clone(), FakeObserver::new(observation())).await);
    let page = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page.clone())
        .await
        .unwrap();
    let operation = {
        let worker = Arc::clone(&worker);
        let page = page.clone();
        tokio::spawn(async move {
            worker_pool::events_or_default(worker.events())
                .click_and_wait_for_popup(
                    &page,
                    &ClickAndWaitForPopupCommand {
                        selector: String::new(),
                        target: Some(types::TargetSpec {
                            test_id: Some("popup-open".into()),
                            ..Default::default()
                        }),
                        timeout_ms: 1_000,
                    },
                )
                .await
        })
    };
    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if bidi
                .calls()
                .await
                .iter()
                .any(|call| call.method == "input.performActions")
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    bidi.emit(
        "browsingContext.contextCreated",
        json!({
            "context": "popup-context",
            "url": "https://example.test/popup",
            "originalOpener": "context-1",
            "parent": null
        }),
    );
    let evidence = operation.await.unwrap().unwrap();
    let popup_page = evidence
        .iter()
        .find_map(|item| match item {
            Evidence::Popup { page_id, .. } => Some(page_id.clone()),
            _ => None,
        })
        .unwrap();
    worker_pool::observation_or_default(worker.observation())
        .inspect(&popup_page, &InspectCommand::default())
        .await
        .unwrap();
    assert_eq!(
        bidi.calls()
            .await
            .iter()
            .filter(|call| call.method == "input.performActions")
            .count(),
        1
    );
}

#[tokio::test]
async fn popup_timeout_never_replays_the_boundary_click() {
    let bidi = FakeBidi::new(vec![
        Ok(json!({"context": "context-1"})),
        Ok(json!({"result": {"type": "node", "sharedId": "popup-button"}})),
        Ok(json!({})),
    ]);
    let worker = worker(bidi.clone(), FakeObserver::new(observation())).await;
    let page = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page.clone())
        .await
        .unwrap();
    let error = worker_pool::events_or_default(worker.events())
        .click_and_wait_for_popup(
            &page,
            &ClickAndWaitForPopupCommand {
                selector: String::new(),
                target: Some(types::TargetSpec {
                    test_id: Some("popup-open".into()),
                    ..Default::default()
                }),
                timeout_ms: 1,
            },
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::WaitConditionTimedOut);
    assert_eq!(
        bidi.calls()
            .await
            .iter()
            .filter(|call| call.method == "input.performActions")
            .count(),
        1
    );
}

async fn start_popup_click(
    bidi: &Arc<FakeBidi>,
    observer: Arc<FakeObserver>,
) -> (
    tokio::task::JoinHandle<Result<Vec<Evidence>, CommandError>>,
    BlockControl,
) {
    let click = bidi.block_once("input.performActions", None).await;
    let worker = worker(bidi.clone(), observer).await;
    let page = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page.clone())
        .await
        .unwrap();
    let operation = tokio::spawn(async move {
        worker_pool::events_or_default(worker.events())
            .click_and_wait_for_popup(
                &page,
                &ClickAndWaitForPopupCommand {
                    selector: String::new(),
                    target: Some(TargetSpec {
                        test_id: Some("popup-open".into()),
                        ..Default::default()
                    }),
                    timeout_ms: 1_000,
                },
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(1), click.started.notified())
        .await
        .expect("native popup click should start");
    (operation, click)
}

fn emit_popup_created(bidi: &FakeBidi) {
    bidi.emit(
        "browsingContext.contextCreated",
        json!({
            "context": "popup-context",
            "url": "https://example.test/popup",
            "originalOpener": "context-1",
        }),
    );
}

#[tokio::test(start_paused = true)]
async fn popup_closed_during_settlement_overrides_a_cached_probe() {
    let settled = json!({
        "url": "https://example.test/popup", "title": "Popup", "quiet": true,
        "begin": {"url": "https://example.test/popup", "title": "Popup"}
    });
    let bidi = FakeBidi::new(vec![
        Ok(json!({"context": "context-1"})),
        Ok(json!({"result": {"type": "node", "sharedId": "popup-button"}})),
        Ok(json!({})),
        Ok(json!({"result": {"type": "string", "value": settled.to_string()}})),
    ]);
    let observer = FakeObserver::new(observation());
    let releases = Arc::clone(&observer.releases);
    let (operation, click) = start_popup_click(&bidi, observer).await;
    let probe = bidi
        .block_once("script.evaluate", Some("MutationObserver"))
        .await;
    emit_popup_created(&bidi);
    click.release.notify_one();
    tokio::time::timeout(Duration::from_secs(1), probe.started.notified())
        .await
        .expect("popup settlement probe should start");

    // The first probe's response is already in flight when the context closes.
    // Later reads of the closed context have no result.
    bidi.emit(
        "browsingContext.contextDestroyed",
        json!({"context": "popup-context"}),
    );
    wait_for_release_count(&releases, 1).await;
    probe.release.notify_one();

    let evidence = operation.await.unwrap().unwrap();
    assert!(
        matches!(evidence[0], Evidence::PopupClosed { .. }),
        "{evidence:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn popup_settlement_uses_the_remaining_timeout_and_preserves_evidence() {
    let bidi = FakeBidi::new(vec![
        Ok(json!({"context": "context-1"})),
        Ok(json!({"result": {"type": "node", "sharedId": "popup-button"}})),
        Ok(json!({})),
    ]);
    let (operation, click) = start_popup_click(&bidi, FakeObserver::new(observation())).await;
    let stalled_probe = bidi
        .block_once("script.evaluate", Some("MutationObserver"))
        .await;
    tokio::time::sleep(Duration::from_millis(750)).await;
    emit_popup_created(&bidi);
    click.release.notify_one();
    tokio::time::timeout(Duration::from_millis(100), stalled_probe.started.notified())
        .await
        .expect("late popup should still start settling");

    let evidence = tokio::time::timeout(Duration::from_millis(300), operation)
        .await
        .expect("stalled settle must finish within the original popup budget")
        .unwrap()
        .unwrap();
    assert!(
        matches!(&evidence[0], Evidence::Popup { url, title, .. }
            if url == "https://example.test/popup" && title == "Original tab title"),
        "{evidence:?}"
    );
}

#[tokio::test]
async fn list_pages_excludes_a_closed_context_and_releases_its_binding() {
    let bidi = FakeBidi::new(vec![Ok(json!({"context": "context-1"}))]);
    let worker = worker(bidi.clone(), FakeObserver::new(observation())).await;
    let page = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page.clone())
        .await
        .unwrap();
    bidi.set_tree(json!({"contexts": [{
        "context": "context-1", "url": "https://example.test/live", "children": []
    }]}))
    .await;
    let live = worker_pool::tabs_or_default(worker.tabs())
        .list_pages(&ListPagesCommand)
        .await
        .unwrap();
    assert!(
        matches!(&live[0], Evidence::Pages { pages } if pages.len() == 1 && pages[0].page_id == page)
    );

    bidi.set_tree(json!({"contexts": []})).await;
    let closed = worker_pool::tabs_or_default(worker.tabs())
        .list_pages(&ListPagesCommand)
        .await
        .unwrap();
    assert!(matches!(&closed[0], Evidence::Pages { pages } if pages.is_empty()));
    assert!(worker_pool::observation_or_default(worker.observation())
        .inspect(&page, &InspectCommand::default())
        .await
        .is_err());
}

#[tokio::test]
async fn popup_capture_ignores_unrelated_contexts_and_handles_event_during_click() {
    let bidi = FakeBidi::new(vec![
        Ok(json!({"context": "context-1"})),
        Ok(json!({"result": {"type": "node", "sharedId": "popup-button"}})),
        Ok(json!({})),
    ]);
    let click = bidi.block_once("input.performActions", None).await;
    let worker = Arc::new(worker(bidi.clone(), FakeObserver::new(observation())).await);
    let page = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page.clone())
        .await
        .unwrap();
    let operation = {
        let worker = Arc::clone(&worker);
        let page = page.clone();
        tokio::spawn(async move {
            worker_pool::events_or_default(worker.events())
                .click_and_wait_for_popup(
                    &page,
                    &ClickAndWaitForPopupCommand {
                        selector: String::new(),
                        target: Some(types::TargetSpec {
                            test_id: Some("popup-open".into()),
                            ..Default::default()
                        }),
                        timeout_ms: 1_000,
                    },
                )
                .await
        })
    };
    click.started.notified().await;
    bidi.emit(
        "browsingContext.contextCreated",
        json!({"context": "unrelated", "originalOpener": "other"}),
    );
    bidi.emit(
        "browsingContext.contextCreated",
        json!({
            "context": "popup-context",
            "url": "https://example.test/popup",
            "originalOpener": "context-1"
        }),
    );
    click.release.notify_one();
    assert!(operation.await.unwrap().is_ok());
}

#[tokio::test]
async fn a_popup_opened_by_the_page_can_be_closed_like_any_page() {
    let bidi = FakeBidi::new(vec![
        Ok(json!({"context": "context-1"})),
        Ok(json!({"result": {"type": "node", "sharedId": "popup-button"}})),
        Ok(json!({})),
    ]);
    let click = bidi.block_once("input.performActions", None).await;
    let worker = Arc::new(worker(bidi.clone(), FakeObserver::new(observation())).await);
    let page = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page.clone())
        .await
        .unwrap();
    let operation = {
        let worker = Arc::clone(&worker);
        let page = page.clone();
        tokio::spawn(async move {
            worker_pool::events_or_default(worker.events())
                .click_and_wait_for_popup(
                    &page,
                    &ClickAndWaitForPopupCommand {
                        selector: String::new(),
                        target: Some(types::TargetSpec {
                            test_id: Some("popup-open".into()),
                            ..Default::default()
                        }),
                        timeout_ms: 1_000,
                    },
                )
                .await
        })
    };
    click.started.notified().await;
    bidi.emit(
        "browsingContext.contextCreated",
        json!({
            "context": "popup-context",
            "url": "https://example.test/popup",
            "originalOpener": "context-1"
        }),
    );
    click.release.notify_one();
    let evidence = operation.await.unwrap().unwrap();
    let popup_page = evidence
        .iter()
        .find_map(|item| match item {
            Evidence::Popup { page_id, .. } => Some(page_id.clone()),
            _ => None,
        })
        .unwrap();

    worker_pool::tabs_or_default(worker.tabs())
        .close_page_command(&ClosePageCommand {
            page_id: popup_page.clone(),
        })
        .await
        .unwrap();

    assert!(bidi.calls().await.iter().any(|call| {
        call.method == "browsingContext.close" && call.params["context"] == "popup-context"
    }));
    assert_eq!(
        worker_pool::observation_or_default(worker.observation())
            .inspect(&popup_page, &InspectCommand::default())
            .await
            .unwrap_err()
            .code,
        ErrorCode::NotFound
    );
}

async fn hidden_upload(
    count: u64,
    target: Option<TargetSpec>,
) -> (Result<Vec<Evidence>, CommandError>, Vec<BidiCall>) {
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("resume.txt");
    std::fs::write(&file, b"hidden-bytes-7731").unwrap();
    let bidi = FakeBidi::new(vec![
        Ok(json!({"context": "context-1"})),
        Ok(json!({"result": {"type": "string", "value": "valid"}})),
        Ok(json!({"result": {"type": "node", "sharedId": "file-input"}})),
        Ok(json!({})),
        Ok(json!({"result": {"type": "number", "value": count}})),
    ]);
    let mut observed = observation();
    if target.is_some() {
        observed.controls[0].attributes = [
            ("type".into(), "file".into()),
            ("name".into(), "resume".into()),
        ]
        .into_iter()
        .collect();
    }
    let worker = worker(bidi.clone(), FakeObserver::new(observed))
        .await
        .with_upload_roots(vec![root.path().to_path_buf()]);
    let page = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page.clone())
        .await
        .unwrap();
    let result = worker_pool::input_or_default(worker.input())
        .upload_files(
            &page,
            &UploadFilesCommand {
                selector: "#hidden-file".into(),
                target,
                paths: vec![file.to_string_lossy().into_owned()],
            },
        )
        .await;
    (result, bidi.calls().await)
}

#[tokio::test]
async fn hidden_file_input_is_filled_by_set_files_and_read_back_from_the_sandbox() {
    let (result, calls) = hidden_upload(1, None).await;
    result.unwrap();
    let set_files = calls
        .iter()
        .position(|call| call.method == "input.setFiles")
        .expect("input.setFiles was not sent");
    assert_eq!(calls[set_files].params["element"]["sharedId"], "file-input");
    assert!(calls[set_files].params["files"][0]
        .as_str()
        .unwrap()
        .ends_with("resume.txt"));
    for call in &calls {
        let expression = call.params["expression"].as_str().unwrap_or_default();
        assert!(
            !expression.contains("DataTransfer") && !expression.contains("dispatchEvent"),
            "the upload built or dispatched in a script: {expression}"
        );
    }
    let verify = &calls[set_files + 1];
    assert_eq!(verify.method, "script.evaluate");
    assert_eq!(
        verify.params["target"]["sandbox"],
        "automation-runtime-companion"
    );
    assert!(verify.params["expression"]
        .as_str()
        .unwrap()
        .contains("#hidden-file"));
    assert_eq!(calls.len(), set_files + 2);
}

#[tokio::test]
async fn hidden_file_input_fails_when_the_page_reports_no_files() {
    let (result, _) = hidden_upload(0, None).await;
    assert_eq!(result.unwrap_err().code, ErrorCode::VerificationFailed);
}

#[tokio::test]
async fn upload_uses_bidi_set_files_and_returns_only_opaque_evidence() {
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("fixture.txt");
    std::fs::write(&file, b"approved fixture").unwrap();
    let bidi = FakeBidi::new(vec![
        Ok(json!({"context": "context-1"})),
        Ok(json!({"result": {"type": "string", "value": "valid"}})),
        Ok(json!({"result": {"type": "node", "sharedId": "file-input"}})),
        Ok(json!({})),
        Ok(json!({"result": {"type": "number", "value": 1}})),
    ]);
    let worker = worker(bidi.clone(), FakeObserver::new(observation()))
        .await
        .with_upload_roots(vec![root.path().to_path_buf()]);
    let page = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page.clone())
        .await
        .unwrap();

    let evidence = worker_pool::input_or_default(worker.input())
        .upload_files(
            &page,
            &UploadFilesCommand {
                selector: "input[type=file]".into(),
                target: None,
                paths: vec![file.to_string_lossy().into_owned()],
            },
        )
        .await
        .unwrap();

    let calls = bidi.calls().await;
    let set_files = calls
        .iter()
        .find(|call| call.method == "input.setFiles")
        .unwrap();
    assert_eq!(set_files.params["element"]["sharedId"], "file-input");
    let serialized = serde_json::to_string(&evidence).unwrap();
    assert!(!serialized.contains(root.path().to_string_lossy().as_ref()));
    assert!(serialized.contains("upload://source/"));
}

#[tokio::test]
async fn download_correlates_bidi_events_after_one_click_and_returns_artifact_ref() {
    let root = tempfile::tempdir().unwrap();
    let artifacts = ArtifactStore::new(root.path().join("artifacts"), 1024 * 1024, 4096);
    let downloads = root.path().join("downloads");
    let session = SessionId::new();
    let bidi = FakeBidi::new(vec![
        Ok(json!({"context": "context-1"})),
        Ok(json!({})),
        Ok(json!({"result": {"type": "node", "sharedId": "download-link"}})),
        Ok(json!({})),
        Ok(json!({"result": {"type": "string", "value": "valid"}})),
        Ok(json!({"result": {"type": "node", "sharedId": "file-input"}})),
        Ok(json!({})),
        Ok(json!({"result": {"type": "number", "value": 1}})),
    ]);
    // The download starts inside a frame of the page.
    bidi.set_tree(json!({"contexts": [{"context": "context-1", "children": [
        {"context": "frame-1", "children": []}
    ]}]}))
    .await;
    let worker = Arc::new(
        worker(bidi.clone(), FakeObserver::new(observation()))
            .await
            .with_runtime_storage(session.clone(), artifacts, downloads.clone()),
    );
    let page = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page.clone())
        .await
        .unwrap();
    let operation = {
        let worker = Arc::clone(&worker);
        let page = page.clone();
        tokio::spawn(async move {
            worker_pool::events_or_default(worker.events())
                .click_and_wait_for_download(
                    &page,
                    &ClickAndWaitForDownloadCommand {
                        selector: "a[download]".into(),
                        target: None,
                        timeout_ms: 1_000,
                    },
                )
                .await
        })
    };
    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if bidi
                .calls()
                .await
                .iter()
                .any(|call| call.method == "input.performActions")
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let destination = bidi
        .calls()
        .await
        .iter()
        .find(|call| call.method == "browser.setDownloadBehavior")
        .and_then(|call| call.params["downloadBehavior"]["destinationFolder"].as_str())
        .map(std::path::PathBuf::from)
        .unwrap();
    assert!(destination
        .starts_with(std::fs::canonicalize(downloads.join(session.0.to_string())).unwrap()));
    std::fs::write(destination.join("receipt.txt"), b"download fixture").unwrap();
    bidi.emit(
        "browsingContext.downloadWillBegin",
        json!({
            "context": "frame-1", "navigation": null, "suggestedFilename": "receipt.txt"
        }),
    );
    bidi.emit(
        "browsingContext.downloadEnd",
        json!({
            "context": "frame-1", "navigation": null, "status": "complete"
        }),
    );
    let evidence = operation.await.unwrap().unwrap();
    let serialized = serde_json::to_string(&evidence).unwrap();
    assert!(serialized.contains("artifact://"));
    assert!(!serialized.contains(downloads.to_string_lossy().as_ref()));
    let artifact_ref = evidence
        .iter()
        .find_map(|item| match item {
            Evidence::Download { path, .. } => Some(path.clone()),
            _ => None,
        })
        .unwrap();
    let upload = worker_pool::input_or_default(worker.input())
        .upload_files(
            &page,
            &UploadFilesCommand {
                selector: "input[type=file]".into(),
                target: None,
                paths: vec![artifact_ref],
            },
        )
        .await
        .unwrap();
    assert!(!serde_json::to_string(&upload)
        .unwrap()
        .contains(downloads.to_string_lossy().as_ref()));
    assert_eq!(
        bidi.calls()
            .await
            .iter()
            .filter(|call| call.method == "input.performActions")
            .count(),
        1
    );
}

#[tokio::test]
async fn semantic_type_text_resolves_exact_label_before_native_input() {
    let bidi = FakeBidi::new(vec![
        Ok(json!({"context": "context-1"})),
        Ok(json!({"result": {"type": "string", "value": "not-select"}})),
        Ok(json!({"result": {"type": "node", "sharedId": "element-1"}})),
        Ok(json!({})),
        Ok(json!({})),
    ]);
    let mut observed = observation();
    observed.controls[0].label = Some("Full name".into());
    observed.controls[0]
        .attributes
        .insert("required".into(), "true".into());
    let worker = worker(bidi.clone(), FakeObserver::new(observed)).await;
    let page = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page.clone())
        .await
        .unwrap();

    worker_pool::input_or_default(worker.input())
        .type_text(
            &page,
            &TypeTextCommand {
                expected_url: None,
                selector: String::new(),
                target: Some(types::TargetSpec {
                    label: Some("Full name".into()),
                    attributes: BTreeMap::from([("required".into(), "true".into())]),
                    ..Default::default()
                }),
                value: "Ada".into(),
                clear_first: true,
            },
        )
        .await
        .unwrap();

    let calls = bidi.calls().await;
    assert!(calls.iter().any(|call| {
        call.method == "script.evaluate"
            && call.params["expression"]
                .as_str()
                .is_some_and(|expression| expression.contains("#confirm"))
    }));
    assert!(calls.iter().any(|call| {
        call.method == "script.callFunction"
            && call.params["functionDeclaration"]
                .as_str()
                .is_some_and(|declaration| declaration.contains("scrollIntoView"))
    }));
    assert!(calls
        .iter()
        .any(|call| call.method == "input.performActions"));
}

#[tokio::test]
async fn semantic_inspect_resolves_label_and_returns_sanitized_control_value() {
    let bidi = FakeBidi::new(vec![Ok(json!({"context": "context-1"}))]);
    let mut observed = observation();
    observed.visible_text.clear();
    observed.controls[0].label = Some("Full name".into());
    observed.controls[0].value = Some("Ada Lovelace".into());
    observed.controls[0]
        .attributes
        .insert("required".into(), "true".into());
    let observer = FakeObserver::new(observed);
    let worker = worker(bidi, observer.clone()).await;
    let page = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page.clone())
        .await
        .unwrap();

    let evidence = worker_pool::observation_or_default(worker.observation())
        .inspect(
            &page,
            &InspectCommand {
                selector: None,
                target: Some(types::TargetSpec {
                    label: Some("Full name".into()),
                    attributes: BTreeMap::from([("required".into(), "true".into())]),
                    ..Default::default()
                }),
                include_html: false,
            },
        )
        .await
        .unwrap();

    assert!(evidence
        .iter()
        .any(|item| matches!(item, Evidence::Inspection { text, .. } if text == "Ada Lovelace")));
    assert_eq!(observer.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn semantic_inspect_text_contains_matches_visible_page_text() {
    let bidi = FakeBidi::new(vec![Ok(json!({"context": "context-1"}))]);
    let mut observed = observation();
    observed.visible_text = "Hello\nSaved Ada Lovelace".into();
    observed.controls.clear();
    let observer = FakeObserver::new(observed);
    let worker = worker(bidi, observer).await;
    let page = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page.clone())
        .await
        .unwrap();

    let evidence = worker_pool::observation_or_default(worker.observation())
        .inspect(
            &page,
            &InspectCommand {
                selector: None,
                target: Some(types::TargetSpec {
                    text: Some(TextMatch::Contains("Saved Ada Lovelace".into())),
                    allow_best_match: true,
                    ordinal: Some(0),
                    ..Default::default()
                }),
                include_html: false,
            },
        )
        .await
        .unwrap();

    assert!(evidence.iter().any(|item| matches!(
        item,
        Evidence::Inspection { text, .. } if text.contains("Saved Ada Lovelace")
    )));
}

#[tokio::test]
async fn whole_page_inspect_lists_filled_fields_and_reports_truncation() {
    let bidi = FakeBidi::new(vec![Ok(json!({"context": "context-1"}))]);
    let mut observed = observation();
    observed.visible_text = "Account settings\nPassword:".into();
    observed.visible_text_truncated = true;
    observed.controls = vec![ExtensionControl {
        css_path: "#email".into(),
        test_id: None,
        role: Some("textbox".into()),
        name: Some("Email".into()),
        label: Some("Email".into()),
        value: Some("ada@example.test".into()),
        attributes: BTreeMap::from([("type".into(), "email".into())]),
        disabled: false,
    }];
    let worker = worker(bidi, FakeObserver::new(observed)).await;
    let page = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page.clone())
        .await
        .unwrap();

    let evidence = worker_pool::observation_or_default(worker.observation())
        .inspect(
            &page,
            &InspectCommand {
                selector: None,
                target: None,
                include_html: false,
            },
        )
        .await
        .unwrap();

    assert!(evidence.iter().any(|item| matches!(
        item,
        Evidence::Inspection { text, truncated, .. }
            if *truncated && text == "Account settings\nPassword:\n\nForm field values:\nEmail: \"ada@example.test\""
    )));
}

#[tokio::test]
async fn semantic_inspect_text_contains_misses_when_visible_page_text_lacks_match() {
    let bidi = FakeBidi::new(vec![Ok(json!({"context": "context-1"}))]);
    let mut observed = observation();
    observed.visible_text = "Hello".into();
    observed.controls.clear();
    let worker = worker(bidi, FakeObserver::new(observed)).await;
    let page = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page.clone())
        .await
        .unwrap();

    let error = worker_pool::observation_or_default(worker.observation())
        .inspect(
            &page,
            &InspectCommand {
                selector: None,
                target: Some(types::TargetSpec {
                    text: Some(TextMatch::Contains("Saved Ada Lovelace".into())),
                    allow_best_match: true,
                    ordinal: Some(0),
                    ..Default::default()
                }),
                include_html: false,
            },
        )
        .await
        .expect_err("missing page text must not inspect as found");

    assert_eq!(error.code, ErrorCode::TargetNotFound);
}

#[tokio::test]
async fn raw_css_select_inspect_prefers_machine_value_over_visible_option_label() {
    let bidi = FakeBidi::new(vec![Ok(json!({"context": "context-1"}))]);
    let mut observed = observation();
    observed.visible_text = "Pro".into();
    observed.controls[0].role = Some("combobox".into());
    observed.controls[0].name = Some("Plan".into());
    observed.controls[0].value = Some("pro".into());
    let worker = worker(bidi, FakeObserver::new(observed)).await;
    let page = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page.clone())
        .await
        .unwrap();

    let evidence = worker_pool::observation_or_default(worker.observation())
        .inspect(
            &page,
            &InspectCommand {
                selector: Some("select[aria-label='Plan']".into()),
                target: None,
                include_html: false,
            },
        )
        .await
        .unwrap();

    assert!(evidence
        .iter()
        .any(|item| matches!(item, Evidence::Inspection { text, .. } if text == "pro")));
}

#[tokio::test]
async fn wait_for_url_uses_exact_bounded_matcher_semantics() {
    let bidi = FakeBidi::new(vec![
        Ok(json!({"context": "context-1"})),
        Ok(
            json!({"result": {"type": "string", "value": "https://example.test/page?checkpoint=7"}}),
        ),
    ]);
    let worker = worker(bidi, FakeObserver::new(observation())).await;
    let page = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page.clone())
        .await
        .unwrap();

    let evidence = worker_pool::PageBehavior::wait_for(
        worker.wait_provider(),
        &page,
        &WaitForCommand {
            condition: WaitCondition::Url {
                matcher: TextMatch::Contains("/page".into()),
            },
            timeout_ms: 100,
        },
    )
    .await
    .unwrap();

    assert!(matches!(
        evidence.as_slice(),
        [Evidence::Wait {
            observations: 1,
            ..
        }]
    ));
}

#[tokio::test]
async fn wait_for_value_reads_multiline_editable_text_with_and_without_a_shadow_host() {
    let expected = "First paragraph\n\nSecond paragraph";
    for shadow_path in [
        Vec::new(),
        vec![Box::new(TargetSpec {
            css: Some("#editor-host".into()),
            ..TargetSpec::default()
        })],
    ] {
        let value = if shadow_path.is_empty() {
            expected.to_owned()
        } else {
            json!([expected]).to_string()
        };
        let bidi = FakeBidi::new(vec![
            Ok(json!({"context":"context-1"})),
            Ok(json!({"result":{"type":"string","value":value}})),
        ]);
        let worker = worker(bidi.clone(), FakeObserver::new(observation())).await;
        let page = PageId::new();
        worker_pool::tabs_or_default(worker.tabs())
            .open_page(page.clone())
            .await
            .unwrap();

        let evidence = worker_pool::PageBehavior::wait_for(
            worker.wait_provider(),
            &page,
            &WaitForCommand {
                condition: WaitCondition::Value {
                    target: Box::new(TargetSpec {
                        css: Some("#editor".into()),
                        shadow_path,
                        ..TargetSpec::default()
                    }),
                    matcher: TextMatch::Exact(expected.into()),
                },
                timeout_ms: 100,
            },
        )
        .await
        .unwrap();
        assert!(matches!(
            evidence.as_slice(),
            [Evidence::Wait { observed: Some(value), .. }] if value == expected
        ));
        assert!(bidi.calls().await.iter().any(|call| {
            call.method == "script.evaluate"
                && call.params["expression"]
                    .as_str()
                    .is_some_and(|expression| {
                        expression.contains("\"#editor\"")
                            && expression
                                .contains("el.isContentEditable?(el.innerText||''):(el.value??'')")
                    })
        }));
    }
}

fn ambiguous_status_control(css_path: &str) -> ExtensionControl {
    ExtensionControl {
        css_path: css_path.into(),
        test_id: None,
        role: Some("status".into()),
        name: None,
        label: None,
        value: None,
        attributes: BTreeMap::new(),
        disabled: false,
    }
}

fn detached_error() -> CommandError {
    CommandError {
        code: ErrorCode::BrowserCommandFailed,
        message: "Error: target detached".into(),
        layer: ErrorLayer::Driver,
        retryable: false,
    }
}

/// Firefox sibling of the Chromium `resolve_ambiguous_wait_values` fix: a
/// `Text` wait whose target matches more than one candidate must not fail
/// the whole wait when one candidate's `script.evaluate` read fails (e.g. it
/// detached between ranking and the read) — it must skip that candidate and
/// let the others decide. Two controls share the same role so the target is
/// ambiguous; `#gone`'s read is scripted to fail, `#keep`'s succeeds with
/// the wanted text.
#[tokio::test]
async fn wait_for_text_skips_an_ambiguous_candidate_whose_read_fails() {
    let bidi = FakeBidi::new(vec![
        Ok(json!({"context": "context-1"})),
        Err(detached_error()),
        Ok(json!({"result": {"type": "string", "value": "Step 2 of 3"}})),
    ]);
    let mut ambiguous = observation();
    ambiguous.controls = vec![
        ambiguous_status_control("#gone"),
        ambiguous_status_control("#keep"),
    ];
    let worker = worker(bidi, FakeObserver::new(ambiguous)).await;
    let page = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page.clone())
        .await
        .unwrap();

    let evidence = worker_pool::PageBehavior::wait_for(
        worker.wait_provider(),
        &page,
        &WaitForCommand {
            condition: WaitCondition::Text {
                target: Box::new(TargetSpec {
                    role: Some("status".into()),
                    ..TargetSpec::default()
                }),
                matcher: TextMatch::Contains("Step 2 of 3".into()),
            },
            timeout_ms: 100,
        },
    )
    .await
    .unwrap();

    match &evidence[0] {
        Evidence::Wait { observed, .. } => {
            assert_eq!(observed.as_deref(), Some("Step 2 of 3"));
        }
        other => panic!("expected Evidence::Wait, got {other:?}"),
    }
}

/// Same race, but every ambiguous candidate's read fails. The wait must
/// keep polling — reporting "not yet satisfied" — instead of surfacing the
/// per-candidate read error, and time out normally like any other
/// unsatisfied wait.
#[tokio::test]
async fn wait_for_text_times_out_instead_of_failing_when_every_ambiguous_candidate_read_fails() {
    let bidi = FakeBidi::new(vec![
        Ok(json!({"context": "context-1"})),
        Err(detached_error()),
        Err(detached_error()),
    ]);
    let mut ambiguous = observation();
    ambiguous.controls = vec![
        ambiguous_status_control("#gone1"),
        ambiguous_status_control("#gone2"),
    ];
    let worker = worker(bidi, FakeObserver::new(ambiguous)).await;
    let page = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page.clone())
        .await
        .unwrap();

    let error = worker_pool::PageBehavior::wait_for(
        worker.wait_provider(),
        &page,
        &WaitForCommand {
            condition: WaitCondition::Text {
                target: Box::new(TargetSpec {
                    role: Some("status".into()),
                    ..TargetSpec::default()
                }),
                matcher: TextMatch::Contains("Step 2 of 3".into()),
            },
            timeout_ms: 60,
        },
    )
    .await
    .unwrap_err();
    assert_eq!(
        error.code,
        ErrorCode::WaitConditionTimedOut,
        "every candidate failing to read must time out, not fail with {error:?}"
    );
}

fn network_quiet_wait(timeout_ms: u64) -> WaitForCommand {
    WaitForCommand {
        condition: WaitCondition::NetworkQuiet {
            idle_ms: 20,
            max_in_flight: 0,
            ignore_url_substrings: Vec::new(),
            ignore_resource_types: Vec::new(),
            ignore_long_lived: false,
        },
        timeout_ms,
    }
}

#[tokio::test]
async fn wait_for_network_quiet_times_out_while_a_page_request_is_in_flight() {
    let bidi = FakeBidi::new(vec![Ok(json!({"context": "ctx-quiet"}))]);
    let worker = worker(bidi.clone(), FakeObserver::new(observation())).await;
    let page = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page.clone())
        .await
        .unwrap();

    bidi.emit(
        "network.beforeRequestSent",
        json!({
            "context": "ctx-quiet",
            "request": {
                "request": "req-1",
                "url": "https://example.test/api",
                "destination": "empty",
                "initiatorType": "fetch"
            }
        }),
    );
    tokio::time::sleep(Duration::from_millis(30)).await;

    let error = worker_pool::PageBehavior::wait_for(
        worker.wait_provider(),
        &page,
        &network_quiet_wait(120),
    )
    .await
    .expect_err("in-flight fetch must block networkQuiet");
    assert_eq!(error.code, ErrorCode::WaitConditionTimedOut);
}

#[tokio::test]
async fn wait_for_network_quiet_settles_after_the_in_flight_request_completes() {
    let bidi = FakeBidi::new(vec![Ok(json!({"context": "ctx-quiet"}))]);
    let worker = worker(bidi.clone(), FakeObserver::new(observation())).await;
    let page = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page.clone())
        .await
        .unwrap();

    bidi.emit(
        "network.beforeRequestSent",
        json!({
            "context": "ctx-quiet",
            "request": {
                "request": "req-1",
                "url": "https://example.test/api",
                "destination": "empty",
                "initiatorType": "fetch"
            }
        }),
    );
    tokio::time::sleep(Duration::from_millis(30)).await;
    bidi.emit(
        "network.responseCompleted",
        json!({
            "context": "ctx-quiet",
            "request": {"request": "req-1"}
        }),
    );
    tokio::time::sleep(Duration::from_millis(30)).await;

    let evidence = worker_pool::PageBehavior::wait_for(
        worker.wait_provider(),
        &page,
        &network_quiet_wait(200),
    )
    .await
    .expect("completed fetch must allow networkQuiet");
    assert!(matches!(
        evidence.as_slice(),
        [Evidence::Wait {
            observations: 1..,
            ..
        }]
    ));
}

#[tokio::test]
async fn wait_for_network_quiet_ignores_filtered_in_flight_urls() {
    let bidi = FakeBidi::new(vec![Ok(json!({"context": "ctx-quiet"}))]);
    let worker = worker(bidi.clone(), FakeObserver::new(observation())).await;
    let page = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page.clone())
        .await
        .unwrap();

    bidi.emit(
        "network.beforeRequestSent",
        json!({
            "context": "ctx-quiet",
            "request": {
                "request": "req-analytics",
                "url": "https://cdn.example.test/analytics.js",
                "destination": "script",
                "initiatorType": "script"
            }
        }),
    );
    tokio::time::sleep(Duration::from_millis(30)).await;

    let evidence = worker_pool::PageBehavior::wait_for(
        worker.wait_provider(),
        &page,
        &WaitForCommand {
            condition: WaitCondition::NetworkQuiet {
                idle_ms: 20,
                max_in_flight: 0,
                ignore_url_substrings: vec!["analytics".into()],
                ignore_resource_types: Vec::new(),
                ignore_long_lived: false,
            },
            timeout_ms: 200,
        },
    )
    .await
    .expect("ignored analytics request must not block networkQuiet");
    assert!(matches!(&evidence[0], Evidence::Wait { .. }));
}

#[tokio::test]
async fn reconnect_live_process_resubscribes_and_keeps_the_page() {
    let bidi = FakeBidi::new(vec![
        Ok(json!({"context": "ctx-reattach"})),
        Ok(json!({"result": {"type": "string", "value": "https://example.test/kept"}})),
    ]);
    let worker = worker(bidi.clone(), FakeObserver::new(observation())).await;
    let page = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page.clone())
        .await
        .unwrap();
    bidi.kill();

    let evidence = BrowserWorker::reconnect_live_process(&worker)
        .await
        .expect("Firefox must reattach without relaunching");
    assert!(evidence.iter().any(|item| matches!(
        item,
        Evidence::Configuration { name, .. } if name == "cdpReattach"
    )));

    let wait = worker_pool::PageBehavior::wait_for(
        worker.wait_provider(),
        &page,
        &WaitForCommand {
            condition: WaitCondition::Url {
                matcher: TextMatch::Contains("/kept".into()),
            },
            timeout_ms: 100,
        },
    )
    .await
    .expect("page state must survive BiDi reattach");
    assert!(matches!(&wait[0], Evidence::Wait { .. }));

    let subscribes = bidi
        .calls()
        .await
        .into_iter()
        .filter(|call| call.method == "session.subscribe")
        .count();
    assert!(
        subscribes >= 2,
        "reattach must re-issue session.subscribe, got {subscribes}"
    );
}

#[tokio::test]
async fn type_text_uses_native_focus_clear_and_key_sequences_and_reads_typed_value() {
    let bidi = FakeBidi::new(vec![
        Ok(json!({"context": "context-1"})),
        Ok(json!({"result": {"type": "string", "value": "not-select"}})),
        Ok(json!({"result": {"type": "node", "sharedId": "element-1"}})),
        Ok(json!({})),
        Ok(json!({})),
    ]);
    let worker = worker(bidi.clone(), FakeObserver::new(observation())).await;
    let page = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page.clone())
        .await
        .unwrap();

    let evidence = worker_pool::input_or_default(worker.input())
        .type_text(
            &page,
            &TypeTextCommand {
                selector: "input[name=q]".into(),
                target: None,
                value: "Hi".into(),
                clear_first: true,
                expected_url: None,
            },
        )
        .await
        .unwrap();

    let calls = bidi.calls().await;
    let pointer = calls
        .iter()
        .find(|call| {
            call.method == "input.performActions" && call.params["actions"][0]["type"] == "pointer"
        })
        .expect("type_text must focus with pointer actions");
    let keys = calls
        .iter()
        .find(|call| {
            call.method == "input.performActions" && call.params["actions"][0]["type"] == "key"
        })
        .expect("type_text must emit key actions");
    assert!(calls.iter().any(|call| {
        call.method == "script.callFunction"
            && call.params["functionDeclaration"]
                .as_str()
                .is_some_and(|declaration| declaration.contains("scrollIntoView"))
    }));
    assert_eq!(pointer.params["actions"][0]["type"], "pointer");
    let keys = keys.params["actions"][0]["actions"].as_array().unwrap();
    assert!(keys.iter().any(|action| action["value"] == "a"));
    assert!(keys.iter().any(|action| action["value"] == "\u{e003}"));
    assert!(keys.iter().any(|action| action["value"] == "H"));
    assert!(keys.iter().any(|action| action["value"] == "i"));
    assert!(evidence.iter().any(|item| matches!(
        item,
        Evidence::Element { text: Some(text), .. } if text == "Hi"
    )));
    assert!(evidence.iter().any(|item| matches!(
        item,
        Evidence::Configuration { name, value }
            if name == "typedControlKind" && value == "text"
    )));
    assert_engine_native(&evidence);
}

#[tokio::test]
async fn type_text_selects_an_exact_option_value_without_keyboard_input() {
    let bidi = FakeBidi::new(vec![
        Ok(json!({"context": "context-1"})),
        Ok(json!({"result": {"type": "string", "value": "selected:pro"}})),
    ]);
    let worker = worker(bidi.clone(), FakeObserver::new(observation())).await;
    let page = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page.clone())
        .await
        .unwrap();

    let evidence = worker_pool::input_or_default(worker.input())
        .type_text(
            &page,
            &TypeTextCommand {
                selector: "select[aria-label='Plan']".into(),
                target: None,
                value: "pro".into(),
                clear_first: true,
                expected_url: None,
            },
        )
        .await
        .unwrap();

    let calls = bidi.calls().await;
    assert!(calls.iter().any(|call| {
        call.method == "script.evaluate"
            && call.params["expression"]
                .as_str()
                .is_some_and(|expression| expression.contains("HTMLSelectElement"))
    }));
    assert!(!calls
        .iter()
        .any(|call| call.method == "input.performActions"));
    let expected = serde_json::to_value(InteractionPath::ExtensionApi)
        .unwrap()
        .as_str()
        .unwrap()
        .to_owned();
    assert!(evidence.iter().any(|item| matches!(
        item,
        Evidence::BrowserExecution { interaction_path, .. } if interaction_path == &expected
    )));
    // The worker reports the option value the page actually holds and the
    // control kind, so the runtime's post-type verification can confirm a
    // select chosen by label.
    assert!(evidence.iter().any(|item| matches!(
        item,
        Evidence::Element { text: Some(text), .. } if text == "pro"
    )));
    assert!(evidence.iter().any(|item| matches!(
        item,
        Evidence::Configuration { name, value } if name == "typedControlKind" && value == "select"
    )));
}

#[tokio::test]
async fn type_text_select_reports_missing_disabled_and_ambiguous_options() {
    for (result, expected_code) in [
        ("missing", ErrorCode::TargetNotFound),
        ("disabled", ErrorCode::TargetNotFound),
        ("ambiguous", ErrorCode::TargetAmbiguous),
    ] {
        let bidi = FakeBidi::new(vec![
            Ok(json!({"context": "context-1"})),
            Ok(json!({"result": {"type": "string", "value": result}})),
        ]);
        let worker = worker(bidi.clone(), FakeObserver::new(observation())).await;
        let page = PageId::new();
        worker_pool::tabs_or_default(worker.tabs())
            .open_page(page.clone())
            .await
            .unwrap();

        let error = worker_pool::input_or_default(worker.input())
            .type_text(
                &page,
                &TypeTextCommand {
                    selector: "select[aria-label='Plan']".into(),
                    target: None,
                    value: "pro".into(),
                    clear_first: true,
                    expected_url: None,
                },
            )
            .await
            .unwrap_err();

        assert_eq!(error.code, expected_code, "select probe result: {result}");
        assert!(!bidi
            .calls()
            .await
            .iter()
            .any(|call| call.method == "input.performActions"));
    }
}

#[tokio::test]
async fn missing_page_context_is_not_found_without_transport_calls() {
    let bidi = FakeBidi::new(vec![]);
    let worker = worker(bidi.clone(), FakeObserver::new(observation())).await;

    let error = worker_pool::input_or_default(worker.input())
        .click(
            &PageId::new(),
            &ClickCommand {
                selector: "button".into(),
                target: None,
                boundary: false,
                expected_url: None,
                modifiers: Vec::new(),
            },
        )
        .await
        .unwrap_err();

    assert_eq!(error.code, ErrorCode::NotFound);
    assert_eq!(
        bidi.calls()
            .await
            .iter()
            .map(|call| call.method.as_str())
            .filter(|method| !is_fingerprint_setup_method(method))
            .collect::<Vec<_>>(),
        vec!["session.subscribe"]
    );
}

#[tokio::test]
async fn native_input_failure_does_not_fall_back_to_dom_click() {
    let native_error = CommandError {
        code: ErrorCode::BrowserCommandFailed,
        message: "native input rejected".into(),
        layer: ErrorLayer::Driver,
        retryable: false,
    };
    let bidi = FakeBidi::new(vec![
        Ok(json!({"context": "context-1"})),
        Ok(json!({"result": {"type": "node", "sharedId": "element-1"}})),
        Err(native_error),
    ]);
    let worker = worker(bidi.clone(), FakeObserver::new(observation())).await;
    let page = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page.clone())
        .await
        .unwrap();

    let error = worker_pool::input_or_default(worker.input())
        .click(
            &page,
            &ClickCommand {
                selector: "button".into(),
                target: None,
                boundary: false,
                expected_url: None,
                modifiers: Vec::new(),
            },
        )
        .await
        .unwrap_err();

    assert_eq!(error.message, "native input rejected");
    let calls = bidi.calls().await;
    assert_eq!(
        calls
            .iter()
            .map(|call| call.method.as_str())
            .filter(|method| !is_fingerprint_setup_method(method))
            .collect::<Vec<_>>(),
        vec![
            "session.subscribe",
            "browsingContext.create",
            "script.evaluate",
            "script.evaluate",
            "script.evaluate",
            "script.evaluate",
            "script.callFunction",
            "script.callFunction",
            "script.callFunction",
            "script.callFunction",
            "input.performActions"
        ]
    );
    assert!(!calls
        .iter()
        .any(|call| call.params.to_string().contains(".click(")));
}

#[tokio::test]
async fn closed_and_destroyed_contexts_are_removed_from_the_page_map() {
    let bidi = FakeBidi::new(vec![
        Ok(json!({"context": "context-1"})),
        Ok(json!({})),
        Ok(json!({})),
        Ok(json!({"context": "context-2"})),
    ]);
    let observer = FakeObserver::new(observation());
    let releases = Arc::clone(&observer.releases);
    let worker = worker(bidi.clone(), observer).await;
    let page = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page.clone())
        .await
        .unwrap();
    worker_pool::tabs_or_default(worker.tabs())
        .close_page_command(&ClosePageCommand {
            page_id: page.clone(),
        })
        .await
        .unwrap();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page.clone())
        .await
        .unwrap();

    bidi.emit(
        "browsingContext.contextDestroyed",
        json!({"context": "context-2"}),
    );
    wait_for_release_count(&releases, 2).await;
    let error = worker_pool::navigation_or_default(worker.navigation())
        .navigate(
            &page,
            &NavigateCommand {
                url: "https://example.test".into(),
                wait_until: WaitUntil::Interactive,
                timeout_ms: 100,
            },
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::NotFound);
}

#[tokio::test]
async fn worker_close_cleans_ready_pages_once_and_prevents_reopening() {
    let bidi = FakeBidi::new(vec![
        Ok(json!({"context": "context-close-one"})),
        Ok(json!({"context": "context-close-two"})),
    ]);
    let releases = Arc::new(AtomicUsize::new(0));
    let observer = FakeObserver::with_release_counter(observation(), Arc::clone(&releases));
    let worker = worker(bidi.clone(), observer).await;
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(PageId::new())
        .await
        .unwrap();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(PageId::new())
        .await
        .unwrap();

    worker.close().await.unwrap();
    assert_eq!(
        bidi.calls()
            .await
            .iter()
            .filter(|call| call.method == "browsingContext.close")
            .count(),
        2
    );
    assert_eq!(releases.load(Ordering::SeqCst), 2);
    let error = worker_pool::tabs_or_default(worker.tabs())
        .open_page(PageId::new())
        .await
        .expect_err("a closed worker must not create another context");
    assert_eq!(error.code, ErrorCode::BrowserCommandFailed);
    assert!(worker_pool::is_browser_gone_error(&error), "{error:?}");

    worker.close().await.unwrap();
    assert_eq!(
        bidi.calls()
            .await
            .iter()
            .filter(|call| call.method == "browsingContext.close")
            .count(),
        2
    );
    assert_eq!(releases.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn worker_close_and_in_flight_open_converge_on_one_cleanup() {
    let bidi = FakeBidi::new(vec![Ok(json!({"context": "context-opening-at-close"}))]);
    let marker = bidi
        .block_once("script.evaluate", Some("automation-runtime-binding:"))
        .await;
    let releases = Arc::new(AtomicUsize::new(0));
    let observer = FakeObserver::with_release_counter(observation(), Arc::clone(&releases));
    let worker = Arc::new(worker(bidi.clone(), observer).await);
    let opening_worker = Arc::clone(&worker);
    let opening = tokio::spawn(async move { opening_worker.open_page(PageId::new()).await });
    marker.started.notified().await;

    worker.close().await.unwrap();
    assert_eq!(releases.load(Ordering::SeqCst), 1);
    assert_eq!(
        bidi.calls()
            .await
            .iter()
            .filter(|call| call.method == "browsingContext.close")
            .count(),
        1
    );
    marker.release.notify_one();
    assert!(opening.await.unwrap().is_err());
    tokio::task::yield_now().await;
    assert_eq!(releases.load(Ordering::SeqCst), 1);
    assert_eq!(
        bidi.calls()
            .await
            .iter()
            .filter(|call| call.method == "browsingContext.close")
            .count(),
        1
    );
}

#[tokio::test]
async fn cancelled_close_waiter_and_worker_drop_do_not_cancel_owned_shutdown() {
    let bidi = FakeBidi::new(vec![
        Ok(json!({"context": "context-owned-close-one"})),
        Ok(json!({"context": "context-owned-close-two"})),
    ]);
    let first_close = bidi.block_once("browsingContext.close", None).await;
    let releases = Arc::new(AtomicUsize::new(0));
    let observer = FakeObserver::with_release_counter(observation(), Arc::clone(&releases));
    let worker = Arc::new(worker(bidi.clone(), observer).await);
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(PageId::new())
        .await
        .unwrap();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(PageId::new())
        .await
        .unwrap();

    let close_worker = Arc::clone(&worker);
    let close_waiter = tokio::spawn(async move { close_worker.close().await });
    first_close.started.notified().await;
    close_waiter.abort();
    let _ = close_waiter.await;
    drop(worker);
    first_close.release.notify_one();

    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            let closed_contexts = bidi
                .calls()
                .await
                .iter()
                .filter(|call| call.method == "browsingContext.close")
                .count();
            if closed_contexts == 2
                && releases.load(Ordering::SeqCst) == 2
                && bidi.transport_close_count() == 1
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("owned shutdown must outlive its cancelled waiter and dropped worker");
}

#[tokio::test]
async fn lagged_context_events_resynchronize_and_prune_missing_contexts() {
    let url = "https://example.test/live";
    let probe = json!({
        "url": url, "title": "Live", "quiet": true,
        "begin": {"url": url, "title": "Live"}
    });
    let settled = json!({"result": {"type": "string", "value": probe.to_string()}});
    let bidi = FakeBidi::new(vec![
        Ok(json!({"context": "context-stale"})),
        Ok(json!({"context": "context-live"})),
        Ok(json!({"url": url})),
        Ok(settled.clone()),
        // A lagged event stream leaves the load count unknown for one probe.
        Ok(settled),
    ]);
    let observer = FakeObserver::new(observation());
    let releases = Arc::clone(&observer.releases);
    let worker = worker(bidi.clone(), observer).await;
    let stale = PageId::new();
    let live = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(stale.clone())
        .await
        .unwrap();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(live.clone())
        .await
        .unwrap();
    bidi.set_tree(json!({
        "contexts": [{"context": "context-live", "url": url, "children": []}]
    }))
    .await;

    for index in 0..16 {
        bidi.emit("log.entryAdded", json!({"index": index}));
    }
    tokio::task::yield_now().await;
    tokio::task::yield_now().await;
    wait_for_release_count(&releases, 1).await;

    let stale_error = worker_pool::navigation_or_default(worker.navigation())
        .navigate(
            &stale,
            &NavigateCommand {
                url: "https://example.test/stale".into(),
                wait_until: WaitUntil::Interactive,
                timeout_ms: 100,
            },
        )
        .await
        .unwrap_err();
    assert_eq!(stale_error.code, ErrorCode::NotFound);
    worker_pool::navigation_or_default(worker.navigation())
        .navigate(
            &live,
            &NavigateCommand {
                url: "https://example.test/live".into(),
                wait_until: WaitUntil::Interactive,
                timeout_ms: 100,
            },
        )
        .await
        .unwrap();
    assert!(bidi
        .calls()
        .await
        .iter()
        .any(|call| call.method == "browsingContext.getTree"));
}

#[tokio::test]
async fn failed_async_binding_release_retries_boundedly_and_fails_the_worker_closed() {
    let bidi = FakeBidi::new(vec![Ok(json!({"context": "context-doomed"}))]);
    let releases = Arc::new(AtomicUsize::new(0));
    let observer = FakeObserver::with_release_error(
        observation(),
        Arc::clone(&releases),
        CommandError {
            code: ErrorCode::BrowserCommandFailed,
            message: "coordinator release failed".into(),
            layer: ErrorLayer::Driver,
            retryable: true,
        },
    );
    let worker = worker(bidi.clone(), observer).await;
    let page = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page.clone())
        .await
        .unwrap();

    bidi.emit(
        "browsingContext.contextDestroyed",
        json!({"context": "context-doomed"}),
    );
    wait_for_release_count(&releases, 3).await;

    let error = worker_pool::tabs_or_default(worker.tabs())
        .open_page(PageId::new())
        .await
        .expect_err("cleanup failure must fail the worker closed");
    assert_eq!(error.code, ErrorCode::BrowserCommandFailed);
    assert!(error.message.contains("coordinator release failed"));
}

#[tokio::test]
async fn hung_binding_release_times_out_each_attempt_and_does_not_stall_later_cleanup() {
    let bidi = FakeBidi::new(vec![
        Ok(json!({"context": "context-hung-release"})),
        Ok(json!({"context": "context-later-release"})),
    ]);
    let attempts = Arc::new(AtomicUsize::new(0));
    let successful_releases = Arc::new(AtomicUsize::new(0));
    let observer = Arc::new(HangingFirstReleaseObserver {
        first_page: Mutex::new(None),
        attempts: Arc::clone(&attempts),
        successful_releases: Arc::clone(&successful_releases),
        timeout: Duration::from_millis(10),
    });
    let worker = FirefoxCompanionWorker::new(
        WorkerId::new(),
        PathBuf::from("/profiles/firefox"),
        lease(),
        bidi.clone(),
        observer,
    )
    .await
    .unwrap();
    let hung_page = PageId::new();
    let later_page = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(hung_page.clone())
        .await
        .unwrap();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(later_page.clone())
        .await
        .unwrap();

    bidi.emit(
        "browsingContext.contextDestroyed",
        json!({"context": "context-hung-release"}),
    );
    bidi.emit(
        "browsingContext.contextDestroyed",
        json!({"context": "context-later-release"}),
    );

    tokio::time::timeout(Duration::from_millis(200), async {
        while successful_releases.load(Ordering::SeqCst) != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("a hung release must not stall the next lifecycle event");
    tokio::time::timeout(Duration::from_secs(1), async {
        while attempts.load(Ordering::SeqCst) < 4 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the hung release retries each attempt");
    // The last hung attempt records its failure once its 10 ms deadline passes.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(attempts.load(Ordering::SeqCst), 4);
    let error = worker_pool::tabs_or_default(worker.tabs())
        .open_page(PageId::new())
        .await
        .expect_err("exhausted release deadlines must fail the worker closed");
    assert_eq!(error.code, ErrorCode::BrowserCommandFailed);
    assert!(error.message.contains("3 attempts"));
    assert!(error.message.contains("timed out"));
}

#[tokio::test]
async fn failed_open_navigation_rolls_back_context_and_preserves_primary_error() {
    let primary = CommandError {
        code: ErrorCode::DeadlineExceeded,
        message: "navigation timed out".into(),
        layer: ErrorLayer::Driver,
        retryable: true,
    };
    let cleanup = CommandError {
        code: ErrorCode::BrowserCommandFailed,
        message: "close rejected".into(),
        layer: ErrorLayer::Driver,
        retryable: false,
    };
    let attempts = MAX_TRACKED_PAGES + 8;
    let mut scripted = Vec::with_capacity(attempts * 3 + 1);
    for index in 0..attempts {
        scripted.push(Ok(json!({"context": format!("failed-{index}")})));
        scripted.push(Err(primary.clone()));
        scripted.push(Err(cleanup.clone()));
    }
    scripted.push(Ok(json!({"context": "still-available"})));
    let bidi = FakeBidi::new(scripted);
    let worker = worker(bidi.clone(), FakeObserver::new(observation())).await;

    for _ in 0..attempts {
        let error = worker_pool::tabs_or_default(worker.tabs())
            .open_page_command(&OpenPageCommand {
                url: Some("https://example.test/fail".into()),
            })
            .await
            .unwrap_err();
        assert_eq!(error.code, primary.code);
        assert_eq!(error.layer, primary.layer);
        assert_eq!(error.retryable, primary.retryable);
        assert!(error.message.contains("navigation timed out"));
        assert!(error.message.contains("cleanup failed"));
        assert!(error.message.contains("close rejected"));
    }

    worker_pool::tabs_or_default(worker.tabs())
        .open_page(PageId::new())
        .await
        .unwrap();
    assert_eq!(
        bidi.calls()
            .await
            .iter()
            .filter(|call| call.method == "browsingContext.close")
            .count(),
        attempts
    );
}

#[tokio::test]
async fn page_context_map_rejects_growth_beyond_its_bound() {
    let bidi = FakeBidi::new(vec![]);
    let worker = worker(bidi.clone(), FakeObserver::new(observation())).await;
    for _ in 0..MAX_TRACKED_PAGES {
        worker_pool::tabs_or_default(worker.tabs())
            .open_page(PageId::new())
            .await
            .unwrap();
    }

    let error = worker_pool::tabs_or_default(worker.tabs())
        .open_page(PageId::new())
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ResourceExhausted);
    let calls = bidi.calls().await;
    assert_eq!(calls[0].method, "session.subscribe");
    assert_eq!(
        calls
            .iter()
            .filter(|call| call.method == "browsingContext.create")
            .count(),
        MAX_TRACKED_PAGES
    );
}

#[derive(Default)]
struct RenewingObserver {
    renewals: AtomicUsize,
}

#[async_trait]
impl ExtensionObserver for RenewingObserver {
    async fn begin_page_binding(
        &self,
        _lease: &AttachmentLease,
        page_id: &PageId,
    ) -> Result<Box<dyn ExtensionPageBinding>, CommandError> {
        let _ = page_id;
        Ok(Box::new(FakePageBinding {
            nonce: "b5f6319a-6b36-43cb-9464-d337fc9d8201".into(),
        }))
    }

    async fn observe(
        &self,
        _lease: &AttachmentLease,
        _page_id: &PageId,
        _command: &InspectCommand,
    ) -> Result<ExtensionObservation, CommandError> {
        Ok(observation())
    }

    async fn release_page_binding(
        &self,
        _lease: &AttachmentLease,
        _page_id: &PageId,
    ) -> Result<(), CommandError> {
        Ok(())
    }

    async fn renew_lease(&self, lease: &AttachmentLease) -> Result<AttachmentLease, CommandError> {
        self.renewals.fetch_add(1, Ordering::SeqCst);
        let mut renewed = lease.clone();
        renewed.expires_at = Instant::now() + Duration::from_secs(300);
        Ok(renewed)
    }
}

#[tokio::test]
async fn worker_renews_attachment_lease_before_expiry() {
    let observer = Arc::new(RenewingObserver::default());
    let mut short_lease = lease();
    short_lease.expires_at = Instant::now() + Duration::from_millis(400);
    let worker = FirefoxCompanionWorker::new(
        WorkerId::new(),
        PathBuf::from("/profiles/firefox"),
        short_lease,
        FakeBidi::new(vec![]),
        observer.clone(),
    )
    .await
    .unwrap();

    tokio::time::timeout(Duration::from_secs(3), async {
        while observer.renewals.load(Ordering::SeqCst) < 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("attachment lease was not renewed before expiry");
    drop(worker);
}

#[tokio::test]
async fn pages_open_in_background_until_explicit_activation() {
    let bidi = FakeBidi::new(vec![Ok(json!({"context": "background-tab"}))]);
    let worker = worker(bidi.clone(), FakeObserver::new(observation())).await;
    let page_id = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page_id.clone())
        .await
        .unwrap();

    let before_activation = bidi.calls().await;
    let created = before_activation
        .iter()
        .find(|call| call.method == "browsingContext.create")
        .unwrap();
    assert_eq!(created.params, json!({"type": "tab", "background": true}));
    assert!(before_activation
        .iter()
        .any(|call| call.method == "script.evaluate"));
    assert!(!before_activation
        .iter()
        .any(|call| call.method == "browsingContext.activate"));

    worker_pool::tabs_or_default(worker.tabs())
        .activate_page(&types::ActivatePageCommand {
            page_id: page_id.clone(),
        })
        .await
        .unwrap();

    let calls = bidi.calls().await;
    let activations: Vec<_> = calls
        .iter()
        .filter(|call| call.method == "browsingContext.activate")
        .collect();
    assert_eq!(activations.len(), 1);
    assert_eq!(activations[0].params, json!({"context": "background-tab"}));

    let missing = worker_pool::tabs_or_default(worker.tabs())
        .activate_page(&types::ActivatePageCommand {
            page_id: PageId::new(),
        })
        .await;
    assert!(missing.is_err());
}

#[tokio::test]
async fn type_text_with_mismatched_expected_url_fails_before_any_native_input() {
    let bidi = FakeBidi::new(vec![]);
    let worker = worker(bidi.clone(), FakeObserver::new(observation())).await;
    let page_id = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page_id.clone())
        .await
        .unwrap();

    let error = worker_pool::input_or_default(worker.input())
        .type_text(
            &page_id,
            &types::TypeTextCommand {
                selector: "#name".into(),
                target: None,
                value: "Ada".into(),
                clear_first: true,
                expected_url: Some("https://wrong.example/".into()),
            },
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::VerificationFailed, "{error:?}");
    assert!(error.message.contains("not the expected"));
    assert!(
        !bidi
            .calls()
            .await
            .iter()
            .any(|call| { call.method.contains("type") || call.method.contains("performActions") }),
        "no native input must be dispatched on URL mismatch"
    );
}

#[tokio::test]
async fn press_key_sends_the_chord_and_reports_the_focused_control() {
    let bidi = FakeBidi::new(vec![
        Ok(json!({"context": "context-1"})),
        Ok(json!({"result": {"type": "boolean", "value": true}})),
        Ok(json!({})),
        Ok(json!({"result": {
            "type": "string",
            "value": r#"{"tag":"input","role":"textbox","name":"Last name"}"#
        }})),
    ]);
    let worker = worker(bidi.clone(), FakeObserver::new(observation())).await;
    let page = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page.clone())
        .await
        .unwrap();

    let evidence = worker_pool::input_or_default(worker.input())
        .press_key(
            &page,
            &types::PressKeyCommand {
                key: types::Key::parse("Tab").unwrap(),
                modifiers: vec![ClickModifier::Shift],
                target: None,
            },
        )
        .await
        .unwrap();

    let calls = bidi.calls().await;
    let inputs = calls
        .iter()
        .filter(|call| call.method == "input.performActions")
        .collect::<Vec<_>>();
    assert_eq!(inputs.len(), 1);
    assert_eq!(inputs[0].params["context"], "context-1");
    let sources = inputs[0].params["actions"].as_array().unwrap();
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0]["type"], "key");
    assert_eq!(
        sources[0]["actions"],
        json!([
            {"type": "keyDown", "value": "\u{e008}"},
            {"type": "keyDown", "value": "\u{e004}"},
            {"type": "keyUp", "value": "\u{e004}"},
            {"type": "keyUp", "value": "\u{e008}"},
        ])
    );
    assert!(evidence.iter().any(|item| matches!(
        item,
        Evidence::KeyPress { key, modifiers, focused: Some(focused) }
            if key.as_str() == "Tab"
                && modifiers == &[ClickModifier::Shift]
                && *focused == types::FocusedControl {
                    tag: "input".into(),
                    role: Some("textbox".into()),
                    name: Some("Last name".into()),
                }
    )));
    assert_engine_native(&evidence);
}

#[tokio::test]
async fn press_key_focuses_its_target_before_the_key() {
    for takes_focus in [true, false] {
        let bidi = FakeBidi::new(vec![
            Ok(json!({"context": "context-1"})),
            Ok(json!({"result": {"type": "boolean", "value": takes_focus}})),
            Ok(json!({})),
            Ok(json!({"result": {"type": "null"}})),
        ]);
        let worker = worker(bidi.clone(), FakeObserver::new(observation())).await;
        let page = PageId::new();
        worker_pool::tabs_or_default(worker.tabs())
            .open_page(page.clone())
            .await
            .unwrap();

        let result = worker_pool::input_or_default(worker.input())
            .press_key(
                &page,
                &types::PressKeyCommand {
                    key: types::Key::parse("ArrowDown").unwrap(),
                    modifiers: Vec::new(),
                    target: Some(TargetSpec {
                        role: Some("button".into()),
                        accessible_name: Some("Confirm".into()),
                        ..Default::default()
                    }),
                },
            )
            .await;

        let calls = bidi.calls().await;
        let key_call = calls
            .iter()
            .position(|call| call.method == "input.performActions");
        if takes_focus {
            result.unwrap();
            let focus_call = calls
                .iter()
                .position(|call| {
                    call.params["expression"].as_str().is_some_and(|script| {
                        script.contains("#confirm") && script.contains(".focus()")
                    })
                })
                .expect("the target must be focused by script");
            let key_call = key_call.expect("the key must be sent");
            assert!(focus_call < key_call);
            assert_eq!(calls[key_call].params["actions"][0]["type"], "key");
        } else {
            let error = result.unwrap_err();
            assert_eq!(error.code, ErrorCode::InvalidRequest, "{error:?}");
            assert_eq!(error.message, "target cannot take focus");
            assert_eq!(key_call, None);
        }
    }
}

#[tokio::test]
async fn page_health_records_log_errors_and_error_responses_under_the_top_context() {
    let bidi = FakeBidi::new(vec![Ok(json!({"context": "context-1"}))]);
    let worker = worker(bidi.clone(), FakeObserver::new(observation())).await;
    let page_id = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page_id.clone())
        .await
        .unwrap();
    // The fake transport buffers two events; each one is read before the next.
    bidi.emit(
        "browsingContext.contextCreated",
        json!({"context": "frame-1", "parent": "context-1", "url": "about:blank", "children": null}),
    );
    tokio::time::sleep(Duration::from_millis(20)).await;
    bidi.emit(
        "log.entryAdded",
        json!({"type": "javascript", "level": "error", "source": {"realm": "r1", "context": "frame-1"},
               "text": "Error: widget failed", "timestamp": 1,
               "stackTrace": {"callFrames": [{"url": "https://app.test/app.js", "lineNumber": 9, "columnNumber": 2, "functionName": "mount"}]}}),
    );
    tokio::time::sleep(Duration::from_millis(20)).await;
    bidi.emit(
        "log.entryAdded",
        json!({"type": "console", "level": "info", "source": {"realm": "r1", "context": "context-1"}, "text": "ready", "timestamp": 2}),
    );
    tokio::time::sleep(Duration::from_millis(20)).await;
    bidi.emit(
        "network.responseCompleted",
        json!({"context": "context-1", "request": {"request": "req-1", "url": "https://app.test/api/stats"},
               "response": {"status": 404, "statusText": "Not Found"}}),
    );
    tokio::time::sleep(Duration::from_millis(20)).await;
    let events = worker_pool::events_or_default(worker.events());
    let mut reported = Vec::new();
    for _ in 0..200 {
        reported.extend(events.take_page_health(&page_id).await);
        if reported.len() >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let expected = vec![
        types::PageHealthEntry {
            kind: types::PageHealthKind::Exception,
            message: "Error: widget failed".into(),
            source: Some("https://app.test/app.js:10".into()),
            count: 1,
        },
        types::PageHealthEntry {
            kind: types::PageHealthKind::HttpError,
            message: "HTTP 404 Not Found".into(),
            source: Some("https://app.test/api/stats".into()),
            count: 1,
        },
    ];
    assert_eq!(reported, expected);
    let read = events
        .page_health(&page_id, &types::PageHealthCommand { clear: true })
        .await
        .unwrap();
    assert_eq!(
        read,
        vec![Evidence::PageHealth {
            entries: expected,
            dropped: 0
        }]
    );
    let emptied = events
        .page_health(&page_id, &types::PageHealthCommand { clear: false })
        .await
        .unwrap();
    assert_eq!(
        emptied,
        vec![Evidence::PageHealth {
            entries: vec![],
            dropped: 0
        }]
    );
}

#[tokio::test]
async fn page_health_keeps_page_failures_and_omits_extension_initiated_failures() {
    let bidi = FakeBidi::new(vec![Ok(json!({"context": "context-1"}))]);
    let worker = worker(bidi.clone(), FakeObserver::new(observation())).await;
    let page_id = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page_id.clone())
        .await
        .unwrap();

    for (id, script, http_error) in [
        ("extension-http", "moz-extension://example/content.js", true),
        (
            "extension-fetch",
            "moz-extension://example/content.js",
            false,
        ),
        ("page-http", "https://app.test/app.js", true),
        ("page-fetch", "https://app.test/app.js", false),
    ] {
        let request = json!({"request": id, "url": format!("https://app.test/{id}")});
        bidi.emit(
            "network.beforeRequestSent",
            json!({
                "context": "context-1",
                "request": request,
                "initiator": {"stackTrace": {"callFrames": [{
                    "url": script, "lineNumber": 0, "columnNumber": 0, "functionName": "load"
                }]}}
            }),
        );
        if http_error {
            bidi.emit(
                "network.responseCompleted",
                json!({"context": "context-1", "request": request,
                       "response": {"status": 503, "statusText": "Unavailable"}}),
            );
        } else {
            bidi.emit(
                "network.fetchError",
                json!({"context": "context-1", "request": request, "errorText": "NS_ERROR_FAILURE"}),
            );
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let events = worker_pool::events_or_default(worker.events());
    let mut failures = Vec::new();
    for _ in 0..200 {
        failures.extend(events.take_page_health(&page_id).await);
        if failures
            .iter()
            .any(|entry| entry.source.as_deref() == Some("https://app.test/page-fetch"))
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(
        failures
            .into_iter()
            .map(|entry| (entry.kind, entry.source))
            .collect::<Vec<_>>(),
        vec![
            (
                types::PageHealthKind::HttpError,
                Some("https://app.test/page-http".into())
            ),
            (
                types::PageHealthKind::RequestFailed,
                Some("https://app.test/page-fetch".into())
            ),
        ]
    );
}

#[tokio::test]
async fn handle_dialog_waits_for_and_accepts_a_user_prompt() {
    let bidi = FakeBidi::new(vec![Ok(json!({"context": "context-1"}))]);
    let worker = Arc::new(worker(bidi.clone(), FakeObserver::new(observation())).await);
    let page_id = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page_id.clone())
        .await
        .unwrap();

    let handle = tokio::spawn({
        let worker = Arc::clone(&worker);
        async move {
            worker_pool::events_or_default(worker.events())
                .handle_dialog(
                    &page_id,
                    &types::HandleDialogCommand {
                        action: types::DialogAction::Accept,
                        timeout_ms: Some(2_000),
                    },
                )
                .await
        }
    });
    tokio::task::yield_now().await;
    bidi.emit(
        "browsingContext.userPromptOpened",
        json!({"context": "context-1", "type": "alert", "message": "Leave site?"}),
    );

    let evidence = handle.await.unwrap().unwrap();
    assert!(evidence.iter().any(|item| matches!(
        item,
        Evidence::Dialog { dialog_type, message, action }
            if dialog_type == "alert" && message == "Leave site?" && action == "accept"
    )));
    assert!(bidi.calls().await.iter().any(|call| {
        call.method == "browsingContext.handleUserPrompt"
            && call.params.get("accept") == Some(&json!(true))
    }));
}

#[tokio::test]
async fn fingerprint_toggle_adds_and_removes_preload_script() {
    let bidi = FakeBidi::new(vec![Ok(json!({"context": "context-fp-toggle"}))]);
    let worker = worker(bidi.clone(), FakeObserver::new(observation())).await;

    let calls = bidi.calls().await;
    assert!(
        calls
            .iter()
            .any(|call| call.method == "script.addPreloadScript"),
        "worker init must register fingerprint preload script"
    );
    assert!(
        calls.iter().any(|call| {
            call.method == "emulation.setUserAgentOverride"
                || call.method == "emulation.setLocaleOverride"
                || call.method == "emulation.setTimezoneOverride"
        }),
        "worker init must attempt emulation overrides"
    );

    worker_pool::session_settings_or_default(worker.session_settings())
        .set_fingerprint_enabled(false)
        .await
        .unwrap();
    assert!(
        bidi.calls()
            .await
            .iter()
            .any(|call| call.method == "script.removePreloadScript"),
        "disable must remove preload script"
    );

    worker_pool::session_settings_or_default(worker.session_settings())
        .set_fingerprint_enabled(true)
        .await
        .unwrap();
    let add_count = bidi
        .calls()
        .await
        .iter()
        .filter(|call| call.method == "script.addPreloadScript")
        .count();
    assert_eq!(add_count, 2, "re-enable must add preload script again");

    let calls_before_open = bidi.calls().await.len();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(PageId::new())
        .await
        .unwrap();
    let new_calls = &bidi.calls().await[calls_before_open..];
    let new_adds = new_calls
        .iter()
        .filter(|call| call.method == "script.addPreloadScript")
        .count();
    assert_eq!(
        new_adds, 0,
        "open_page must not double-add when preload already synced"
    );
    assert!(
        new_calls.iter().any(|call| {
            call.method == "browsingContext.setViewport"
                && call.params.get("context") == Some(&json!("context-fp-toggle"))
        }),
        "open_page must re-apply viewport with the new browsing context"
    );
}

#[tokio::test]
async fn fingerprint_overrides_return_what_the_browser_refused() {
    let bidi = FakeBidi::new(vec![]);
    let host = FirefoxBidiHost {
        transport: bidi.as_ref(),
        context: Some("context-1"),
    };
    let plan = FingerprintApplyPlan::from_config(&FingerprintConfig {
        enabled: true,
        ..FingerprintConfig::default()
    })
    .unwrap()
    .unwrap();

    assert!(host.apply_emulation_overrides(&plan).await.is_empty());

    bidi.refuse(
        "emulation.setUserAgentOverride",
        CommandError {
            code: ErrorCode::BrowserCommandFailed,
            message: "unknown command: emulation.setUserAgentOverride".into(),
            layer: ErrorLayer::Driver,
            retryable: false,
        },
    )
    .await;
    let calls_before = bidi.calls().await.len();
    let refused = host.apply_emulation_overrides(&plan).await;

    assert_eq!(refused.len(), 1);
    assert_eq!(refused[0].name, "userAgent");
    assert!(refused[0]
        .error
        .contains("unknown command: emulation.setUserAgentOverride"));
    let methods = bidi.calls().await[calls_before..]
        .iter()
        .map(|call| call.method.clone())
        .collect::<Vec<_>>();
    assert_eq!(
        methods,
        [
            "emulation.setUserAgentOverride",
            "emulation.setLocaleOverride",
            "emulation.setTimezoneOverride",
            "browsingContext.setViewport",
        ]
    );
}

#[tokio::test]
async fn close_page_returns_page_evidence_captured_before_teardown() {
    let bidi = FakeBidi::new(vec![
        Ok(json!({"context": "context-1"})),
        Ok(json!({"result": {"type": "string", "value": "https://example.test/closed"}})),
        Ok(json!({})),
    ]);
    let worker = worker(bidi.clone(), FakeObserver::new(observation())).await;
    let page = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page.clone())
        .await
        .unwrap();

    let evidence = worker_pool::tabs_or_default(worker.tabs())
        .close_page_command(&ClosePageCommand {
            page_id: page.clone(),
        })
        .await
        .unwrap();

    // The executor rejects a close with no Page evidence, which recorded
    // every successful close as a verification failure.
    let page_evidence = evidence.iter().find_map(|item| match item {
        Evidence::Page {
            page_id,
            url,
            title,
        } => Some((page_id.clone(), url.clone(), title.clone())),
        _ => None,
    });
    let (page_id, url, title) = page_evidence.expect("close_page must produce Page evidence");
    assert_eq!(page_id, page);
    assert_eq!(url, "https://example.test/closed");
    assert!(!title.is_empty());
}

/// An observer whose bounded walks are truncated before the target, and whose
/// unbounded search answers with `location`.
struct LargePageObserver {
    location: Option<TargetLocation>,
}

#[async_trait]
impl ExtensionObserver for LargePageObserver {
    async fn begin_page_binding(
        &self,
        _lease: &AttachmentLease,
        _page_id: &PageId,
    ) -> Result<Box<dyn ExtensionPageBinding>, CommandError> {
        Ok(Box::new(FakePageBinding {
            nonce: "c9506f20-3021-4c15-b389-0ca762f89415".into(),
        }))
    }

    async fn observe(
        &self,
        _lease: &AttachmentLease,
        _page_id: &PageId,
        _command: &InspectCommand,
    ) -> Result<ExtensionObservation, CommandError> {
        let mut observed = observation();
        observed.controls_truncated = true;
        Ok(observed)
    }

    async fn release_page_binding(
        &self,
        _lease: &AttachmentLease,
        _page_id: &PageId,
    ) -> Result<(), CommandError> {
        Ok(())
    }

    async fn a11y_snapshot(
        &self,
        _lease: &AttachmentLease,
        _page_id: &PageId,
        _max_nodes: u32,
        _target: Option<&TargetSpec>,
        _include_text: bool,
    ) -> Result<firefox_companion::AccessibilitySnapshot, CommandError> {
        Ok((
            vec![types::AccessibilityNode {
                role: Some("button".into()),
                name: Some("Item 0".into()),
                ..types::AccessibilityNode::default()
            }],
            true,
        )
            .into())
    }

    async fn locate_target(
        &self,
        _lease: &AttachmentLease,
        _page_id: &PageId,
        _target: &TargetSpec,
    ) -> Result<TargetLocation, CommandError> {
        self.location.clone().ok_or_else(|| CommandError {
            code: ErrorCode::BrowserCommandFailed,
            message: "target location is not supported by this observer".into(),
            layer: ErrorLayer::Driver,
            retryable: false,
        })
    }
}

fn show_all_link() -> TargetSpec {
    TargetSpec {
        role: Some("link".into()),
        accessible_name: Some("Show all".into()),
        ..TargetSpec::default()
    }
}

fn located(found: bool, ambiguous: bool) -> TargetLocation {
    TargetLocation {
        found,
        ambiguous,
        css_path: found.then(|| "main > a".to_owned()),
        role: found.then(|| "link".to_owned()),
        input_type: None,
        name: found.then(|| "Show all".to_owned()),
        disabled: false,
    }
}

async fn large_page_worker(
    location: Option<TargetLocation>,
) -> (FirefoxCompanionWorker, PageId, Arc<FakeBidi>) {
    let bidi = FakeBidi::new(Vec::new());
    let worker = FirefoxCompanionWorker::new(
        WorkerId::new(),
        PathBuf::from("/profiles/firefox"),
        lease(),
        bidi.clone(),
        Arc::new(LargePageObserver { location }),
    )
    .await
    .unwrap();
    let page = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page.clone())
        .await
        .unwrap();
    (worker, page, bidi)
}

#[tokio::test]
async fn truncated_snapshot_still_yields_a_target_the_page_holds() {
    let (worker, page, _) = large_page_worker(Some(located(true, false))).await;
    let candidates = worker_pool::observation_or_default(worker.observation())
        .collect_candidates(&page, &show_all_link())
        .await
        .unwrap();
    let found = candidates
        .iter()
        .find(|candidate| candidate.name.as_deref() == Some("Show all"))
        .expect("the located link is a candidate");
    assert_eq!(found.role.as_deref(), Some("link"));
    assert_eq!(found.css.as_deref(), Some("main > a"));
}

#[tokio::test]
async fn truncated_snapshot_without_the_target_reports_resource_exhausted() {
    let (worker, page, _) = large_page_worker(Some(located(false, false))).await;
    let error = worker_pool::observation_or_default(worker.observation())
        .collect_candidates(&page, &show_all_link())
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ResourceExhausted);
    assert!(error.message.contains("truncated"), "{}", error.message);
}

#[tokio::test]
async fn truncated_snapshot_with_an_ambiguous_target_reports_ambiguity() {
    let (worker, page, _) = large_page_worker(Some(located(false, true))).await;
    let error = worker_pool::observation_or_default(worker.observation())
        .collect_candidates(&page, &show_all_link())
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::TargetAmbiguous);
}

#[tokio::test]
async fn observer_that_cannot_locate_keeps_the_truncation_error() {
    let (worker, page, _) = large_page_worker(None).await;
    let error = worker_pool::observation_or_default(worker.observation())
        .collect_candidates(&page, &show_all_link())
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ResourceExhausted);
}

#[tokio::test]
async fn pinned_target_names_the_located_element_by_its_path() {
    let (worker, page, _) = large_page_worker(Some(located(true, false))).await;
    let pinned = worker_pool::observation_or_default(worker.observation())
        .pin_target(&page, &show_all_link())
        .await;
    assert_eq!(pinned.css.as_deref(), Some("main > a"));
    assert_eq!(pinned.role, None);
    assert_eq!(pinned.accessible_name, None);
}

#[tokio::test]
async fn css_target_candidates_come_from_the_companion() {
    let path = TargetSpec {
        css: Some("main > a".into()),
        ..TargetSpec::default()
    };
    let (worker, page, _) = large_page_worker(Some(located(true, false))).await;
    let candidates = worker_pool::observation_or_default(worker.observation())
        .collect_candidates(&page, &path)
        .await
        .unwrap();
    let named: Vec<_> = candidates
        .iter()
        .filter(|candidate| candidate.css.as_deref() == Some("main > a"))
        .collect();
    assert_eq!(named.len(), 1, "{candidates:?}");
    assert!(
        candidates.iter().any(|candidate| candidate.css.is_none()),
        "the accessibility candidates stay in the set"
    );

    let (worker, page, _) = large_page_worker(Some(located(false, false))).await;
    let candidates = worker_pool::observation_or_default(worker.observation())
        .collect_candidates(&page, &path)
        .await
        .unwrap();
    assert!(
        candidates.iter().all(|candidate| candidate.css.is_none()),
        "a hidden or detached element adds no candidate: {candidates:?}"
    );
}

#[tokio::test]
async fn click_on_a_target_past_the_control_walk_uses_the_located_selector() {
    let (worker, page, bidi) = large_page_worker(Some(located(true, false))).await;
    let _ = worker_pool::input_or_default(worker.input())
        .click(
            &page,
            &ClickCommand {
                selector: String::new(),
                target: Some(show_all_link()),
                boundary: false,
                expected_url: None,
                modifiers: Vec::new(),
            },
        )
        .await;
    let calls = bidi.calls().await;
    assert!(
        calls
            .iter()
            .any(|call| call.params.to_string().contains("main > a")),
        "the located selector never reached the browser: {calls:?}"
    );
}

#[tokio::test]
async fn navigate_keeps_redirect_quiet_after_returning_to_the_requested_url() {
    let login = "https://example.test/login?next=/feed";
    let feed = "https://example.test/feed";
    let settled = json!({
        "url": feed, "title": "Feed", "quiet": true,
        "begin": {"url": feed, "title": "Feed"}
    });
    let bidi = FakeBidi::new(vec![
        Ok(json!({"context": "context-1"})),
        Ok(json!({"url": login, "navigation": "nav-1"})),
        Ok(json!({"result": {"type": "string", "value": settled.to_string()}})),
    ]);
    bidi.set_tree(json!({"contexts": [{"context": "context-1", "url": login, "children": []}]}))
        .await;
    // The first probe runs in the login document, which the redirect then
    // replaces; Firefox leaves that evaluation pending.
    let _hung = bidi
        .block_once("script.evaluate", Some("MutationObserver"))
        .await;
    let worker = worker(bidi.clone(), FakeObserver::new(observation())).await;
    let page = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page.clone())
        .await
        .unwrap();
    let flipper = {
        let bidi = bidi.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            bidi.set_tree(
                json!({"contexts": [{"context": "context-1", "url": feed, "children": []}]}),
            )
            .await;
        })
    };

    let evidence = worker_pool::navigation_or_default(worker.navigation())
        .navigate(
            &page,
            &NavigateCommand {
                url: "https://example.test/feed".into(),
                wait_until: WaitUntil::NetworkIdle,
                timeout_ms: 3_000,
            },
        )
        .await
        .unwrap();
    flipper.await.unwrap();

    let calls = bidi.calls().await;
    let probes: Vec<_> = calls
        .iter()
        .filter_map(|call| call.params["expression"].as_str())
        .filter(|expression| expression.contains("MutationObserver"))
        .collect();
    assert!(probes.len() >= 2);
    assert!(
        probes.last().unwrap().contains("let moved=true||"),
        "the final probe must retain the redirected quiet window after returning to the requested URL"
    );
    assert!(
        evidence.iter().any(|item| matches!(
            item,
            Evidence::Navigation { url, title } if url == feed && title == "Feed"
        )),
        "{evidence:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn navigate_settlement_respects_the_remaining_timeout() {
    let url = "https://example.test/ready";
    let bidi = FakeBidi::new(vec![
        Ok(json!({"context": "context-1"})),
        Ok(json!({"url": url})),
    ]);
    let worker = worker(bidi.clone(), FakeObserver::new(observation())).await;
    let page = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page.clone())
        .await
        .unwrap();
    let navigation = bidi.block_once("browsingContext.navigate", None).await;
    let operation = tokio::spawn(async move {
        worker_pool::navigation_or_default(worker.navigation())
            .navigate(
                &page,
                &NavigateCommand {
                    url: url.into(),
                    wait_until: WaitUntil::DomContentLoaded,
                    timeout_ms: 100,
                },
            )
            .await
    });
    tokio::time::timeout(Duration::from_millis(50), navigation.started.notified())
        .await
        .expect("BiDi navigation should start");
    let settle = bidi
        .block_once("script.evaluate", Some("MutationObserver"))
        .await;
    tokio::time::sleep(Duration::from_millis(75)).await;
    navigation.release.notify_one();
    tokio::time::timeout(Duration::from_millis(10), settle.started.notified())
        .await
        .expect("settlement should start with time left");

    let error = tokio::time::timeout(Duration::from_millis(30), operation)
        .await
        .expect("settlement must finish within the original navigation budget")
        .unwrap()
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::DeadlineExceeded);
}

#[tokio::test]
async fn typed_file_targets_keep_existing_semantic_resolution() {
    for accessible_name in [None, Some("Confirm".to_owned())] {
        let target = TargetSpec {
            role: Some("button".into()),
            accessible_name,
            attributes: [
                ("type".into(), "file".into()),
                ("name".into(), "resume".into()),
            ]
            .into_iter()
            .collect(),
            ..TargetSpec::default()
        };
        let (result, _) = hidden_upload(1, Some(target)).await;
        result.unwrap();
    }
}

async fn read_har_json(
    artifacts: &ArtifactStore,
    session: &SessionId,
    evidence: &[Evidence],
) -> (u32, Value) {
    match &evidence[0] {
        Evidence::HarArtifact {
            artifact_id,
            media_type,
            entries,
            ..
        } => {
            assert_eq!(media_type, "application/json");
            let bytes = artifacts.get(session, artifact_id).await.unwrap();
            let doc: Value = serde_json::from_slice(&bytes).unwrap();
            (*entries, doc)
        }
        other => panic!("expected HarArtifact, got {other:?}"),
    }
}

fn has_recording_started(evidence: &[Evidence]) -> bool {
    evidence.iter().any(|item| {
        matches!(
            item,
            Evidence::Configuration { name, value }
                if name == "networkRecordingStarted" && value == "true"
        )
    })
}

async fn wait_for_network_activity_count(
    worker: &FirefoxCompanionWorker,
    page: &PageId,
    expected: usize,
) -> Vec<types::NetworkRequestSummary> {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Some(Evidence::NetworkActivity { requests }) =
                worker_pool::events_or_default(worker.events())
                    .network_activity(page, 0.0)
                    .await
            {
                if requests.iter().filter(|req| !req.pending).count() >= expected {
                    return requests;
                }
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("expected completed network activity entries")
}

#[tokio::test]
async fn network_log_failed_writes_preserve_recording_state_and_entries() {
    let root = tempfile::tempdir().unwrap();
    let artifact_root = root.path().join("artifacts");
    let artifacts = ArtifactStore::new(artifact_root.clone(), 1024 * 1024, 4096);
    let session = SessionId::new();
    let bidi = FakeBidi::new(vec![Ok(json!({"context": "context-1"}))]);
    let url = "https://example.test/recorded?filter=recent";
    bidi.set_tree(json!({"contexts": [{"context": "context-1", "url": url}]}))
        .await;
    let worker = worker(bidi.clone(), FakeObserver::new(observation()))
        .await
        .with_runtime_storage(
            session.clone(),
            artifacts.clone(),
            root.path().join("downloads"),
        );
    let page = PageId::new();
    worker.open_page(page.clone()).await.unwrap();
    let events = worker_pool::events_or_default(worker.events());
    let command = types::NetworkLogCommand { clear: true };

    std::fs::write(&artifact_root, b"blocked").unwrap();
    let error = events.network_log(&page, &command).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::BrowserCommandFailed);
    std::fs::remove_file(&artifact_root).unwrap();

    let first = events.network_log(&page, &command).await.unwrap();
    assert!(has_recording_started(&first));
    assert_eq!(read_har_json(&artifacts, &session, &first).await.0, 0);

    bidi.emit(
        "network.beforeRequestSent",
        json!({"context": "context-1", "request": {"request": "recorded", "url": url}}),
    );
    bidi.emit(
        "network.responseCompleted",
        json!({"context": "context-1", "request": {"request": "recorded"}, "response": {"status": 200}}),
    );
    wait_for_network_activity_count(&worker, &page, 1).await;

    let saved_artifacts = root.path().join("saved-artifacts");
    std::fs::rename(&artifact_root, &saved_artifacts).unwrap();
    std::fs::write(&artifact_root, b"blocked").unwrap();
    let error = events.network_log(&page, &command).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::BrowserCommandFailed);
    std::fs::remove_file(&artifact_root).unwrap();
    std::fs::rename(&saved_artifacts, &artifact_root).unwrap();

    let retry = events.network_log(&page, &command).await.unwrap();
    let (count, doc) = read_har_json(&artifacts, &session, &retry).await;
    assert!(!has_recording_started(&retry));
    assert_eq!(count, 1);
    assert_eq!(doc["log"]["entries"][0]["request"]["url"], url);
    let cleared = events.network_log(&page, &command).await.unwrap();
    assert_eq!(read_har_json(&artifacts, &session, &cleared).await.0, 0);
}

#[tokio::test]
async fn network_log_isolates_pages_defers_export_and_reports_timing_and_url() {
    let root = tempfile::tempdir().unwrap();
    let artifacts = ArtifactStore::new(root.path().join("artifacts"), 1024 * 1024, 4096);
    let session = SessionId::new();
    let bidi = FakeBidi::new(vec![
        Ok(json!({"context": "context-1"})),
        Ok(json!({"context": "context-2"})),
    ]);
    bidi.set_tree(json!({"contexts": [
        {"context": "context-1", "url": "https://one.test/app", "children": []},
        {"context": "context-2", "url": "https://two.test/dashboard", "children": []},
    ]}))
    .await;
    let worker = worker(bidi.clone(), FakeObserver::new(observation()))
        .await
        .with_runtime_storage(
            session.clone(),
            artifacts.clone(),
            root.path().join("downloads"),
        );
    let page_a = PageId::new();
    let page_b = PageId::new();
    worker.open_page(page_a.clone()).await.unwrap();
    worker.open_page(page_b.clone()).await.unwrap();

    // Register a child iframe under context-1.
    bidi.emit(
        "browsingContext.contextCreated",
        json!({"context": "frame-a", "parent": "context-1"}),
    );
    tokio::time::sleep(Duration::from_millis(10)).await;

    // Pre-export request on context-1 must appear in diagnostic activity (stripped)
    // but must NOT be exported by the first network_log call.
    bidi.emit(
        "network.beforeRequestSent",
        json!({
            "context": "context-1",
            "request": {"request": "pre-1", "url": "https://one.test/pre?secret=token", "method": "GET"}
        }),
    );
    tokio::time::sleep(Duration::from_millis(10)).await;
    bidi.emit(
        "network.responseCompleted",
        json!({
            "context": "context-1",
            "request": {"request": "pre-1", "url": "https://one.test/pre?secret=token"},
            "response": {"status": 200, "statusText": "Pre OK", "mimeType": "text/plain", "content": {"size": 7}}
        }),
    );
    let pre_activity = wait_for_network_activity_count(&worker, &page_a, 1).await;
    assert_eq!(pre_activity[0].url.as_deref(), Some("https://one.test/pre"));
    assert_eq!(pre_activity[0].status, Some(200));

    let events = worker_pool::events_or_default(worker.events());
    let first = events
        .network_log(&page_a, &types::NetworkLogCommand { clear: false })
        .await
        .unwrap();
    assert!(
        has_recording_started(&first),
        "first network_log call must emit networkRecordingStarted: {first:?}"
    );
    let (first_count, first_doc) = read_har_json(&artifacts, &session, &first).await;
    assert_eq!(
        first_count, 0,
        "pre-export request must not be included in first HAR"
    );
    assert_eq!(
        first_doc["log"]["pages"][0]["title"],
        "https://one.test/app"
    );

    // Post-export request on context-1 with measurable latency.
    bidi.emit(
        "network.beforeRequestSent",
        json!({
            "context": "context-1",
            "request": {"request": "a-1", "url": "https://one.test/api?k=1", "method": "POST"}
        }),
    );
    tokio::time::sleep(Duration::from_millis(25)).await;
    bidi.emit(
        "network.responseCompleted",
        json!({
            "context": "context-1",
            "request": {"request": "a-1", "url": "https://one.test/api?k=1"},
            "response": {"status": 200, "statusText": "OK", "mimeType": "application/json", "content": {"size": 42}}
        }),
    );
    wait_for_network_activity_count(&worker, &page_a, 2).await;

    // Post-export request in child frame of context-1 belongs to page_a.
    bidi.emit(
        "network.beforeRequestSent",
        json!({
            "context": "frame-a",
            "request": {"request": "a-frame", "url": "https://one.test/frame?k=f", "method": "GET"}
        }),
    );
    tokio::time::sleep(Duration::from_millis(10)).await;
    bidi.emit(
        "network.responseCompleted",
        json!({
            "context": "frame-a",
            "request": {"request": "a-frame", "url": "https://one.test/frame?k=f"},
            "response": {"status": 204, "statusText": "No Content", "mimeType": "text/plain", "content": {"size": 0}}
        }),
    );
    wait_for_network_activity_count(&worker, &page_a, 3).await;

    // Even after page_a started exporting, a request on page_b (before page_b
    // calls network_log) must stay excluded, and page_b's first call must emit
    // networkRecordingStarted.
    bidi.emit(
        "network.beforeRequestSent",
        json!({
            "context": "context-2",
            "request": {"request": "b-pre", "url": "https://two.test/pre?secret=b", "method": "GET"}
        }),
    );
    tokio::time::sleep(Duration::from_millis(10)).await;
    bidi.emit(
        "network.responseCompleted",
        json!({
            "context": "context-2",
            "request": {"request": "b-pre", "url": "https://two.test/pre?secret=b"},
            "response": {"status": 200, "statusText": "B Pre Secret", "mimeType": "text/plain", "content": {"size": 3}}
        }),
    );
    let b_pre_activity = wait_for_network_activity_count(&worker, &page_b, 1).await;
    assert_eq!(
        b_pre_activity[0].url.as_deref(),
        Some("https://two.test/pre")
    );
    let b_first = events
        .network_log(&page_b, &types::NetworkLogCommand { clear: false })
        .await
        .unwrap();
    assert!(
        has_recording_started(&b_first),
        "page_b's first network_log call must emit networkRecordingStarted: {b_first:?}"
    );
    let (b_first_count, b_first_doc) = read_har_json(&artifacts, &session, &b_first).await;
    assert_eq!(
        b_first_count, 0,
        "page_b pre-export request must not be exported after page_a started exporting"
    );
    assert_eq!(
        b_first_doc["log"]["pages"][0]["title"],
        "https://two.test/dashboard"
    );

    // Post-export requests on context-2 (one completed, one fetchError).
    bidi.emit(
        "network.beforeRequestSent",
        json!({
            "context": "context-2",
            "request": {"request": "b-1", "url": "https://two.test/api?k=2", "method": "GET"}
        }),
    );
    tokio::time::sleep(Duration::from_millis(15)).await;
    bidi.emit(
        "network.responseCompleted",
        json!({
            "context": "context-2",
            "request": {"request": "b-1", "url": "https://two.test/api?k=2"},
            "response": {"status": 201, "statusText": "Created", "mimeType": "application/json", "content": {"size": 12}}
        }),
    );
    wait_for_network_activity_count(&worker, &page_b, 2).await;

    bidi.emit(
        "network.beforeRequestSent",
        json!({
            "context": "context-2",
            "request": {"request": "b-err", "url": "https://two.test/fail?k=3", "method": "GET"}
        }),
    );
    tokio::time::sleep(Duration::from_millis(15)).await;
    bidi.emit(
        "network.fetchError",
        json!({
            "context": "context-2",
            "request": {"request": "b-err", "url": "https://two.test/fail?k=3"},
            "errorText": "NS_ERROR_FAILURE"
        }),
    );
    wait_for_network_activity_count(&worker, &page_b, 3).await;

    // Reading and clearing page_a returns only page_a's post-export entries.
    let a_log = events
        .network_log(&page_a, &types::NetworkLogCommand { clear: true })
        .await
        .unwrap();
    assert!(
        !has_recording_started(&a_log),
        "subsequent network_log call must not emit networkRecordingStarted: {a_log:?}"
    );
    let (a_count, a_doc) = read_har_json(&artifacts, &session, &a_log).await;
    assert_eq!(
        a_count, 2,
        "page_a must only receive context-1 + frame-a: {a_doc}"
    );
    assert_eq!(a_doc["log"]["pages"][0]["title"], "https://one.test/app");
    let a_entries = a_doc["log"]["entries"].as_array().unwrap();
    let api_entry = a_entries
        .iter()
        .find(|entry| entry["request"]["url"] == "https://one.test/api?k=1")
        .expect("page_a API entry missing");
    assert_eq!(api_entry["response"]["status"], 200);
    assert_eq!(api_entry["response"]["statusText"], "OK");
    assert_eq!(
        api_entry["response"]["content"]["mimeType"],
        "application/json"
    );
    assert_eq!(api_entry["response"]["content"]["size"], 42);
    let elapsed = api_entry["time"].as_f64().unwrap();
    assert!(
        elapsed >= 10.0,
        "expected real elapsed_ms >= 10.0, got {elapsed}"
    );
    assert_eq!(api_entry["timings"]["wait"].as_f64().unwrap(), elapsed);
    assert!(
        a_entries
            .iter()
            .any(|entry| entry["request"]["url"] == "https://one.test/frame?k=f"),
        "child frame request must be attributed to page_a: {a_doc}"
    );

    // page_a is now empty.
    let a_empty = events
        .network_log(&page_a, &types::NetworkLogCommand { clear: false })
        .await
        .unwrap();
    let (a_empty_count, _) = read_har_json(&artifacts, &session, &a_empty).await;
    assert_eq!(a_empty_count, 0);

    // page_b entries were NOT cleared by page_a's clear: true.
    let b_log = events
        .network_log(&page_b, &types::NetworkLogCommand { clear: true })
        .await
        .unwrap();
    assert!(!has_recording_started(&b_log));
    let (b_count, b_doc) = read_har_json(&artifacts, &session, &b_log).await;
    assert_eq!(b_count, 2, "page_b must retain its own entries: {b_doc}");
    assert_eq!(
        b_doc["log"]["pages"][0]["title"],
        "https://two.test/dashboard"
    );
    let b_entries = b_doc["log"]["entries"].as_array().unwrap();
    let b_err = b_entries
        .iter()
        .find(|entry| entry["request"]["url"] == "https://two.test/fail?k=3")
        .expect("page_b fetchError entry missing");
    assert_eq!(b_err["response"]["statusText"], "NS_ERROR_FAILURE");
    assert!(
        b_err["time"].as_f64().unwrap() >= 5.0,
        "fetchError must report real elapsed_ms: {b_err}"
    );

    let b_empty = events
        .network_log(&page_b, &types::NetworkLogCommand { clear: false })
        .await
        .unwrap();
    let (b_empty_count, _) = read_har_json(&artifacts, &session, &b_empty).await;
    assert_eq!(b_empty_count, 0);
}
