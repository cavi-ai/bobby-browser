//! In-process runtime behind the production MCP server, on either engine,
//! plus the JSON helpers the regression cases read results with.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use super::journey_budget::{self, Meter, Usage};
use artifact_store::ArtifactStore;
use config::{AppConfig, BrowserConfig, ServerConfig, StorageConfig};
use interface_conformance::live::all_capabilities;
use interface_core::{
    ArtifactOwnershipLimits, ArtifactReader, AuthorityStore, EventStore, SessionOwnershipRegistry,
};
use jiff::SignedDuration as Duration;
use mcp_gateway::{ArtifactResources, Server};
use runtime_tests::{InstalledFirefoxConfig, InstalledFirefoxRuntime};
use sdk_core::{AuthenticatedRuntime, RuntimeService};
use serde_json::{json, Value};
use types::PrincipalId;

pub struct Rig {
    server: Server,
    next_id: AtomicU64,
    journey_meter: Meter,
    // Stop Firefox before removing the profile directory it owns.
    _firefox: Option<InstalledFirefoxRuntime>,
    _root: tempfile::TempDir,
}

pub(crate) fn config(root: &std::path::Path, upload_roots: Vec<std::path::PathBuf>) -> AppConfig {
    AppConfig {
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
            executable: None,
            profiles_dir: root.join("profiles"),
            headless: true,
            max_active: BrowserConfig::default().max_active,
            upload_roots,
            downloads_dir: root.join("downloads"),
            artifacts_dir: root.join("artifacts"),
            max_artifact_bytes: 8 * 1024 * 1024,
            max_screenshot_dimension: 16_384,
            max_js_result_bytes: 64 * 1024,
            max_js_timeout_ms: 30_000,
        },
        storage: StorageConfig {
            journal_path: root.join("commands.jsonl"),
            checkpoints_dir: root.join("checkpoints"),
            authority_path: root.join("authority.json"),
            scheduler_journal_path: root.join("scheduler-jobs.jsonl"),
            journal_key_path: None,
        },
        interface: config::InterfaceConfig::default(),
        observability: config::ObservabilityConfig::default(),
        vision: config::VisionConfig::default(),
        context: Default::default(),
        nodes: Default::default(),
        cdp: config::CdpConfig::default(),
        mcp: config::McpConfig::default(),
        credentials: Vec::new(),
    }
}

impl Rig {
    /// Test-owned storage for corruption and materialization cleanup assertions.
    pub fn storage_root(&self) -> &std::path::Path {
        self._root.path()
    }

    pub async fn seed_artifact(
        &self,
        session_id: &Value,
        page_id: &Value,
        bytes: &[u8],
    ) -> artifact_store::ArtifactRecord {
        let config = config(self._root.path(), vec![]);
        artifact_store::ArtifactStore::new(
            config.browser.artifacts_dir,
            config.browser.max_artifact_bytes,
            config.browser.max_screenshot_dimension,
        )
        .put(
            &serde_json::from_value(session_id.clone()).unwrap(),
            &serde_json::from_value(page_id.clone()).unwrap(),
            "application/octet-stream",
            "bin",
            bytes,
            config.browser.max_artifact_bytes,
        )
        .await
        .expect("seed session-owned artifact")
    }

    pub fn is_firefox(&self) -> bool {
        self._firefox.is_some()
    }

    /// Keep control memory across sessions but only within this temporary rig.
    pub async fn with_memory(firefox: bool) -> Self {
        let root = tempfile::tempdir().expect("create rig root");
        let mut config = config(root.path(), vec![]);
        config.context.dir = Some(root.path().join("context"));
        let browser = if firefox {
            Some(Self::isolated_firefox(&root, &config).await)
        } else {
            None
        };
        let factory: Arc<dyn worker_pool::WorkerFactory> = if let Some(browser) = &browser {
            browser.factory()
        } else {
            if let Some(path) = std::env::var_os("BOBBY_CHROME_EXECUTABLE") {
                config.browser.executable = Some(path.into());
            }
            Arc::new(worker_pool::ChromiumWorkerFactory::new(
                config.browser.clone(),
            ))
        };
        let service =
            RuntimeService::build_with_context_promotion(&config, factory, "site-regressions")
                .await
                .expect("build runtime with profile context");
        Self::serve(root, service, browser).await
    }

