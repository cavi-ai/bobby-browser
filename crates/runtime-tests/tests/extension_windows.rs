//! Windows an installed extension opens for approval on a shared Chrome.
//! A session sees and presses such a window only when the operator listed
//! the extension, the session opted in, and Chrome reports its opener. The
//! window's field contents never come back and nothing is typed into them.
//!
//! Chrome for Testing loads the unpacked fixture extension; branded Chrome
//! refuses `--load-extension`. Unix only: the Chrome is stopped by signal.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use jiff::SignedDuration as Duration;
use sdk_core::RuntimeService;
use test_site::{FixtureSite, Route};
use types::{
    AccessibilitySnapshotCommand, AttemptId, CaptureScreenshotCommand, CheckpointId,
    ClickAndWaitForDownloadCommand, ClickAndWaitForPopupCommand, ClickCommand, CommandClass,
    CommandEnvelope, CommandId, CommandOutcome, CreateSessionRequest, ErrorCode,
    EvaluateJavaScriptCommand, Evidence, ExecutionPolicy, ExtractField, ExtractIntent,
    ExtractValueKind, InspectCommand, IntentCommand, IntentHints, ListPagesCommand, LocateIntent,
    NavigateCommand, OpenPageRequest, PageId, PrimitiveCommand, PrintToPdfCommand, RuntimeCommand,
    ScreenshotMode, SessionId, TargetSpec, TextMatch, TypeTextCommand, WaitCondition,
    WaitForCommand, WaitUntil, WorkflowCheckpoint, WorkflowId,
};
use worker_pool::ChromiumWorkerFactory;

/// Public key that pins the fixture extension to [`EXTENSION_ID`].
const EXTENSION_KEY: &str = "MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAsG2DKUsl9jdNS+0rFj9Zwf2th0rRBGXdgGnq+vNExcABQlKLwwNaVjIeV4Cy0tjVjJ3buKKhWMi4h6X9u9aD1LtdTJg6kR82JwGy4OSeOJ4J7IPUtiGlXVDAgIQtCoREYzV0GWup/xVBW4e94WuaPcPCn57j54/vq0C4TMcK0Mpk6yAr/3p//wJx7Qj8MV9BswjuSQihdrBHllUcizpf8fF0xhT03wReCUjUT08vUrh5nfcpOoeoQ+2qJpGLXXmuDjq3RxNf8bo4t09UBtnr45DO7+p1MBBfwCvgeA/d9Tq3zl1UigU6v8qwq1559SYK45sVC9SbxFeCzJukGSvqzQIDAQAB";
const EXTENSION_ID: &str = "mgkhaghdpkjmppcmnkfdedceidnbemnm";
/// A valid id of an extension that is not installed.
const OTHER_EXTENSION_ID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const PASSWORD: &str = "fixture-secret-value";
const PHRASE: &str = "fixture recovery words";

const REQUEST_PAGE: &str = "<!doctype html><title>Request page</title>\
<button id=request onclick=\"window.postMessage({type:'fixture-approval'}, '*')\">Request approval</button>\
<button id=background-request onclick=\"window.postMessage({type:'fixture-background'}, '*')\">Request background approval</button>\
<p id=status>Waiting</p>";

