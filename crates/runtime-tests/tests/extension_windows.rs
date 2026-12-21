//! Windows an installed extension opens for approval on a shared Chrome.
//! A session sees and presses such a window only when the operator listed
//! the extension and the session opted in, and the window either has an
//! opener tab the session owns or names the site of the one open tab the
//! session owns there. The window's field contents never come back and
//! nothing is typed into them.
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
    NavigateCommand, OpenPageRequest, PageEvidence, PageId, PrimitiveCommand, PrintToPdfCommand,
    RuntimeCommand, ScreenshotMode, SessionId, TargetSpec, TextMatch, TypeTextCommand,
    WaitCondition, WaitForCommand, WaitUntil, WorkflowCheckpoint, WorkflowId,
};
use worker_pool::ChromiumWorkerFactory;

/// Public key that pins the fixture extension to [`EXTENSION_ID`].
const EXTENSION_KEY: &str = "MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAsG2DKUsl9jdNS+0rFj9Zwf2th0rRBGXdgGnq+vNExcABQlKLwwNaVjIeV4Cy0tjVjJ3buKKhWMi4h6X9u9aD1LtdTJg6kR82JwGy4OSeOJ4J7IPUtiGlXVDAgIQtCoREYzV0GWup/xVBW4e94WuaPcPCn57j54/vq0C4TMcK0Mpk6yAr/3p//wJx7Qj8MV9BswjuSQihdrBHllUcizpf8fF0xhT03wReCUjUT08vUrh5nfcpOoeoQ+2qJpGLXXmuDjq3RxNf8bo4t09UBtnr45DO7+p1MBBfwCvgeA/d9Tq3zl1UigU6v8qwq1559SYK45sVC9SbxFeCzJukGSvqzQIDAQAB";
const EXTENSION_ID: &str = "mgkhaghdpkjmppcmnkfdedceidnbemnm";
/// A valid id of an extension that is not installed.
const OTHER_EXTENSION_ID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const PASSWORD: &str = "fixture-secret-value";
const PHRASE: &str = "fixture recovery words";

/// `?site=` names a site in place of the page's own; `?locked` asks for a
/// window that wants a password; `?reuse` asks the extension to show the
/// request in its open window instead of opening another.
const REQUEST_PAGE: &str = "<!doctype html><title>Request page</title>\
<button id=request onclick=\"ask()\">Request approval</button>\
<button id=opener-request onclick=\"window.postMessage({type:'fixture-opener-request'}, '*')\">Request approval in a linked window</button>\
<button id=to-localhost onclick=\"location.host = 'localhost:' + location.port\">Move to localhost</button>\
<p id=status>Waiting</p>\
<script>function ask() {\
  const query = new URLSearchParams(location.search);\
  window.postMessage({type: 'fixture-request', site: query.get('site') ?? undefined, locked: query.has('locked'), reuse: query.has('reuse')}, '*');\
}</script>";

