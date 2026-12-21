use std::sync::Arc;

use config::{AppConfig, BrowserConfig, HttpConfig, ServerConfig, StorageConfig};
use jiff::SignedDuration as Duration;
use sdk_core::RuntimeService;
use types::{
    AttemptId, CommandEnvelope, CommandId, CommandOutcome, CreateSessionRequest,
    DownloadUrlCommand, Evidence, ExecutionPath, NavigateCommand, OpenPageRequest, PageId,
    PrimitiveCommand, RuntimeCommand, SessionId, WaitUntil, WorkflowId,
};

fn config(root: &tempfile::TempDir) -> AppConfig {
    AppConfig {
        cdp: config::CdpConfig::default(),
        mcp: config::McpConfig::default(),
        credentials: Vec::new(),
        server: ServerConfig {
            host: "127.0.0.1".into(),
            port: 0,
            shutdown_timeout_ms: 10_000,
        },
        browser: BrowserConfig {
            executable: None,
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
        http: HttpConfig {
            allow_loopback: true,
            max_concurrent_requests: 4,
            request_timeout_ms: 5_000,
            ..HttpConfig::default()
        },
        interface: config::InterfaceConfig::default(),
        observability: config::ObservabilityConfig::default(),
        vision: config::VisionConfig::default(),
        context: Default::default(),
        nodes: Default::default(),
    }
}

fn envelope(session: &SessionId, page: &PageId, command: PrimitiveCommand) -> CommandEnvelope {
    CommandEnvelope {
        schema_version: CommandEnvelope::SCHEMA_VERSION,
        command_id: CommandId::new(),
        workflow_id: WorkflowId::new(),
        attempt_id: AttemptId::new(),
        session_id: session.clone(),
        page_id: Some(page.clone()),
        // The real bound on this test. The runtime refuses a command whose
        // deadline has elapsed, so a `Completed` outcome proves the work fit
        // inside it. Sized for a loaded machine, not for a quiet one.
        deadline: types::WireTimestamp::now() + Duration::from_secs(120),
        command: RuntimeCommand::Primitive(command),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn eight_downloads_complete_with_a_peak_of_four_and_no_browser_dispatch() {
    let site = test_site::spawn().await;
    let root = tempfile::tempdir().unwrap();
    let runtime = Arc::new(RuntimeService::build(&config(&root)).await.unwrap());
    let slow_url = format!("{}/slow", site.base_url());
    let mut pages = Vec::new();
    for index in 0..8 {
        let session = runtime
            .create_session(CreateSessionRequest {
                profile: format!("capacity-{index}"),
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
        let outcome = runtime
            .submit(envelope(
                &session.id,
                &page.id,
                PrimitiveCommand::Navigate(NavigateCommand {
                    url: slow_url.clone(),
                    wait_until: WaitUntil::Interactive,
                    // Generous against a 100ms fixture. This bounds a hang; it
                    // is not a latency assertion, and a value close to the
                    // fixture's own delay would fail whenever the suite runs
                    // alongside other test binaries.
                    timeout_ms: 60_000,
                }),
            ))
            .await;
        assert!(matches!(outcome, CommandOutcome::Completed { .. }));
        pages.push((session.id, page.id));
    }

    site.reset_peak_requests();
    let mut tasks = Vec::new();
    for (session, page) in &pages {
        let runtime = runtime.clone();
        let session = session.clone();
        let page = page.clone();
        let url = slow_url.clone();
        tasks.push(tokio::spawn(async move {
            runtime
                .submit(envelope(
                    &session,
                    &page,
                    PrimitiveCommand::DownloadUrl(DownloadUrlCommand {
                        url,
                        expected_content_type: None,
                        max_bytes: 1024,
                        save_as: None,
                    }),
                ))
                .await
        }));
    }

    for task in tasks {
        let evidence = match task.await.unwrap() {
            CommandOutcome::Completed { evidence, .. } => evidence,
            outcome => panic!("direct runtime download failed: {outcome:?}"),
        };
        assert!(evidence.iter().any(|item| matches!(
            item,
            Evidence::ExecutionPath {
                path: ExecutionPath::DirectHttp,
                ..
            }
        )));
        assert!(!evidence.iter().any(|item| matches!(
            item,
            Evidence::ExecutionPath {
                path: ExecutionPath::Browser,
                ..
            }
        )));
    }
    assert_eq!(site.peak_requests(), 4);
}
