//! A key press through a real runtime and a real headless browser: focus
//! moves, controls change, and page key handlers run.

use std::path::PathBuf;

use config::{AppConfig, BrowserConfig, ServerConfig, StorageConfig};
use jiff::SignedDuration as Duration;
use sdk_core::RuntimeService;
use test_site::{FixtureSite, Route};
use types::{
    AttemptId, ClickModifier, CommandEnvelope, CommandId, CommandOutcome, CreateSessionRequest,
    DialogAction, Evidence, FocusedControl, HandleDialogCommand, InspectCommand, Key,
    NavigateCommand, OpenPageRequest, PressKeyCommand, PrimitiveCommand, RuntimeCommand,
    TargetSpec, WaitUntil, WorkflowId,
};

const KEYS: &str = r#"<!doctype html><title>Keys</title>
<main><h1>Keys</h1>
<label for="first">First name</label><input id="first">
<label for="last">Last name</label><input id="last">
<label for="email">Email</label><input id="email">
<fieldset><legend>Plan</legend>
<label><input type="radio" name="plan" value="free" checked> Free</label>
<label><input type="radio" name="plan" value="team"> Team</label>
</fieldset>
<button id="delete">Delete</button>
<p id="log"></p>
<script>
const log = (entry) => { document.getElementById("log").textContent = entry; };
document.getElementById("first").addEventListener("input", (event) => {
  log("first:" + event.target.value);
});
for (const radio of document.querySelectorAll("input[name=plan]"))
  radio.addEventListener("change", (event) => log("plan:" + event.target.value));
document.getElementById("delete").addEventListener("click", () => {
  log("deleted:" + confirm("Delete?"));
});
document.addEventListener("keydown", (event) => {
  if (event.key === "Escape") log("panel:closed");
  if (event.key === "k" && event.ctrlKey) {
    event.preventDefault();
    log("palette:open");
  }
});
</script></main>"#;

fn chrome_executable() -> PathBuf {
    std::env::var("BOBBY_CHROME_EXECUTABLE")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            PathBuf::from("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome")
        })
}

fn target(role: &str, name: &str) -> Option<TargetSpec> {
    Some(TargetSpec {
        role: Some(role.into()),
        accessible_name: Some(name.into()),
        ..TargetSpec::default()
    })
}

fn press(key: &str, modifiers: Vec<ClickModifier>, target: Option<TargetSpec>) -> PrimitiveCommand {
    PrimitiveCommand::PressKey(PressKeyCommand {
        key: Key::parse(key).unwrap(),
        modifiers,
        target,
    })
}

fn completed(outcome: CommandOutcome) -> Vec<Evidence> {
    match outcome {
        CommandOutcome::Completed { evidence, .. } => evidence,
        other => panic!("command did not complete: {other:?}"),
    }
}

fn key_press(evidence: &[Evidence]) -> (&str, &[ClickModifier], Option<&FocusedControl>) {
    evidence
        .iter()
        .find_map(|item| match item {
            Evidence::KeyPress {
                key,
                modifiers,
                focused,
            } => Some((key.as_str(), modifiers.as_slice(), focused.as_ref())),
            _ => None,
        })
        .expect("a completed key press carries keyPress evidence")
}

fn focused_name(evidence: &[Evidence]) -> Option<&str> {
    key_press(evidence)
        .2
        .and_then(|focused| focused.name.as_deref())
}

fn inspected_text(evidence: &[Evidence]) -> &str {
    evidence
        .iter()
        .find_map(|item| match item {
            Evidence::Inspection { text, .. } => Some(text.trim()),
            _ => None,
        })
        .expect("an inspection carries text")
}

