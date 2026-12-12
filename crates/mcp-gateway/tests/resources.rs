#![cfg(unix)]

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use artifact_store::ArtifactStore;
use async_trait::async_trait;
use base64::Engine as _;
use interface_core::{
    ArtifactOwnershipLimits, ArtifactReader, AuthorityStore, EventStore, SessionOwnershipRegistry,
};
use jiff::SignedDuration as Duration;
use mcp_gateway::{ArtifactResources, Server};
use page_runtime::PageRuntime;
use sdk_core::{AuthenticatedRuntime, RuntimeService};
use serde_json::{json, Value};
use session_manager::SessionManager;
use sha2::{Digest, Sha256};
use types::{
    AttemptId, Capability, CaptureScreenshotCommand, ClickAndWaitForDownloadCommand, ClickCommand,
    ClosePageCommand, CommandEnvelope, CommandError, CommandId, ErrorLayer, Evidence,
    InspectCommand, ListPagesCommand, NavigateCommand, PageId, PrimitiveCommand, PrincipalId,
    RuntimeCommand, SessionId, TypeTextCommand, WorkerId, WorkflowId,
};
use uuid::uuid;
use worker_pool::{BrowserWorker, WorkerFactory, WorkerPool};
use workflow_journal::JsonlJournal;

const ONE_PIXEL_PNG: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 6, 0,
    0, 0, 31, 21, 196, 137,
];
const DOWNLOAD_BYTES: &[u8] = b"private fixture download";

struct ScreenshotWorker {
    id: WorkerId,
    profile: PathBuf,
    session_id: SessionId,
    artifacts: ArtifactStore,
    download_path: PathBuf,
    screenshot_count: usize,
    png: Arc<Vec<u8>>,
}

#[async_trait]
impl BrowserWorker for ScreenshotWorker {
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

    fn capture(&self) -> Option<&dyn worker_pool::CaptureEngine> {
        Some(self)
    }
}

#[async_trait]
impl worker_pool::TabsEngine for ScreenshotWorker {
    async fn open_page(&self, _: PageId) -> Result<(), CommandError> {
        Ok(())
    }

    async fn close_page_command(
        &self,
        command: &ClosePageCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        Ok(vec![Evidence::Page {
            page_id: command.page_id.clone(),
            url: "about:blank".to_owned(),
            title: "Fixture page".to_owned(),
        }])
    }

    async fn list_pages(&self, _: &ListPagesCommand) -> Result<Vec<Evidence>, CommandError> {
        Ok(vec![Evidence::Pages { pages: vec![] }])
    }
}

#[async_trait]
impl worker_pool::NavigationEngine for ScreenshotWorker {
    async fn navigate(
        &self,
        _: &PageId,
        command: &NavigateCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        if command.url.ends_with("/fail") {
            return Err(fixture_error("fixture navigation failed"));
        }
        if command.url.ends_with("/slow") {
            return Err(CommandError {
                code: types::ErrorCode::DeadlineExceeded,
                message: "navigation exceeded 30000ms during interactive readiness".to_owned(),
                layer: ErrorLayer::Driver,
                retryable: true,
            });
        }
        Ok(vec![Evidence::Navigation {
            url: command.url.clone(),
            title: "Fixture page".to_owned(),
        }])
    }
}

#[async_trait]
impl worker_pool::ObservationEngine for ScreenshotWorker {
    async fn inspect(&self, _: &PageId, _: &InspectCommand) -> Result<Vec<Evidence>, CommandError> {
        Ok(vec![])
    }
}

#[async_trait]
impl worker_pool::InputEngine for ScreenshotWorker {
    async fn click(&self, _: &PageId, _: &ClickCommand) -> Result<Vec<Evidence>, CommandError> {
        Ok(vec![])
    }

    async fn type_text(
        &self,
        _: &PageId,
        _: &TypeTextCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        Ok(vec![])
    }
}