/// Chrome opens one panel from a web tab and another from the service worker.
/// The panels act on a local HTML fixture and require no wallet or network.
fn write_extension(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    let manifest = serde_json::json!({
        "manifest_version": 3,
        "name": "Approval fixture",
        "version": "1.0",
        "key": EXTENSION_KEY,
        "background": {"service_worker": "background.js"},
        "content_scripts": [{"matches": ["http://127.0.0.1/*"], "js": ["content.js"]}],
        "web_accessible_resources": [{"resources": ["approve.html"], "matches": ["http://127.0.0.1/*"]}]
    });
    std::fs::write(dir.join("manifest.json"), manifest.to_string()).unwrap();
    std::fs::write(
        dir.join("background.js"),
        "chrome.runtime.onMessage.addListener((message, sender, reply) => {\n\
         if (message.type !== 'open' || !sender.tab) return;\n\
         chrome.windows.create({url: chrome.runtime.getURL('approve.html?tab=' + sender.tab.id), type: 'popup', width: 360, height: 600})\n\
           .then(window => reply({opened: !!window}));\n\
         return true;\n});\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("content.js"),
        "const panelUrl = chrome.runtime.getURL('approve.html');\n\
         window.addEventListener('message', (event) => {\n\
           if (!event.data) return;\n\
           if (event.source === window && event.data.type === 'fixture-approval')\n\
             window.open(panelUrl, '_blank', 'popup,width=360,height=600');\n\
           if (event.source === window && event.data.type === 'fixture-background')\n\
             chrome.runtime.sendMessage({type: 'open'}).then(result => {\n\
               if (result.opened) document.getElementById('status').textContent = 'Background window opened';\n\
             });\n\
           if (event.origin === new URL(panelUrl).origin && event.data.type === 'fixture-approved')\n\
             document.getElementById('status').textContent = 'Approved';\n\
         });\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("approve.html"),
        "<!doctype html><title>Approve request</title><h1>Approve request</h1>\
         <label>Password <input id=password type=password></label>\
         <label>Recovery phrase <textarea id=phrase></textarea></label>\
         <button id=approve>Approve</button><script src=approve.js></script>",
    )
    .unwrap();
    std::fs::write(
        dir.join("approve.js"),
        format!(
            "document.getElementById('password').setAttribute('value', '{PASSWORD}');\n\
             document.getElementById('password').value = '{PASSWORD}';\n\
             document.getElementById('phrase').value = '{PHRASE}';\n\
             document.getElementById('approve').addEventListener('click', () => {{\n\
             window.opener?.postMessage({{type: 'fixture-approved'}}, '*');\n\
             window.close();\n\
             }});\n"
        ),
    )
    .unwrap();
}

fn chrome_executable() -> PathBuf {
    std::env::var("BOBBY_CHROME_EXECUTABLE")
        .map(PathBuf::from)
        .expect("BOBBY_CHROME_EXECUTABLE names a Chrome for Testing binary")
}

fn config(root: &Path) -> config::AppConfig {
    config::AppConfig {
        http: config::HttpConfig {
            allow_loopback: true,
            ..config::HttpConfig::default()
        },
        server: config::ServerConfig {
            host: "127.0.0.1".into(),
            port: 0,
            shutdown_timeout_ms: 10_000,
        },
        browser: config::BrowserConfig {
            executable: Some(chrome_executable()),
            profiles_dir: root.join("profiles"),
            headless: true,
            max_active: 4,
            upload_roots: vec![],
            downloads_dir: root.join("downloads"),
            artifacts_dir: root.join("artifacts"),
            max_artifact_bytes: 8 * 1024 * 1024,
            max_screenshot_dimension: 16_384,
            max_js_result_bytes: 64 * 1024,
            max_js_timeout_ms: 30_000,
        },
        storage: config::StorageConfig {
            journal_path: root.join("commands.jsonl"),
            checkpoints_dir: root.join("checkpoints"),
            authority_path: root.join("authority.json"),
            scheduler_journal_path: root.join("scheduler-jobs.jsonl"),
            journal_key_path: None,
        },
        interface: config::InterfaceConfig::default(),
        observability: config::ObservabilityConfig::default(),
        vision: config::VisionConfig::default(),
        cdp: config::CdpConfig::default(),
        mcp: config::McpConfig::default(),
        credentials: Vec::new(),
        context: config::ContextConfig::default(),
        nodes: Default::default(),
    }
}

/// One Chrome for Testing on a durable profile with the fixture extension,
/// shared by every runtime and session of a test.
struct Rig {
    chrome: std::process::Child,
    root: tempfile::TempDir,
    profile: PathBuf,
    site: FixtureSite,
}