    pub async fn chromium() -> Self {
        Self::chromium_with_upload_roots(vec![]).await
    }

    pub async fn chromium_with_upload_roots(upload_roots: Vec<std::path::PathBuf>) -> Self {
        Self::chromium_configured(|config| config.browser.upload_roots = upload_roots).await
    }

    /// A Chromium rig whose workers may fill `credentials`.
    pub async fn chromium_with_credentials(credentials: Vec<config::CredentialConfig>) -> Self {
        Self::chromium_configured(|config| config.credentials = credentials).await
    }

    /// A Chromium rig whose principal may also ask for humanized input.
    pub async fn chromium_humanized() -> Self {
        let root = tempfile::tempdir().expect("create rig root");
        let mut config = config(root.path(), vec![]);
        if let Some(executable) = std::env::var_os("BOBBY_CHROME_EXECUTABLE") {
            config.browser.executable = Some(executable.into());
        }
        let service = RuntimeService::build(&config)
            .await
            .expect("build Chromium runtime");
        let capabilities = all_capabilities()
            .into_iter()
            .chain([types::Capability::BrowserHumanize])
            .collect();
        Self::serve_with(root, service, None, capabilities, vec![]).await
    }

    async fn chromium_configured(configure: impl FnOnce(&mut AppConfig)) -> Self {
        Self::chromium_serving(configure, vec![]).await
    }

    /// A Chromium rig whose `workflow_run` reads workflow files from `dirs`.
    pub async fn chromium_with_workflow_dirs(dirs: Vec<std::path::PathBuf>) -> Self {
        Self::chromium_serving(|_| {}, dirs).await
    }

    async fn chromium_serving(
        configure: impl FnOnce(&mut AppConfig),
        workflow_dirs: Vec<std::path::PathBuf>,
    ) -> Self {
        let root = tempfile::tempdir().expect("create rig root");
        let mut config = config(root.path(), vec![]);
        configure(&mut config);
        if let Some(executable) = std::env::var_os("BOBBY_CHROME_EXECUTABLE") {
            config.browser.executable = Some(executable.into());
        }
        let service = RuntimeService::build(&config)
            .await
            .expect("build Chromium runtime");
        Self::serve_with(
            root,
            service,
            None,
            all_capabilities().to_vec(),
            workflow_dirs,
        )
        .await
    }

    /// A Chromium rig whose only vision node is the loopback `endpoint`, with a
    /// principal that also holds `vision:assist`.
    pub async fn chromium_with_vision_node(endpoint: &str) -> Self {
        Self::chromium_with_vision_node_at(endpoint, 1.0).await
    }

    /// [`Rig::chromium_with_vision_node`] on a display with `pixel_ratio`
    /// device pixels per CSS pixel, so screenshots are that much larger than
    /// the viewport.
    pub async fn chromium_with_vision_node_at(endpoint: &str, pixel_ratio: f64) -> Self {
        Self::chromium_with_vision_config(endpoint, pixel_ratio, |_| {}).await
    }