#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn keys_move_focus_change_controls_and_reach_page_handlers() {
    let server = FixtureSite::spawn(vec![("/keys", Route::Html(KEYS.into()))]).await;
    let root = tempfile::tempdir().unwrap();
    let config = AppConfig {
        cdp: config::CdpConfig::default(),
        mcp: config::McpConfig::default(),
        credentials: Vec::new(),
        http: config::HttpConfig {
            allow_loopback: true,
            ..config::HttpConfig::default()
        },
        server: ServerConfig {
            host: "127.0.0.1".into(),
            port: 0,
            shutdown_timeout_ms: 10_000,
        },
        browser: BrowserConfig {
            executable: Some(chrome_executable()),
            profiles_dir: root.path().join("profiles"),
            headless: true,
            max_active: 8,
            upload_roots: vec![root.path().join("uploads")],
            downloads_dir: root.path().join("downloads"),
            artifacts_dir: root.path().join("artifacts"),
            max_artifact_bytes: 8 * 1024 * 1024,
            max_screenshot_dimension: 16_384,
            max_js_result_bytes: 64 * 1024,
            max_js_timeout_ms: 30_000,
        },
        storage: StorageConfig {
            journal_path: root.path().join("commands.jsonl"),
            checkpoints_dir: root.path().join("checkpoints"),
            authority_path: root.path().join("authority.json"),
            scheduler_journal_path: root.path().join("scheduler-jobs.jsonl"),
            journal_key_path: None,
        },
        interface: config::InterfaceConfig::default(),
        observability: config::ObservabilityConfig::default(),
        vision: config::VisionConfig::default(),
        context: Default::default(),
        nodes: Default::default(),
    };
    let runtime = RuntimeService::build(&config).await.unwrap();
    let session = runtime
        .create_session(CreateSessionRequest {
            profile: "press-key".into(),
            proxy: None,
            execution_policy: Default::default(),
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

    let submit = |command: PrimitiveCommand| {
        runtime.submit(CommandEnvelope {
            schema_version: CommandEnvelope::SCHEMA_VERSION,
            command_id: CommandId::new(),
            workflow_id: WorkflowId::new(),
            attempt_id: AttemptId::new(),
            session_id: session.id.clone(),
            page_id: Some(page.id.clone()),
            deadline: types::WireTimestamp::now() + Duration::from_secs(30),
            command: RuntimeCommand::Primitive(command),
        })
    };
    let read_log = || {
        submit(PrimitiveCommand::Inspect(InspectCommand {
            selector: Some("#log".into()),
            target: None,
            include_html: false,
        }))
    };

    completed(
        submit(PrimitiveCommand::Navigate(NavigateCommand {
            url: server.url("/keys"),
            wait_until: WaitUntil::Interactive,
            timeout_ms: 30_000,
        }))
        .await,
    );

    let evidence = completed(submit(press("Tab", vec![], target("textbox", "First name"))).await);
    let (key, modifiers, focused) = key_press(&evidence);
    assert_eq!(key, "Tab");
    assert!(modifiers.is_empty());
    let focused = focused.expect("Tab leaves a control focused");
    assert_eq!(focused.role.as_deref(), Some("textbox"));
    assert_eq!(focused.name.as_deref(), Some("Last name"));

    let evidence = completed(submit(press("Tab", vec![], None)).await);
    assert_eq!(focused_name(&evidence), Some("Email"));

    let evidence = completed(submit(press("Tab", vec![ClickModifier::Shift], None)).await);
    assert_eq!(key_press(&evidence).1, [ClickModifier::Shift]);
    assert_eq!(focused_name(&evidence), Some("Last name"));

    completed(submit(press("a", vec![], target("textbox", "First name"))).await);
    assert_eq!(inspected_text(&completed(read_log().await)), "first:a");

    completed(submit(press("ArrowDown", vec![], target("radio", "Free"))).await);
    assert_eq!(inspected_text(&completed(read_log().await)), "plan:team");

    completed(submit(press("k", vec![ClickModifier::Ctrl], None)).await);
    assert_eq!(inspected_text(&completed(read_log().await)), "palette:open");

    completed(submit(press("Escape", vec![], None)).await);
    assert_eq!(inspected_text(&completed(read_log().await)), "panel:closed");

    let evidence = completed(submit(press("Enter", vec![], target("button", "Delete"))).await);
    let (key, _, focused) = key_press(&evidence);
    assert_eq!(key, "Enter");
    assert!(focused.is_none(), "an open dialog blocks the focus read");
    assert!(
        evidence.iter().any(|item| matches!(
            item,
            Evidence::Configuration { name, value }
                if name == "dialogOpened" && value == "confirm: Delete?"
        )),
        "{evidence:?}"
    );
    completed(
        submit(PrimitiveCommand::HandleDialog(HandleDialogCommand {
            action: DialogAction::Accept,
            timeout_ms: None,
        }))
        .await,
    );
    assert_eq!(inspected_text(&completed(read_log().await)), "deleted:true");

    runtime.sessions.delete(&session.id).await.unwrap();
}