impl Rig {
    async fn start() -> Self {
        let site = FixtureSite::spawn(vec![("/request", Route::Html(REQUEST_PAGE.into()))]).await;
        let root = tempfile::tempdir().unwrap();
        let extension = root.path().join("extension");
        write_extension(&extension);
        let profile = root.path().join("profile");
        let chrome = std::process::Command::new(chrome_executable())
            .arg("--headless=new")
            .arg(format!("--user-data-dir={}", profile.display()))
            .arg("--remote-debugging-port=0")
            .arg(format!("--load-extension={}", extension.display()))
            .arg(format!(
                "--disable-extensions-except={}",
                extension.display()
            ))
            .args([
                "--no-first-run",
                "--no-default-browser-check",
                "--use-mock-keychain",
                "about:blank",
            ])
            .spawn()
            .expect("launch Chrome for Testing");
        for _ in 0..200 {
            if profile.join("DevToolsActivePort").exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        Self {
            chrome,
            root,
            profile,
            site,
        }
    }

    /// A runtime on the shared Chrome whose operator listed `listed`.
    async fn runtime(&self, name: &str, listed: &[&str]) -> RuntimeService {
        let config = config(&self.root.path().join(name));
        let factory = ChromiumWorkerFactory::new(config.browser.clone())
            .with_durable_profile_dir(self.profile.clone())
            .with_extension_windows(listed.iter().map(|id| id.to_string()).collect());
        RuntimeService::build_with_worker_factory(&config, Arc::new(factory))
            .await
            .unwrap()
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = self.chrome.kill();
        let _ = self.chrome.wait();
    }
}

struct Session<'a> {
    runtime: &'a RuntimeService,
    id: SessionId,
    page: PageId,
}

impl<'a> Session<'a> {
    /// A session on the request page.
    async fn open(runtime: &'a RuntimeService, rig: &Rig, policy: ExecutionPolicy) -> Self {
        let session = runtime
            .create_session(CreateSessionRequest {
                profile: "extension-windows".into(),
                proxy: None,
                execution_policy: policy,
                zigzagzig: false,
            })
            .await
            .unwrap();
        let page = runtime
            .open_page(OpenPageRequest {
                session_id: session.id.clone(),
            })
            .await
            .unwrap();
        let this = Self {
            runtime,
            id: session.id,
            page: page.id,
        };
        evidence(
            this.on(
                &this.page,
                PrimitiveCommand::Navigate(NavigateCommand {
                    url: rig.site.url("/request"),
                    wait_until: WaitUntil::Interactive,
                    timeout_ms: 10_000,
                }),
            )
            .await,
        );
        this
    }

    async fn submit(&self, page: &PageId, command: RuntimeCommand) -> CommandOutcome {
        self.runtime
            .submit(CommandEnvelope {
                schema_version: CommandEnvelope::SCHEMA_VERSION,
                command_id: CommandId::new(),
                workflow_id: WorkflowId::new(),
                attempt_id: AttemptId::new(),
                session_id: self.id.clone(),
                page_id: Some(page.clone()),
                deadline: types::WireTimestamp::now() + Duration::from_secs(30),
                command,
            })
            .await
    }

    async fn on(&self, page: &PageId, command: PrimitiveCommand) -> CommandOutcome {
        self.submit(page, RuntimeCommand::Primitive(command)).await
    }

    /// Asks the extension for approval and waits for the window it opens.
    async fn request(&self) -> CommandOutcome {
        self.request_popup("#request").await
    }

    async fn request_popup(&self, selector: &str) -> CommandOutcome {
        self.boundary(
            &self.page,
            PrimitiveCommand::ClickAndWaitForPopup(ClickAndWaitForPopupCommand {
                selector: selector.into(),
                target: None,
                timeout_ms: 3_000,
            }),
        )
        .await
    }