    pub async fn chromium_with_vision_config(
        endpoint: &str,
        pixel_ratio: f64,
        configure: impl FnOnce(&mut AppConfig),
    ) -> Self {
        let root = tempfile::tempdir().expect("create rig root");
        let mut config = config(root.path(), vec![]);
        if let Some(executable) = std::env::var_os("BOBBY_CHROME_EXECUTABLE") {
            config.browser.executable = Some(executable.into());
        }
        configure(&mut config);
        config.nodes.insert(
            "vision".to_owned(),
            config::NodeConfig {
                kind: config::NodeKind::Vision,
                endpoint_url: endpoint.to_owned(),
                token_env: None,
                timeout_ms: 15_000,
            },
        );
        let factory = worker_pool::ChromiumWorkerFactory::new(config.browser.clone());
        let factory = if pixel_ratio == 1.0 {
            factory
        } else {
            factory.with_fingerprint(
                fingerprinting::FingerprintConfig::default()
                    .with_enabled(true)
                    .with_screen(fingerprinting::ScreenConfig {
                        pixel_ratio,
                        ..fingerprinting::ScreenConfig::default()
                    }),
            )
        };
        let service = RuntimeService::build_with_worker_factory(&config, Arc::new(factory))
            .await
            .expect("build Chromium runtime");
        let capabilities = all_capabilities()
            .into_iter()
            .chain([types::Capability::VisionAssist])
            .collect();
        Self::serve_with(root, service, None, capabilities, vec![]).await
    }

    pub async fn firefox() -> Self {
        Self::firefox_with_upload_roots(vec![]).await
    }

    pub async fn firefox_with_upload_roots(upload_roots: Vec<std::path::PathBuf>) -> Self {
        Self::firefox_configured(|config| config.browser.upload_roots = upload_roots).await
    }

    /// A Firefox rig whose workers may fill `credentials`.
    pub async fn firefox_with_credentials(credentials: Vec<config::CredentialConfig>) -> Self {
        Self::firefox_configured(|config| config.credentials = credentials).await
    }

    /// A Firefox rig whose principal may also ask for humanized input.
    pub async fn firefox_humanized() -> Self {
        let capabilities = all_capabilities()
            .into_iter()
            .chain([types::Capability::BrowserHumanize])
            .collect();
        Self::firefox_serving(|_| {}, capabilities, vec![]).await
    }

    /// A Firefox rig whose `workflow_run` reads workflow files from `dirs`.
    pub async fn firefox_with_workflow_dirs(dirs: Vec<std::path::PathBuf>) -> Self {
        Self::firefox_serving(|_| {}, all_capabilities().to_vec(), dirs).await
    }

    async fn isolated_firefox(
        root: &tempfile::TempDir,
        config: &AppConfig,
    ) -> InstalledFirefoxRuntime {
        let mut installed = InstalledFirefoxConfig::from_env()
            .unwrap_or_else(|name| panic!("{name} must be set to run the Firefox suite"));
        // A rig retains browser state across its cases, but separate rigs must
        // not share crash counters, cookies, or profile locks.
        installed.profile = root.path().join("firefox-profile");
        std::fs::create_dir(&installed.profile).expect("create rig Firefox profile");
        runtime_tests::launch_installed_firefox_runtime(installed, config, "about:blank")
            .await
            .expect("launch installed Firefox runtime")
    }

    async fn firefox_configured(configure: impl FnOnce(&mut AppConfig)) -> Self {
        Self::firefox_serving(configure, all_capabilities().to_vec(), vec![]).await
    }

    async fn firefox_serving(
        configure: impl FnOnce(&mut AppConfig),
        capabilities: Vec<types::Capability>,
        workflow_dirs: Vec<std::path::PathBuf>,
    ) -> Self {
        let root = tempfile::tempdir().expect("create rig root");
        let mut config = config(root.path(), vec![]);
        configure(&mut config);
        let firefox = Self::isolated_firefox(&root, &config).await;
        let service = RuntimeService::build_with_worker_factory(&config, firefox.factory())
            .await
            .expect("build Firefox runtime");
        Self::serve_with(root, service, Some(firefox), capabilities, workflow_dirs).await
    }

    /// A runtime over a Firefox factory the caller composes from the rig's
    /// configuration; the caller owns the browser.
    pub async fn firefox_composed(
        compose: impl FnOnce(&AppConfig) -> Arc<dyn worker_pool::WorkerFactory>,
    ) -> Self {
        let root = tempfile::tempdir().expect("create rig root");
        let config = config(root.path(), vec![]);
        let service = RuntimeService::build_with_worker_factory(&config, compose(&config))
            .await
            .expect("build Firefox runtime");
        Self::serve(root, service, None).await
    }