/// The service worker opens the approval window with `chrome.windows.create`,
/// so it has no opener, and the window names the requesting site. Approving a
/// connection opens a signature window with no further click. A request that
/// asks for reuse is shown in the open window, which is focused, and no window
/// is created. The content script can also open a linked window with
/// `window.open`.
fn write_extension(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    let pages = ["http://127.0.0.1/*", "http://localhost/*"];
    let manifest = serde_json::json!({
        "manifest_version": 3,
        "name": "Approval fixture",
        "version": "1.0",
        "key": EXTENSION_KEY,
        "background": {"service_worker": "background.js"},
        "content_scripts": [{"matches": pages, "js": ["content.js"]}],
        "web_accessible_resources": [{"resources": ["approve.html"], "matches": pages}]
    });
    std::fs::write(dir.join("manifest.json"), manifest.to_string()).unwrap();
    std::fs::write(
        dir.join("background.js"),
        "let shown = null;\n\
         chrome.windows.onRemoved.addListener((id) => { if (id === shown) shown = null; });\n\
         const open = (tab, site, step, locked) => chrome.windows.create({\n\
           url: chrome.runtime.getURL('approve.html?' + new URLSearchParams({tab, site, step, locked: locked ? '1' : ''})),\n\
           type: 'popup', width: 360, height: 600}).then((window) => { shown = window.id; });\n\
         chrome.runtime.onMessage.addListener((message, sender, reply) => {\n\
           if (message.type === 'open' && sender.tab && message.reuse && shown !== null) {\n\
             chrome.windows.update(shown, {focused: true});\n\
             chrome.runtime.sendMessage({type: 'show', tab: sender.tab.id, site: message.site});\n\
             reply({});\n\
             return;\n\
           }\n\
           if (message.type === 'open' && sender.tab) {\n\
             open(sender.tab.id, message.site, 'connect', message.locked).then(() => reply({}));\n\
             return true;\n\
           }\n\
           if (message.type === 'approved') {\n\
             chrome.tabs.sendMessage(message.tab, {type: message.step});\n\
             if (message.step === 'connect') open(message.tab, message.site, 'sign', false);\n\
             reply({});\n\
           }\n\
         });\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("content.js"),
        "const panelOrigin = new URL(chrome.runtime.getURL('')).origin;\n\
         const status = (text) => { document.getElementById('status').textContent = text; };\n\
         window.addEventListener('message', (event) => {\n\
           if (!event.data) return;\n\
           if (event.source === window && event.data.type === 'fixture-request')\n\
             chrome.runtime.sendMessage({type: 'open', site: event.data.site ?? location.hostname, locked: event.data.locked, reuse: event.data.reuse});\n\
           if (event.source === window && event.data.type === 'fixture-opener-request')\n\
             window.open(chrome.runtime.getURL('approve.html?site=' + location.hostname), '_blank', 'popup,width=360,height=600');\n\
           if (event.origin === panelOrigin && event.data.type === 'fixture-approved') status('Approved');\n\
         });\n\
         chrome.runtime.onMessage.addListener((message) => {\n\
           status(message.type === 'connect' ? 'Approved' : 'Signed');\n\
         });\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("approve.html"),
        "<!doctype html><title>Approve request</title><h1 id=heading>Approve request</h1>\
         <p id=site></p><div id=fields></div>\
         <button id=approve>Approve</button><button id=reveal>Show recovery phrase</button>\
         <button id=reveal-password>Ask for the password</button>\
         <script src=approve.js></script>",
    )
    .unwrap();
    std::fs::write(
        dir.join("approve.js"),
        format!(
            "const params = new URLSearchParams(location.search);\n\
             const step = params.get('step') || 'connect';\n\
             const site = params.get('site') || '';\n\
             if (step === 'sign') document.getElementById('heading').textContent = 'Sign request';\n\
             document.getElementById('site').textContent = 'Request from ' + site;\n\
             const revealPhrase = () => {{\n\
               document.getElementById('fields').innerHTML =\n\
                 '<label>Recovery phrase <textarea id=phrase></textarea></label>';\n\
               document.getElementById('phrase').value = '{PHRASE}';\n\
             }};\n\
             const reveal = () => {{\n\
               document.getElementById('fields').innerHTML =\n\
                 '<label>Password <input id=password type=password></label>' +\n\
                 '<label>Recovery phrase <textarea id=phrase></textarea></label>';\n\
               document.getElementById('password').setAttribute('value', '{PASSWORD}');\n\
               document.getElementById('password').value = '{PASSWORD}';\n\
               document.getElementById('phrase').value = '{PHRASE}';\n\
             }};\n\
             if (params.get('locked')) reveal();\n\
             document.getElementById('reveal-password').addEventListener('click', reveal);\n\
             chrome.runtime.onMessage.addListener((message) => {{\n\
               if (message.type !== 'show') return;\n\
               params.set('tab', message.tab);\n\
               document.getElementById('site').textContent = 'Request from ' + message.site;\n\
             }});\n\
             document.getElementById('reveal').addEventListener('click', revealPhrase);\n\
             document.getElementById('approve').addEventListener('click', () => {{\n\
               if (window.opener) {{\n\
                 window.opener.postMessage({{type: 'fixture-approved'}}, '*');\n\
                 window.close();\n\
                 return;\n\
               }}\n\
               chrome.runtime.sendMessage({{type: 'approved', tab: Number(params.get('tab')), step, site}})\n\
                 .then(() => window.close());\n\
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

    /// The request page on the `127.0.0.1` site.
    fn request_url(&self) -> String {
        self.site.url("/request")
    }

    /// The request page on the `localhost` site, served by the same server.
    fn localhost_url(&self, query: &str) -> String {
        format!(
            "{}{query}",
            self.request_url().replacen("127.0.0.1", "localhost", 1)
        )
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
    url: String,
}

impl<'a> Session<'a> {
    /// A session on the request page.
    async fn open(runtime: &'a RuntimeService, rig: &Rig, policy: ExecutionPolicy) -> Self {
        Self::open_at(runtime, &rig.request_url(), policy).await
    }

    /// A session on `url`.
    async fn open_at(runtime: &'a RuntimeService, url: &str, policy: ExecutionPolicy) -> Self {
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
            url: url.into(),
        };
        evidence(
            this.on(
                &this.page,
                PrimitiveCommand::Navigate(NavigateCommand {
                    url: url.into(),
                    wait_until: WaitUntil::Interactive,
                    timeout_ms: 10_000,
                }),
            )
            .await,
        );
        this
    }

    /// A session on the request page of the `localhost` site with `query`.
    /// Chrome moves the page there, as it resolves `localhost` itself.
    async fn open_on_localhost(
        runtime: &'a RuntimeService,
        rig: &Rig,
        query: &str,
        policy: ExecutionPolicy,
    ) -> Self {
        let url = format!("{}{query}", rig.request_url());
        let mut session = Self::open_at(runtime, &url, policy).await;
        // The press navigates the page, which can race the click's reply and
        // listings made while the page loads.
        let _ = session.click(&session.page, "#to-localhost").await;
        session.url = rig.localhost_url(query);
        for _ in 0..50 {
            let moved = session
                .on(&session.page, PrimitiveCommand::ListPages(ListPagesCommand))
                .await;
            if let CommandOutcome::Completed { evidence, .. } = moved {
                if evidence.iter().any(|item| matches!(item, Evidence::Pages { pages } if pages.len() == 1 && pages[0].url == session.url)) {
                    return session;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        panic!("the page never moved to {}", session.url);
    }

    async fn submit(&self, page: &PageId, command: RuntimeCommand) -> CommandOutcome {
        // Boxed: callers then hold a pointer instead of the runtime's whole
        // call chain, which in a debug build outgrows a test thread's stack.
        Box::pin(self.runtime.submit(CommandEnvelope {
            schema_version: CommandEnvelope::SCHEMA_VERSION,
            command_id: CommandId::new(),
            workflow_id: WorkflowId::new(),
            attempt_id: AttemptId::new(),
            session_id: self.id.clone(),
            page_id: Some(page.clone()),
            deadline: types::WireTimestamp::now() + Duration::from_secs(30),
            command,
        }))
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
        Box::pin(self.runtime.submit(envelope(command_id, command))).await
    }

    /// The approval window `selector` asks for.
    async fn window_from(&self, selector: &str) -> PageId {
        let popup = evidence(self.request_popup(selector).await)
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

    /// The approval window `request` returned.
    async fn approval_window(&self) -> PageId {
        self.window_from("#request").await
    }

    /// Why the window a request opens stays hidden from this session.
    async fn hidden_request(&self) -> String {
        let reason = match self.request().await {
            CommandOutcome::Failed { error, .. } | CommandOutcome::PolicyDenied { error, .. } => {
                assert_eq!(error.code, ErrorCode::PolicyDenied, "{error:?}");
                error.message
            }
            outcome => panic!("the window was not hidden: {outcome:?}"),
        };
        assert_eq!(self.page_urls().await, vec![self.url.clone()]);
        reason
    }

    async fn pages(&self) -> Vec<PageEvidence> {
        evidence(
            self.on(&self.page, PrimitiveCommand::ListPages(ListPagesCommand))
                .await,
        )
        .into_iter()
        .find_map(|item| match item {
            Evidence::Pages { pages } => Some(pages),
            _ => None,
        })
        .expect("page listing")
    }

    /// Why each listed extension window `page_list` leaves out is hidden.
    async fn hidden_windows(&self) -> Vec<String> {
        evidence(
            self.on(&self.page, PrimitiveCommand::ListPages(ListPagesCommand))
                .await,
        )
        .into_iter()
        .filter_map(|item| match item {
            Evidence::Configuration { name, value } if name == "hiddenExtensionWindow" => {
                Some(value)
            }
            _ => None,
        })
        .collect()
    }

    async fn page_urls(&self) -> Vec<String> {
        self.pages()
            .await
            .into_iter()
            .map(|page| page.url)
            .collect()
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

    async fn click(&self, page: &PageId, selector: &str) -> CommandOutcome {
        self.on(
            page,
            PrimitiveCommand::Click(ClickCommand {
                selector: selector.into(),
                target: None,
                boundary: false,
                expected_url: None,
                modifiers: Vec::new(),
            }),
        )
        .await
    }

    /// Presses Approve; the window closes itself, which can race the reply.
    async fn approve(&self, window: &PageId) {
        let pressed = self.click(window, "#approve").await;
        assert!(
            !matches!(pressed, CommandOutcome::PolicyDenied { .. }),
            "{pressed:?}"
        );
    }

    /// Waits for the request page to read `status`.
    async fn shows(&self, status: &str) -> bool {
        for _ in 0..50 {
            if self.snapshot(&self.page).await.contains(status) {
                return true;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        false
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
async fn a_window_naming_the_sessions_site_is_pressed_and_its_follow_up_appears() {
    let rig = Rig::start().await;
    let runtime = rig.runtime("runtime", &[EXTENSION_ID]).await;
    let session = Session::open(&runtime, &rig, opted_in()).await;

    let window = session.approval_window().await;
    assert_eq!(extension_pages(&session.page_urls().await), 1);
    assert!(session.snapshot(&window).await.contains("Approve request"));
    session.approve(&window).await;
    assert!(
        session.shows("Approved").await,
        "the page never saw the approval"
    );

    // The signature window opens on its own after the approval.
    let mut follow_up = None;
    for _ in 0..50 {
        follow_up = session
            .pages()
            .await
            .into_iter()
            .find(|page| page.url.contains("step=sign"))
            .map(|page| page.page_id);
        if follow_up.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let follow_up = follow_up.expect("page_list never showed the follow-up window");
    assert!(session.snapshot(&follow_up).await.contains("Sign request"));
    session.approve(&follow_up).await;
    assert!(
        session.shows("Signed").await,
        "the page never saw the signature"
    );
    assert_eq!(session.page_urls().await, vec![rig.request_url()]);
}

#[tokio::test]
#[ignore = "requires Chrome for Testing"]
async fn a_window_with_an_opener_is_pressed_and_the_session_returns_to_its_page() {
    let rig = Rig::start().await;
    let runtime = rig.runtime("runtime", &[EXTENSION_ID]).await;
    let session = Session::open(&runtime, &rig, opted_in()).await;

    let window = session.window_from("#opener-request").await;
    assert_eq!(extension_pages(&session.page_urls().await), 1);
    session.approve(&window).await;
    assert!(
        session.shows("Approved").await,
        "the page never saw the approval"
    );
    assert_eq!(session.page_urls().await, vec![rig.request_url()]);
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
        assert_eq!(session.page_urls().await, vec![rig.request_url()], "{name}");
    }
}

#[tokio::test]
#[ignore = "requires Chrome for Testing"]
async fn a_listed_window_appears_for_an_opted_in_session() {
    let rig = Rig::start().await;
    let runtime = rig.runtime("listed-and-opted-in", &[EXTENSION_ID]).await;
    let session = Session::open(&runtime, &rig, opted_in()).await;
    session.approval_window().await;
    assert_eq!(extension_pages(&session.page_urls().await), 1);
}

#[tokio::test]
#[ignore = "requires Chrome for Testing"]
async fn a_bound_window_keeps_its_session_when_another_opens_its_site() {
    let rig = Rig::start().await;
    let runtime = rig.runtime("runtime", &[EXTENSION_ID]).await;
    let asking = Session::open(&runtime, &rig, opted_in()).await;
    asking.approval_window().await;

    let other = Session::open(&runtime, &rig, opted_in()).await;
    assert_eq!(other.page_urls().await, vec![rig.request_url()]);
    assert_eq!(extension_pages(&asking.page_urls().await), 1);
}

#[tokio::test]
#[ignore = "requires Chrome for Testing"]
async fn a_window_naming_another_sessions_site_stays_hidden() {
    let rig = Rig::start().await;
    let runtime = rig.runtime("runtime", &[EXTENSION_ID]).await;
    let _owner = Session::open(&runtime, &rig, opted_in()).await;
    let asking = Session::open_on_localhost(&runtime, &rig, "?site=127.0.0.1", opted_in()).await;
    let reason = asking.hidden_request().await;
    assert!(
        reason.contains("names 127.0.0.1, a site this session has no page on"),
        "{reason}"
    );
    assert_eq!(asking.hidden_windows().await, vec![reason]);
}

#[tokio::test]
#[ignore = "requires Chrome for Testing"]
async fn a_window_naming_a_site_open_in_two_tabs_stays_hidden() {
    let rig = Rig::start().await;
    let runtime = rig.runtime("runtime", &[EXTENSION_ID]).await;
    let asking = Session::open(&runtime, &rig, opted_in()).await;
    let other = Session::open(&runtime, &rig, opted_in()).await;
    let reason = asking.hidden_request().await;
    assert!(
        reason.contains("names 127.0.0.1, which is open in 2 tabs"),
        "{reason}"
    );
    assert_eq!(asking.hidden_windows().await, vec![reason]);
    assert_eq!(other.page_urls().await, vec![rig.request_url()]);
}

#[tokio::test]
#[ignore = "requires Chrome for Testing"]
async fn a_window_naming_two_open_sites_stays_hidden() {
    let rig = Rig::start().await;
    let runtime = rig.runtime("runtime", &[EXTENSION_ID]).await;
    let other = Session::open(&runtime, &rig, opted_in()).await;
    let asking =
        Session::open_on_localhost(&runtime, &rig, "?site=localhost+and+127.0.0.1", opted_in())
            .await;
    let reason = asking.hidden_request().await;
    assert!(
        reason.contains("names several open sites: 127.0.0.1, localhost"),
        "{reason}"
    );
    assert_eq!(asking.hidden_windows().await, vec![reason]);
    assert_eq!(other.page_urls().await, vec![rig.request_url()]);
}

#[tokio::test]
#[ignore = "requires Chrome for Testing"]
async fn a_window_naming_no_site_or_locked_stays_hidden() {
    let rig = Rig::start().await;
    let runtime = rig.runtime("runtime", &[EXTENSION_ID]).await;
    let unnamed = Session::open_at(
        &runtime,
        &format!("{}?site=", rig.request_url()),
        opted_in(),
    )
    .await;
    let reason = unnamed.hidden_request().await;
    assert!(reason.contains("names no site"), "{reason}");
    assert_eq!(unnamed.hidden_windows().await, vec![reason]);

    let locked = Session::open_on_localhost(&runtime, &rig, "?locked", opted_in()).await;
    let reason = locked.hidden_request().await;
    assert!(reason.contains("locked"), "{reason}");
    let hidden = locked.hidden_windows().await;
    assert_eq!(hidden.len(), 2, "{hidden:?}");
    assert!(hidden.contains(&reason), "{hidden:?}");
}

#[tokio::test]
#[ignore = "requires Chrome for Testing"]
async fn a_window_open_before_the_runtime_attached_stays_hidden() {
    let rig = Rig::start().await;
    let earlier = rig.runtime("earlier", &[EXTENSION_ID]).await;
    // The window names a site no tab is on yet, so nobody takes it.
    let asking = Session::open_on_localhost(&earlier, &rig, "?site=127.0.0.1", opted_in()).await;
    asking.hidden_request().await;

    let later = rig.runtime("later", &[EXTENSION_ID]).await;
    let session = Session::open(&later, &rig, opted_in()).await;
    assert_eq!(session.page_urls().await, vec![rig.request_url()]);
    let hidden = session.hidden_windows().await;
    assert_eq!(hidden.len(), 1, "{hidden:?}");
    assert!(
        hidden[0].contains("already open before this runtime")
            && hidden[0].contains("it names 127.0.0.1"),
        "{hidden:?}"
    );
}

#[tokio::test]
#[ignore = "requires Chrome for Testing"]
async fn a_request_shown_in_a_window_open_before_the_attach_says_why_it_is_hidden() {
    let rig = Rig::start().await;
    let earlier = rig.runtime("earlier", &[EXTENSION_ID]).await;
    let asking = Session::open_on_localhost(&earlier, &rig, "?site=127.0.0.1", opted_in()).await;
    asking.hidden_request().await;

    // The extension shows the next request in that window and opens none.
    let later = rig.runtime("later", &[EXTENSION_ID]).await;
    let session =
        Session::open_at(&later, &format!("{}?reuse", rig.request_url()), opted_in()).await;
    let reason = session.hidden_request().await;
    assert!(
        reason.contains("no new window opened")
            && reason.contains("already open before this runtime")
            && reason.contains("it names 127.0.0.1"),
        "{reason}"
    );
    let hidden = session.hidden_windows().await;
    assert_eq!(hidden.len(), 1, "{hidden:?}");
    assert!(reason.ends_with(&hidden[0]), "{reason} / {hidden:?}");
}

#[tokio::test]
#[ignore = "requires Chrome for Testing"]
async fn a_popup_timeout_reports_an_open_window_still_awaiting_confirmation() {
    let rig = Rig::start().await;
    let runtime = rig.runtime("runtime", &[EXTENSION_ID]).await;
    let asking = Session::open_on_localhost(&runtime, &rig, "?site=127.0.0.1", opted_in()).await;
    asking.hidden_request().await;

    let session = Session::open_at(
        &runtime,
        &format!("{}?reuse", rig.request_url()),
        opted_in(),
    )
    .await;
    let error = match session.request().await {
        CommandOutcome::Failed { error, .. } | CommandOutcome::PolicyDenied { error, .. } => error,
        outcome => panic!("expected a hidden window, got {outcome:?}"),
    };
    assert_eq!(error.code, ErrorCode::PolicyDenied, "{error:?}");
    assert!(
        error.message.contains("no new window opened")
            && error
                .message
                .contains("waiting for its tab to be confirmed"),
        "{error:?}"
    );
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
    // The window shows its recovery phrase only after a press.
    evidence(session.click(&window, "#reveal").await);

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
                    fields: vec![field("phrase", "Recovery phrase", ExtractValueKind::Text)],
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

    // Once the window asks for a password it is locked: nothing reads or types.
    evidence(session.click(&window, "#reveal-password").await);
    let typed = session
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
        .await;
    let read = session
        .on(
            &window,
            PrimitiveCommand::Inspect(InspectCommand {
                selector: None,
                target: None,
                include_html: true,
            }),
        )
        .await;
    for outcome in [typed, read] {
        match outcome {
            CommandOutcome::Failed { error, .. } | CommandOutcome::PolicyDenied { error, .. } => {
                assert_eq!(error.code, ErrorCode::PolicyDenied, "{error:?}");
                assert!(error.message.contains("locked"), "{}", error.message);
            }
            outcome => panic!("the locked window was not refused: {outcome:?}"),
        }
    }
}