#[async_trait]
impl worker_pool::EventsEngine for ScreenshotWorker {
    async fn click_and_wait_for_download(
        &self,
        _: &PageId,
        _: &ClickAndWaitForDownloadCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        Ok(vec![Evidence::Download {
            filename: "fixture.txt".to_owned(),
            path: self.download_path.to_string_lossy().into_owned(),
            bytes: DOWNLOAD_BYTES.len() as u64,
            sha256: hex::encode(Sha256::digest(DOWNLOAD_BYTES)),
            saved_to: None,
        }])
    }
}

#[async_trait]
impl worker_pool::CaptureEngine for ScreenshotWorker {
    async fn capture_screenshot(
        &self,
        page_id: &PageId,
        _: &CaptureScreenshotCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        let mut evidence = Vec::new();
        for _ in 0..self.screenshot_count {
            let record = self
                .artifacts
                .put_png(&self.session_id, page_id, &self.png)
                .await
                .map_err(|_| fixture_error("fixture artifact write failed"))?;
            evidence.push(Evidence::Screenshot {
                artifact_id: record.artifact_id,
                media_type: record.media_type,
                width: record.width,
                height: record.height,
                bytes: record.bytes,
                sha256: record.sha256,
                origin: Default::default(),
            });
        }
        Ok(evidence)
    }
}

struct ScreenshotFactory {
    profile: PathBuf,
    artifacts: ArtifactStore,
    downloads: PathBuf,
    screenshot_count: usize,
    png: Arc<Vec<u8>>,
}

#[async_trait]
impl WorkerFactory for ScreenshotFactory {
    async fn launch(&self, session_id: &SessionId) -> Result<Arc<dyn BrowserWorker>, CommandError> {
        let download_dir = self.downloads.join(session_id.0.to_string());
        tokio::fs::create_dir_all(&download_dir)
            .await
            .map_err(|_| fixture_error("fixture download directory failed"))?;
        let download_path = download_dir.join("fixture.txt");
        tokio::fs::write(&download_path, DOWNLOAD_BYTES)
            .await
            .map_err(|_| fixture_error("fixture download write failed"))?;
        Ok(Arc::new(ScreenshotWorker {
            id: WorkerId::new(),
            profile: self.profile.clone(),
            session_id: session_id.clone(),
            artifacts: self.artifacts.clone(),
            download_path,
            screenshot_count: self.screenshot_count,
            png: Arc::clone(&self.png),
        }))
    }
}

async fn fixture() -> (Server, tempfile::TempDir) {
    fixture_with(1, 8).await
}

async fn fixture_with(
    screenshot_count: usize,
    catalog_entries: usize,
) -> (Server, tempfile::TempDir) {
    let (server, root, _) = fixture_capturing(
        screenshot_count,
        catalog_entries,
        ONE_PIXEL_PNG.to_vec(),
        4096,
        true,
    )
    .await;
    (server, root)
}