    async fn serve(
        root: tempfile::TempDir,
        service: RuntimeService,
        firefox: Option<InstalledFirefoxRuntime>,
    ) -> Self {
        Self::serve_with(root, service, firefox, all_capabilities().to_vec(), vec![]).await
    }

    pub(crate) async fn serve_with(
        root: tempfile::TempDir,
        service: RuntimeService,
        firefox: Option<InstalledFirefoxRuntime>,
        capabilities: Vec<types::Capability>,
        workflow_dirs: Vec<std::path::PathBuf>,
    ) -> Self {
        // `RUST_LOG` prints the runtime's own events, such as each navigation settle.
        std::mem::forget(observability::init_stdio());
        let authority = Arc::new(AuthorityStore::in_memory());
        let token = authority
            .issue(
                PrincipalId::from_uuid(uuid::Uuid::new_v4()),
                capabilities,
                types::WireTimestamp::now() + Duration::from_mins(30),
            )
            .await
            .expect("issue token")
            .expose_once();
        let handle = authority.verify(&token).await.expect("verify token");
        // Artifact resources as the production server builds them.
        const MAX_ARTIFACT_BYTES: usize = 64 * 1024 * 1024;
        const MAX_ARTIFACTS: usize = 1024;
        let (ownership, recorder) =
            SessionOwnershipRegistry::bounded(BrowserConfig::default().max_active);
        let artifact_store =
            ArtifactStore::new(root.path().join("artifacts"), MAX_ARTIFACT_BYTES, 16_384);
        let artifact_reader = ArtifactReader::new(
            artifact_store.clone(),
            ownership,
            MAX_ARTIFACT_BYTES,
            ArtifactOwnershipLimits {
                max_records: MAX_ARTIFACTS,
                max_bytes: (MAX_ARTIFACT_BYTES * MAX_ARTIFACTS) as u64,
            },
        )
        .expect("artifact reader");
        let resources = ArtifactResources::production(
            artifact_reader,
            artifact_store,
            root.path().join("downloads"),
            MAX_ARTIFACT_BYTES,
            MAX_ARTIFACTS,
        );
        let server = Server::production(
            Arc::new(AuthenticatedRuntime::with_session_ownership(
                service, handle, recorder,
            )),
            EventStore::new(16_384),
            resources,
        )
        .with_workflow_dirs(workflow_dirs);
        let rig = Self {
            server,
            next_id: AtomicU64::new(1),
            journey_meter: Meter::default(),
            _root: root,
            _firefox: firefox,
        };
        let initialized = rig
            .request(
                "initialize",
                json!({"protocolVersion":"2025-11-25","capabilities":{},
                       "clientInfo":{"name":"site-regressions","version":"1"}}),
            )
            .await;
        assert!(
            initialized.get("result").is_some(),
            "initialize: {initialized}"
        );
        rig.server
            .handle_message(
                json!({"jsonrpc":"2.0","method":"notifications/initialized","params":{}}),
            )
            .await;
        rig
    }