    /// Runs a boundary `command` on `page` behind the checkpoint it requires.
    async fn boundary(&self, page: &PageId, command: PrimitiveCommand) -> CommandOutcome {
        let workflow_id = WorkflowId::new();
        let attempt_id = AttemptId::new();
        let inspect_id = CommandId::new();
        let envelope = |command_id, command| CommandEnvelope {
            schema_version: CommandEnvelope::SCHEMA_VERSION,
            command_id,
            workflow_id: workflow_id.clone(),
            attempt_id: attempt_id.clone(),
            session_id: self.id.clone(),
            page_id: Some(page.clone()),
            deadline: types::WireTimestamp::now() + Duration::from_secs(30),
            command: RuntimeCommand::Primitive(command),
        };
        let url = evidence(
            self.runtime
                .submit(envelope(
                    inspect_id.clone(),
                    PrimitiveCommand::Inspect(InspectCommand::default()),
                ))
                .await,
        )
        .into_iter()
        .find_map(|item| match item {
            Evidence::Inspection { url, .. } => Some(url),
            _ => None,
        })
        .expect("inspection evidence");
        let command_id = CommandId::new();
        self.runtime
            .checkpoint(
                WorkflowCheckpoint {
                    schema_version: WorkflowCheckpoint::SCHEMA_VERSION,
                    checkpoint_id: CheckpointId::new(),
                    workflow_id: workflow_id.clone(),
                    attempt_id: attempt_id.clone(),
                    session_id: self.id.clone(),
                    page_id: page.clone(),
                    restart_url: url.clone(),
                    current_url: url,
                    cursor: Some(inspect_id.clone()),
                    boundary_command_id: Some(command_id.clone()),
                    recovery_class: CommandClass::Boundary,
                    invariants: Vec::new(),
                    replayable_inputs: Vec::new(),
                    evidence: Vec::new(),
                    recovery_history: Vec::new(),
                    recovery_receipts: Vec::new(),
                    created_at: types::WireTimestamp::now(),
                },
                vec![inspect_id],
            )
            .await
            .unwrap();
        self.runtime.submit(envelope(command_id, command)).await
    }

    /// The approval window `request` returned.
    async fn approval_window(&self) -> PageId {
        let popup = evidence(self.request().await)
            .into_iter()
            .find_map(|item| match item {
                Evidence::Popup { page_id, url, .. } => Some((page_id, url)),
                _ => None,
            });
        let (page_id, url) = popup.expect("no approval window");
        assert!(
            url.starts_with(&format!("chrome-extension://{EXTENSION_ID}/approve.html")),
            "{url}"
        );
        page_id
    }

    async fn page_urls(&self) -> Vec<String> {
        evidence(
            self.on(&self.page, PrimitiveCommand::ListPages(ListPagesCommand))
                .await,
        )
        .into_iter()
        .find_map(|item| match item {
            Evidence::Pages { pages } => Some(pages.into_iter().map(|page| page.url).collect()),
            _ => None,
        })
        .expect("page listing")
    }

    async fn snapshot(&self, page: &PageId) -> String {
        text(evidence(
            self.on(
                page,
                PrimitiveCommand::AccessibilitySnapshot(AccessibilitySnapshotCommand {
                    max_nodes: None,
                    target: None,
                }),
            )
            .await,
        ))
    }
}

fn evidence(outcome: CommandOutcome) -> Vec<Evidence> {
    match outcome {
        CommandOutcome::Completed { evidence, .. } => evidence,
        outcome => panic!("command did not complete: {outcome:?}"),
    }
}

fn text(evidence: Vec<Evidence>) -> String {
    serde_json::to_string(&evidence).unwrap()
}

fn extension_pages(urls: &[String]) -> usize {
    urls.iter()
        .filter(|url| url.starts_with("chrome-extension://"))
        .count()
}

fn opted_in() -> ExecutionPolicy {
    ExecutionPolicy {
        extension_windows: true,
        ..ExecutionPolicy::default()
    }
}