/// `max_bytes` bounds one artifact; the store, reader and imports share it.
async fn fixture_capturing(
    screenshot_count: usize,
    catalog_entries: usize,
    png: Vec<u8>,
    max_bytes: usize,
    allow_file_download: bool,
) -> (Server, tempfile::TempDir, ArtifactResources) {
    let root = tempfile::tempdir().unwrap();
    let artifacts = ArtifactStore::new(root.path().join("artifacts"), max_bytes, 4096);
    let journal = Arc::new(
        JsonlJournal::open(root.path().join("journal.jsonl"))
            .await
            .unwrap(),
    );
    let workers = Arc::new(WorkerPool::new(
        1,
        Arc::new(ScreenshotFactory {
            profile: root.path().join("profile"),
            artifacts: artifacts.clone(),
            downloads: root.path().join("downloads"),
            screenshot_count,
            png: Arc::new(png),
        }),
    ));
    let runtime = RuntimeService::new(
        SessionManager::new(workers.clone()),
        PageRuntime::new(journal, workers),
    );
    let authority = AuthorityStore::with_capacity(1);
    let mut capabilities = vec![
        Capability::SessionRead,
        Capability::SessionWrite,
        Capability::PageWrite,
        Capability::BrowserMutate,
        Capability::ArtifactRead,
        Capability::ArtifactCapture,
    ];
    if allow_file_download {
        capabilities.push(Capability::FileDownload);
    }
    let token = authority
        .issue(
            PrincipalId::from_uuid(uuid!("10000000-0000-0000-0000-000000000026")),
            capabilities,
            types::WireTimestamp::now() + Duration::from_hours(1),
        )
        .await
        .unwrap();
    let handle = authority.verify(&token.expose_once()).await.unwrap();
    let (ownership, recorder) = SessionOwnershipRegistry::bounded(4);
    let reader = ArtifactReader::new(
        artifacts.clone(),
        ownership,
        max_bytes,
        ArtifactOwnershipLimits {
            max_records: catalog_entries.max(8),
            max_bytes: (32 * 1024).max(max_bytes as u64),
        },
    )
    .unwrap();
    let authenticated = Arc::new(AuthenticatedRuntime::with_session_ownership(
        runtime, handle, recorder,
    ));
    let resources = ArtifactResources::production(
        reader,
        artifacts,
        root.path().join("downloads"),
        4096,
        catalog_entries,
    );
    let server = Server::production(authenticated, EventStore::new(8), resources.clone());
    initialize(&server).await;
    (server, root, resources)
}

fn fixture_error(message: &str) -> CommandError {
    CommandError {
        code: types::ErrorCode::BrowserCommandFailed,
        message: message.to_owned(),
        layer: ErrorLayer::Driver,
        retryable: false,
    }
}

async fn initialize(server: &Server) {
    server
        .handle_message(request(
            1,
            "initialize",
            json!({
                "protocolVersion":"2025-11-25", "capabilities":{},
                "clientInfo":{"name":"test","version":"1"}
            }),
        ))
        .await;
    server
        .handle_message(json!({
            "jsonrpc":"2.0","method":"notifications/initialized","params":{}
        }))
        .await;
}

fn request(id: u64, method: &str, params: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
}

async fn create_session_page(server: &Server) -> (SessionId, PageId) {
    let session_id = create_session(server).await;
    let page = server
        .handle_message(request(
            3,
            "tools/call",
            json!({
                "name":"page_open","arguments":{"sessionId":session_id}
            }),
        ))
        .await
        .unwrap();
    let page_id: PageId =
        serde_json::from_value(page["result"]["structuredContent"]["id"].clone()).unwrap();
    (session_id, page_id)
}