    pub(crate) async fn request(&self, method: &str, params: Value) -> Value {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let tool = params["name"].as_str().unwrap_or_default().to_owned();
        // Boxed: every awaiting case then holds a pointer instead of the
        // server's whole call chain, which in a debug build nears a test
        // thread's stack.
        let response = Box::pin(
            self.server
                .handle_message(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})),
        )
        .await
        .unwrap_or(Value::Null);
        if method == "tools/call" {
            assert!(!response.is_null(), "MCP tool call returned no response");
            self.journey_meter.record(&tool, &response);
        }
        response
    }

    pub fn journey_usage(&self) -> Usage {
        self.journey_meter.snapshot()
    }

    pub fn assert_journey_budget(&self, name: &str, before: Usage) {
        let engine = if self.is_firefox() {
            "firefox"
        } else {
            "chromium"
        };
        let usage = self
            .journey_usage()
            .since(before)
            .expect("monotonic journey counters");
        let calls = self.journey_meter.calls_since(before);
        for call in &calls {
            eprintln!(
                "journey_call engine={engine} journey={name} tool={} text_bytes={} structured_bytes={} image_base64_bytes={} response_bytes={}",
                call.tool, call.text_bytes, call.structured_bytes, call.image_base64_bytes, call.response_bytes
            );
        }
        let text: u64 = calls.iter().map(|call| call.text_bytes).sum();
        let structured: u64 = calls.iter().map(|call| call.structured_bytes).sum();
        let images: u64 = calls.iter().map(|call| call.image_base64_bytes).sum();
        eprintln!(
            "journey_usage engine={engine} journey={name} calls={} response_bytes={} text_bytes={text} structured_bytes={structured} image_base64_bytes={images}",
            usage.calls, usage.response_bytes
        );
        usage
            .check(journey_budget::limit(engine, name))
            .unwrap_or_else(|error| panic!("{engine}/{name}: {error}"));
    }

    /// Closes every session the rig's principal still holds, so a case that
    /// failed before closing its own leaves no capacity behind.
    pub async fn close_open_sessions(&self) {
        let listed = self.tool("session_list", json!({})).await;
        for session in listed["sessions"].as_array().into_iter().flatten() {
            self.request(
                "tools/call",
                json!({"name":"session_close","arguments":{"sessionId":session["id"]}}),
            )
            .await;
        }
    }

    /// The tool's `structuredContent`.
    pub async fn tool(&self, name: &str, arguments: Value) -> Value {
        let response = self
            .request("tools/call", json!({"name":name,"arguments":arguments}))
            .await;
        assert!(
            response.get("error").is_none(),
            "{name} returned a protocol error: {response}"
        );
        response["result"]["structuredContent"].clone()
    }
}

/// One open session and page.
pub struct Live<'a> {
    pub rig: &'a Rig,
    pub session_id: Value,
    pub page_id: Value,
    pub started: Value,
}