#[tokio::test]
#[ignore = "requires Chrome for Testing"]
async fn a_listed_window_is_pressed_and_the_session_returns_to_its_page() {
    let rig = Rig::start().await;
    let runtime = rig.runtime("runtime", &[EXTENSION_ID]).await;
    let session = Session::open(&runtime, &rig, opted_in()).await;

    let window = session.approval_window().await;
    assert_eq!(extension_pages(&session.page_urls().await), 1);
    assert!(session.snapshot(&window).await.contains("Approve request"));

    // The window closes itself once pressed, which can race the click's reply.
    let pressed = session
        .on(
            &window,
            PrimitiveCommand::Click(ClickCommand {
                selector: "#approve".into(),
                target: None,
                boundary: false,
                expected_url: None,
                modifiers: Vec::new(),
            }),
        )
        .await;
    assert!(
        !matches!(pressed, CommandOutcome::PolicyDenied { .. }),
        "{pressed:?}"
    );
    let mut approved = false;
    for _ in 0..50 {
        if session.snapshot(&session.page).await.contains("Approved") {
            approved = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(approved, "the request page never saw the approval");
    assert_eq!(session.page_urls().await, vec![rig.site.url("/request")]);
}

#[tokio::test]
#[ignore = "requires Chrome for Testing"]
async fn a_window_stays_hidden_unless_listed_and_opted_in() {
    let rig = Rig::start().await;
    for (name, listed, policy) in [
        (
            "not-opted-in",
            vec![EXTENSION_ID],
            ExecutionPolicy::default(),
        ),
        ("nothing-listed", vec![], opted_in()),
        ("other-listed", vec![OTHER_EXTENSION_ID], opted_in()),
    ] {
        let runtime = rig.runtime(name, &listed).await;
        let session = Session::open(&runtime, &rig, policy).await;
        let outcome = session.request().await;
        assert!(
            !matches!(outcome, CommandOutcome::Completed { .. }),
            "{name}: {outcome:?}"
        );
        assert_eq!(
            session.page_urls().await,
            vec![rig.site.url("/request")],
            "{name}"
        );
    }
    // The same Chrome with the extension listed and the session opted in.
    let runtime = rig.runtime("listed-and-opted-in", &[EXTENSION_ID]).await;
    let session = Session::open(&runtime, &rig, opted_in()).await;
    session.approval_window().await;
    assert_eq!(extension_pages(&session.page_urls().await), 1);
}

#[tokio::test]
#[ignore = "requires Chrome for Testing"]
async fn another_session_never_sees_the_window() {
    let rig = Rig::start().await;
    let runtime = rig.runtime("runtime", &[EXTENSION_ID]).await;
    let asking = Session::open(&runtime, &rig, opted_in()).await;
    asking.approval_window().await;

    let other = Session::open(&runtime, &rig, opted_in()).await;
    assert_eq!(other.page_urls().await, vec![rig.site.url("/request")]);
    assert_eq!(extension_pages(&asking.page_urls().await), 1);
}

#[tokio::test]
#[ignore = "requires Chrome for Testing"]
async fn an_openerless_extension_window_stays_hidden_even_during_its_request() {
    let rig = Rig::start().await;
    let runtime = rig.runtime("runtime", &[EXTENSION_ID]).await;
    let session = Session::open(&runtime, &rig, opted_in()).await;

    let outcome = session.request_popup("#background-request").await;
    assert!(
        !matches!(outcome, CommandOutcome::Completed { .. }),
        "{outcome:?}"
    );
    assert!(session
        .snapshot(&session.page)
        .await
        .contains("Background window opened"));
    assert_eq!(session.page_urls().await, vec![rig.site.url("/request")]);
}

#[tokio::test]
#[ignore = "requires Chrome for Testing"]
async fn an_extension_window_never_returns_or_takes_field_contents() {
    let rig = Rig::start().await;
    let runtime = rig.runtime("runtime", &[EXTENSION_ID]).await;
    let session = Session::open(
        &runtime,
        &rig,
        ExecutionPolicy {
            javascript_evaluation: true,
            ..opted_in()
        },
    )
    .await;
    let window = session.approval_window().await;

    let snapshot = session.snapshot(&window).await;
    assert!(snapshot.contains("Approve request"), "{snapshot}");
    let form = serde_json::to_string(
        &runtime
            .form_snapshot(&session.id, &window, None)
            .await
            .unwrap(),
    )
    .unwrap();
    let page = text(evidence(
        session
            .on(
                &window,
                PrimitiveCommand::Inspect(InspectCommand {
                    selector: None,
                    target: None,
                    include_html: true,
                }),
            )
            .await,
    ));
    let field = text(evidence(
        session
            .on(
                &window,
                PrimitiveCommand::Inspect(InspectCommand {
                    selector: Some("#phrase".into()),
                    target: None,
                    include_html: false,
                }),
            )
            .await,
    ));
    for read in [&snapshot, &form, &page, &field] {
        assert!(!read.contains(PASSWORD), "{read}");
        assert!(!read.contains(PHRASE), "{read}");
    }

    // Intents resolve controls on the window like on any page.
    evidence(
        session
            .submit(
                &window,
                RuntimeCommand::Intent(IntentCommand::Locate(LocateIntent {
                    purpose: "Approve".into(),
                    hints: IntentHints {
                        role: Some("button".into()),
                        ..IntentHints::default()
                    },
                })),
            )
            .await,
    );
    evidence(
        session
            .on(
                &window,
                PrimitiveCommand::CaptureScreenshot(CaptureScreenshotCommand {
                    mode: ScreenshotMode::Viewport,
                    max_edge: None,
                }),
            )
            .await,
    );

    match session
        .on(
            &window,
            PrimitiveCommand::TypeText(TypeTextCommand {
                selector: "#password".into(),
                target: None,
                value: "typed".into(),
                clear_first: true,
                expected_url: None,
            }),
        )
        .await
    {
        CommandOutcome::Failed { error, .. } | CommandOutcome::PolicyDenied { error, .. } => {
            assert_eq!(error.code, ErrorCode::PolicyDenied, "{error:?}");
            assert!(error.message.contains("locked"), "{}", error.message);
        }
        outcome => panic!("typing into the window was not refused: {outcome:?}"),
    }
    let read = session
        .on(
            &window,
            PrimitiveCommand::EvaluateJavaScript(EvaluateJavaScriptCommand {
                expression: "document.getElementById('phrase').value".into(),
                timeout_ms: 5_000,
                await_promise: false,
            }),
        )
        .await;
    assert!(
        !matches!(read, CommandOutcome::Completed { .. }),
        "script read the window: {read:?}"
    );

    // No other read hands back a field's contents or a file from the window.
    let mut leaks = Vec::new();
    let phrase = Box::new(TargetSpec {
        css: Some("#phrase".into()),
        ..TargetSpec::default()
    });
    let refusals = [
        (
            "pdf",
            session
                .on(
                    &window,
                    PrimitiveCommand::PrintToPdf(PrintToPdfCommand {
                        landscape: false,
                        print_background: true,
                        scale: None,
                        page_ranges: None,
                    }),
                )
                .await,
        ),
        (
            "download",
            session
                .boundary(
                    &window,
                    PrimitiveCommand::ClickAndWaitForDownload(ClickAndWaitForDownloadCommand {
                        selector: "h1".into(),
                        target: None,
                        timeout_ms: 1_000,
                    }),
                )
                .await,
        ),
        (
            "value wait",
            session
                .on(
                    &window,
                    PrimitiveCommand::WaitFor(WaitForCommand {
                        condition: WaitCondition::Value {
                            target: phrase.clone(),
                            matcher: TextMatch::Exact(PHRASE.into()),
                        },
                        timeout_ms: 1_000,
                    }),
                )
                .await,
        ),
    ];
    for (read, outcome) in refusals {
        match &outcome {
            CommandOutcome::Failed { error, .. } | CommandOutcome::PolicyDenied { error, .. }
                if error.code == ErrorCode::PolicyDenied => {}
            outcome => leaks.push(format!("{read} was not refused: {outcome:?}")),
        }
    }
    let text_wait = format!(
        "{:?}",
        session
            .on(
                &window,
                PrimitiveCommand::WaitFor(WaitForCommand {
                    condition: WaitCondition::Text {
                        target: phrase,
                        matcher: TextMatch::Exact(PHRASE.into()),
                    },
                    timeout_ms: 1_000,
                }),
            )
            .await
    );
    let field = |name: &str, label: &str, value| ExtractField {
        name: name.into(),
        purpose: label.into(),
        hints: IntentHints {
            role: Some("textbox".into()),
            accessible_name: Some(label.into()),
            ..IntentHints::default()
        },
        value,
    };
    let extracted = text(evidence(
        session
            .submit(
                &window,
                RuntimeCommand::Intent(IntentCommand::Extract(ExtractIntent {
                    purpose: "Read the window's fields".into(),
                    fields: vec![
                        field("password", "Password", ExtractValueKind::Text),
                        field(
                            "passwordAttribute",
                            "Password",
                            ExtractValueKind::Attribute {
                                attribute: "value".into(),
                            },
                        ),
                        field("phrase", "Recovery phrase", ExtractValueKind::Text),
                    ],
                })),
            )
            .await,
    ));
    for (read, output) in [("text wait", &text_wait), ("extraction", &extracted)] {
        if output.contains(PASSWORD) || output.contains(PHRASE) {
            leaks.push(format!("{read} returned field contents: {output}"));
        }
    }
    assert!(leaks.is_empty(), "{leaks:#?}");
}