#[tokio::test]
async fn download_tool_advertises_the_downloads_root_save_as_lands_in() {
    let (server, root) = fixture().await;
    server
        .handle_message(request(
            1,
            "tools/call",
            json!({"name":"toolset_select","arguments":{"toolset":"act"}}),
        ))
        .await
        .expect("toolset_select response");
    let listed = server
        .handle_message(request(2, "tools/list", json!({})))
        .await
        .expect("tools/list response");
    let download = listed["result"]["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .find(|tool| tool["name"] == "download_url")
        .expect("download_url is advertised");
    let save_as = download["inputSchema"]["properties"]["saveAs"]["description"]
        .as_str()
        .unwrap_or_default();
    let downloads = root.path().join("downloads");
    assert!(
        save_as.contains(downloads.to_string_lossy().as_ref()),
        "saveAs must name the downloads root it resolves against: {download}"
    );
}

#[tokio::test]
async fn download_tool_advertises_the_runtime_configured_byte_limit() {
    let (server, _root) = fixture().await;
    // `download_url` is outside the default `explore` catalog; it is still
    // callable, and advertised in `act`.
    server
        .handle_message(request(
            1,
            "tools/call",
            json!({"name":"toolset_select","arguments":{"toolset":"act"}}),
        ))
        .await
        .expect("toolset_select response");
    let listed = server
        .handle_message(request(2, "tools/list", json!({})))
        .await
        .expect("tools/list response");
    let download = listed["result"]["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .find(|tool| tool["name"] == "download_url")
        .expect("download_url is advertised");

    // `maxBytes` is declared once, in the schema's own top-level `properties`;
    // it applies under both oneOf scope branches without being restated in
    // either (see `apply_workflow_scope_advertisement`).
    assert_eq!(
        download["inputSchema"]["properties"]["maxBytes"]["maximum"],
        4096
    );
    assert!(
        download["description"]
            .as_str()
            .expect("description")
            .contains("advertised maximum"),
        "description must direct agents to the configured schema limit: {download}"
    );
}

async fn create_session(server: &Server) -> SessionId {
    let session = server
        .handle_message(request(
            2,
            "tools/call",
            json!({
                "name":"session_create","arguments":{"profile":"fixture"}
            }),
        ))
        .await
        .unwrap();
    serde_json::from_value(session["result"]["structuredContent"]["id"].clone()).unwrap()
}

#[tokio::test]
async fn page_open_accepts_a_url_and_returns_the_navigation_outcome() {
    let (server, _root) = fixture().await;
    let session_id = create_session(&server).await;

    let response = server
        .handle_message(request(
            3,
            "tools/call",
            json!({
                "name":"page_open","arguments":{
                    "sessionId":session_id,
                    "url":"https://example.test/jobs"
                }
            }),
        ))
        .await
        .unwrap();

    assert!(response.get("error").is_none(), "{response}");
    assert!(response["result"]["structuredContent"]["id"].is_string());
    assert_eq!(
        response["result"]["structuredContent"]["navigationOutcome"]["status"],
        json!("completed")
    );
    assert_eq!(
        response["result"]["structuredContent"]["navigationOutcome"]["evidence"][0]["url"],
        json!("https://example.test/jobs")
    );
    assert_eq!(
        response["result"]["structuredContent"]["url"],
        json!("https://example.test/jobs"),
        "page url must reflect the completed navigation, not the pre-navigation open: {response}"
    );
    assert_eq!(
        response["result"]["structuredContent"]["ready_state"],
        json!("interactive"),
        "page ready_state must reflect the completed navigation: {response}"
    );
}

#[tokio::test]
async fn page_open_closes_the_new_page_when_initial_navigation_fails() {
    let (server, _root) = fixture().await;
    let session_id = create_session(&server).await;

    let response = server
        .handle_message(request(
            3,
            "tools/call",
            json!({
                "name":"page_open","arguments":{
                    "sessionId":session_id,
                    "url":"https://example.test/fail"
                }
            }),
        ))
        .await
        .unwrap();

    assert!(response.get("error").is_none(), "{response}");
    assert_eq!(
        response["result"]["structuredContent"]["navigationOutcome"]["status"],
        json!("failed")
    );
    assert_eq!(
        response["result"]["structuredContent"]["cleanupOutcome"]["status"],
        json!("completed")
    );
    assert_eq!(
        response["result"]["structuredContent"]["pageClosed"],
        json!(true)
    );
}

#[tokio::test]
async fn page_open_keeps_the_new_page_when_initial_navigation_runs_out_of_time() {
    let (server, _root) = fixture().await;
    let session_id = create_session(&server).await;

    let response = server
        .handle_message(request(
            3,
            "tools/call",
            json!({
                "name":"page_open","arguments":{
                    "sessionId":session_id,
                    "url":"https://example.test/slow"
                }
            }),
        ))
        .await
        .unwrap();

    assert!(response.get("error").is_none(), "{response}");
    let content = &response["result"]["structuredContent"];
    assert_eq!(
        content["navigationOutcome"]["status"],
        json!("retryableFailure")
    );
    assert_eq!(
        content["navigationOutcome"]["error"]["code"],
        json!("deadlineExceeded")
    );
    assert!(content.get("cleanupOutcome").is_none(), "{response}");
    assert!(content.get("pageClosed").is_none(), "{response}");

    let captured = server
        .handle_message(request(
            4,
            "tools/call",
            json!({
                "name":"screenshot","arguments":{
                    "sessionId":session_id,
                    "pageId":content["id"].clone()
                }
            }),
        ))
        .await
        .unwrap();
    assert!(captured.get("error").is_none(), "{captured}");
    assert_ne!(captured["result"]["isError"], json!(true), "{captured}");
}

#[tokio::test]
async fn command_execute_list_pages_succeeds_without_a_page_id() {
    let (server, _root) = fixture().await;
    let session_id = create_session(&server).await;

    let response = server
        .handle_message(request(
            3,
            "tools/call",
            json!({
                "name":"command_execute","arguments":{"envelope":{
                    "schemaVersion":2,
                    "commandId":"10000000-0000-0000-0000-000000000121",
                    "workflowId":"10000000-0000-0000-0000-000000000122",
                    "attemptId":"10000000-0000-0000-0000-000000000123",
                    "sessionId":session_id,
                    "pageId":null,
                    "deadline":(types::WireTimestamp::now() + Duration::from_secs(270)).rfc3339(),
                    "command":{"kind":"primitive","input":{"kind":"listPages","input":null}}
                }}
            }),
        ))
        .await
        .unwrap();

    assert!(response.get("error").is_none(), "{response}");
    assert_eq!(
        response["result"]["structuredContent"]["status"],
        json!("completed"),
        "{response}"
    );
    assert_eq!(
        response["result"]["structuredContent"]["evidence"][0]["kind"],
        json!("pages")
    );
}

async fn execute_screenshot(server: &Server, structured_only: bool) -> Value {
    let (session_id, page_id) = create_session_page(server).await;
    let envelope = CommandEnvelope {
        schema_version: CommandEnvelope::SCHEMA_VERSION,
        command_id: CommandId::new(),
        workflow_id: WorkflowId::new(),
        attempt_id: AttemptId::new(),
        session_id,
        page_id: Some(page_id),
        deadline: types::WireTimestamp::now() + Duration::from_secs(30),
        command: RuntimeCommand::Primitive(PrimitiveCommand::CaptureScreenshot(
            CaptureScreenshotCommand {
                mode: types::ScreenshotMode::Viewport,
                max_edge: None,
            },
        )),
    };
    server
        .handle_message(request(
            4,
            "tools/call",
            json!({
                "name":"command_execute","arguments":{"envelope":envelope},
                "_meta":{"cavi-ai.xyz/structuredOnly":structured_only}
            }),
        ))
        .await
        .unwrap()
}

async fn capture(server: &Server) -> String {
    let captured = execute_screenshot(server, false).await;
    let link = captured["result"]["content"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["type"] == "resource_link")
        .expect("production registration emits a resource link");
    link["uri"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn screenshot_result_includes_the_verified_image() {
    let (server, _root) = fixture().await;
    let captured = execute_screenshot(&server, false).await;
    let image = captured["result"]["content"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["type"] == "image")
        .unwrap_or_else(|| panic!("screenshot response had no image: {captured}"));
    assert_eq!(image["mimeType"], "image/png");
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(image["data"].as_str().unwrap())
        .unwrap();
    assert_eq!(bytes, ONE_PIXEL_PNG);
}

#[tokio::test]
async fn screenshot_save_as_requires_file_download_but_plain_capture_does_not() {
    let (server, root, _) = fixture_capturing(1, 8, ONE_PIXEL_PNG.to_vec(), 4096, false).await;
    let (session_id, page_id) = create_session_page(&server).await;
    let args = json!({"sessionId": session_id, "pageId": page_id});
    let capture = server
        .handle_message(request(
            4,
            "tools/call",
            json!({"name": "screenshot", "arguments": args}),
        ))
        .await
        .unwrap();
    assert_eq!(
        capture["result"]["structuredContent"]["status"], "completed",
        "{capture}"
    );

    let mut export_args = args;
    export_args["saveAs"] = json!("capture.png");
    let denied = server
        .handle_message(request(
            5,
            "tools/call",
            json!({"name": "screenshot", "arguments": export_args}),
        ))
        .await
        .unwrap();
    let error = &denied["error"]["data"]["interfaceError"];
    assert_eq!(error["code"], "missingCapability", "{denied}");
    assert_eq!(error["requiredCapability"], "file:download", "{denied}");
    assert!(!root.path().join("downloads/capture.png").exists());
}

/// A screenshot too large to inline still returns an image: a downscaled
/// preview under the inline limit whose scale the result names, beside the
/// link to the full-size artifact.
#[tokio::test]
async fn an_oversized_screenshot_inlines_a_downscaled_preview() {
    let (width, height) = (1000u32, 3000u32);
    let mut state = 0x2545_f491_u32;
    let pixels: Vec<u8> = (0..width * height * 3)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state as u8
        })
        .collect();
    let mut full = Vec::new();
    let mut encoder = png::Encoder::new(&mut full, width, height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().unwrap();
    writer.write_image_data(&pixels).unwrap();
    writer.finish().unwrap();
    let inline_limit = 768 * 1024;
    assert!(full.len() * 4 / 3 > inline_limit);

    let (server, _root, _) = fixture_capturing(1, 8, full, 16 * 1024 * 1024, true).await;
    let captured = execute_screenshot(&server, true).await;
    let content = captured["result"]["content"].as_array().unwrap();
    let image = content
        .iter()
        .find(|item| item["type"] == "image")
        .unwrap_or_else(|| panic!("oversized screenshot had no inline image: {captured}"));
    assert_eq!(image["mimeType"], "image/png");
    let data = image["data"].as_str().unwrap();
    assert!(data.len() <= inline_limit, "{}", data.len());
    let preview = base64::engine::general_purpose::STANDARD
        .decode(data)
        .unwrap();
    let reader = png::Decoder::new(std::io::Cursor::new(preview))
        .read_info()
        .unwrap();
    let (preview_width, preview_height) = (reader.info().width, reader.info().height);
    let factor = width / preview_width;
    assert!(factor >= 2, "{preview_width}x{preview_height}");
    assert_eq!(preview_height, height / factor);
    let scale = format!("1/{factor} scale ({preview_width}x{preview_height})");
    assert_eq!(
        content.iter().filter(|item| item["type"] == "text").count(),
        1
    );
    assert!(
        content
            .iter()
            .any(|item| item["type"] == "text" && item["text"].as_str().unwrap().contains(&scale)),
        "the result must name the preview scale {scale}: {captured}"
    );
    assert!(content.iter().any(|item| item["type"] == "resource_link"));
}

/// Screenshots that together outgrow one frame inline only what fits; the
/// result still arrives, with a link to every screenshot.
#[tokio::test]
async fn screenshots_past_the_frame_limit_stay_links() {
    let (width, height) = (300u32, 500u32);
    let mut state = 0x9e37_79b9_u32;
    let pixels: Vec<u8> = (0..width * height * 3)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state as u8
        })
        .collect();
    let mut png = Vec::new();
    let mut encoder = png::Encoder::new(&mut png, width, height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().unwrap();
    writer.write_image_data(&pixels).unwrap();
    writer.finish().unwrap();
    assert!(png.len() * 4 / 3 <= 768 * 1024);
    assert!(3 * png.len() * 4 / 3 > mcp_gateway::protocol::MAX_FRAME_BYTES);

    let (server, _root, _) = fixture_capturing(3, 8, png, 16 * 1024 * 1024, true).await;
    let captured = execute_screenshot(&server, false).await;
    let frame = serde_json::to_vec(&captured).unwrap().len();
    assert!(
        frame <= mcp_gateway::protocol::MAX_FRAME_BYTES,
        "frame is {frame} bytes"
    );
    let content = captured["result"]["content"].as_array().unwrap();
    let count = |kind: &str| content.iter().filter(|item| item["type"] == kind).count();
    assert_eq!(count("resource_link"), 3, "{content:?}");
    assert!(count("image") >= 1, "{content:?}");
}

#[tokio::test]
async fn production_constructor_registers_runtime_artifact_then_lists_and_reads_it() {
    let (server, _root) = fixture().await;
    let uri = capture(&server).await;
    let listed = server
        .handle_message(request(5, "resources/list", json!({})))
        .await
        .unwrap();
    let listed_uris: Vec<String> = listed["result"]["resources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|resource| resource["uri"].as_str().unwrap().to_owned())
        .collect();
    assert!(
        listed_uris.contains(&uri),
        "captured artifact not listed: {listed_uris:?}"
    );
    for expected in [
        "bobby://capabilities",
        "bobby://failure-taxonomy",
        "bobby://intents",
        "bobby://primitives",
        "bobby://job-handlers",
    ] {
        assert!(
            listed_uris.contains(&expected.to_owned()),
            "{expected} not listed alongside the captured artifact: {listed_uris:?}"
        );
    }
    let read = server
        .handle_message(request(6, "resources/read", json!({"uri":uri})))
        .await
        .unwrap();
    assert_eq!(read["result"]["contents"][0]["mimeType"], "image/png");
    assert!(
        read["result"]["contents"][0]["blob"]
            .as_str()
            .unwrap()
            .len()
            < 128
    );
}

#[tokio::test]
async fn resource_listing_pages_without_losing_admitted_artifacts() {
    let (server, _root, resources) =
        fixture_capturing(66, 66, ONE_PIXEL_PNG.to_vec(), 4096, true).await;
    let capture = execute_screenshot(&server, true).await;
    let mut expected: Vec<_> = capture["result"]["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|entry| entry["type"] == "resource_link")
        .map(|entry| entry["uri"].as_str().unwrap().to_owned())
        .collect();
    expected.sort();
    assert_eq!(expected.len(), 66);

    let list = |id, params| server.handle_message(request(id, "resources/list", params));
    let first = list(10, json!({})).await.unwrap();
    let cursor = first["result"]["nextCursor"]
        .as_str()
        .expect("a bounded first page has a continuation");
    let first_entries = first["result"]["resources"].as_array().unwrap();
    assert!(first_entries
        .iter()
        .any(|entry| entry["uri"] == "bobby://capabilities"));

    let second = list(11, json!({"cursor":cursor})).await.unwrap();
    assert!(second["result"].get("nextCursor").is_none(), "{second}");
    let second_entries = second["result"]["resources"].as_array().unwrap();
    assert_eq!(second_entries.len(), 2);
    let listed: Vec<_> = first_entries
        .iter()
        .chain(second_entries)
        .filter_map(|entry| entry["uri"].as_str())
        .filter(|uri| uri.starts_with("artifact://"))
        .collect();
    assert_eq!(listed, expected);

    let invalid = list(12, json!({"cursor":"invalid"})).await.unwrap();
    assert_eq!(invalid["error"]["code"], -32602, "{invalid}");
    let last = server
        .handle_message(request(13, "resources/read", json!({"uri":listed[65]})))
        .await
        .unwrap();
    assert_eq!(last["result"]["contents"][0]["mimeType"], "image/png");

    let authority = AuthorityStore::with_capacity(1);
    let token = authority
        .issue(
            PrincipalId::from_uuid(uuid!("10000000-0000-0000-0000-000000000027")),
            [Capability::ArtifactRead],
            types::WireTimestamp::now() + Duration::from_hours(1),
        )
        .await
        .unwrap();
    let handle = authority.verify(&token.expose_once()).await.unwrap();
    let other = Server::production(
        Arc::new(AuthenticatedRuntime::new(RuntimeService::default(), handle)),
        EventStore::new(8),
        resources,
    );
    initialize(&other).await;
    let other_list = other
        .handle_message(request(14, "resources/list", json!({})))
        .await
        .unwrap();
    assert!(other_list["result"]["resources"]
        .as_array()
        .unwrap()
        .iter()
        .all(|entry| !entry["uri"].as_str().unwrap().starts_with("artifact://")));
    let foreign_cursor = other
        .handle_message(request(15, "resources/list", json!({"cursor":cursor})))
        .await
        .unwrap();
    assert_eq!(foreign_cursor["error"]["code"], -32602);
}

#[tokio::test]
async fn resource_uris_reject_paths_queries_fragments_and_authority_changes() {
    let (server, _root) = fixture().await;
    let uri = capture(&server).await;
    let artifact_id = uri.strip_prefix("artifact://").unwrap();
    for (index, invalid) in [
        format!("artifact://{artifact_id}/child"),
        format!("artifact://{artifact_id}?session=other"),
        format!("artifact://{artifact_id}#fragment"),
        format!("artifact://other@{artifact_id}"),
        "file:///etc/passwd".to_owned(),
    ]
    .into_iter()
    .enumerate()
    {
        let response = server
            .handle_message(request(
                10 + index as u64,
                "resources/read",
                json!({"uri":invalid}),
            ))
            .await
            .unwrap();
        assert_eq!(response["error"]["code"], -32602, "{response}");
    }
}

#[tokio::test]
async fn download_paths_are_replaced_by_authenticated_resources_and_never_exposed() {
    let (server, root) = fixture().await;
    let (session_id, page_id) = create_session_page(&server).await;
    let envelope = CommandEnvelope {
        schema_version: CommandEnvelope::SCHEMA_VERSION,
        command_id: CommandId::new(),
        workflow_id: WorkflowId::new(),
        attempt_id: AttemptId::new(),
        session_id,
        page_id: Some(page_id),
        deadline: types::WireTimestamp::now() + Duration::from_secs(30),
        command: RuntimeCommand::Primitive(PrimitiveCommand::ClickAndWaitForDownload(
            ClickAndWaitForDownloadCommand {
                selector: "#download".to_owned(),
                target: None,
                timeout_ms: 1_000,
            },
        )),
    };
    let response = server
        .handle_message(request(
            30,
            "tools/call",
            json!({"name":"command_execute","arguments":{"envelope":envelope}}),
        ))
        .await
        .unwrap();
    let serialized = response.to_string();
    assert!(
        !serialized.contains(&root.path().to_string_lossy().into_owned()),
        "{response}"
    );
    let path = response["result"]["structuredContent"]["evidence"][0]["path"]
        .as_str()
        .expect("download path replacement");
    assert!(path.starts_with("artifact://"), "{response}");
    assert!(response["result"]["content"]
        .as_array()
        .unwrap()
        .iter()
        .any(|item| item["type"] == "resource_link" && item["uri"] == path));
    let preview = &response["result"]["structuredContent"]["downloadPreviews"][0];
    assert_eq!(preview["filename"], "fixture.txt");
    assert_eq!(preview["text"], "private fixture download");
    assert_eq!(preview["truncated"], false);
    let read = server
        .handle_message(request(31, "resources/read", json!({"uri":path})))
        .await
        .unwrap();
    assert_eq!(
        read["result"]["contents"][0]["mimeType"],
        "application/octet-stream"
    );
}

#[tokio::test]
async fn artifact_admission_failure_after_completed_command_never_becomes_retryable_error() {
    let (server, _root) = fixture_with(2, 1).await;
    let response = execute_screenshot(&server, false).await;
    assert!(response.get("error").is_none(), "{response}");
    assert_eq!(response["result"]["isError"], false, "{response}");
    assert_eq!(
        response["result"]["structuredContent"]["status"],
        "completed"
    );
    let diagnostic = &response["result"]["structuredContent"]["artifactRegistration"];
    assert_eq!(diagnostic["status"], "partial", "{response}");
    assert_eq!(diagnostic["reconciliationRequired"], true);
    assert!(diagnostic["commandId"].is_string());
    assert_eq!(diagnostic["retryable"], false);
}