impl<'a> Live<'a> {
    pub async fn open(rig: &'a Rig, url: &str) -> Live<'a> {
        Self::open_with_options(rig, url, false).await
    }

    pub async fn open_with_state(rig: &'a Rig, url: &str) -> Live<'a> {
        Self::open_with_options(rig, url, true).await
    }

    /// A session and page on `engine`, whatever the runtime's default engine is.
    pub async fn open_on_engine(rig: &'a Rig, url: &str, engine: &str) -> Live<'a> {
        let started = rig
            .tool(
                "workflow_start",
                json!({"profile":"site-regressions","url":url,"executionPolicy":{"engine":engine}}),
            )
            .await;
        Self::started(rig, started)
    }

    async fn open_with_options(rig: &'a Rig, url: &str, include_post_state: bool) -> Live<'a> {
        let started = rig
            .tool(
                "workflow_start",
                json!({"profile":"site-regressions","url":url,"includePostState":include_post_state}),
            )
            .await;
        Self::started(rig, started)
    }

    pub fn started(rig: &'a Rig, started: Value) -> Live<'a> {
        assert_eq!(started["status"], "completed", "workflow_start: {started}");
        let live = Live {
            rig,
            session_id: started["sessionId"].clone(),
            page_id: started["pageId"].clone(),
            started,
        };
        assert!(
            live.session_id.is_string() && live.page_id.is_string(),
            "workflow_start did not return a session and page: {}",
            live.started
        );
        live
    }

    pub fn initial_state(&self) -> &Value {
        assert_eq!(
            self.started["postStateStatus"]["status"], "available",
            "{}",
            self.started
        );
        let state = &self.started["postState"];
        assert_eq!(state["status"], "completed", "{state}");
        for field in ["workflowHandle", "sessionId", "pageId", "workflowId"] {
            assert_eq!(state[field], self.started[field], "{field}: {state}");
        }
        assert_eq!(state["pageDerived"], true);
        state
    }

    pub fn post_state<'b>(&self, result: &'b Value) -> &'b Value {
        self.post_state_on_page(result, self.page_id.as_str().expect("page id"))
    }

    pub fn post_state_on_page<'b>(&self, result: &'b Value, page_id: &str) -> &'b Value {
        assert_eq!(result["status"], "completed", "{result}");
        assert_eq!(result["postStateStatus"]["status"], "available", "{result}");
        assert!(result["workflowId"].is_string(), "{result}");
        let state = &result["postState"];
        assert_eq!(state["status"], "completed", "{state}");
        assert_eq!(state["sessionId"], self.session_id, "{state}");
        assert_eq!(state["pageId"], page_id, "{state}");
        assert_eq!(state["workflowId"], result["workflowId"], "{state}");
        assert_eq!(state["pageDerived"], true, "{state}");
        state
    }

    pub async fn call(&self, tool: &str, extra: Value) -> Value {
        let mut arguments = json!({"sessionId":self.session_id,"pageId":self.page_id});
        for (key, value) in extra.as_object().expect("arguments are an object") {
            arguments[key] = value.clone();
        }
        self.rig.tool(tool, arguments).await
    }

    pub async fn observe(&self, extra: Value) -> Value {
        self.call("workflow_observe", extra).await
    }

    pub async fn snapshot(&self, extra: Value) -> Value {
        self.call("a11y_snapshot", extra).await
    }

    pub async fn close(self) {
        let _ = self
            .rig
            .tool("session_close", json!({"sessionId":self.session_id}))
            .await;
    }
}

/// The first object with this `role` (and `name`, when given). A node whose
/// target carries its name has no `name` of its own.
pub fn find_node<'a>(value: &'a Value, role: &str, name: Option<&str>) -> Option<&'a Value> {
    match value {
        Value::Object(map) => {
            let role_matches = map.get("role").and_then(Value::as_str) == Some(role);
            let own_name = map
                .get("name")
                .or_else(|| map.get("target")?.get("accessibleName"))
                .and_then(Value::as_str);
            let name_matches = name.is_none_or(|expected| own_name == Some(expected));
            if role_matches && name_matches {
                return Some(value);
            }
            map.values().find_map(|child| find_node(child, role, name))
        }
        Value::Array(items) => items.iter().find_map(|child| find_node(child, role, name)),
        _ => None,
    }
}

pub fn assert_node(result: &Value, role: &str, name: Option<&str>) {
    assert!(
        find_node(result, role, name).is_some(),
        "no {role} node{} in the result: {result}",
        name.map(|name| format!(" named {name:?}"))
            .unwrap_or_default()
    );
}

/// Every `(role, target)` pair on a node that carries a target.
pub fn targets_under<'a>(value: &'a Value, out: &mut Vec<(&'a str, &'a Value)>) {
    match value {
        Value::Object(map) => {
            if let (Some(role), Some(target)) = (
                map.get("role").and_then(Value::as_str),
                map.get("target").filter(|target| target.is_object()),
            ) {
                out.push((role, target));
            }
            map.values().for_each(|child| targets_under(child, out));
        }
        Value::Array(items) => items.iter().for_each(|child| targets_under(child, out)),
        _ => {}
    }
}

pub fn strings_under<'a>(value: &'a Value, key: &str, out: &mut Vec<&'a str>) {
    match value {
        Value::Object(map) => {
            if let Some(text) = map.get(key).and_then(Value::as_str) {
                out.push(text);
            }
            map.values()
                .for_each(|child| strings_under(child, key, out));
        }
        Value::Array(items) => items
            .iter()
            .for_each(|child| strings_under(child, key, out)),
        _ => {}
    }
}
