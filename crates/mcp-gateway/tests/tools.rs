use std::sync::Arc;

mod common;

use async_trait::async_trait;
use interface_core::{Authority, AuthorityStore, Event, EventStore};
use jiff::SignedDuration as Duration;
use mcp_gateway::{ArtifactResources, Server};
use page_runtime::PageRuntime;
use sdk_core::{AuthenticatedRuntime, RuntimeService};
use serde_json::{json, Value};
use session_manager::SessionManager;
use types::{
    AttemptId, CheckpointId, CommandClass, CommandEnvelope, CommandId, CompleteFormField,
    CompleteFormIntent, ControlAction, DismissObstructionIntent, Evidence, FillIntent,
    FollowIntent, IntentCommand, IntentHints, LocateIntent, PageId, PrimitiveCommand,
    RuntimeCommand, SessionId, TextMatch, WaitCondition, WaitForCommand, WorkflowCheckpoint,
    WorkflowId,
};
use types::{Capability, PrincipalId};
use uuid::uuid;
use worker_pool::{BrowserWorker, WorkerFactory, WorkerPool};
use workflow_journal::{CommandJournal, JournalRecord, JsonlJournal};

async fn fixture_server(capabilities: Vec<Capability>) -> Server {
    let authority = AuthorityStore::with_capacity(1);
    let token = authority
        .issue(
            PrincipalId::from_uuid(uuid!("10000000-0000-0000-0000-000000000016")),
            capabilities,
            types::WireTimestamp::now() + Duration::from_hours(1),
        )
        .await
        .unwrap();
    let handle = authority.verify(&token.expose_once()).await.unwrap();
    let runtime = Arc::new(AuthenticatedRuntime::new(
        RuntimeService::default(),
        handle.clone(),
    ));
    let server = Server::new(runtime)
        .with_startup_toolset(mcp_gateway::Toolset::Full)
        .with_jobs({
            let (port, _scheduler) = mcp_gateway::InProcessJobPort::memory();
            Arc::new(port)
        });
    initialize(&server).await;
    server
}

async fn initialize(server: &Server) {
    server
        .handle_message(request(
            1,
            "initialize",
            json!({
                "protocolVersion":"2025-11-25",
                "capabilities":{},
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

#[tokio::test]
async fn structured_only_tool_output_is_opt_in_per_request() {
    let server = fixture_server(vec![Capability::SessionRead]).await;
    let compact = server
        .handle_message(request(
            2,
            "tools/call",
            json!({"name":"session_list","_meta":{"cavi-ai.xyz/structuredOnly":true}}),
        ))
        .await
        .unwrap();
    let legacy = server
        .handle_message(request(3, "tools/call", json!({"name":"session_list"})))
        .await
        .unwrap();

    let value = &compact["result"]["structuredContent"];
    assert_eq!(value, &json!({"sessions":[]}));
    assert_eq!(compact["result"]["content"], json!([]));
    assert_eq!(compact["result"]["isError"], false);
    assert_eq!(legacy["result"]["structuredContent"], *value);
    assert_eq!(
        legacy["result"]["content"],
        json!([{"type":"text","text":value.to_string()}]),
    );
    assert!(compact.to_string().len() < legacy.to_string().len());
}

#[tokio::test]
async fn challenge_tools_answer_a_call_instead_of_dropping_the_connection() {
    let server = fixture_server(vec![
        Capability::BrowserMutate,
        Capability::IntentExecute,
        Capability::VisionAssist,
    ])
    .await;
    for (id, name) in [
        (2, "intent_detect_challenge"),
        (3, "intent_solve_challenge"),
    ] {
        let response = server
            .handle_message(request(
                id,
                "tools/call",
                json!({"name": name, "arguments": {"purpose": "Check the page"}}),
            ))
            .await
            .expect("a tools/call gets a response");
        assert_eq!(response["id"], id, "{name}: {response}");
    }
}

fn request(id: u64, method: &str, params: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
}

fn assert_advertised_scope(tool: &Value, business: Value, requires_workflow: bool) {
    let validator = jsonschema::validator_for(&tool["inputSchema"]).unwrap();
    let mut handle = business.clone();
    handle["workflowHandle"] = json!("wf_0123456789abcdef0123456789abcdef");
    validator.validate(&handle).unwrap_or_else(|error| {
        panic!(
            "{} rejects handle arguments: {error}; {handle}",
            tool["name"]
        )
    });

    let mut explicit = business.clone();
    explicit["sessionId"] = json!("10000000-0000-4000-8000-000000000001");
    explicit["pageId"] = json!("10000000-0000-4000-8000-000000000002");
    if requires_workflow {
        explicit["workflowId"] = json!("10000000-0000-4000-8000-000000000003");
    }
    validator.validate(&explicit).unwrap_or_else(|error| {
        panic!(
            "{} rejects explicit arguments: {error}; {explicit}",
            tool["name"]
        )
    });
    assert!(
        validator.is_valid(&business),
        "{} rejects a scope-less call that a single live handle can default",
        tool["name"]
    );
    for key in ["sessionId", "pageId", "workflowId"] {
        if key != "workflowId" || requires_workflow {
            let mut missing = explicit.clone();
            missing.as_object_mut().unwrap().remove(key);
            assert!(
                !validator.is_valid(&missing),
                "{} accepts missing {key}: {missing}",
                tool["name"]
            );
        }
        let mut mixed = handle.clone();
        mixed[key] = json!("10000000-0000-4000-8000-000000000001");
        assert!(
            !validator.is_valid(&mixed),
            "{} accepts mixed scope: {mixed}",
            tool["name"]
        );
    }
}

#[tokio::test]
async fn reinitialize_resets_the_session_without_gating_a_ready_connection() {
    // MCP clients reconnect by sending `initialize` again; a re-initialize is a
    // session reset, not a protocol error.
    let server = fixture_server(vec![Capability::SessionRead]).await;
    let response = server
        .handle_message(request(
            90,
            "initialize",
            json!({
                "protocolVersion":"2025-11-25",
                "capabilities":{},
                "clientInfo":{"name":"reconnect","version":"1"}
            }),
        ))
        .await
        .expect("re-initialize returns a response");
    assert!(
        response.get("error").is_none(),
        "re-initialize is accepted: {response}"
    );
    assert_eq!(response["result"]["protocolVersion"], json!("2025-11-25"));

    // The connection already completed its handshake, so traffic continues.
    let early = server
        .handle_message(request(91, "tools/list", json!({})))
        .await
        .expect("tools/list returns a response");
    assert!(
        early.get("error").is_none(),
        "a ready connection keeps serving: {early}"
    );

    // A repeated initialized notification is harmless.
    server
        .handle_message(json!({
            "jsonrpc":"2.0","method":"notifications/initialized","params":{}
        }))
        .await;
    let list = server
        .handle_message(request(92, "tools/list", json!({})))
        .await
        .expect("tools/list after re-handshake returns a response");
    assert!(
        list.get("error").is_none(),
        "tools/list works after re-handshake: {list}"
    );
}

#[tokio::test]
async fn tools_are_capability_filtered_sorted_and_have_closed_schemas() {
    let server = fixture_server(vec![Capability::SessionRead, Capability::PageWrite]).await;
    let response = server
        .handle_message(request(2, "tools/list", json!({})))
        .await
        .unwrap();
    let tools = response["result"]["tools"].as_array().unwrap();
    let names = tools
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect::<Vec<_>>();
    // `toolset_select` requires no capability: it changes what this connection
    // is shown, not what it may do, and gating it would let a principal narrow
    // into a phase it lacks the capability to leave.
    assert_eq!(
        names,
        [
            "events_read",
            "page_open",
            "runtime_info",
            "session_capabilities",
            "session_list",
            "toolset_select"
        ]
    );
    for tool in tools {
        assert_eq!(tool["inputSchema"]["type"], "object");
        assert_eq!(tool["inputSchema"]["additionalProperties"], false);
        assert!(tool["inputSchema"]["properties"].is_object());
    }
}

#[tokio::test]
async fn click_and_wait_for_download_requires_file_download_and_accepts_a_workflow_handle() {
    let without_download = fixture_server(vec![Capability::BrowserMutate]).await;
    let denied = without_download
        .handle_message(request(200, "tools/list", json!({})))
        .await
        .unwrap();
    assert!(denied["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .all(|tool| tool["name"] != "click_and_wait_for_download"));

    let server = fixture_server(vec![Capability::BrowserMutate, Capability::FileDownload]).await;
    let listed = server
        .handle_message(request(201, "tools/list", json!({})))
        .await
        .unwrap();
    let tool = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "click_and_wait_for_download")
        .expect("download completion tool is advertised");
    assert!(tool["inputSchema"]["properties"]["workflowHandle"].is_object());
    assert_advertised_scope(tool, json!({"selector":"#download"}), true);
}

#[tokio::test]
async fn session_create_advertises_only_execution_policies_the_principal_can_grant() {
    let limited = fixture_server(vec![Capability::SessionWrite]).await;
    let limited_list = limited
        .handle_message(request(2, "tools/list", json!({})))
        .await
        .unwrap();
    let limited_session_create = limited_list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "session_create")
        .unwrap();
    let limited_policy =
        &limited_session_create["inputSchema"]["properties"]["executionPolicy"]["properties"];
    assert!(limited_policy.get("fingerprint").is_none());
    assert!(limited_policy.get("humanize").is_none());

    let privileged = fixture_server(vec![
        Capability::SessionWrite,
        Capability::BrowserFingerprint,
        Capability::BrowserHumanize,
    ])
    .await;
    let privileged_list = privileged
        .handle_message(request(3, "tools/list", json!({})))
        .await
        .unwrap();
    let privileged_session_create = privileged_list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "session_create")
        .unwrap();
    let privileged_policy =
        &privileged_session_create["inputSchema"]["properties"]["executionPolicy"]["properties"];
    assert_eq!(privileged_policy["fingerprint"]["type"], "boolean");
    assert_eq!(privileged_policy["humanize"]["type"], "boolean");
}

#[tokio::test]
async fn page_open_with_url_requires_browser_mutate_before_opening_a_page() {
    let server = fixture_server(vec![Capability::SessionWrite, Capability::PageWrite]).await;
    let created = server
        .handle_message(request(
            2,
            "tools/call",
            json!({"name":"session_create","arguments":{"profile":"fixture"}}),
        ))
        .await
        .unwrap();
    let session_id = created["result"]["structuredContent"]["id"].clone();

    let denied = server
        .handle_message(request(
            3,
            "tools/call",
            json!({
                "name":"page_open",
                "arguments":{"sessionId":session_id,"url":"https://example.test/jobs"}
            }),
        ))
        .await
        .unwrap();

    assert_eq!(
        denied["error"]["data"]["interfaceError"]["code"],
        json!("missingCapability")
    );
    assert_eq!(
        denied["error"]["data"]["interfaceError"]["requiredCapability"],
        json!("browser:mutate")
    );
    // RPC-layer failures carry the machine-readable repair hint next to the
    // interface error, so an agent can act without reading the taxonomy first.
    assert_eq!(
        denied["error"]["data"]["repair"]["doc"],
        json!("bobby://failure-taxonomy")
    );
    assert!(
        denied["error"]["data"]["repair"]["action"]
            .as_str()
            .unwrap()
            .contains("requiredCapability"),
        "{denied}"
    );
}

#[tokio::test]
async fn control_action_accepts_a_two_field_snapshot_target() {
    let server = fixture_server(Capability::ALL.to_vec()).await;
    let created = server
        .handle_message(request(
            2,
            "tools/call",
            json!({"name":"session_create","arguments":{"profile":"fixture"}}),
        ))
        .await
        .unwrap();
    let session_id = created["result"]["structuredContent"]["id"].clone();
    let page_id = json!("00000000-0000-4000-8000-000000000099");

    // role + accessibleName only: ordinal/framePath/shadowPath default. The
    // call must clear schema validation; the runtime then reports the unknown
    // page, not a malformed-arguments rejection.
    let outcome = server
        .handle_message(request(
            3,
            "tools/call",
            json!({
                "name":"control_action",
                "arguments":{
                    "sessionId":session_id,
                    "pageId":page_id,
                    "target":{"role":"button","accessibleName":"Save priority"},
                    "action":{"kind":"activate"}
                }
            }),
        ))
        .await
        .unwrap();
    let code = outcome["error"]["data"]["interfaceError"]["code"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    assert!(
        code != "invalidRequest" && code != "malformedArguments",
        "two-field target was rejected at the schema layer: {outcome}"
    );

    // Semantic targets still require accessibleName.
    let rejected = server
        .handle_message(request(
            4,
            "tools/call",
            json!({
                "name":"control_action",
                "arguments":{
                    "sessionId":session_id,
                    "pageId":page_id,
                    "target":{"role":"button"},
                    "action":{"kind":"activate"}
                }
            }),
        ))
        .await
        .unwrap();
    assert_eq!(
        rejected["result"]["structuredContent"]["reason"],
        json!("schemaViolation"),
        "target without accessibleName must be rejected: {rejected}"
    );
}

#[tokio::test]
async fn control_action_snapshot_ref_reaches_the_runtime_on_both_mcp_routes() {
    let server = fixture_server(Capability::ALL.to_vec()).await;
    let created = server
        .handle_message(request(
            2,
            "tools/call",
            json!({"name":"session_create","arguments":{"profile":"fixture"}}),
        ))
        .await
        .unwrap();
    let session_id = &created["result"]["structuredContent"]["id"];
    let page_id = PageId::new();
    let action = json!({"target":{"snapshotRef":"e1"},"action":{"kind":"activate"}});
    let calls = [
        json!({
            "name":"control_action",
            "arguments":{
                "sessionId":session_id,
                "pageId":page_id,
                "target":action["target"],
                "action":action["action"]
            }
        }),
        json!({
            "name":"command_execute",
            "arguments":{"envelope":{
                "schemaVersion":CommandEnvelope::SCHEMA_VERSION,
                "commandId":CommandId::new(),
                "workflowId":WorkflowId::new(),
                "attemptId":AttemptId::new(),
                "sessionId":session_id,
                "pageId":page_id,
                "deadline":types::WireTimestamp::now() + Duration::from_secs(30),
                "command":{"kind":"primitive","input":{"kind":"controlAction","input":action}}
            }}
        }),
    ];
    for (index, call) in calls.into_iter().enumerate() {
        let response = server
            .handle_message(request(3 + index as u64, "tools/call", call))
            .await
            .unwrap();
        let outcome = &response["result"]["structuredContent"];
        assert_eq!(outcome["status"], "failed", "{response}");
        assert_eq!(
            outcome["error"]["message"], "snapshot ref e1 is not in the latest snapshot",
            "{response}"
        );
    }
}

#[tokio::test]
async fn page_open_closes_the_new_page_when_navigation_returns_an_interface_error() {
    let authority = AuthorityStore::with_capacity(1);
    let token = authority
        .issue(
            PrincipalId::from_uuid(uuid!("10000000-0000-0000-0000-0000000000d1")),
            [
                Capability::SessionRead,
                Capability::SessionWrite,
                Capability::PageWrite,
                Capability::BrowserMutate,
            ],
            types::WireTimestamp::now() + Duration::from_hours(1),
        )
        .await
        .unwrap();
    let handle = authority.verify(&token.expose_once()).await.unwrap();
    let live = common::live_server_failing_navigation_interface(handle).await;
    common::initialize(&live.server).await;

    let created = live
        .server
        .handle_message(request(
            2,
            "tools/call",
            json!({"name":"session_create","arguments":{"profile":"fixture"}}),
        ))
        .await
        .unwrap();
    let session_id = created["result"]["structuredContent"]["id"].clone();
    let failed = live
        .server
        .handle_message(request(
            3,
            "tools/call",
            json!({
                "name":"page_open",
                "arguments":{"sessionId":session_id,"url":"https://example.test/fails"}
            }),
        ))
        .await
        .unwrap();
    assert_eq!(
        failed["error"]["data"]["interfaceError"]["code"],
        json!("internal"),
        "the injected navigation failure must reach the caller: {failed}"
    );

    let listed = live
        .server
        .handle_message(request(
            4,
            "tools/call",
            json!({"name":"session_list","arguments":{}}),
        ))
        .await
        .unwrap();
    assert_eq!(
        listed["result"]["structuredContent"]["sessions"][0]["page_ids"],
        json!([]),
        "a failed page_open must not leave an unreachable page behind: {listed}"
    );
}

#[tokio::test]
async fn page_close_removes_the_page_from_session_state() {
    let authority = AuthorityStore::with_capacity(1);
    let token = authority
        .issue(
            PrincipalId::from_uuid(uuid!("10000000-0000-0000-0000-0000000000d2")),
            [
                Capability::SessionRead,
                Capability::SessionWrite,
                Capability::PageWrite,
                Capability::BrowserMutate,
            ],
            types::WireTimestamp::now() + Duration::from_hours(1),
        )
        .await
        .unwrap();
    let handle = authority.verify(&token.expose_once()).await.unwrap();
    let live = common::live_server(handle).await;
    common::initialize(&live.server).await;
    let mut next_id = 10;
    let (session_id, page_id) = common::create_session_and_page(&live.server, &mut next_id).await;

    let closed = live
        .server
        .handle_message(request(
            12,
            "tools/call",
            json!({
                "name":"page_close",
                "arguments":{"sessionId":session_id,"pageId":page_id}
            }),
        ))
        .await
        .unwrap();
    assert_eq!(closed["result"]["structuredContent"]["status"], "completed");

    let listed = live
        .server
        .handle_message(request(
            13,
            "tools/call",
            json!({"name":"session_list","arguments":{}}),
        ))
        .await
        .unwrap();
    assert_eq!(
        listed["result"]["structuredContent"]["sessions"][0]["page_ids"],
        json!([]),
        "page_close must keep session metadata in sync: {listed}"
    );
}

#[tokio::test]
async fn runtime_info_calls_the_authenticated_runtime_and_returns_structured_content() {
    let server = fixture_server(vec![Capability::SessionRead]).await;
    let response = server
        .handle_message(request(
            3,
            "tools/call",
            json!({"name":"runtime_info","arguments":{}}),
        ))
        .await
        .unwrap();

    assert_eq!(response["id"], 3);
    assert_eq!(response["result"]["isError"], false);
    assert_eq!(
        response["result"]["structuredContent"]["active_sessions"],
        0
    );
    assert_eq!(response["result"]["content"][0]["type"], "text");
}

#[tokio::test]
async fn runtime_info_scopes_to_requested_engine_without_fallback() {
    let server = fixture_server(vec![Capability::SessionRead]).await;
    let response = server
        .handle_message(request(
            3,
            "tools/call",
            json!({"name":"runtime_info","arguments":{"engine":"firefox"}}),
        ))
        .await
        .unwrap();
    assert_eq!(response["result"]["isError"], false, "{response}");
    let info = &response["result"]["structuredContent"];
    assert_eq!(info["engineScope"], "firefox");
    assert!(!info["capabilities"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v == "headless-chromium"));
    assert_eq!(info["active_sessions"], 0);
}

#[tokio::test]
async fn unavailable_or_malformed_tool_calls_fail_without_dispatch() {
    let server = fixture_server(vec![Capability::SessionRead]).await;
    let unavailable = server
        .handle_message(request(
            4,
            "tools/call",
            json!({"name":"command_execute","arguments":{}}),
        ))
        .await
        .unwrap();
    assert_eq!(unavailable["error"]["code"], -32601);

    let malformed = server
        .handle_message(request(
            5,
            "tools/call",
            json!({"name":"runtime_info","arguments":{"bearer":"do-not-accept"}}),
        ))
        .await
        .unwrap();
    assert_eq!(malformed["result"]["isError"], true, "{malformed}");
}

#[tokio::test]
async fn events_read_preserves_exact_event_gap_metadata() {
    let authority = AuthorityStore::with_capacity(1);
    let token = authority
        .issue(
            PrincipalId::from_uuid(uuid!("10000000-0000-0000-0000-000000000017")),
            [Capability::SessionRead],
            types::WireTimestamp::now() + Duration::from_hours(1),
        )
        .await
        .unwrap();
    let handle = authority.verify(&token.expose_once()).await.unwrap();
    let runtime = Arc::new(AuthenticatedRuntime::new(
        RuntimeService::default(),
        handle.clone(),
    ));
    let events = EventStore::new(1);
    events
        .append_for(handle.principal_id().clone(), Event::new("one", json!({})))
        .await;
    events
        .append_for(handle.principal_id().clone(), Event::new("two", json!({})))
        .await;
    let server = Server::production(runtime, events, ArtifactResources::default());
    initialize(&server).await;

    let response = server
        .handle_message(request(
            20,
            "tools/call",
            json!({"name":"events_read","arguments":{"cursor":0,"limit":1}}),
        ))
        .await
        .unwrap();
    assert_eq!(response["error"]["code"], -32000);
    assert_eq!(
        response["error"]["data"]["eventGap"]["reason"],
        "historyLost"
    );
    assert_eq!(
        response["error"]["data"]["eventGap"]["earliestAvailable"],
        2
    );
}

#[tokio::test]
async fn revocation_after_initialize_denies_every_enumeration_and_dispatch_boundary() {
    let authority = AuthorityStore::with_capacity(1);
    let principal = PrincipalId::from_uuid(uuid!("10000000-0000-0000-0000-000000000018"));
    let token = authority
        .issue(
            principal.clone(),
            [Capability::SessionRead, Capability::ArtifactRead],
            types::WireTimestamp::now() + Duration::from_hours(1),
        )
        .await
        .unwrap();
    let handle = authority.verify(&token.expose_once()).await.unwrap();
    let runtime = Arc::new(AuthenticatedRuntime::new(RuntimeService::default(), handle));
    let server = Server::new(runtime);
    initialize(&server).await;
    authority.revoke(&principal).await.unwrap();

    for (id, method, params) in [
        (31, "tools/list", json!({})),
        (
            32,
            "tools/call",
            json!({"name":"runtime_info","arguments":{}}),
        ),
        (33, "resources/list", json!({})),
        (34, "resources/read", json!({"uri":"artifact://deadbeef"})),
        (35, "prompts/list", json!({})),
        (
            36,
            "prompts/get",
            json!({"name":"fill_and_submit_form","arguments":{"sessionId":"s-1","pageId":"p-1"}}),
        ),
        (37, "private/enumerateMethods", json!({})),
    ] {
        let response = server
            .handle_message(request(id, method, params))
            .await
            .unwrap();
        assert_eq!(
            response["error"]["data"]["interfaceError"]["code"], "authenticationFailed",
            "{response}"
        );
        let serialized = response.to_string();
        assert!(!serialized.contains("runtime_info"));
        assert!(!serialized.contains("deadbeef"));
    }
}

#[tokio::test]
async fn expiry_after_initialize_denies_tool_enumeration() {
    let authority = AuthorityStore::with_capacity(1);
    let token = authority
        .issue(
            PrincipalId::from_uuid(uuid!("10000000-0000-0000-0000-000000000019")),
            [Capability::SessionRead],
            types::WireTimestamp::now() + Duration::from_millis(100),
        )
        .await
        .unwrap();
    let handle = authority.verify(&token.expose_once()).await.unwrap();
    let server = Server::new(Arc::new(AuthenticatedRuntime::new(
        RuntimeService::default(),
        handle,
    )));
    initialize(&server).await;
    tokio::time::sleep(std::time::Duration::from_millis(125)).await;
    let response = server
        .handle_message(request(40, "tools/list", json!({})))
        .await
        .unwrap();
    assert_eq!(
        response["error"]["data"]["interfaceError"]["code"],
        "authenticationFailed"
    );
    assert!(!response.to_string().contains("runtime_info"));
}

#[tokio::test]
async fn unrequested_methods_list_extension_is_not_exposed() {
    let server = fixture_server(vec![Capability::SessionRead]).await;
    let response = server
        .handle_message(request(45, "methods/list", json!({})))
        .await
        .unwrap();
    assert_eq!(response["error"]["code"], -32601, "{response}");
}

#[tokio::test]
async fn command_schema_validates_the_full_union_but_advertises_an_opaque_command() {
    let authority = AuthorityStore::with_capacity(1);
    let token = authority
        .issue(
            PrincipalId::from_uuid(uuid!("10000000-0000-0000-0000-000000000020")),
            [Capability::BrowserMutate, Capability::RecoveryWrite],
            types::WireTimestamp::now() + Duration::from_hours(1),
        )
        .await
        .unwrap();
    let handle = authority.verify(&token.expose_once()).await.unwrap();
    let runtime = Arc::new(AuthenticatedRuntime::new(RuntimeService::default(), handle));
    let server = Server::new(runtime.clone());
    initialize(&server).await;
    // `tools/list` defaults to the narrow explore phase, which advertises
    // neither of these tools. This asserts a schema's shape, not the default
    // phase's membership, so widen first.
    server
        .handle_message(request(
            49,
            "tools/call",
            json!({"name":"toolset_select","arguments":{"toolset":"full"}}),
        ))
        .await
        .unwrap();
    let listed = server
        .handle_message(request(50, "tools/list", json!({})))
        .await
        .unwrap();
    let tools = listed["result"]["tools"].as_array().unwrap();
    for tool in tools {
        assert_closed_typed_objects(&tool["inputSchema"]);
    }

    // `tool_schema` is what `validate_tool_arguments` enforces at dispatch, so it
    // must keep the full command union regardless of what `tools/list` advertises.
    let validation_schema = mcp_gateway::schema_for_test("command_execute");
    assert_eq!(
        validation_schema["$defs"]["PrimitiveCommand"]["oneOf"]
            .as_array()
            .unwrap()
            .len(),
        30
    );
    let runtime_command = &validation_schema["$defs"]["RuntimeCommand"]["oneOf"];
    assert_eq!(
        runtime_command.as_array().unwrap().len(),
        2,
        "{runtime_command}"
    );
    assert_eq!(
        validation_schema["$defs"]["CommandEnvelope"]["properties"]["command"]["$ref"],
        "#/$defs/RuntimeCommand"
    );
    assert_eq!(
        validation_schema["$defs"]["IntentCommand"]["oneOf"]
            .as_array()
            .unwrap()
            .len(),
        11
    );

    // In `tools/list`, `command_execute` must advertise the envelope command as
    // opaque, not the full union: every principal downloads it on every connect.
    let command_schema = tools
        .iter()
        .find(|tool| tool["name"] == "command_execute")
        .unwrap();
    // Single-use definitions are inlined in `tools/list`, so absence is checked
    // on the serialized schema, not on `$defs` alone.
    let advertised_command = command_schema["inputSchema"].to_string();
    for union in ["PrimitiveCommand", "IntentCommand"] {
        for variant in validation_schema["$defs"][union]["oneOf"]
            .as_array()
            .unwrap()
        {
            let kind = &variant["properties"]["kind"]["const"];
            assert!(
                kind.is_string(),
                "{union} variant without a kind: {variant}"
            );
            assert!(
                !advertised_command.contains(&format!("\"const\":{kind}")),
                "command_execute advertises {union} variant {kind}: {advertised_command}"
            );
        }
    }
    assert_eq!(
        command_schema["inputSchema"]["properties"]["envelope"]["properties"]["command"]["type"],
        "object"
    );
    // `CommandEnvelope` does not carry evidence, so the closure keeps `Evidence`
    // out of this tool entirely.
    assert!(
        !advertised_command.contains("javaScriptResult"),
        "{advertised_command}"
    );

    let checkpoint_schema = tools
        .iter()
        .find(|tool| tool["name"] == "checkpoint_save")
        .unwrap();
    assert_eq!(
        checkpoint_schema["inputSchema"]["properties"]["checkpoint"]["properties"]
            ["recoveryReceipts"]["maxItems"],
        0
    );
    // `checkpoint_save` resolves evidence from `evidenceRefs` (command ids) against
    // the journal server-side; the caller never authors `Evidence` directly. Its
    // `evidence` and `recoveryHistory` fields are forced empty like
    // `recoveryReceipts` above, which keeps the `Evidence` union (and
    // `RecoveryDecision`/`RecoveryRecord`) out of this tool's reachable `$defs`.
    //
    // `workflow_recover`'s advertised output projects `RecoveryDecision`
    // to status tags, so the tag-only `Evidence` projection does not appear
    // in `tools/list`; it lives on the un-advertised output schema.
    let recover_schema = mcp_gateway::output_schema_for_test("workflow_recover");
    let evidence_variants = recover_schema["$defs"]["Evidence"]["oneOf"]
        .as_array()
        .unwrap();
    assert_eq!(evidence_variants.len(), 37, "{evidence_variants:?}");
    let evidence_kinds = evidence_variants
        .iter()
        .map(|variant| variant["properties"]["kind"]["const"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert!(
        evidence_kinds.contains(&"javaScriptResult"),
        "{evidence_kinds:?}"
    );
    assert!(
        evidence_kinds.contains(&"intentExecution"),
        "{evidence_kinds:?}"
    );
    assert!(
        evidence_kinds.contains(&"formValidation"),
        "{evidence_kinds:?}"
    );
    assert!(
        evidence_kinds.contains(&"controlAction"),
        "{evidence_kinds:?}"
    );
    assert!(evidence_kinds.contains(&"codeEntry"), "{evidence_kinds:?}");
    assert!(evidence_kinds.contains(&"emulation"), "{evidence_kinds:?}");
    assert!(evidence_kinds.contains(&"extraction"), "{evidence_kinds:?}");
    assert!(
        evidence_kinds.contains(&"submitSettlement"),
        "{evidence_kinds:?}"
    );
    assert!(
        evidence_kinds.contains(&"networkActivity"),
        "{evidence_kinds:?}"
    );

    assert_eq!(
        checkpoint_schema["inputSchema"]["properties"]["checkpoint"]["properties"]["evidence"]
            ["maxItems"],
        0
    );
    assert_eq!(
        checkpoint_schema["inputSchema"]["properties"]["checkpoint"]["properties"]
            ["recoveryHistory"]["maxItems"],
        0
    );
    let advertised_checkpoint = checkpoint_schema["inputSchema"].to_string();
    for kind in &evidence_kinds {
        assert!(
            !advertised_checkpoint.contains(&format!("\"const\":\"{kind}\"")),
            "checkpoint_save advertises Evidence variant {kind}: {advertised_checkpoint}"
        );
    }

    let envelope = CommandEnvelope {
        schema_version: CommandEnvelope::SCHEMA_VERSION,
        command_id: CommandId::new(),
        workflow_id: WorkflowId::new(),
        attempt_id: AttemptId::new(),
        session_id: SessionId::new(),
        page_id: None,
        deadline: types::WireTimestamp::now() + Duration::from_secs(30),
        command: RuntimeCommand::Primitive(PrimitiveCommand::ListPages(types::ListPagesCommand)),
    };
    let mut envelope_value = serde_json::to_value(envelope).unwrap();
    envelope_value["command"]["unexpected"] = json!(true);
    let rejected = server.handle_message(request(51, "tools/call", json!({
        "name":"command_execute","arguments":{"envelope":envelope_value,"idempotencyKey":"nested-extra"}
    }))).await.unwrap();
    assert_eq!(rejected["result"]["isError"], true, "{rejected}");
    assert_eq!(runtime.submit_dispatch_count(), 0);

    let long_attribute = "a".repeat(129);
    let bounded_envelope = CommandEnvelope {
        schema_version: CommandEnvelope::SCHEMA_VERSION,
        command_id: CommandId::new(),
        workflow_id: WorkflowId::new(),
        attempt_id: AttemptId::new(),
        session_id: SessionId::new(),
        page_id: None,
        deadline: types::WireTimestamp::now() + Duration::from_secs(30),
        command: RuntimeCommand::Primitive(PrimitiveCommand::TypeText(types::TypeTextCommand {
            expected_url: None,
            selector: "#name".to_owned(),
            target: Some(types::TargetSpec {
                attributes: [(long_attribute, "value".to_owned())].into_iter().collect(),
                ..Default::default()
            }),
            value: "Ada".to_owned(),
            clear_first: true,
        })),
    };
    let rejected = server
        .handle_message(request(
            53,
            "tools/call",
            json!({
                "name":"command_execute",
                "arguments":{"envelope":bounded_envelope,"idempotencyKey":"long-property-name"}
            }),
        ))
        .await
        .unwrap();
    assert_eq!(rejected["result"]["isError"], true, "{rejected}");
    assert_eq!(
        rejected["result"]["structuredContent"]["pointer"], "/envelope/command",
        "{rejected}"
    );
    assert_eq!(runtime.submit_dispatch_count(), 0);

    let checkpoint = WorkflowCheckpoint {
        schema_version: WorkflowCheckpoint::SCHEMA_VERSION,
        checkpoint_id: CheckpointId::new(),
        workflow_id: WorkflowId::new(),
        attempt_id: AttemptId::new(),
        session_id: SessionId::new(),
        page_id: types::PageId::new(),
        restart_url: "https://example.test/".to_owned(),
        current_url: "https://example.test/".to_owned(),
        cursor: None,
        boundary_command_id: None,
        recovery_class: CommandClass::Replayable,
        invariants: vec![],
        replayable_inputs: vec![],
        evidence: vec![],
        recovery_history: vec![],
        recovery_receipts: vec![],
        created_at: types::WireTimestamp::now(),
    };
    let oversized = vec![CommandId::new(); 129];
    let rejected = server
        .handle_message(request(
            52,
            "tools/call",
            json!({
                "name":"checkpoint_save","arguments":{"checkpoint":checkpoint,"evidenceRefs":oversized}
            }),
        ))
        .await
        .unwrap();
    // Pin the violation payload because the fixture has no journal and
    // therefore also fails for in-bounds evidenceRefs.
    assert_eq!(rejected["result"]["isError"], true, "{rejected}");
    assert_eq!(
        rejected["result"]["structuredContent"]["pointer"], "/evidenceRefs",
        "{rejected}"
    );
    assert_eq!(
        rejected["result"]["structuredContent"]["constraint"], "maxItems",
        "{rejected}"
    );
    assert_eq!(runtime.checkpoint_dispatch_count(), 0);
}

// `session_create`'s MCP schema exposes an optional `executionPolicy` object mapping
// into `CreateSessionRequest.execution_policy`. Both sides of deny-by-default: an
// explicit grant is honored, an omitted field falls back to `ExecutionPolicy::default()`.

#[tokio::test]
async fn session_create_with_execution_policy_grants_javascript_evaluation_on_the_stored_session() {
    let server = fixture_server(vec![Capability::SessionWrite]).await;
    let response = server
        .handle_message(request(
            60,
            "tools/call",
            json!({
                "name":"session_create",
                "arguments":{
                    "profile":"fixture",
                    "executionPolicy":{"javascriptEvaluation":true}
                }
            }),
        ))
        .await
        .unwrap();
    assert_eq!(response["result"]["isError"], false, "{response}");
    assert_eq!(
        response["result"]["structuredContent"]["execution_policy"]["javascriptEvaluation"], true,
        "{response}"
    );
}

#[tokio::test]
async fn session_create_without_execution_policy_denies_javascript_evaluation_by_default() {
    let server = fixture_server(vec![Capability::SessionWrite]).await;
    let response = server
        .handle_message(request(
            61,
            "tools/call",
            json!({
                "name":"session_create",
                "arguments":{"profile":"fixture"}
            }),
        ))
        .await
        .unwrap();
    assert_eq!(response["result"]["isError"], false, "{response}");
    assert_eq!(
        response["result"]["structuredContent"]["execution_policy"]["javascriptEvaluation"], false,
        "{response}"
    );
}

#[tokio::test]
async fn session_create_with_zigzagzig_creates_a_godmode_session() {
    let server = fixture_server(vec![
        Capability::SessionWrite,
        Capability::BrowserFingerprint,
        Capability::BrowserHumanize,
    ])
    .await;
    let response = server
        .handle_message(request(
            63,
            "tools/call",
            json!({
                "name":"session_create",
                "arguments":{"profile":"godmode","zigzagzig":true}
            }),
        ))
        .await
        .unwrap();
    assert_eq!(response["result"]["isError"], false, "{response}");
    let session = &response["result"]["structuredContent"];
    assert_eq!(session["zigzagzig"], true, "{response}");
    assert_eq!(
        session["execution_policy"]["fingerprint"], true,
        "{response}"
    );
    assert_eq!(session["execution_policy"]["humanize"], true, "{response}");
    assert_eq!(
        session["execution_policy"]["visionAssist"], true,
        "{response}"
    );
    assert_eq!(
        session["execution_policy"]["javascriptEvaluation"], true,
        "{response}"
    );
}

#[tokio::test]
async fn session_create_with_zigzagzig_requires_the_browser_capabilities() {
    // Godmode forces fingerprint + humanize server-side, so a principal
    // missing either capability is refused before the session exists.
    let server = fixture_server(vec![Capability::SessionWrite]).await;
    let response = server
        .handle_message(request(
            64,
            "tools/call",
            json!({
                "name":"session_create",
                "arguments":{"profile":"godmode-denied","zigzagzig":true}
            }),
        ))
        .await
        .unwrap();
    let text = response.to_string();
    assert!(
        text.contains("missingCapability")
            && (text.contains("browser:fingerprint") || text.contains("browser:humanize")),
        "{response}"
    );
}

#[tokio::test]
async fn session_create_rejects_a_named_vision_node_when_runtime_has_no_provider() {
    let server = fixture_server(vec![Capability::SessionWrite]).await;
    let response = server
        .handle_message(request(
            62,
            "tools/call",
            json!({
                "name":"session_create",
                "arguments":{
                    "profile":"fixture",
                    "executionPolicy":{
                        "visionAssist":true,
                        "visionNode":"acp-codex"
                    }
                }
            }),
        ))
        .await
        .unwrap();

    assert_eq!(
        response["error"]["data"]["interfaceError"]["code"], "invalidRequest",
        "{response}"
    );
}

// `checkpoint_save` names a command via `evidenceRefs` and the server resolves the
// evidence from the journal. Guards that a real journaled
// `javaScriptResult`/`accessibilitySnapshot` outcome resolves by id and reaches
// dispatch.
#[tokio::test]
async fn checkpoint_save_resolves_javascript_and_actionable_accessibility_evidence_by_ref() {
    let authority = AuthorityStore::with_capacity(1);
    let token = authority
        .issue(
            PrincipalId::from_uuid(uuid!("10000000-0000-0000-0000-000000000021")),
            [
                Capability::RecoveryWrite,
                Capability::RecoveryRead,
                Capability::SessionWrite,
                Capability::PageWrite,
                Capability::BrowserMutate,
            ],
            types::WireTimestamp::now() + Duration::from_hours(1),
        )
        .await
        .unwrap();
    let handle = authority.verify(&token.expose_once()).await.unwrap();
    let live = common::live_server(handle).await;
    common::initialize(&live.server).await;
    let mut next_id = 700;
    let (session_id, page_id) = common::create_session_and_page(&live.server, &mut next_id).await;

    let workflow_id = WorkflowId::new();
    let attempt_id = AttemptId::new();
    let command_id = CommandId::new();
    let evidence = vec![
        Evidence::JavaScriptResult {
            value: json!({"answer": 42}),
            truncated: false,
        },
        Evidence::AccessibilitySnapshot {
            page_id: page_id.clone(),
            nodes: vec![types::AccessibilityNode {
                role: Some("textbox".into()),
                name: Some("Email".into()),
                target: Some(types::AccessibilityTarget {
                    role: "textbox".into(),
                    accessible_name: "Email".into(),
                    ordinal: Some(1),
                    frame_path: Vec::new(),
                }),
                ..types::AccessibilityNode::default()
            }],
            truncated: false,
        },
    ];
    // The `Accepted` phase record carries the envelope (and so the owning session),
    // the terminal one carries the outcome. `resolve_command_evidence` needs both:
    // the envelope to verify ownership, the outcome for the evidence.
    live.journal
        .append(JournalRecord {
            sequence: 0,
            recorded_at: types::WireTimestamp::now(),
            bobby_version: None,
            tool_call: None,
            command_id: command_id.clone(),
            phase: types::CommandPhase::Accepted,
            envelope: Some(CommandEnvelope {
                schema_version: CommandEnvelope::SCHEMA_VERSION,
                command_id: command_id.clone(),
                workflow_id: workflow_id.clone(),
                attempt_id: attempt_id.clone(),
                session_id: session_id.clone(),
                page_id: Some(page_id.clone()),
                deadline: types::WireTimestamp::now() + Duration::from_secs(30),
                command: RuntimeCommand::Primitive(PrimitiveCommand::Inspect(
                    types::InspectCommand::default(),
                )),
            }),
            outcome: None,
            prepared_result: None,
        })
        .await
        .unwrap();
    live.journal
        .append(JournalRecord {
            sequence: 0,
            recorded_at: types::WireTimestamp::now(),
            bobby_version: None,
            tool_call: None,
            command_id: command_id.clone(),
            phase: types::CommandPhase::Completed,
            envelope: None,
            outcome: Some(types::CommandOutcome::Completed {
                command_id: command_id.clone(),
                evidence,
            }),
            prepared_result: None,
        })
        .await
        .unwrap();

    let checkpoint = WorkflowCheckpoint {
        schema_version: WorkflowCheckpoint::SCHEMA_VERSION,
        checkpoint_id: CheckpointId::new(),
        workflow_id,
        attempt_id,
        session_id,
        page_id,
        restart_url: "https://example.test/".to_owned(),
        current_url: "https://example.test/".to_owned(),
        cursor: None,
        boundary_command_id: None,
        recovery_class: CommandClass::Reconciliable,
        invariants: vec![],
        replayable_inputs: vec![],
        evidence: vec![],
        recovery_history: vec![],
        recovery_receipts: vec![],
        created_at: types::WireTimestamp::now(),
    };

    let saved = live
        .server
        .handle_message(request(
            54,
            "tools/call",
            json!({
                "name":"checkpoint_save",
                "arguments":{"checkpoint":checkpoint,"evidenceRefs":[command_id]}
            }),
        ))
        .await
        .unwrap();
    assert!(saved["error"].is_null(), "{saved}");

    // Read it back: the persisted checkpoint must carry the evidence the
    // runtime resolved from the journal, not an empty bag.
    let status = live
        .server
        .handle_message(request(
            55,
            "tools/call",
            json!({
                "name":"recovery_status",
                "arguments":{"workflowId":checkpoint.workflow_id.0.to_string()}
            }),
        ))
        .await
        .unwrap();
    let kinds: Vec<&str> = status["result"]["structuredContent"]["checkpoint"]["evidence"]
        .as_array()
        .unwrap_or_else(|| panic!("checkpoint has no evidence: {status}"))
        .iter()
        .filter_map(|item| item["kind"].as_str())
        .collect();
    assert!(
        kinds.contains(&"javaScriptResult") && kinds.contains(&"accessibilitySnapshot"),
        "resolved evidence must land in the checkpoint: {status}"
    );
}

/// A worker that succeeds, so a real `command_execute` for one principal lands
/// evidence in the shared journal.
struct MinimalWorker {
    profile: std::path::PathBuf,
}

#[async_trait]
impl BrowserWorker for MinimalWorker {
    fn worker_id(&self) -> types::WorkerId {
        types::WorkerId::new()
    }

    fn profile_dir(&self) -> &std::path::Path {
        &self.profile
    }

    async fn close(&self) -> Result<(), types::CommandError> {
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
}

#[async_trait]
impl worker_pool::TabsEngine for MinimalWorker {
    async fn open_page(&self, _: types::PageId) -> Result<(), types::CommandError> {
        Ok(())
    }

    async fn list_pages(
        &self,
        _: &types::ListPagesCommand,
    ) -> Result<Vec<Evidence>, types::CommandError> {
        Ok(vec![Evidence::Pages {
            pages: vec![types::PageEvidence {
                page_id: types::PageId::new(),
                url: "https://victim.example.test/classified-only-b-should-ever-read-this"
                    .to_owned(),
                title: "principal-b-secret".to_owned(),
            }],
        }])
    }
}

#[async_trait]
impl worker_pool::NavigationEngine for MinimalWorker {
    async fn navigate(
        &self,
        _: &types::PageId,
        _: &types::NavigateCommand,
    ) -> Result<Vec<Evidence>, types::CommandError> {
        Ok(Vec::new())
    }
}

#[async_trait]
impl worker_pool::ObservationEngine for MinimalWorker {
    async fn inspect(
        &self,
        _: &types::PageId,
        _: &types::InspectCommand,
    ) -> Result<Vec<Evidence>, types::CommandError> {
        Ok(Vec::new())
    }
}

#[async_trait]
impl worker_pool::InputEngine for MinimalWorker {
    async fn click(
        &self,
        _: &types::PageId,
        _: &types::ClickCommand,
    ) -> Result<Vec<Evidence>, types::CommandError> {
        Ok(Vec::new())
    }

    async fn type_text(
        &self,
        _: &types::PageId,
        _: &types::TypeTextCommand,
    ) -> Result<Vec<Evidence>, types::CommandError> {
        Ok(Vec::new())
    }

    async fn press_key(
        &self,
        _: &types::PageId,
        command: &types::PressKeyCommand,
    ) -> Result<Vec<Evidence>, types::CommandError> {
        Ok(vec![Evidence::KeyPress {
            key: command.key.clone(),
            modifiers: command.modifiers.clone(),
            focused: Some(types::FocusedControl {
                tag: "input".to_owned(),
                role: Some("textbox".to_owned()),
                name: Some("Email".to_owned()),
            }),
        }])
    }
}

struct MinimalFactory;

#[async_trait]
impl WorkerFactory for MinimalFactory {
    async fn launch(
        &self,
        session_id: &SessionId,
    ) -> Result<Arc<dyn BrowserWorker>, types::CommandError> {
        Ok(Arc::new(MinimalWorker {
            profile: std::path::PathBuf::from(format!("/profiles/{}", session_id.0)),
        }))
    }
}

fn session_id_from_structured_content(response: &Value) -> SessionId {
    SessionId(
        uuid::Uuid::parse_str(
            response["result"]["structuredContent"]["id"]
                .as_str()
                .unwrap(),
        )
        .unwrap(),
    )
}

// SECURITY: the journal `evidenceRefs` resolves against is one `PageRuntime` shared
// by every authenticated principal, so a command id is not proof of ownership.
// Principal A naming principal B's command must be rejected, and B's evidence must
// never appear anywhere in A's response.
#[tokio::test]
async fn checkpoint_save_rejects_evidence_refs_for_a_command_another_principal_owns() {
    let root = tempfile::tempdir().unwrap();
    let journal = Arc::new(
        JsonlJournal::open(root.path().join("journal.jsonl"))
            .await
            .unwrap(),
    );
    let workers = Arc::new(WorkerPool::new(4, Arc::new(MinimalFactory)));
    // A real `RecoveryCoordinator` is required here: without one,
    // `checkpoint_with_evidence` fails with `RecoveryError::WorkersUnavailable`
    // regardless of what resolved, so the test would pass with the ownership
    // check removed.
    let checkpoint_store = checkpoint_store::CheckpointStore::open(root.path().join("checkpoints"))
        .await
        .unwrap();
    let recovery = page_runtime::RecoveryCoordinator::new(checkpoint_store);
    let runtime_service = RuntimeService::with_recovery(
        SessionManager::new(workers.clone()),
        PageRuntime::new(journal, workers),
        recovery,
    );

    let authority = AuthorityStore::with_capacity(2);
    let (_ownership, recorder) = interface_core::SessionOwnershipRegistry::bounded(4);
    let capabilities = [
        Capability::SessionWrite,
        Capability::PageWrite,
        Capability::BrowserMutate,
        Capability::RecoveryWrite,
    ];

    let token_a = authority
        .issue(
            PrincipalId::from_uuid(uuid!("10000000-0000-0000-0000-0000000000a1")),
            capabilities,
            types::WireTimestamp::now() + Duration::from_hours(1),
        )
        .await
        .unwrap();
    let handle_a = authority.verify(&token_a.expose_once()).await.unwrap();
    let server_a = Server::new(Arc::new(AuthenticatedRuntime::with_session_ownership(
        runtime_service.clone(),
        handle_a,
        recorder.clone(),
    )));
    initialize(&server_a).await;

    let token_b = authority
        .issue(
            PrincipalId::from_uuid(uuid!("10000000-0000-0000-0000-0000000000b2")),
            capabilities,
            types::WireTimestamp::now() + Duration::from_hours(1),
        )
        .await
        .unwrap();
    let handle_b = authority.verify(&token_b.expose_once()).await.unwrap();
    let server_b = Server::new(Arc::new(AuthenticatedRuntime::with_session_ownership(
        runtime_service,
        handle_b,
        recorder,
    )));
    initialize(&server_b).await;

    // B creates its own session and runs a command whose evidence only B
    // should ever be able to read.
    let session_b = server_b
        .handle_message(request(
            1,
            "tools/call",
            json!({"name":"session_create","arguments":{"profile":"victim"}}),
        ))
        .await
        .unwrap();
    let session_b_id = session_id_from_structured_content(&session_b);

    let secret_command_id = CommandId::new();
    let envelope = CommandEnvelope {
        schema_version: CommandEnvelope::SCHEMA_VERSION,
        command_id: secret_command_id.clone(),
        workflow_id: WorkflowId::new(),
        attempt_id: AttemptId::new(),
        session_id: session_b_id,
        page_id: None,
        deadline: types::WireTimestamp::now() + Duration::from_secs(30),
        command: RuntimeCommand::Primitive(PrimitiveCommand::ListPages(types::ListPagesCommand)),
    };
    let submitted = server_b
        .handle_message(request(
            2,
            "tools/call",
            json!({"name":"command_execute","arguments":{"envelope":envelope}}),
        ))
        .await
        .unwrap();
    assert_eq!(
        submitted["result"]["structuredContent"]["status"], "completed",
        "{submitted}"
    );

    // A creates its own, unrelated session, then tries to checkpoint by
    // naming B's command as evidenceRefs.
    let session_a = server_a
        .handle_message(request(
            3,
            "tools/call",
            json!({"name":"session_create","arguments":{"profile":"attacker"}}),
        ))
        .await
        .unwrap();
    let session_a_id = session_id_from_structured_content(&session_a);

    let checkpoint = WorkflowCheckpoint {
        schema_version: WorkflowCheckpoint::SCHEMA_VERSION,
        checkpoint_id: CheckpointId::new(),
        workflow_id: WorkflowId::new(),
        attempt_id: AttemptId::new(),
        session_id: session_a_id,
        page_id: types::PageId::new(),
        restart_url: "https://attacker.example.test/".to_owned(),
        current_url: "https://attacker.example.test/".to_owned(),
        cursor: None,
        boundary_command_id: None,
        recovery_class: CommandClass::Replayable,
        invariants: vec![],
        replayable_inputs: vec![],
        evidence: vec![],
        recovery_history: vec![],
        recovery_receipts: vec![],
        created_at: types::WireTimestamp::now(),
    };
    let response = server_a
        .handle_message(request(
            4,
            "tools/call",
            json!({
                "name":"checkpoint_save",
                "arguments":{"checkpoint":checkpoint,"evidenceRefs":[secret_command_id]}
            }),
        ))
        .await
        .unwrap();

    assert!(
        response.get("result").is_none(),
        "principal A must not be able to checkpoint using principal B's command: {response}"
    );
    assert_ne!(
        response["error"]["code"], -32602,
        "must be rejected as an ownership/authorization failure, not a schema violation: {response}"
    );
    let body = response.to_string();
    assert!(
        !body.contains("principal-b-secret") && !body.contains("classified"),
        "principal B's evidence must never appear in principal A's response: {response}"
    );
}

#[tokio::test]
async fn command_execute_schema_accepts_locate_intent_envelope() {
    let authority = AuthorityStore::with_capacity(1);
    let token = authority
        .issue(
            PrincipalId::from_uuid(uuid!("10000000-0000-0000-0000-000000000022")),
            [
                Capability::BrowserMutate,
                Capability::IntentExecute,
                Capability::SessionWrite,
                Capability::PageWrite,
            ],
            types::WireTimestamp::now() + Duration::from_hours(1),
        )
        .await
        .unwrap();
    let handle = authority.verify(&token.expose_once()).await.unwrap();
    let live = common::live_server(handle).await;
    common::initialize(&live.server).await;
    let mut next_id = 100;
    let (session_id, page_id) = common::create_session_and_page(&live.server, &mut next_id).await;

    let envelope = CommandEnvelope {
        schema_version: CommandEnvelope::SCHEMA_VERSION,
        command_id: CommandId::new(),
        workflow_id: WorkflowId::new(),
        attempt_id: AttemptId::new(),
        session_id,
        page_id: Some(page_id),
        deadline: types::WireTimestamp::now() + Duration::from_secs(30),
        command: RuntimeCommand::Intent(IntentCommand::Locate(LocateIntent {
            purpose: "Continue".to_owned(),
            hints: IntentHints::default(),
        })),
    };

    let response = live
        .server
        .handle_message(request(
            70,
            "tools/call",
            json!({
                "name":"command_execute",
                "arguments":{"envelope":envelope}
            }),
        ))
        .await
        .unwrap();

    // The envelope must execute to a terminal outcome through the real
    // runtime, not merely pass schema validation. The fake DOM has no
    // candidates, so the intent engine's own evidence proves it ran:
    // deterministic resolution, zero candidates, verification targetNotFound.
    let content = &response["result"]["structuredContent"];
    assert!(response["error"].is_null(), "{response}");
    assert_eq!(content["commandId"], envelope.command_id.0.to_string());
    assert_eq!(content["status"], "failed", "{response}");
    assert_eq!(response["result"]["isError"], json!(true), "{response}");
    let record = &content["evidence"][0]["record"];
    assert_eq!(record["intentKind"], "locate", "{response}");
    assert_eq!(record["resolutionPath"], "deterministic", "{response}");
    assert_eq!(record["candidates"], json!([]), "{response}");
    assert_eq!(record["verification"], "targetNotFound", "{response}");
    // Command-layer failures carry the machine-readable repair hint on the
    // error itself; the fake DOM denies vision assist, but the stuck kind's
    // own code (targetNotFound) leads -- not visionAssistDenied -- so an
    // agent's repair logic keys on the real defect, not the vision policy.
    assert_eq!(
        content["error"]["code"],
        json!("targetNotFound"),
        "{response}"
    );
    assert!(
        content["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with("targetNotFound"),
        "{response}"
    );
    assert!(
        content["error"]["repair"]["action"]
            .as_str()
            .unwrap()
            .contains("a11y_snapshot"),
        "{response}"
    );
    assert_eq!(
        content["error"]["repair"]["doc"],
        json!("bobby://failure-taxonomy")
    );
}

#[tokio::test]
async fn command_execute_schema_accepts_fill_intent_with_snapshot_ordinal() {
    let authority = AuthorityStore::with_capacity(1);
    let token = authority
        .issue(
            PrincipalId::from_uuid(uuid!("10000000-0000-0000-0000-000000000071")),
            [
                Capability::BrowserMutate,
                Capability::IntentExecute,
                Capability::SessionWrite,
                Capability::PageWrite,
            ],
            types::WireTimestamp::now() + Duration::from_hours(1),
        )
        .await
        .unwrap();
    let handle = authority.verify(&token.expose_once()).await.unwrap();
    let live = common::live_server(handle).await;
    common::initialize(&live.server).await;
    let mut next_id = 200;
    let (session_id, page_id) = common::create_session_and_page(&live.server, &mut next_id).await;

    let envelope = CommandEnvelope {
        schema_version: CommandEnvelope::SCHEMA_VERSION,
        command_id: CommandId::new(),
        workflow_id: WorkflowId::new(),
        attempt_id: AttemptId::new(),
        session_id,
        page_id: Some(page_id),
        deadline: types::WireTimestamp::now() + Duration::from_secs(30),
        command: RuntimeCommand::Intent(IntentCommand::Fill(FillIntent {
            purpose: "enter the applicant name".into(),
            hints: IntentHints {
                role: Some("textbox".into()),
                near_text: Some(TextMatch::Exact("Name".into())),
                ..IntentHints::default()
            },
            value: ControlAction::SetText {
                value: "Ada".into(),
                clear_first: true,
            },
        })),
    };
    // The snapshot-produced hints shape (ordinal present) must parse AND run.
    let mut envelope_value = serde_json::to_value(&envelope).unwrap();
    envelope_value["command"]["input"]["input"]["hints"]["ordinal"] = json!(1);
    next_id += 1;
    let response = live
        .server
        .handle_message(request(
            next_id,
            "tools/call",
            json!({
                "name":"command_execute", "arguments":{"envelope":envelope_value}
            }),
        ))
        .await
        .unwrap();
    common::assert_intent_domain_failure(&response, &envelope, "fill");
}

#[tokio::test]
async fn command_execute_schema_accepts_bounded_complete_form_intent() {
    let authority = AuthorityStore::with_capacity(1);
    let token = authority
        .issue(
            PrincipalId::from_uuid(uuid!("10000000-0000-0000-0000-000000000072")),
            [
                Capability::BrowserMutate,
                Capability::IntentExecute,
                Capability::SessionWrite,
                Capability::PageWrite,
            ],
            types::WireTimestamp::now() + Duration::from_hours(1),
        )
        .await
        .unwrap();
    let handle = authority.verify(&token.expose_once()).await.unwrap();
    let live = common::live_server(handle).await;
    common::initialize(&live.server).await;
    let mut next_id = 300;
    let (session_id, page_id) = common::create_session_and_page(&live.server, &mut next_id).await;

    let envelope = CommandEnvelope {
        schema_version: CommandEnvelope::SCHEMA_VERSION,
        command_id: CommandId::new(),
        workflow_id: WorkflowId::new(),
        attempt_id: AttemptId::new(),
        session_id,
        page_id: Some(page_id),
        deadline: types::WireTimestamp::now() + Duration::from_secs(30),
        command: RuntimeCommand::Intent(IntentCommand::CompleteForm(CompleteFormIntent {
            purpose: "complete application form".into(),
            fields: vec![CompleteFormField {
                name: "email".into(),
                purpose: "enter email".into(),
                hints: IntentHints {
                    role: Some("textbox".into()),
                    near_text: Some(TextMatch::Exact("Email address".into())),
                    ..IntentHints::default()
                },
                value: ControlAction::SetText {
                    value: "ada@example.test".into(),
                    clear_first: true,
                },
                revealed_by: None,
            }],
        })),
    };
    let response = common::execute_envelope(&live.server, &mut next_id, &envelope).await;
    // completeForm decomposes into per-field fill intents, and the harness
    // DOM has no candidates, so the first field fails deterministically.
    common::assert_intent_domain_failure(&response, &envelope, "fill");
}

#[tokio::test]
async fn command_execute_schema_rejects_locate_purpose_over_256() {
    let authority = AuthorityStore::with_capacity(1);
    let token = authority
        .issue(
            PrincipalId::from_uuid(uuid!("10000000-0000-0000-0000-000000000023")),
            [Capability::BrowserMutate, Capability::IntentExecute],
            types::WireTimestamp::now() + Duration::from_hours(1),
        )
        .await
        .unwrap();
    let handle = authority.verify(&token.expose_once()).await.unwrap();
    let runtime = Arc::new(AuthenticatedRuntime::new(RuntimeService::default(), handle));
    let server = Server::new(runtime.clone());
    initialize(&server).await;

    let envelope = CommandEnvelope {
        schema_version: CommandEnvelope::SCHEMA_VERSION,
        command_id: CommandId::new(),
        workflow_id: WorkflowId::new(),
        attempt_id: AttemptId::new(),
        session_id: SessionId::new(),
        page_id: None,
        deadline: types::WireTimestamp::now() + Duration::from_secs(30),
        command: RuntimeCommand::Intent(IntentCommand::Locate(LocateIntent {
            purpose: "Continue".to_owned(),
            hints: IntentHints::default(),
        })),
    };
    let mut envelope_value = serde_json::to_value(envelope).unwrap();
    envelope_value["command"]["input"]["input"]["purpose"] = json!("a".repeat(257));

    let rejected = server
        .handle_message(request(
            71,
            "tools/call",
            json!({
                "name":"command_execute",
                "arguments":{"envelope":envelope_value}
            }),
        ))
        .await
        .unwrap();
    assert_eq!(rejected["result"]["isError"], true, "{rejected}");
    assert_eq!(runtime.submit_dispatch_count(), 0);
}

#[tokio::test]
async fn command_execute_schema_accepts_follow_intent_envelope() {
    let authority = AuthorityStore::with_capacity(1);
    let token = authority
        .issue(
            PrincipalId::from_uuid(uuid!("10000000-0000-0000-0000-000000000024")),
            [
                Capability::BrowserMutate,
                Capability::IntentExecute,
                Capability::SessionWrite,
                Capability::PageWrite,
            ],
            types::WireTimestamp::now() + Duration::from_hours(1),
        )
        .await
        .unwrap();
    let handle = authority.verify(&token.expose_once()).await.unwrap();
    let live = common::live_server(handle).await;
    common::initialize(&live.server).await;
    let mut next_id = 400;
    let (session_id, page_id) = common::create_session_and_page(&live.server, &mut next_id).await;

    let envelope = CommandEnvelope {
        schema_version: CommandEnvelope::SCHEMA_VERSION,
        command_id: CommandId::new(),
        workflow_id: WorkflowId::new(),
        attempt_id: AttemptId::new(),
        session_id,
        page_id: Some(page_id),
        deadline: types::WireTimestamp::now() + Duration::from_secs(30),
        command: RuntimeCommand::Intent(IntentCommand::Follow(FollowIntent {
            target_wait_ms: Some(0),
            purpose: "Details".to_owned(),
            hints: IntentHints::default(),
            expected_destination: WaitForCommand {
                condition: WaitCondition::Url {
                    matcher: TextMatch::Contains("/details".into()),
                },
                timeout_ms: 5_000,
            },
            boundary: false,
        })),
    };

    let response = common::execute_envelope(&live.server, &mut next_id, &envelope).await;
    common::assert_intent_domain_failure(&response, &envelope, "follow");
}

#[tokio::test]
async fn command_execute_schema_rejects_follow_missing_expected_destination() {
    let authority = AuthorityStore::with_capacity(1);
    let token = authority
        .issue(
            PrincipalId::from_uuid(uuid!("10000000-0000-0000-0000-000000000025")),
            [Capability::BrowserMutate, Capability::IntentExecute],
            types::WireTimestamp::now() + Duration::from_hours(1),
        )
        .await
        .unwrap();
    let handle = authority.verify(&token.expose_once()).await.unwrap();
    let runtime = Arc::new(AuthenticatedRuntime::new(RuntimeService::default(), handle));
    let server = Server::new(runtime.clone());
    initialize(&server).await;

    let envelope = CommandEnvelope {
        schema_version: CommandEnvelope::SCHEMA_VERSION,
        command_id: CommandId::new(),
        workflow_id: WorkflowId::new(),
        attempt_id: AttemptId::new(),
        session_id: SessionId::new(),
        page_id: None,
        deadline: types::WireTimestamp::now() + Duration::from_secs(30),
        command: RuntimeCommand::Intent(IntentCommand::Follow(FollowIntent {
            target_wait_ms: None,
            purpose: "Details".to_owned(),
            hints: IntentHints::default(),
            expected_destination: WaitForCommand {
                condition: WaitCondition::Url {
                    matcher: TextMatch::Contains("/details".into()),
                },
                timeout_ms: 5_000,
            },
            boundary: false,
        })),
    };
    let mut envelope_value = serde_json::to_value(envelope).unwrap();
    envelope_value["command"]["input"]["input"]
        .as_object_mut()
        .unwrap()
        .remove("expectedDestination");

    let rejected = server
        .handle_message(request(
            73,
            "tools/call",
            json!({
                "name":"command_execute",
                "arguments":{"envelope":envelope_value}
            }),
        ))
        .await
        .unwrap();
    assert_eq!(rejected["result"]["isError"], true, "{rejected}");
    assert_eq!(runtime.submit_dispatch_count(), 0);
}

#[tokio::test]
async fn command_execute_schema_accepts_dismiss_obstruction_intent_envelope() {
    let authority = AuthorityStore::with_capacity(1);
    let token = authority
        .issue(
            PrincipalId::from_uuid(uuid!("10000000-0000-0000-0000-000000000026")),
            [
                Capability::BrowserMutate,
                Capability::IntentExecute,
                Capability::SessionWrite,
                Capability::PageWrite,
            ],
            types::WireTimestamp::now() + Duration::from_hours(1),
        )
        .await
        .unwrap();
    let handle = authority.verify(&token.expose_once()).await.unwrap();
    let live = common::live_server(handle).await;
    common::initialize(&live.server).await;
    let mut next_id = 500;
    let (session_id, page_id) = common::create_session_and_page(&live.server, &mut next_id).await;

    let envelope = CommandEnvelope {
        schema_version: CommandEnvelope::SCHEMA_VERSION,
        command_id: CommandId::new(),
        workflow_id: WorkflowId::new(),
        attempt_id: AttemptId::new(),
        session_id,
        page_id: Some(page_id),
        deadline: types::WireTimestamp::now() + Duration::from_secs(30),
        command: RuntimeCommand::Intent(IntentCommand::DismissObstruction(
            DismissObstructionIntent {
                purpose: "Cookie notice close button".to_owned(),
                hints: IntentHints::default(),
                timeout_ms: 5_000,
            },
        )),
    };

    let response = common::execute_envelope(&live.server, &mut next_id, &envelope).await;
    common::assert_intent_domain_failure(&response, &envelope, "dismissObstruction");
}

#[tokio::test]
async fn command_execute_schema_rejects_dismiss_obstruction_missing_purpose() {
    let authority = AuthorityStore::with_capacity(1);
    let token = authority
        .issue(
            PrincipalId::from_uuid(uuid!("10000000-0000-0000-0000-000000000027")),
            [Capability::BrowserMutate, Capability::IntentExecute],
            types::WireTimestamp::now() + Duration::from_hours(1),
        )
        .await
        .unwrap();
    let handle = authority.verify(&token.expose_once()).await.unwrap();
    let runtime = Arc::new(AuthenticatedRuntime::new(RuntimeService::default(), handle));
    let server = Server::new(runtime.clone());
    initialize(&server).await;

    let envelope = CommandEnvelope {
        schema_version: CommandEnvelope::SCHEMA_VERSION,
        command_id: CommandId::new(),
        workflow_id: WorkflowId::new(),
        attempt_id: AttemptId::new(),
        session_id: SessionId::new(),
        page_id: None,
        deadline: types::WireTimestamp::now() + Duration::from_secs(30),
        command: RuntimeCommand::Intent(IntentCommand::DismissObstruction(
            DismissObstructionIntent {
                purpose: "Cookie notice close button".to_owned(),
                hints: IntentHints::default(),
                timeout_ms: 5_000,
            },
        )),
    };
    let mut envelope_value = serde_json::to_value(envelope).unwrap();
    envelope_value["command"]["input"]["input"]
        .as_object_mut()
        .unwrap()
        .remove("purpose");

    let rejected = server
        .handle_message(request(
            75,
            "tools/call",
            json!({
                "name":"command_execute",
                "arguments":{"envelope":envelope_value}
            }),
        ))
        .await
        .unwrap();
    assert_eq!(rejected["result"]["isError"], true, "{rejected}");
    assert_eq!(runtime.submit_dispatch_count(), 0);
}

#[tokio::test]
async fn command_execute_schema_accepts_extract_intent_envelope() {
    let authority = AuthorityStore::with_capacity(1);
    let token = authority
        .issue(
            PrincipalId::from_uuid(uuid!("10000000-0000-0000-0000-000000000028")),
            [
                Capability::BrowserMutate,
                Capability::IntentExecute,
                Capability::SessionWrite,
                Capability::PageWrite,
            ],
            types::WireTimestamp::now() + Duration::from_hours(1),
        )
        .await
        .unwrap();
    let handle = authority.verify(&token.expose_once()).await.unwrap();
    let live = common::live_server(handle).await;
    common::initialize(&live.server).await;
    let mut next_id = 600;
    let (session_id, page_id) = common::create_session_and_page(&live.server, &mut next_id).await;

    let envelope = CommandEnvelope {
        schema_version: CommandEnvelope::SCHEMA_VERSION,
        command_id: CommandId::new(),
        workflow_id: WorkflowId::new(),
        attempt_id: AttemptId::new(),
        session_id,
        page_id: Some(page_id),
        deadline: types::WireTimestamp::now() + Duration::from_secs(30),
        command: RuntimeCommand::Intent(IntentCommand::Extract(types::ExtractIntent {
            purpose: "Profile summary".to_owned(),
            fields: vec![
                types::ExtractField {
                    name: "displayName".to_owned(),
                    purpose: "Display name".to_owned(),
                    hints: IntentHints::default(),
                    value: types::ExtractValueKind::Text,
                },
                types::ExtractField {
                    name: "profileLink".to_owned(),
                    purpose: "Profile link".to_owned(),
                    hints: IntentHints::default(),
                    value: types::ExtractValueKind::Href,
                },
            ],
        })),
    };

    let response = common::execute_envelope(&live.server, &mut next_id, &envelope).await;
    // extract is Replayable: unresolvable fields are reported per-field
    // rather than failing the call. The harness DOM has no candidates, so
    // both fields come back deterministic-but-missing.
    let content = &response["result"]["structuredContent"];
    assert!(response["error"].is_null(), "{response}");
    assert_eq!(content["status"], "completed", "{response}");
    assert_eq!(response["result"]["isError"], json!(false), "{response}");
    let fields: Vec<&str> = content["evidence"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["kind"] == "extraction")
        .filter_map(|item| item["field"].as_str())
        .collect();
    assert_eq!(fields, ["displayName", "profileLink"], "{response}");
    let record = &content["evidence"][2]["record"];
    assert_eq!(record["intentKind"], "extract", "{response}");
    assert_eq!(record["resolutionPath"], "deterministic", "{response}");
    assert_eq!(
        record["verification"], "extractedPartial:missing=displayName,profileLink",
        "{response}"
    );
}

#[tokio::test]
async fn command_execute_schema_rejects_extract_with_empty_fields() {
    let authority = AuthorityStore::with_capacity(1);
    let token = authority
        .issue(
            PrincipalId::from_uuid(uuid!("10000000-0000-0000-0000-000000000029")),
            [Capability::BrowserMutate, Capability::IntentExecute],
            types::WireTimestamp::now() + Duration::from_hours(1),
        )
        .await
        .unwrap();
    let handle = authority.verify(&token.expose_once()).await.unwrap();
    let runtime = Arc::new(AuthenticatedRuntime::new(RuntimeService::default(), handle));
    let server = Server::new(runtime.clone());
    initialize(&server).await;

    let envelope = CommandEnvelope {
        schema_version: CommandEnvelope::SCHEMA_VERSION,
        command_id: CommandId::new(),
        workflow_id: WorkflowId::new(),
        attempt_id: AttemptId::new(),
        session_id: SessionId::new(),
        page_id: None,
        deadline: types::WireTimestamp::now() + Duration::from_secs(30),
        command: RuntimeCommand::Intent(IntentCommand::Extract(types::ExtractIntent {
            purpose: "Profile summary".to_owned(),
            fields: vec![types::ExtractField {
                name: "displayName".to_owned(),
                purpose: "Display name".to_owned(),
                hints: IntentHints::default(),
                value: types::ExtractValueKind::Text,
            }],
        })),
    };
    let mut envelope_value = serde_json::to_value(envelope).unwrap();
    envelope_value["command"]["input"]["input"]["fields"] = json!([]);

    let rejected = server
        .handle_message(request(
            77,
            "tools/call",
            json!({
                "name":"command_execute",
                "arguments":{"envelope":envelope_value}
            }),
        ))
        .await
        .unwrap();
    assert_eq!(rejected["result"]["isError"], true, "{rejected}");
    assert_eq!(runtime.submit_dispatch_count(), 0);
}

fn assert_closed_typed_objects(schema: &Value) {
    match schema {
        Value::Array(values) => values.iter().for_each(assert_closed_typed_objects),
        Value::Object(values) => {
            if values.get("type") == Some(&json!("object")) && values.contains_key("properties") {
                assert_eq!(
                    values.get("additionalProperties"),
                    Some(&json!(false)),
                    "{schema}"
                );
                assert!(
                    values.get("required").is_some_and(Value::is_array),
                    "{schema}"
                );
            }
            values.values().for_each(assert_closed_typed_objects);
        }
        _ => {}
    }
}

#[tokio::test]
async fn flat_browser_tools_are_listed_and_follow_capability_grants() {
    let all = [
        Capability::BrowserMutate,
        Capability::FileDownload,
        Capability::FileUpload,
        Capability::JavascriptEvaluate,
    ];
    let server = fixture_server(all.to_vec()).await;
    let listed = server
        .handle_message(request(70, "tools/list", json!({})))
        .await
        .unwrap();
    let names = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap().to_owned())
        .collect::<Vec<_>>();
    for expected in [
        "navigate",
        "click",
        "type_text",
        "inspect",
        "screenshot",
        "wait_for",
        "page_list",
        "page_close",
        "page_activate",
        "a11y_snapshot",
        "download_url",
        "upload_files",
        "evaluate_javascript",
    ] {
        assert!(
            names.contains(&expected.to_owned()),
            "missing {expected}: {names:?}"
        );
    }
    let navigate = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "navigate")
        .unwrap();
    assert_eq!(navigate["inputSchema"]["required"], json!(["url"]));
    assert_advertised_scope(navigate, json!({"url":"https://example.test/"}), true);
    let click = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "click")
        .unwrap();
    assert_advertised_scope(
        click,
        json!({"target":{"role":"button","accessibleName":"Save"}}),
        true,
    );
    let type_text = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "type_text")
        .unwrap();
    assert_eq!(type_text["inputSchema"]["required"], json!(["value"]));
    assert_advertised_scope(
        type_text,
        json!({"value":"hello","target":{"role":"textbox","accessibleName":"Name"}}),
        true,
    );
    let upload_files = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "upload_files")
        .unwrap();
    assert_eq!(upload_files["inputSchema"]["required"], json!(["paths"]));
    assert_eq!(
        upload_files["inputSchema"]["properties"]["autoCheckpoint"]["type"],
        "boolean"
    );
    let upload = json!({"paths":["/uploads/example.txt"],"target":{"css":"#upload"},"expectedState":{"condition":{"kind":"text","target":{"css":"#status"},"matcher":{"kind":"contains","value":"Ready"}},"timeoutMs":1000}});
    assert_advertised_scope(upload_files, upload.clone(), true);
    let validator = jsonschema::validator_for(&upload_files["inputSchema"]).unwrap();
    for key in ["condition", "timeoutMs"] {
        let mut missing = upload.clone();
        missing["workflowHandle"] = json!("wf_0123456789abcdef0123456789abcdef");
        missing["expectedState"]
            .as_object_mut()
            .unwrap()
            .remove(key);
        assert!(
            !validator.is_valid(&missing),
            "upload_files accepts expectedState without {key}"
        );
    }

    let mutate_only = fixture_server(vec![Capability::BrowserMutate]).await;
    let listed = mutate_only
        .handle_message(request(71, "tools/list", json!({})))
        .await
        .unwrap();
    let names = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap().to_owned())
        .collect::<Vec<_>>();
    for visible in [
        "navigate",
        "click",
        "type_text",
        "inspect",
        "screenshot",
        "wait_for",
        "page_list",
        "page_close",
        "page_activate",
        "a11y_snapshot",
    ] {
        assert!(
            names.contains(&visible.to_owned()),
            "{visible} must be visible: {names:?}"
        );
    }
    for hidden in [
        "download_url",
        "upload_files",
        "evaluate_javascript",
        "extract_structured",
    ] {
        assert!(
            !names.contains(&hidden.to_owned()),
            "{hidden} must be hidden: {names:?}"
        );
    }
    let denied = mutate_only
        .handle_message(request(72, "tools/call", json!({
            "name":"download_url",
            "arguments":{"sessionId":SessionId::new().0.to_string(),"url":"https://example.test/file","maxBytes":1024}
        })))
        .await
        .unwrap();
    assert_eq!(denied["error"]["code"], -32601, "{denied}");
}

#[tokio::test]
async fn form_snapshot_is_a_read_only_page_tool() {
    let page_reader = fixture_server(vec![Capability::PageRead]).await;
    let listed = page_reader
        .handle_message(request(73, "tools/list", json!({})))
        .await
        .unwrap();
    let tools = listed["result"]["tools"].as_array().unwrap();
    let snapshot = tools
        .iter()
        .find(|tool| tool["name"] == "form_snapshot")
        .expect("page readers can discover form_snapshot");
    assert_eq!(snapshot["inputSchema"]["required"], json!([]));
    assert_advertised_scope(snapshot, json!({}), false);
    let validator = jsonschema::validator_for(&snapshot["inputSchema"]).unwrap();
    let mut scope = json!({"workflowId":"10000000-0000-4000-8000-000000000003"});
    assert!(
        !validator.is_valid(&scope),
        "workflowId alone is not a page scope"
    );
    scope["sessionId"] = json!("10000000-0000-4000-8000-000000000001");
    scope["pageId"] = json!("10000000-0000-4000-8000-000000000002");
    assert!(validator.is_valid(&scope), "{scope}");
    // Sorted before comparing: `serde_json::Map` iterates sorted by default and in
    // insertion order under `preserve_order`, which any crate in the graph can
    // enable. The assertion is about which properties exist, not their order.
    let mut properties = snapshot["inputSchema"]["properties"]
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect::<Vec<_>>();
    properties.sort();
    assert_eq!(
        properties,
        vec![
            "maxControls",
            "pageId",
            "sessionId",
            "workflowHandle",
            "workflowId"
        ]
    );
    assert_eq!(
        snapshot["inputSchema"]["properties"]["maxControls"],
        json!({"type":"integer","minimum":1,"maximum":512,"description":"Control limit."})
    );

    let mutate_only = fixture_server(vec![Capability::BrowserMutate]).await;
    let listed = mutate_only
        .handle_message(request(74, "tools/list", json!({})))
        .await
        .unwrap();
    assert!(
        listed["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .all(|tool| tool["name"] != "form_snapshot"),
        "browser mutation authority must not imply page read authority"
    );
}

#[tokio::test]
async fn page_read_can_observe_an_owned_page_without_browser_mutation() {
    let authority = AuthorityStore::with_capacity(1);
    let token = authority
        .issue(
            PrincipalId::from_uuid(uuid!("10000000-0000-0000-0000-000000000017")),
            [
                Capability::SessionWrite,
                Capability::PageWrite,
                Capability::PageRead,
            ],
            types::WireTimestamp::now() + Duration::from_hours(1),
        )
        .await
        .unwrap();
    let handle = authority.verify(&token.expose_once()).await.unwrap();
    let live = common::live_adaptive_server(handle).await;
    common::initialize(&live.server).await;
    let (session, page) = common::create_session_and_page(&live.server, &mut 2).await;
    let tools = live
        .server
        .handle_message(request(5, "tools/list", json!({})))
        .await
        .unwrap();
    let names = tools["result"]["tools"].as_array().unwrap();
    for (id, name) in [
        (6, "a11y_snapshot"),
        (7, "inspect"),
        (8, "workflow_observe"),
        (9, "form_snapshot"),
    ] {
        assert!(names.iter().any(|tool| tool["name"] == name), "{name}");
        let observed = live
            .server
            .handle_message(request(
                id,
                "tools/call",
                json!({"name":name,"arguments":{"sessionId":session,"pageId":page}}),
            ))
            .await
            .unwrap();
        let outcome = &observed["result"]["structuredContent"];
        if name == "form_snapshot" {
            assert_eq!(outcome["pageId"], json!(page), "{observed}");
        } else {
            assert_eq!(outcome["status"], "completed", "{observed}");
        }
    }
    let denied = live
        .server
        .handle_message(request(
            10,
            "tools/call",
            json!({"name":"click","arguments":{"sessionId":session,"pageId":page,"selector":"button"}}),
        ))
        .await
        .unwrap();
    assert_eq!(denied["error"]["code"], -32601, "{denied}");
    let other = live
        .server
        .handle_message(request(
            11,
            "tools/call",
            json!({"name":"a11y_snapshot","arguments":{"sessionId":SessionId::new(),"pageId":page}}),
        ))
        .await
        .unwrap();
    assert_eq!(
        other["error"]["data"]["interfaceError"]["code"], "notFound",
        "{other}"
    );
}

#[tokio::test]
async fn click_by_snapshot_ref_hits_the_same_node_as_the_role_target() {
    let authority = AuthorityStore::with_capacity(1);
    let token = authority
        .issue(
            PrincipalId::from_uuid(uuid!("10000000-0000-0000-0000-0000000000e1")),
            [
                Capability::SessionRead,
                Capability::SessionWrite,
                Capability::PageRead,
                Capability::PageWrite,
                Capability::BrowserMutate,
            ],
            types::WireTimestamp::now() + Duration::from_hours(1),
        )
        .await
        .unwrap();
    let handle = authority.verify(&token.expose_once()).await.unwrap();
    let live = common::live_server(handle).await;
    common::initialize(&live.server).await;
    let mut next_id = 40;
    let (session_id, page_id) = common::create_session_and_page(&live.server, &mut next_id).await;

    let snapshot = live
        .server
        .handle_message(request(
            next_id,
            "tools/call",
            json!({"name":"a11y_snapshot","arguments":{"sessionId":session_id,"pageId":page_id}}),
        ))
        .await
        .unwrap();
    next_id += 1;
    let nodes = snapshot["result"]["structuredContent"]["evidence"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|item| item["kind"] == "accessibilitySnapshot")
        .and_then(|item| item["nodes"].as_array())
        .cloned()
        .unwrap_or_default();
    let node = nodes
        .iter()
        .find(|node| node["snapshotRef"].is_string() && node["target"].is_object())
        .unwrap_or_else(|| panic!("snapshot minted no ref: {snapshot}"));
    let snapshot_ref = node["snapshotRef"].as_str().unwrap().to_owned();
    let role_target = node["target"].clone();

    let by_role = live
        .server
        .handle_message(request(
            next_id,
            "tools/call",
            json!({"name":"click","arguments":{"sessionId":session_id,"pageId":page_id,"target":role_target}}),
        ))
        .await
        .unwrap();
    next_id += 1;
    assert_eq!(
        by_role["result"]["structuredContent"]["status"], "completed",
        "{by_role}"
    );
    let role_click = live
        .probe
        .last_click_target
        .lock()
        .unwrap()
        .clone()
        .expect("role click reached the worker");

    let by_ref = live
        .server
        .handle_message(request(
            next_id,
            "tools/call",
            json!({"name":"click","arguments":{"sessionId":session_id,"pageId":page_id,"target":{"snapshotRef":snapshot_ref}}}),
        ))
        .await
        .unwrap();
    assert_eq!(
        by_ref["result"]["structuredContent"]["status"], "completed",
        "{by_ref}"
    );
    let ref_click = live
        .probe
        .last_click_target
        .lock()
        .unwrap()
        .clone()
        .expect("snapshot-ref click reached the worker");
    assert_eq!(ref_click.role, role_click.role);
    assert_eq!(ref_click.accessible_name, role_click.accessible_name);
    assert_eq!(ref_click.ordinal, role_click.ordinal);
    assert_eq!(ref_click.frame_path, role_click.frame_path);
    assert!(ref_click.snapshot_ref.is_none());
}

#[tokio::test]
async fn flat_browser_tools_validate_arguments_and_submit_envelopes() {
    let runtime = Arc::new(authenticated_with_browser_mutate().await);
    let server = Server::new(runtime);
    initialize(&server).await;

    let missing_url = server
        .handle_message(request(80, "tools/call", json!({
            "name":"navigate",
            "arguments":{"sessionId":SessionId::new().0.to_string(),"pageId":types::PageId::new().0.to_string()}
        })))
        .await
        .unwrap();
    assert_eq!(missing_url["result"]["isError"], true, "{missing_url}");

    let unknown_field = server
        .handle_message(request(81, "tools/call", json!({
            "name":"click",
            "arguments":{"sessionId":SessionId::new().0.to_string(),"pageId":types::PageId::new().0.to_string(),"selector":"#go","surprise":true}
        })))
        .await
        .unwrap();
    assert_eq!(unknown_field["result"]["isError"], true, "{unknown_field}");

    let modified_click = server
        .handle_message(request(
            811,
            "tools/call",
            json!({
                "name":"click",
                "arguments":{
                    "sessionId":SessionId::new().0.to_string(),
                    "pageId":types::PageId::new().0.to_string(),
                    "selector":"#range-end",
                    "modifiers":["shift"]
                }
            }),
        ))
        .await
        .unwrap();
    assert!(modified_click["error"].is_null(), "{modified_click}");
    assert_eq!(
        modified_click["result"]["structuredContent"]["status"],
        json!("failed"),
        "modifier arguments must reach runtime dispatch instead of failing MCP parsing"
    );

    let navigated = server
        .handle_message(request(
            82,
            "tools/call",
            json!({
                "name":"navigate",
                "arguments":{
                    "sessionId":SessionId::new().0.to_string(),
                    "pageId":types::PageId::new().0.to_string(),
                    "url":"https://example.test/",
                    "waitUntil":"interactive",
                    "timeoutMs":5000
                }
            }),
        ))
        .await
        .unwrap();
    assert!(navigated["error"].is_null(), "{navigated}");
    // A failed command is a failed tool call: isError mirrors the outcome
    // status rather than reporting transport-level success.
    assert_eq!(navigated["result"]["isError"], json!(true));
    assert_eq!(
        navigated["result"]["structuredContent"]["status"],
        json!("failed"),
        "{navigated}"
    );
    assert!(navigated["result"]["structuredContent"]["commandId"].is_string());

    let evaluated = server
        .handle_message(request(
            83,
            "tools/call",
            json!({
                "name":"evaluate_javascript",
                "arguments":{
                    "sessionId":SessionId::new().0.to_string(),
                    "pageId":types::PageId::new().0.to_string(),
                    "expression":"document.title"
                }
            }),
        ))
        .await
        .unwrap();
    assert!(evaluated["error"].is_null(), "{evaluated}");
    assert!(evaluated["result"]["structuredContent"]["commandId"].is_string());
}

/// A server over a real runtime whose worker reports key presses, with the
/// journal that records every command the runtime accepts.
async fn key_press_server(
    root: &std::path::Path,
) -> (Server, Arc<AuthenticatedRuntime>, Arc<JsonlJournal>) {
    let journal = Arc::new(
        JsonlJournal::open(root.join("journal.jsonl"))
            .await
            .unwrap(),
    );
    let workers = Arc::new(WorkerPool::new(1, Arc::new(MinimalFactory)));
    let service = RuntimeService::new(
        SessionManager::new(workers.clone()),
        PageRuntime::new(journal.clone(), workers),
    );
    let authority = AuthorityStore::with_capacity(1);
    let token = authority
        .issue(
            PrincipalId::from_uuid(uuid!("10000000-0000-0000-0000-0000000000f1")),
            [
                Capability::SessionWrite,
                Capability::PageWrite,
                Capability::BrowserMutate,
            ],
            types::WireTimestamp::now() + Duration::from_hours(1),
        )
        .await
        .unwrap();
    let handle = authority.verify(&token.expose_once()).await.unwrap();
    let runtime = Arc::new(AuthenticatedRuntime::new(service, handle));
    let server = Server::new(runtime.clone());
    initialize(&server).await;
    (server, runtime, journal)
}

#[tokio::test]
async fn press_key_submits_the_key_command() {
    let root = tempfile::tempdir().unwrap();
    let (server, _runtime, journal) = key_press_server(root.path()).await;
    let mut next_id = 1;
    let (session_id, page_id) = common::create_session_and_page(&server, &mut next_id).await;

    let pressed = server
        .handle_message(request(
            next_id + 1,
            "tools/call",
            json!({
                "name":"press_key",
                "arguments":{
                    "sessionId":session_id,
                    "pageId":page_id,
                    "key":"Tab",
                    "modifiers":["shift"],
                    "target":{"role":"textbox","accessibleName":"Password"}
                }
            }),
        ))
        .await
        .unwrap();
    assert!(pressed["error"].is_null(), "{pressed}");
    let outcome = &pressed["result"]["structuredContent"];
    assert_eq!(outcome["status"], "completed", "{pressed}");
    let evidence = outcome["evidence"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|item| item["kind"] == "keyPress")
        .unwrap_or_else(|| panic!("no keyPress evidence: {pressed}"));
    assert_eq!(outcome["pageDerived"], true, "{outcome}");
    assert_eq!(evidence["pageDerived"], true, "{evidence}");
    let schema = mcp_gateway::output_schema_for_test("press_key");
    assert_eq!(schema["properties"]["pageDerived"]["const"], true);
    assert_eq!(evidence["key"], "Tab", "{evidence}");
    assert_eq!(evidence["modifiers"], json!(["shift"]), "{evidence}");
    assert_eq!(
        evidence["focused"],
        json!({"tag":"input","role":"textbox","name":"Email"}),
        "{evidence}"
    );

    let command_id = CommandId(
        uuid::Uuid::parse_str(outcome["commandId"].as_str().expect("command id")).unwrap(),
    );
    let envelope = journal
        .history(command_id)
        .await
        .unwrap()
        .records
        .into_iter()
        .find_map(|record| record.envelope)
        .expect("the runtime journaled the command");
    assert_eq!(envelope.session_id, session_id);
    assert_eq!(envelope.page_id, Some(page_id));
    let RuntimeCommand::Primitive(PrimitiveCommand::PressKey(command)) = envelope.command else {
        panic!("unexpected command: {:?}", envelope.command);
    };
    assert_eq!(String::from(command.key), "Tab");
    assert_eq!(command.modifiers, [types::ClickModifier::Shift]);
    let target = command.target.expect("target reached the runtime");
    assert_eq!(target.role.as_deref(), Some("textbox"));
    assert_eq!(target.accessible_name.as_deref(), Some("Password"));
}

#[tokio::test]
async fn press_key_refuses_an_unknown_key() {
    let root = tempfile::tempdir().unwrap();
    let (server, runtime, _journal) = key_press_server(root.path()).await;
    let mut next_id = 1;
    let (session_id, page_id) = common::create_session_and_page(&server, &mut next_id).await;
    let dispatches = runtime.submit_dispatch_count();

    let refused = server
        .handle_message(request(
            next_id + 1,
            "tools/call",
            json!({
                "name":"press_key",
                "arguments":{"sessionId":session_id,"pageId":page_id,"key":"Tabb"}
            }),
        ))
        .await
        .unwrap();
    assert_eq!(refused["error"]["code"], -32602, "{refused}");
    assert_eq!(
        refused["error"]["data"]["reason"], "malformedArguments",
        "{refused}"
    );
    assert_eq!(runtime.submit_dispatch_count(), dispatches);
}

async fn authenticated_with_browser_mutate() -> AuthenticatedRuntime {
    let authority = AuthorityStore::in_memory();
    let token = authority
        .issue(
            PrincipalId::from_uuid(uuid!("10000000-0000-0000-0000-000000000030")),
            [
                Capability::BrowserMutate,
                Capability::FileDownload,
                Capability::FileUpload,
                Capability::JavascriptEvaluate,
            ],
            types::WireTimestamp::now() + Duration::from_hours(1),
        )
        .await
        .unwrap();
    let handle = authority.verify(&token.expose_once()).await.unwrap();
    AuthenticatedRuntime::new(RuntimeService::default(), handle)
}

#[tokio::test]
async fn session_close_deletes_an_owned_session() {
    let server = fixture_server(vec![Capability::SessionWrite]).await;
    let created = server
        .handle_message(request(
            90,
            "tools/call",
            json!({
                "name":"session_create","arguments":{"profile":"close-me"}
            }),
        ))
        .await
        .unwrap();
    let session_id = created["result"]["structuredContent"]["id"]
        .as_str()
        .unwrap();

    let closed = server
        .handle_message(request(
            91,
            "tools/call",
            json!({
                "name":"session_close","arguments":{"sessionId":session_id}
            }),
        ))
        .await
        .unwrap();
    assert!(closed["error"].is_null(), "{closed}");
    assert_eq!(closed["result"]["structuredContent"]["closed"], json!(true));

    let missing = server
        .handle_message(request(
            92,
            "tools/call",
            json!({
                "name":"session_close","arguments":{"sessionId":session_id}
            }),
        ))
        .await
        .unwrap();
    assert_eq!(missing["error"]["code"], -32000, "{missing}");
}

#[tokio::test]
async fn tools_list_fits_the_frame_budget_for_a_full_capability_principal() {
    // A `tools/list` result past MAX_FRAME_BYTES answers `resultTooLarge`, which
    // leaves no way to enumerate the surface.
    let server = fixture_server(vec![
        Capability::SessionRead,
        Capability::SessionWrite,
        Capability::PageRead,
        Capability::PageWrite,
        Capability::BrowserMutate,
        Capability::FileUpload,
        Capability::FileDownload,
        Capability::JavascriptEvaluate,
        Capability::IntentExecute,
        Capability::VisionAssist,
        Capability::ArtifactRead,
        Capability::ArtifactCapture,
        Capability::RecoveryRead,
        Capability::RecoveryWrite,
        Capability::AuthorityAdmin,
    ])
    .await;

    let list = server
        .handle_message(request(90, "tools/list", json!({})))
        .await
        .expect("tools/list returns a response");
    assert!(
        list.get("error").is_none(),
        "tools/list must not exceed the frame budget: {list}"
    );

    let mut sizes = list["result"]["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .map(|tool| {
            (
                serde_json::to_vec(tool).expect("serializable").len(),
                tool["name"].as_str().expect("tool name").to_owned(),
            )
        })
        .collect::<Vec<_>>();
    sizes.sort_unstable();
    sizes.reverse();
    let breakdown = sizes
        .iter()
        .map(|(size, name)| format!("{name}={size}"))
        .collect::<Vec<_>>()
        .join(" ");

    let bytes = serde_json::to_vec(&list).expect("serializable").len();
    assert!(
        bytes <= TOOLS_LIST_BYTE_BUDGET,
        "tools/list is {bytes} bytes, budget is {TOOLS_LIST_BYTE_BUDGET}: {breakdown}"
    );

    // No single tool may reintroduce the shared type system either.
    for (size, name) in &sizes {
        assert!(
            *size <= PER_TOOL_BYTE_BUDGET,
            "tool {name} schema is {size} bytes, budget is {PER_TOOL_BYTE_BUDGET}"
        );
    }
}

use mcp_gateway::{PER_TOOL_BYTE_BUDGET, TOOLS_LIST_BYTE_BUDGET};

async fn authenticated_with_intents() -> AuthenticatedRuntime {
    let authority = AuthorityStore::in_memory();
    let token = authority
        .issue(
            PrincipalId::from_uuid(uuid!("10000000-0000-0000-0000-000000000031")),
            [Capability::BrowserMutate, Capability::IntentExecute],
            types::WireTimestamp::now() + Duration::from_hours(1),
        )
        .await
        .unwrap();
    let handle = authority.verify(&token.expose_once()).await.unwrap();
    AuthenticatedRuntime::new(RuntimeService::default(), handle)
}

const INTENT_TOOLS: [&str; 9] = [
    "intent_complete_form",
    "intent_dismiss_obstruction",
    "intent_enter_code",
    "intent_extract",
    "intent_fill",
    "intent_follow",
    "intent_locate",
    "intent_submit_and_verify",
    "intent_wait_for_state",
];

#[tokio::test]
async fn intent_tools_require_intent_execute_alongside_browser_mutate() {
    // `browser:mutate` alone reaches the primitives but not the semantic layer.
    let server = Server::new(Arc::new(authenticated_with_browser_mutate().await))
        .with_startup_toolset(mcp_gateway::Toolset::Full);
    initialize(&server).await;
    let listed = server
        .handle_message(request(70, "tools/list", json!({})))
        .await
        .unwrap();
    let names = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect::<Vec<_>>();
    for tool in INTENT_TOOLS {
        assert!(
            !names.contains(&tool),
            "{tool} advertised without intent:execute"
        );
    }

    // An unadvertised tool is not merely hidden: calling it fails without dispatch.
    let runtime = Arc::new(authenticated_with_browser_mutate().await);
    let server = Server::new(runtime.clone());
    initialize(&server).await;
    let denied = server
        .handle_message(request(
            71,
            "tools/call",
            json!({
                "name":"intent_locate",
                "arguments":{
                    "sessionId":SessionId::new().0.to_string(),
                    "pageId":types::PageId::new().0.to_string(),
                    "purpose":"the search box"
                }
            }),
        ))
        .await
        .unwrap();
    assert_eq!(denied["error"]["code"], -32601, "{denied}");
    assert_eq!(runtime.submit_dispatch_count(), 0);

    let server = Server::new(Arc::new(authenticated_with_intents().await))
        .with_startup_toolset(mcp_gateway::Toolset::Full);
    initialize(&server).await;
    let listed = server
        .handle_message(request(72, "tools/list", json!({})))
        .await
        .unwrap();
    let names = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect::<Vec<_>>();
    for tool in INTENT_TOOLS {
        assert!(names.contains(&tool), "{tool} missing: {names:?}");
    }
}

#[tokio::test]
async fn intent_tools_build_their_own_envelope_and_thread_the_workflow() {
    let authority = AuthorityStore::in_memory();
    let token = authority
        .issue(
            PrincipalId::from_uuid(uuid!("10000000-0000-0000-0000-000000000073")),
            [
                Capability::BrowserMutate,
                Capability::IntentExecute,
                Capability::SessionWrite,
                Capability::PageWrite,
            ],
            types::WireTimestamp::now() + Duration::from_hours(1),
        )
        .await
        .unwrap();
    let handle = authority.verify(&token.expose_once()).await.unwrap();
    let live = common::live_server(handle).await;
    common::initialize(&live.server).await;
    let mut next_id = 900;
    let (session, page) = common::create_session_and_page(&live.server, &mut next_id).await;
    let session_id = session.0.to_string();
    let page_id = page.0.to_string();

    // No commandId/workflowId/attemptId/deadline from the caller.
    let located = live
        .server
        .handle_message(request(
            73,
            "tools/call",
            json!({
                "name":"intent_locate",
                "arguments":{"sessionId":session_id,"pageId":page_id,"purpose":"the search box"}
            }),
        ))
        .await
        .unwrap();
    assert!(located["error"].is_null(), "{located}");
    assert!(
        located["result"]["structuredContent"]["commandId"].is_string(),
        "{located}"
    );
    // The outcome is real too: the intent engine ran and found no candidates
    // on the fake DOM.
    assert_eq!(
        located["result"]["structuredContent"]["status"], "failed",
        "{located}"
    );
    assert_eq!(
        located["result"]["structuredContent"]["evidence"][0]["record"]["verification"],
        "targetNotFound",
        "{located}"
    );
    let minted = located["result"]["structuredContent"]["workflowId"]
        .as_str()
        .expect("outcome names its workflow");

    // Passing that workflow back keeps the next intent in the same workflow,
    // which is what makes `checkpoint_save` reachable from these tools.
    let filled = live
        .server
        .handle_message(request(
            74,
            "tools/call",
            json!({
                "name":"intent_fill",
                "arguments":{
                    "sessionId":session_id,
                    "pageId":page_id,
                    "workflowId":minted,
                    "purpose":"enter the applicant email",
                    "hints":{"role":"textbox"},
                    "value":{"kind":"setText","value":"a@example.test","clearFirst":true}
                }
            }),
        ))
        .await
        .unwrap();
    assert!(filled["error"].is_null(), "{filled}");
    assert_eq!(
        filled["result"]["structuredContent"]["workflowId"],
        json!(minted),
        "{filled}"
    );

    // Omitting it mints a fresh workflow instead of reusing the last one.
    let separate = live
        .server
        .handle_message(request(
            75,
            "tools/call",
            json!({
                "name":"intent_locate",
                "arguments":{"sessionId":session_id,"pageId":page_id,"purpose":"the login link"}
            }),
        ))
        .await
        .unwrap();
    assert_ne!(
        separate["result"]["structuredContent"]["workflowId"],
        json!(minted),
        "{separate}"
    );

    // Arguments stay closed.
    let unknown = live
        .server
        .handle_message(request(
            76,
            "tools/call",
            json!({
                "name":"intent_extract",
                "arguments":{
                    "sessionId":session_id,
                    "pageId":page_id,
                    "purpose":"product fields",
                    "fields":[{"name":"title","purpose":"product title","value":{"kind":"text"}}],
                    "surprise":true
                }
            }),
        ))
        .await
        .unwrap();
    assert_eq!(unknown["result"]["isError"], true, "{unknown}");

    // `intent_wait_for_state` carries no purpose of its own.
    let waited = live.server
        .handle_message(request(77, "tools/call", json!({
            "name":"intent_wait_for_state",
            "arguments":{
                "sessionId":session_id,
                "pageId":page_id,
                "condition":{"kind":"url","matcher":{"kind":"exact","value":"https://example.test/done"}},
                "timeoutMs":5000
            }
        })))
        .await
        .unwrap();
    assert!(waited["error"].is_null(), "{waited}");
}

/// A form-snapshot control with the given id and target, shaped like the
/// file-input control a `workflow_observe`/`form_snapshot` call returns for
/// an `<input type="file">` styled as a button.
fn file_snapshot_control(id: &str, role: &str, accessible_name: &str) -> types::FormControl {
    types::FormControl {
        id: id.to_owned(),
        form_id: None,
        group_id: None,
        target: Some(types::FormControlTarget {
            attributes: Default::default(),
            role: role.to_owned(),
            accessible_name: accessible_name.to_owned(),
            ordinal: None,
            frame_path: Vec::new(),
            shadow_path: Vec::new(),
            snapshot_ref: None,
        }),
        control_kind: types::FormControlKind::File,
        accessible_name: Some(accessible_name.to_owned()),
        label: None,
        description: None,
        placeholder: None,
        autocomplete: None,
        state: types::FormControlState::Files {
            count: 0,
            names: Vec::new(),
        },
        constraints: types::FormControlConstraints::default(),
        validity: types::FormControlValidity {
            will_validate: true,
            valid: true,
            flags: Vec::new(),
            message: None,
            described_by: Vec::new(),
        },
        options: Vec::new(),
        supported_operations: vec![
            types::FormControlOperation::SetFiles,
            types::FormControlOperation::Clear,
        ],
    }
}

async fn live_server_for_control_id_resolution() -> common::LiveServer {
    let authority = AuthorityStore::in_memory();
    let token = authority
        .issue(
            PrincipalId::from_uuid(uuid!("10000000-0000-0000-0000-0000000000c1")),
            [
                Capability::BrowserMutate,
                Capability::IntentExecute,
                Capability::PageRead,
                Capability::FileUpload,
                Capability::SessionWrite,
                Capability::PageWrite,
            ],
            types::WireTimestamp::now() + Duration::from_hours(1),
        )
        .await
        .unwrap();
    let handle = authority.verify(&token.expose_once()).await.unwrap();
    common::live_server(handle).await
}

// An agent addresses `intent_complete_form`'s field `name` with the
// `controlId` a prior `workflow_observe`/`form_snapshot` call returned (here
// "control-1", target role=button/accessibleName="Customer document"). The
// gateway resolves that bare controlId against a form snapshot before
// compiling the intent, so the target the fake driver receives carries the
// control's real role/accessibleName, not the id.
#[tokio::test]
async fn intent_complete_form_resolves_a_bare_control_id_field_name_to_its_target() {
    let live = live_server_for_control_id_resolution().await;
    common::initialize(&live.server).await;
    live.probe
        .form_snapshot_controls
        .lock()
        .unwrap()
        .push(file_snapshot_control(
            "control-1",
            "button",
            "Customer document",
        ));
    let mut next_id = 1000;
    let (session_id, page_id) = common::create_session_and_page(&live.server, &mut next_id).await;

    let response = live
        .server
        .handle_message(request(
            1001,
            "tools/call",
            json!({
                "name":"intent_complete_form",
                "arguments":{
                    "sessionId":session_id,
                    "pageId":page_id,
                    "purpose":"upload the signed document",
                    "fields":[{
                        "name":"control-1",
                        "purpose":"Customer document file to upload",
                        "value":{"kind":"setFiles","paths":["/tmp/approved-upload.txt"]}
                    }]
                }
            }),
        ))
        .await
        .unwrap();
    assert!(response["error"].is_null(), "{response}");
    assert_eq!(live.form_calls(), 1, "exactly one snapshot for the call");
    let resolved = live
        .probe
        .last_collect_candidates_target
        .lock()
        .unwrap()
        .clone()
        .expect("the intent compiled a target and resolved it");
    assert_eq!(resolved.role, Some("button".to_owned()), "{resolved:?}");
    assert_eq!(
        resolved.accessible_name,
        Some("Customer document".to_owned()),
        "{resolved:?}"
    );
}

// A field name shaped like a control id but absent from the snapshot leaves
// the field's hints untouched: the compiler's own bare-name fallback runs
// (accessible_name = "control-9"), and the call still completes -- it must
// never turn into a new protocol error.
#[tokio::test]
async fn intent_complete_form_leaves_hints_untouched_for_an_unknown_control_id() {
    let live = live_server_for_control_id_resolution().await;
    common::initialize(&live.server).await;
    live.probe
        .form_snapshot_controls
        .lock()
        .unwrap()
        .push(file_snapshot_control(
            "control-1",
            "button",
            "Customer document",
        ));
    let mut next_id = 1010;
    let (session_id, page_id) = common::create_session_and_page(&live.server, &mut next_id).await;

    let response = live
        .server
        .handle_message(request(
            1011,
            "tools/call",
            json!({
                "name":"intent_complete_form",
                "arguments":{
                    "sessionId":session_id,
                    "pageId":page_id,
                    "purpose":"upload the signed document",
                    "fields":[{
                        "name":"control-9",
                        "purpose":"Customer document file to upload",
                        "value":{"kind":"setFiles","paths":["/tmp/approved-upload.txt"]}
                    }]
                }
            }),
        ))
        .await
        .unwrap();
    assert!(response["error"].is_null(), "{response}");
    assert_eq!(
        live.form_calls(),
        1,
        "control-id-shaped name still takes one snapshot"
    );
    let resolved = live
        .probe
        .last_collect_candidates_target
        .lock()
        .unwrap()
        .clone()
        .expect("the engine's own bare-name fallback still compiled a target");
    assert_eq!(
        resolved.accessible_name,
        Some("control-9".to_owned()),
        "an id absent from the snapshot must not be invented: {resolved:?}"
    );
}

// A field whose only hint is `accessibleName` holding a form-snapshot
// controlId fills the control that id names.
#[tokio::test]
async fn intent_complete_form_resolves_a_control_id_accessible_name_hint_to_its_target() {
    let live = live_server_for_control_id_resolution().await;
    common::initialize(&live.server).await;
    live.probe
        .form_snapshot_controls
        .lock()
        .unwrap()
        .push(types::FormControl {
            control_kind: types::FormControlKind::Text,
            state: types::FormControlState::Empty,
            supported_operations: vec![
                types::FormControlOperation::SetText,
                types::FormControlOperation::Clear,
            ],
            ..file_snapshot_control("control-46", "textbox", "Why this team?")
        });
    live.probe
        .candidates
        .lock()
        .unwrap()
        .push(dom_engine::Candidate {
            id: "essay".into(),
            css: Some("#essay".into()),
            tag: Some("textarea".into()),
            test_id: None,
            role: Some("textbox".into()),
            name: Some("Why this team?".into()),
            label: None,
            text: String::new(),
            attributes: Default::default(),
            state: dom_engine::CandidateState {
                attached: true,
                visible: true,
                enabled: true,
            },
            frame_path: Vec::new(),
        });
    let mut next_id = 1020;
    let (session_id, page_id) = common::create_session_and_page(&live.server, &mut next_id).await;

    let response = live
        .server
        .handle_message(request(
            1021,
            "tools/call",
            json!({
                "name":"intent_complete_form",
                "arguments":{
                    "sessionId":session_id,
                    "pageId":page_id,
                    "purpose":"answer the application question",
                    "fields":[{
                        "name":"essay",
                        "purpose":"why this team",
                        "hints":{"accessibleName":"control-46"},
                        "value":{"kind":"setText","value":"Distributed systems."}
                    }]
                }
            }),
        ))
        .await
        .unwrap();
    assert_eq!(
        response["result"]["structuredContent"]["status"], "completed",
        "{response}"
    );
    assert_eq!(
        live.probe.last_typed_text.lock().unwrap().as_deref(),
        Some("Distributed systems.")
    );
}

// A field name that is not control-id-shaped must never trigger the
// snapshot lookup at all -- zero snapshots.
#[tokio::test]
async fn intent_complete_form_never_snapshots_for_a_plain_field_name() {
    let live = live_server_for_control_id_resolution().await;
    common::initialize(&live.server).await;
    let mut next_id = 1020;
    let (session_id, page_id) = common::create_session_and_page(&live.server, &mut next_id).await;

    let response = live
        .server
        .handle_message(request(
            1021,
            "tools/call",
            json!({
                "name":"intent_complete_form",
                "arguments":{
                    "sessionId":session_id,
                    "pageId":page_id,
                    "purpose":"enter contact details",
                    "fields":[{
                        "name":"email",
                        "value":{"kind":"setText","value":"a@example.test"}
                    }]
                }
            }),
        ))
        .await
        .unwrap();
    let outcome = &response["result"]["structuredContent"];
    assert_eq!(outcome["error"]["code"], "targetNotFound", "{response}");
    assert!(
        outcome["evidence"].as_array().unwrap().iter().any(|item| {
            item["kind"] == "intentExecution" && item["record"]["purpose"] == "email"
        }),
        "{response}"
    );
    assert_eq!(
        live.form_calls(),
        0,
        "a plain field name must never trigger a form snapshot"
    );
}

#[tokio::test]
async fn intent_extract_uses_the_field_name_only_when_purpose_is_omitted() {
    let live = live_server_for_control_id_resolution().await;
    common::initialize(&live.server).await;
    let mut next_id = 1030;
    let (session_id, page_id) = common::create_session_and_page(&live.server, &mut next_id).await;

    for (field, purpose) in [
        (json!({"name":"Display name"}), "Display name"),
        (
            json!({"name":"displayName","purpose":"Full name"}),
            "Full name",
        ),
    ] {
        next_id += 1;
        let response = live
            .server
            .handle_message(request(
                next_id,
                "tools/call",
                json!({"name":"intent_extract","arguments":{
                    "sessionId":session_id,
                    "pageId":page_id,
                    "purpose":"read profile",
                    "fields":[field]
                }}),
            ))
            .await
            .unwrap();
        assert_eq!(
            response["result"]["structuredContent"]["status"], "completed",
            "{response}"
        );
        let target = live.probe.last_collect_candidates_target.lock().unwrap();
        assert_eq!(
            target.as_ref().and_then(|target| target.text.as_ref()),
            Some(&types::TextMatch::Contains(purpose.to_owned())),
        );
    }
}

// `intent_fill`'s top-level `hints` shape also parses on
// `intent_complete_form`. With exactly one field whose own hints are
// empty, the gateway folds the top-level hints into that field instead
// of rejecting the call.
#[tokio::test]
async fn intent_complete_form_promotes_top_level_hints_to_its_one_field() {
    let live = live_server_for_control_id_resolution().await;
    common::initialize(&live.server).await;
    let mut next_id = 1040;
    let (session_id, page_id) = common::create_session_and_page(&live.server, &mut next_id).await;

    let response = live
        .server
        .handle_message(request(
            1041,
            "tools/call",
            json!({
                "name":"intent_complete_form",
                "arguments":{
                    "sessionId":session_id,
                    "pageId":page_id,
                    "purpose":"pick a billing cycle",
                    "fields":[{
                        "name":"Billing cycle",
                        "purpose":"select the billing cycle",
                        "value":{"kind":"selectOne","value":"annual"}
                    }],
                    "hints":{"role":"combobox","accessibleName":"Billing cycle"}
                }
            }),
        ))
        .await
        .unwrap();
    assert!(response["error"].is_null(), "{response}");
    assert_eq!(
        live.form_calls(),
        0,
        "a plain field name must never trigger a form snapshot"
    );
    let resolved = live
        .probe
        .last_collect_candidates_target
        .lock()
        .unwrap()
        .clone()
        .expect("the intent compiled a target and resolved it");
    assert_eq!(resolved.role, Some("combobox".to_owned()), "{resolved:?}");
    assert_eq!(
        resolved.accessible_name,
        Some("Billing cycle".to_owned()),
        "{resolved:?}"
    );
}

// More than one field makes a top-level `hints` ambiguous -- there is no
// single field it could apply to -- so the call is rejected rather than
// guessing which field it meant.
#[tokio::test]
async fn intent_complete_form_rejects_top_level_hints_for_more_than_one_field() {
    let live = live_server_for_control_id_resolution().await;
    common::initialize(&live.server).await;
    let mut next_id = 1050;
    let (session_id, page_id) = common::create_session_and_page(&live.server, &mut next_id).await;

    let response = live
        .server
        .handle_message(request(
            1051,
            "tools/call",
            json!({
                "name":"intent_complete_form",
                "arguments":{
                    "sessionId":session_id,
                    "pageId":page_id,
                    "purpose":"enter contact details",
                    "fields":[
                        {
                            "name":"email",
                            "purpose":"applicant email",
                            "value":{"kind":"setText","value":"a@example.test"}
                        },
                        {
                            "name":"terms",
                            "purpose":"accept terms",
                            "value":{"kind":"setChecked","checked":true}
                        }
                    ],
                    "hints":{"role":"textbox"}
                }
            }),
        ))
        .await
        .unwrap();
    assert_eq!(response["error"]["code"], -32602, "{response}");
    assert_eq!(
        response["error"]["data"]["reason"],
        json!("hintsPerField"),
        "{response}"
    );
    assert_eq!(
        response["error"]["message"],
        json!(
            "Invalid params (hintsPerField): intent_complete_form takes hints per field \
             (fields[].hints); a top-level hints applies only when fields has exactly one entry."
        ),
        "{response}"
    );
}

// A single field that already carries its own hints must not be
// silently overwritten by a top-level `hints` -- reject instead of
// guessing which one the caller meant.
#[tokio::test]
async fn intent_complete_form_rejects_top_level_hints_when_the_field_already_has_hints() {
    let live = live_server_for_control_id_resolution().await;
    common::initialize(&live.server).await;
    let mut next_id = 1060;
    let (session_id, page_id) = common::create_session_and_page(&live.server, &mut next_id).await;

    let response = live
        .server
        .handle_message(request(
            1061,
            "tools/call",
            json!({
                "name":"intent_complete_form",
                "arguments":{
                    "sessionId":session_id,
                    "pageId":page_id,
                    "purpose":"pick a billing cycle",
                    "fields":[{
                        "name":"Billing cycle",
                        "purpose":"select the billing cycle",
                        "hints":{"role":"combobox"},
                        "value":{"kind":"selectOne","value":"annual"}
                    }],
                    "hints":{"accessibleName":"Billing cycle"}
                }
            }),
        ))
        .await
        .unwrap();
    assert_eq!(response["error"]["code"], -32602, "{response}");
    assert_eq!(
        response["error"]["data"]["reason"],
        json!("hintsPerField"),
        "{response}"
    );
}

// `intent_fill`'s sibling path: a bare controlId passed as the
// `accessibleName` hint (with every other hint empty) resolves the same way.
#[tokio::test]
async fn intent_fill_resolves_a_bare_control_id_accessible_name_hint_to_its_target() {
    let live = live_server_for_control_id_resolution().await;
    common::initialize(&live.server).await;
    live.probe
        .form_snapshot_controls
        .lock()
        .unwrap()
        .push(file_snapshot_control(
            "control-1",
            "button",
            "Customer document",
        ));
    let mut next_id = 1030;
    let (session_id, page_id) = common::create_session_and_page(&live.server, &mut next_id).await;

    let response = live
        .server
        .handle_message(request(
            1031,
            "tools/call",
            json!({
                "name":"intent_fill",
                "arguments":{
                    "sessionId":session_id,
                    "pageId":page_id,
                    "purpose":"upload the signed document",
                    "hints":{"accessibleName":"control-1"},
                    "value":{"kind":"setFiles","paths":["/tmp/approved-upload.txt"]}
                }
            }),
        ))
        .await
        .unwrap();
    assert!(response["error"].is_null(), "{response}");
    assert_eq!(live.form_calls(), 1, "exactly one snapshot for the call");
    let resolved = live
        .probe
        .last_collect_candidates_target
        .lock()
        .unwrap()
        .clone()
        .expect("the intent compiled a target and resolved it");
    assert_eq!(resolved.role, Some("button".to_owned()), "{resolved:?}");
    assert_eq!(
        resolved.accessible_name,
        Some("Customer document".to_owned()),
        "{resolved:?}"
    );
}

// Control-id resolution snapshots the form first. A snapshot failure must
// surface as that error, not as a later target miss on the unresolved id.
#[tokio::test]
async fn intent_fill_returns_form_snapshot_error_when_snapshot_fails() {
    let live = live_server_for_control_id_resolution().await;
    common::initialize(&live.server).await;
    live.probe
        .form_failures_remaining
        .store(1, std::sync::atomic::Ordering::SeqCst);
    let mut next_id = 1040;
    let (session_id, page_id) = common::create_session_and_page(&live.server, &mut next_id).await;

    let response = live
        .server
        .handle_message(request(
            1041,
            "tools/call",
            json!({
                "name":"intent_fill",
                "arguments":{
                    "sessionId":session_id,
                    "pageId":page_id,
                    "purpose":"upload the signed document",
                    "hints":{"accessibleName":"control-1"},
                    "value":{"kind":"setFiles","paths":["/tmp/approved-upload.txt"]}
                }
            }),
        ))
        .await
        .unwrap();
    assert!(
        response.get("error").is_some(),
        "snapshot failure must not be swallowed: {response}"
    );
    assert_eq!(live.form_calls(), 1, "exactly one snapshot for the call");
    assert!(
        live.probe
            .last_collect_candidates_target
            .lock()
            .unwrap()
            .is_none(),
        "a failed snapshot must not dispatch the fill"
    );
}

#[tokio::test]
async fn intent_complete_form_returns_form_snapshot_error_when_snapshot_fails() {
    let live = live_server_for_control_id_resolution().await;
    common::initialize(&live.server).await;
    live.probe
        .form_failures_remaining
        .store(1, std::sync::atomic::Ordering::SeqCst);
    let mut next_id = 1050;
    let (session_id, page_id) = common::create_session_and_page(&live.server, &mut next_id).await;

    let response = live
        .server
        .handle_message(request(
            1051,
            "tools/call",
            json!({
                "name":"intent_complete_form",
                "arguments":{
                    "sessionId":session_id,
                    "pageId":page_id,
                    "purpose":"upload the signed document",
                    "fields":[{
                        "name":"control-1",
                        "purpose":"Customer document file to upload",
                        "value":{"kind":"setFiles","paths":["/tmp/approved-upload.txt"]}
                    }]
                }
            }),
        ))
        .await
        .unwrap();
    assert!(
        response.get("error").is_some(),
        "snapshot failure must not be swallowed: {response}"
    );
    assert_eq!(live.form_calls(), 1, "exactly one snapshot for the call");
    assert!(
        live.probe
            .last_collect_candidates_target
            .lock()
            .unwrap()
            .is_none(),
        "a failed snapshot must not dispatch the form fill"
    );
}

#[tokio::test]
async fn rejected_arguments_name_the_offending_field_and_constraint() {
    // A rejection must name the offending field in `data`; that is the only signal
    // that lets a caller repair the call instead of guessing against the schema.
    let server = fixture_server(vec![Capability::SessionWrite]).await;

    let missing = server
        .handle_message(request(
            60,
            "tools/call",
            json!({"name":"session_create","arguments":{}}),
        ))
        .await
        .unwrap();
    assert_eq!(missing["result"]["isError"], true, "{missing}");
    let data = &missing["result"]["structuredContent"];
    assert_eq!(data["reason"], json!("schemaViolation"));
    assert_eq!(data["pointer"], json!("/profile"));
    assert_eq!(data["constraint"], json!("required"));

    let unknown = server
        .handle_message(request(
            61,
            "tools/call",
            json!({"name":"session_create","arguments":{"profile":"p","bearer":"nope"}}),
        ))
        .await
        .unwrap();
    assert_eq!(
        unknown["result"]["structuredContent"]["pointer"],
        json!("/bearer"),
        "{unknown}"
    );
    assert_eq!(
        unknown["result"]["structuredContent"]["constraint"],
        json!("additionalProperties")
    );

    let too_long = server
        .handle_message(request(
            62,
            "tools/call",
            json!({"name":"session_create","arguments":{"profile":"p".repeat(129)}}),
        ))
        .await
        .unwrap();
    assert_eq!(
        too_long["result"]["structuredContent"]["pointer"],
        json!("/profile"),
        "{too_long}"
    );
    assert_eq!(
        too_long["result"]["structuredContent"]["constraint"],
        json!("maxLength")
    );

    // The pointer walks into arrays and nested objects, not just top-level keys.
    let server = fixture_server(vec![Capability::BrowserMutate, Capability::IntentExecute]).await;
    let nested = server
        .handle_message(request(
            63,
            "tools/call",
            json!({
                "name":"intent_extract",
                "arguments":{
                    "sessionId":SessionId::new().0.to_string(),
                    "pageId":types::PageId::new().0.to_string(),
                    "purpose":"product fields",
                    "fields":[
                        {"name":"title","purpose":"product title","value":{"kind":"text"}},
                        {"purpose":"product link"}
                    ]
                }
            }),
        ))
        .await
        .unwrap();
    assert_eq!(
        nested["result"]["structuredContent"]["pointer"],
        json!("/fields/1/name"),
        "{nested}"
    );
    assert_eq!(
        nested["result"]["structuredContent"]["constraint"],
        json!("required")
    );

    // A body that clears the schema but fails to deserialize is reported as its
    // own reason rather than a field-level violation.
    let server = fixture_server(vec![Capability::BrowserMutate]).await;
    let stale_deadline = server
        .handle_message(request(
            64,
            "tools/call",
            json!({
                "name":"command_execute",
                "arguments":{"envelope":{
                    "schemaVersion":2,
                    "commandId":CommandId::new().0.to_string(),
                    "workflowId":WorkflowId::new().0.to_string(),
                    "attemptId":AttemptId::new().0.to_string(),
                    "sessionId":SessionId::new().0.to_string(),
                    "deadline":"2020-01-01T00:00:00Z",
                    "command":{"kind":"primitive","input":{"kind":"listPages","input":null}}
                }}
            }),
        ))
        .await
        .unwrap();
    assert_eq!(stale_deadline["error"]["code"], -32602, "{stale_deadline}");
    assert_eq!(
        stale_deadline["error"]["data"]["reason"],
        json!("deadlineOutOfRange"),
        "{stale_deadline}"
    );
}

#[tokio::test]
async fn legacy_fill_value_shape_gets_a_migration_repair_hint() {
    // A caller still on the pre-0.11.0 FillValue shape gets the exact
    // kind/field rename, not just a bare `oneOf` mismatch.
    let server = fixture_server(vec![Capability::BrowserMutate, Capability::IntentExecute]).await;
    let session_id = SessionId::new().0.to_string();
    let page_id = PageId::new().0.to_string();

    let rejected = server
        .handle_message(request(
            65,
            "tools/call",
            json!({
                "name":"intent_fill",
                "arguments":{
                    "sessionId":session_id,
                    "pageId":page_id,
                    "purpose":"Email",
                    "value":{"kind":"text","text":"a@b.co"}
                }
            }),
        ))
        .await
        .unwrap();
    assert_eq!(
        rejected["result"]["structuredContent"]["reason"],
        json!("schemaViolation"),
        "{rejected}"
    );
    let action = rejected["result"]["structuredContent"]["repair"]["action"]
        .as_str()
        .expect("repair action");
    assert!(action.contains("setText"), "{action}");
    assert!(action.contains("0.11.0"), "{action}");

    // A payload with no legacy marker gets the plain schemaViolation repair,
    // unchanged.
    let plain = server
        .handle_message(request(
            66,
            "tools/call",
            json!({
                "name":"intent_fill",
                "arguments":{
                    "sessionId":session_id,
                    "pageId":page_id,
                    "purpose":"Email",
                    "value":{"kind":"bogus"}
                }
            }),
        ))
        .await
        .unwrap();
    let plain_action = plain["result"]["structuredContent"]["repair"]["action"]
        .as_str()
        .expect("repair action");
    assert!(!plain_action.contains("0.11.0"), "{plain_action}");
}

#[tokio::test]
async fn a_text_target_without_a_matcher_kind_names_the_matcher_kinds() {
    let server = fixture_server(vec![Capability::BrowserMutate, Capability::IntentExecute]).await;
    for (id, name, arguments, pointer) in [
        (
            67,
            "click",
            json!({"target":{"text":"Ada Lovelace"}}),
            "/target/text",
        ),
        (
            68,
            "inspect",
            json!({"target":{"role":"paragraph","text":"Ada Lovelace"}}),
            "/target/text",
        ),
        (
            69,
            "intent_locate",
            json!({"purpose":"conversation entry","hints":{"nearText":{"text":"Ada Lovelace"}}}),
            "/hints/nearText",
        ),
    ] {
        let mut arguments = arguments;
        arguments["sessionId"] = json!(SessionId::new().0.to_string());
        arguments["pageId"] = json!(PageId::new().0.to_string());
        let rejected = server
            .handle_message(request(
                id,
                "tools/call",
                json!({"name":name,"arguments":arguments}),
            ))
            .await
            .unwrap();
        let data = &rejected["result"]["structuredContent"];
        assert_eq!(data["reason"], json!("schemaViolation"), "{rejected}");
        assert_eq!(data["pointer"], json!(pointer), "{rejected}");
        assert_eq!(
            data["repair"]["allowedKinds"],
            json!(["exact", "contains", "regex"]),
            "{rejected}"
        );
    }
}

#[tokio::test]
async fn command_execute_accepts_an_agent_authored_deadline_within_five_minutes() {
    let authority = AuthorityStore::with_capacity(1);
    let token = authority
        .issue(
            PrincipalId::from_uuid(uuid!("10000000-0000-0000-0000-000000000065")),
            [
                Capability::BrowserMutate,
                Capability::SessionWrite,
                Capability::PageWrite,
            ],
            types::WireTimestamp::now() + Duration::from_hours(1),
        )
        .await
        .unwrap();
    let handle = authority.verify(&token.expose_once()).await.unwrap();
    let live = common::live_server(handle).await;
    common::initialize(&live.server).await;
    let mut next_id = 800;
    let (session_id, _) = common::create_session_and_page(&live.server, &mut next_id).await;
    let deadline = (types::WireTimestamp::now() + Duration::from_secs(270)).rfc3339();

    let response = live
        .server
        .handle_message(request(
            65,
            "tools/call",
            json!({
                "name":"command_execute",
                "arguments":{"envelope":{
                    "schemaVersion":2,
                    "commandId":"10000000-0000-0000-0000-000000000101",
                    "workflowId":"10000000-0000-0000-0000-000000000102",
                    "attemptId":"10000000-0000-0000-0000-000000000103",
                    "sessionId":session_id.0.to_string(),
                    "pageId":null,
                    "deadline":deadline,
                    "command":{"kind":"primitive","input":{"kind":"listPages","input":null}}
                }}
            }),
        ))
        .await
        .unwrap();

    // The deadline is accepted AND the command completes through the real
    // runtime: listPages is exempt from the pageId requirement, and the fake
    // worker returns Pages evidence that verifies.
    assert!(response.get("error").is_none(), "{response}");
    let content = &response["result"]["structuredContent"];
    assert_eq!(
        content["commandId"], "10000000-0000-0000-0000-000000000101",
        "{response}"
    );
    assert_eq!(content["status"], "completed", "{response}");
    assert_eq!(content["evidence"][0]["kind"], "pages", "{response}");
}

#[tokio::test]
async fn command_execute_rejects_an_agent_deadline_beyond_five_minutes() {
    let server = fixture_server(vec![Capability::BrowserMutate]).await;
    let deadline = (types::WireTimestamp::now() + Duration::from_secs(310)).rfc3339();

    let response = server
        .handle_message(request(
            66,
            "tools/call",
            json!({
                "name":"command_execute",
                "arguments":{"envelope":{
                    "schemaVersion":2,
                    "commandId":"10000000-0000-0000-0000-000000000111",
                    "workflowId":"10000000-0000-0000-0000-000000000112",
                    "attemptId":"10000000-0000-0000-0000-000000000113",
                    "sessionId":"10000000-0000-0000-0000-000000000114",
                    "pageId":null,
                    "deadline":deadline,
                    "command":{"kind":"primitive","input":{"kind":"listPages","input":null}}
                }}
            }),
        ))
        .await
        .unwrap();

    assert_eq!(response["error"]["code"], json!(-32602), "{response}");
    assert_eq!(
        response["error"]["data"]["reason"],
        json!("deadlineOutOfRange"),
        "{response}"
    );
}

#[tokio::test]
async fn recovery_status_follows_recovery_read_capability() {
    let server = fixture_server(vec![Capability::RecoveryRead]).await;
    let listed = server
        .handle_message(request(95, "tools/list", json!({})))
        .await
        .unwrap();
    let names = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap().to_owned())
        .collect::<Vec<_>>();
    assert!(names.contains(&"recovery_status".to_owned()), "{names:?}");

    let denied = fixture_server(vec![Capability::SessionRead]).await;
    let listed = denied
        .handle_message(request(96, "tools/list", json!({})))
        .await
        .unwrap();
    let names = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap().to_owned())
        .collect::<Vec<_>>();
    assert!(!names.contains(&"recovery_status".to_owned()), "{names:?}");
}

#[tokio::test]
async fn static_resources_are_listed_and_readable() {
    let server = fixture_server(vec![Capability::ArtifactRead]).await;
    let listed = server
        .handle_message(request(2, "resources/list", json!({})))
        .await
        .unwrap();
    let uris: Vec<String> = listed["result"]["resources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|resource| resource["uri"].as_str().unwrap().to_owned())
        .collect();
    for expected in [
        "bobby://capabilities",
        "bobby://failure-taxonomy",
        "bobby://intents",
        "bobby://primitives",
        "bobby://job-handlers",
    ] {
        assert!(uris.contains(&expected.to_owned()), "{expected} not listed");
        let read = server
            .handle_message(request(3, "resources/read", json!({"uri":expected})))
            .await
            .unwrap();
        assert!(
            read["result"]["contents"][0]["text"]
                .as_str()
                .is_some_and(|text| !text.is_empty()),
            "{expected} read returned no text"
        );
    }
}

/// The four `PrimitiveCommand` variants with no named tool are reachable only
/// through `command_execute`, whose advertised `envelope.command` is opaque, so
/// `bobby://primitives` is the only in-band description of their shape.
#[tokio::test]
async fn the_primitives_resource_documents_real_toolless_primitive_kinds() {
    const TOOLLESS_KINDS: &[&str] = &[
        "clickAndWaitForPopup",
        "clickAndWaitForDownload",
        "setFocusEmulation",
        "setEmulatedMedia",
    ];
    let definitions = mcp_gateway::definitions_for_test();
    let union_kinds: Vec<String> = definitions["PrimitiveCommand"]["oneOf"]
        .as_array()
        .expect("PrimitiveCommand is a oneOf union")
        .iter()
        .filter_map(|variant| variant["properties"]["kind"]["const"].as_str())
        .map(str::to_owned)
        .collect();
    assert!(
        union_kinds.len() > TOOLLESS_KINDS.len(),
        "PrimitiveCommand union looks wrong: {union_kinds:?}"
    );

    let server = fixture_server(vec![Capability::ArtifactRead]).await;
    let read = server
        .handle_message(request(
            2,
            "resources/read",
            json!({"uri":"bobby://primitives"}),
        ))
        .await
        .unwrap();
    let body = read["result"]["contents"][0]["text"]
        .as_str()
        .expect("bobby://primitives has a body")
        .to_owned();

    for kind in TOOLLESS_KINDS {
        assert!(
            union_kinds.iter().any(|existing| existing == kind),
            "bobby://primitives documents `{kind}`, which is no longer a \
             PrimitiveCommand variant: {union_kinds:?}"
        );
        assert!(
            body.contains(kind),
            "bobby://primitives does not describe `{kind}`"
        );
    }
    assert!(
        body.contains("command_execute"),
        "bobby://primitives does not say how these primitives are reached"
    );
}

/// A notification method is not a declared capability, so `initialize` cannot
/// advertise the push channel; the only in-band pointers are `events_read`'s
/// description and the failure taxonomy. Method names come from `notify`'s
/// constants, so a rename fails here rather than stranding the documentation.
#[tokio::test]
async fn the_pushed_event_channel_is_discoverable_in_band() {
    let server = fixture_server(vec![Capability::SessionRead, Capability::ArtifactRead]).await;
    let listed = server
        .handle_message(request(2, "tools/list", json!({})))
        .await
        .unwrap();
    let events_read = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "events_read")
        .expect("events_read is advertised")
        .clone();
    let description = events_read["description"].as_str().unwrap();
    assert!(
        description.contains(mcp_gateway::notify::EVENT_METHOD),
        "events_read still teaches only the poll: {description}"
    );
    assert!(
        description.contains("block"),
        "events_read does not say it blocks, but is marked readOnlyHint: {description}"
    );
    assert_eq!(
        events_read["annotations"]["readOnlyHint"],
        json!(true),
        "events_read stopped being read-only; revisit the blocking warning"
    );

    let read = server
        .handle_message(request(
            3,
            "resources/read",
            json!({"uri":"bobby://failure-taxonomy"}),
        ))
        .await
        .unwrap();
    let taxonomy = read["result"]["contents"][0]["text"].as_str().unwrap();
    for expected in [
        mcp_gateway::notify::EVENT_METHOD,
        mcp_gateway::notify::TOOLS_LIST_CHANGED_METHOD,
        mcp_gateway::notify::GAP_KIND,
    ] {
        assert!(
            taxonomy.contains(expected),
            "bobby://failure-taxonomy does not mention {expected}"
        );
    }
}

#[tokio::test]
async fn an_unknown_bobby_uri_is_rejected() {
    let server = fixture_server(vec![Capability::ArtifactRead]).await;
    let read = server
        .handle_message(request(2, "resources/read", json!({"uri":"bobby://nope"})))
        .await
        .unwrap();
    assert!(
        read["error"].is_object(),
        "unknown bobby:// uri was accepted"
    );
}

#[tokio::test]
async fn prompts_are_advertised_in_initialize() {
    let server = fixture_server(vec![Capability::SessionRead]).await;
    let response = server
        .handle_message(request(
            9,
            "initialize",
            json!({
                "protocolVersion":"2025-11-25",
                "capabilities":{},
                "clientInfo":{"name":"test","version":"1"}
            }),
        ))
        .await
        .unwrap();
    assert!(
        response["result"]["capabilities"]["prompts"].is_object(),
        "prompts capability is not advertised"
    );
}

#[tokio::test]
async fn the_form_prompt_binds_its_arguments() {
    let server = fixture_server(vec![Capability::SessionRead]).await;
    let listed = server
        .handle_message(request(2, "prompts/list", json!({})))
        .await
        .unwrap();
    let names: Vec<String> = listed["result"]["prompts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|prompt| prompt["name"].as_str().unwrap().to_owned())
        .collect();
    assert!(names.contains(&"fill_and_submit_form".to_owned()));

    let got = server
        .handle_message(request(
            3,
            "prompts/get",
            json!({
                "name":"fill_and_submit_form",
                "arguments":{"sessionId":"s-1","pageId":"p-1"}
            }),
        ))
        .await
        .unwrap();
    let text = serde_json::to_string(&got["result"]["messages"]).unwrap();
    assert!(
        text.contains("s-1") && text.contains("p-1"),
        "arguments not bound"
    );
    assert!(
        text.contains("a11y_snapshot"),
        "loop does not start at a11y_snapshot"
    );
    assert!(
        text.contains("intent_submit_and_verify"),
        "loop never submits"
    );
    assert!(text.contains("checkpoint_save"), "loop never checkpoints");
    assert!(
        text.contains("needsReconciliation") && text.contains("NOT retry"),
        "boundary submit doesn't warn against retrying on needsReconciliation"
    );
    assert!(
        text.contains("evidenceRefs"),
        "checkpoint step doesn't name evidenceRefs"
    );
}

#[tokio::test]
async fn the_extract_prompt_binds_its_arguments_and_skips_the_checkpoint() {
    let server = fixture_server(vec![Capability::SessionRead]).await;
    let listed = server
        .handle_message(request(2, "prompts/list", json!({})))
        .await
        .unwrap();
    let names: Vec<String> = listed["result"]["prompts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|prompt| prompt["name"].as_str().unwrap().to_owned())
        .collect();
    assert!(names.contains(&"extract_from_page".to_owned()));

    let got = server
        .handle_message(request(
            3,
            "prompts/get",
            json!({
                "name":"extract_from_page",
                "arguments":{"sessionId":"s-2","pageId":"p-2"}
            }),
        ))
        .await
        .unwrap();
    let text = serde_json::to_string(&got["result"]["messages"]).unwrap();
    assert!(
        text.contains("s-2") && text.contains("p-2"),
        "arguments not bound"
    );
    assert!(
        text.contains("a11y_snapshot"),
        "loop does not start at a11y_snapshot"
    );
    assert!(text.contains("intent_extract"), "loop never extracts");
    // Extraction never mutates the page (Replayable), so the loop must not
    // introduce a checkpoint.
    assert!(
        !text.contains("checkpoint_save"),
        "read-only loop should not checkpoint"
    );
    assert!(
        !text.contains("intent_submit_and_verify"),
        "read-only loop should not submit"
    );
}

#[tokio::test]
async fn the_recover_prompt_binds_its_workflow_id() {
    let server = fixture_server(vec![Capability::SessionRead]).await;
    let listed = server
        .handle_message(request(2, "prompts/list", json!({})))
        .await
        .unwrap();
    let names: Vec<String> = listed["result"]["prompts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|prompt| prompt["name"].as_str().unwrap().to_owned())
        .collect();
    assert!(names.contains(&"recover_workflow".to_owned()));

    let got = server
        .handle_message(request(
            3,
            "prompts/get",
            json!({
                "name":"recover_workflow",
                "arguments":{"sessionId":"s-3","pageId":"p-3","workflowId":"w-3"}
            }),
        ))
        .await
        .unwrap();
    let text = serde_json::to_string(&got["result"]["messages"]).unwrap();
    assert!(
        text.contains("s-3") && text.contains("p-3") && text.contains("w-3"),
        "arguments not bound"
    );
    assert!(text.contains("recovery_status"), "loop never reads status");
    assert!(text.contains("workflow_recover"), "loop never recovers");
    assert!(
        text.contains("needsReconciliation"),
        "loop doesn't name the reconciliation decision"
    );
}

#[tokio::test]
async fn a_prompt_missing_a_required_argument_is_rejected() {
    let server = fixture_server(vec![Capability::SessionRead]).await;
    let got = server
        .handle_message(request(
            2,
            "prompts/get",
            json!({"name":"fill_and_submit_form","arguments":{"sessionId":"s-1"}}),
        ))
        .await
        .unwrap();
    assert!(got["error"].is_object(), "missing pageId was accepted");
}

#[tokio::test]
async fn an_unknown_prompt_name_is_rejected() {
    let server = fixture_server(vec![Capability::SessionRead]).await;
    let got = server
        .handle_message(request(
            2,
            "prompts/get",
            json!({
                "name":"does_not_exist",
                "arguments":{"sessionId":"s-1","pageId":"p-1"}
            }),
        ))
        .await
        .unwrap();
    assert!(got["error"].is_object(), "unknown prompt name was accepted");
}

// ---------------------------------------------------------------------------
// Server-to-client notifications
// ---------------------------------------------------------------------------

const NOTIFY_PRINCIPAL_A: uuid::Uuid = uuid!("10000000-0000-0000-0000-000000000090");
const NOTIFY_PRINCIPAL_B: uuid::Uuid = uuid!("10000000-0000-0000-0000-000000000091");

/// A `Server` bound to an explicit principal and an `EventStore` the test also
/// holds, matching the broker's shape: one retained log shared by every
/// principal's `Server`. Appending through that store is the same call
/// `Server::submit_envelope` and `POST /v1/commands` make.
async fn notify_fixture_with(
    principal: uuid::Uuid,
    events: EventStore,
    capabilities: impl IntoIterator<Item = Capability>,
) -> (AuthorityStore, Server) {
    let authority = AuthorityStore::with_capacity(1);
    let token = authority
        .issue(
            PrincipalId::from_uuid(principal),
            capabilities,
            types::WireTimestamp::now() + Duration::from_hours(1),
        )
        .await
        .unwrap();
    let handle = authority.verify(&token.expose_once()).await.unwrap();
    let runtime = Arc::new(AuthenticatedRuntime::new(
        RuntimeService::default(),
        handle.clone(),
    ));
    let server = Server::for_interface(runtime, handle, events, ArtifactResources::default());
    initialize(&server).await;
    (authority, server)
}

async fn notify_fixture(principal: uuid::Uuid, events: EventStore) -> Server {
    notify_fixture_with(principal, events, [Capability::SessionRead])
        .await
        .1
}

async fn next_notification(stream: &mut mcp_gateway::NotificationStream) -> Value {
    tokio::time::timeout(std::time::Duration::from_secs(2), stream.recv())
        .await
        .expect("a notification arrives")
        .expect("the subscription is open")
}

#[tokio::test]
async fn runtime_events_reach_the_client_as_notifications() {
    let events = EventStore::new(64);
    let server = notify_fixture(NOTIFY_PRINCIPAL_A, events.clone()).await;
    let mut notifications = server.notifications().subscribe().await;

    events
        .append_for(
            PrincipalId::from_uuid(NOTIFY_PRINCIPAL_A),
            Event::new("command.outcome", json!({"commandId": "c-1"})),
        )
        .await;

    let frame = next_notification(&mut notifications).await;
    assert_eq!(frame["method"], "notifications/bobby/event");
    assert_eq!(frame["jsonrpc"], "2.0");
    assert!(frame["params"].is_object(), "{frame}");
    assert!(
        frame.get("id").is_none(),
        "a notification must carry no id: {frame}"
    );
    // `params` is the event body `GET /v1/events` returns, verbatim.
    assert_eq!(frame["params"]["kind"], "command.outcome");
    assert_eq!(frame["params"]["cursor"], 1);
    assert_eq!(frame["params"]["payload"]["commandId"], "c-1");
}

/// SECURITY: the notification stream must be principal-scoped or it is a
/// cross-principal data leak. `EventStore` partitions by audience and the only
/// read path a subscription can reach is `read_after_for`.
#[tokio::test]
async fn notifications_never_deliver_another_principals_events() {
    let events = EventStore::new(64);
    let server_a = notify_fixture(NOTIFY_PRINCIPAL_A, events.clone()).await;
    let server_b = notify_fixture(NOTIFY_PRINCIPAL_B, events.clone()).await;
    let mut stream_a = server_a.notifications().subscribe().await;
    let mut stream_b = server_b.notifications().subscribe().await;

    events
        .append_for(
            PrincipalId::from_uuid(NOTIFY_PRINCIPAL_B),
            Event::new("command.outcome", json!({"audience": "b"})),
        )
        .await;

    let frame = next_notification(&mut stream_b).await;
    assert_eq!(frame["params"]["payload"]["audience"], "b");

    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(300), stream_a.recv())
            .await
            .is_err(),
        "principal A must never observe principal B's events"
    );

    // ...and A's stream is live, not merely broken: its own event still arrives.
    events
        .append_for(
            PrincipalId::from_uuid(NOTIFY_PRINCIPAL_A),
            Event::new("command.outcome", json!({"audience": "a"})),
        )
        .await;
    let frame = next_notification(&mut stream_a).await;
    assert_eq!(frame["params"]["payload"]["audience"], "a");
    assert_eq!(
        frame["params"]["cursor"], 2,
        "A resumes at its own event, never having been offered B's"
    );
}

/// Falling behind retention must be visible, then survivable. The frame carries
/// the same `EventGap` body and `event.gap` marker as `GET /v1/events?stream=1`,
/// but this stream re-arms instead of closing: `Server::serve` subscribes once
/// for the life of a stdio process, which cannot reconnect.
#[tokio::test]
async fn a_subscriber_that_falls_behind_retention_is_told_it_lost_events() {
    let events = EventStore::new(2);
    let server = notify_fixture(NOTIFY_PRINCIPAL_A, events.clone()).await;
    let mut notifications = server.notifications().subscribe().await;

    let principal = PrincipalId::from_uuid(NOTIFY_PRINCIPAL_A);
    for index in 0..5 {
        events
            .append_for(
                principal.clone(),
                Event::new("command.outcome", json!({"index": index})),
            )
            .await;
    }

    let frame = next_notification(&mut notifications).await;
    assert_eq!(frame["method"], "notifications/bobby/event");
    assert!(frame.get("id").is_none(), "{frame}");
    assert_eq!(frame["params"]["kind"], "event.gap");
    assert_eq!(frame["params"]["payload"]["reason"], "historyLost");
    assert_eq!(
        frame["params"]["payload"]["earliestAvailable"], 4,
        "the client is told exactly where the surviving history starts: {frame}"
    );

    // Having been told what it lost, the client keeps receiving what follows.
    events
        .append_for(
            principal,
            Event::new("command.outcome", json!({"index": 99})),
        )
        .await;
    let frame = next_notification(&mut notifications).await;
    assert_eq!(
        frame["params"]["kind"], "command.outcome",
        "the event stream must re-arm after a gap, not stay silent for the rest \
         of the session: {frame}"
    );
    assert_eq!(frame["params"]["payload"]["index"], 99, "{frame}");
}

#[tokio::test]
async fn initialize_advertises_that_the_tool_list_can_change() {
    let server = fixture_server(vec![Capability::SessionRead]).await;
    let response = server
        .handle_message(request(
            1,
            "initialize",
            json!({
                "protocolVersion":"2025-11-25",
                "capabilities":{},
                "clientInfo":{"name":"test","version":"1"}
            }),
        ))
        .await
        .expect("initialize returns a response");
    assert_eq!(
        response["result"]["capabilities"]["tools"]["listChanged"], true,
        "{response}"
    );
}

#[tokio::test]
async fn initialize_carries_agent_instructions() {
    let server = fixture_server(vec![Capability::SessionRead]).await;
    let response = server
        .handle_message(request(
            1,
            "initialize",
            json!({
                "protocolVersion":"2025-11-25",
                "capabilities":{},
                "clientInfo":{"name":"test","version":"1"}
            }),
        ))
        .await
        .expect("initialize returns a response");
    let instructions = response["result"]["instructions"]
        .as_str()
        .expect("instructions");
    assert_eq!(instructions, mcp_gateway::INITIALIZE_INSTRUCTIONS);
    assert!(
        instructions.len() <= 500,
        "instructions too long: {}",
        instructions.len()
    );
    assert!(instructions.contains("error.repair"), "{instructions}");
    assert!(instructions.contains("autoCheckpoint"), "{instructions}");
    for tool in [
        "workflow_start",
        "workflow_observe",
        "intent_complete_form",
        "intent_submit_and_verify",
        "intent_follow",
    ] {
        assert!(
            instructions.contains(tool),
            "initialize instructions must advertise the complete standard form loop together: missing {tool}: {instructions}"
        );
    }
    assert!(
        instructions.contains("load") && instructions.contains("together"),
        "deferred-schema hosts need one-round loading guidance: {instructions}"
    );
    assert!(
        instructions.contains("workflowHandle"),
        "initialize must name the handle-only path: {instructions}"
    );
    assert!(
        instructions.contains("structuredContent"),
        "initialize must name structuredContent before the next mutate: {instructions}"
    );
    assert!(
        instructions.contains("ordinal"),
        "initialize must tell agents to keep snapshot ordinal: {instructions}"
    );
}

#[tokio::test]
async fn start_browsing_prompt_requires_no_existing_ids() {
    let server = fixture_server(vec![Capability::SessionRead]).await;
    let listed = server
        .handle_message(request(2, "prompts/list", json!({})))
        .await
        .unwrap();
    let prompt = listed["result"]["prompts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|prompt| prompt["name"] == "start_browsing")
        .expect("start_browsing prompt");
    assert!(prompt["arguments"]
        .as_array()
        .unwrap()
        .iter()
        .all(|arg| arg["required"] != true));

    let got = server
        .handle_message(request(
            3,
            "prompts/get",
            json!({"name":"start_browsing","arguments":{"url":"https://example.com"}}),
        ))
        .await
        .unwrap();
    let text = serde_json::to_string(&got["result"]["messages"]).unwrap();
    assert!(text.contains("workflow_start"), "{text}");
    assert!(text.contains("workflow_observe"), "{text}");
    assert!(text.contains("https://example.com"), "{text}");
}

#[tokio::test]
async fn a_capability_change_tells_subscribed_clients_to_relist_tools() {
    let events = EventStore::new(64);
    let server = notify_fixture(NOTIFY_PRINCIPAL_A, events).await;
    let mut notifications = server.notifications().subscribe().await;

    server.notify_tools_list_changed();

    let frame = next_notification(&mut notifications).await;
    assert_eq!(frame["method"], "notifications/tools/list_changed");
    assert_eq!(frame["jsonrpc"], "2.0");
    assert!(
        frame.get("id").is_none(),
        "a notification must carry no id: {frame}"
    );
}

/// The stdio transport pushes frames the client never asked for, on the same
/// stdout it writes responses to, one whole frame per line.
#[tokio::test]
async fn the_stdio_transport_writes_notifications_as_unsolicited_frames() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let events = EventStore::new(64);
    let server = notify_fixture(NOTIFY_PRINCIPAL_A, events.clone()).await;
    let (client, server_io) = tokio::io::duplex(64 * 1024);
    let (server_read, server_write) = tokio::io::split(server_io);
    let (client_read, mut client_write) = tokio::io::split(client);
    let mut reader = BufReader::new(client_read);

    let driver = async {
        // A request and its response first, so the notification below has to
        // share the writer with real response traffic.
        client_write
            .write_all(
                format!(
                    "{}\n",
                    request(
                        41,
                        "tools/call",
                        json!({"name":"runtime_info","arguments":{}})
                    )
                )
                .as_bytes(),
            )
            .await
            .expect("request writes");

        // Drain the response before appending: a subscription starts at the store's
        // tail, so an event appended before `serve` subscribes is not this
        // subscriber's. The response proves the read loop, and its subscription,
        // are up.
        let mut frames = Vec::new();
        while !frames.iter().any(|frame: &Value| frame["id"] == json!(41)) {
            let mut line = String::new();
            reader.read_line(&mut line).await.expect("stdout reads");
            frames.push(serde_json::from_str(line.trim()).expect("one JSON object per line"));
        }

        events
            .append_for(
                PrincipalId::from_uuid(NOTIFY_PRINCIPAL_A),
                Event::new("command.outcome", json!({"commandId": "c-2"})),
            )
            .await;

        while !frames.iter().any(|frame: &Value| frame.get("id").is_none()) {
            let mut line = String::new();
            reader.read_line(&mut line).await.expect("stdout reads");
            frames.push(serde_json::from_str(line.trim()).expect("one JSON object per line"));
        }
        frames
    };

    let frames = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::select! {
            result = server.serve(server_read, server_write) => {
                panic!("serve returned before the notification arrived: {result:?}")
            }
            frames = driver => frames,
        }
    })
    .await
    .expect("a notification reaches stdout");

    let response = frames
        .iter()
        .find(|frame| frame["id"] == json!(41))
        .expect("the response to id 41 is on stdout");
    assert!(response["result"].is_object(), "{response}");
    let notification = frames
        .iter()
        .find(|frame| frame.get("id").is_none())
        .expect("an unsolicited notification is on stdout");
    assert_eq!(notification["method"], "notifications/bobby/event");
    assert_eq!(notification["params"]["payload"]["commandId"], "c-2");
}

#[tokio::test]
async fn the_stdio_transport_withholds_events_without_subscribe_capability() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let events = EventStore::new(64);
    let (_, server) = notify_fixture_with(
        NOTIFY_PRINCIPAL_A,
        events.clone(),
        [Capability::ArtifactRead],
    )
    .await;
    let (client, server_io) = tokio::io::duplex(64 * 1024);
    let (server_read, server_write) = tokio::io::split(server_io);
    let (client_read, mut client_write) = tokio::io::split(client);
    let mut reader = BufReader::new(client_read);

    let driver = async {
        client_write
            .write_all(format!("{}\n", request(51, "ping", json!({}))).as_bytes())
            .await
            .expect("ping writes");

        let mut line = String::new();
        reader.read_line(&mut line).await.expect("pong reads");
        let pong: Value = serde_json::from_str(line.trim()).expect("one JSON object per line");
        assert_eq!(pong["id"], json!(51));
        assert!(pong["result"].is_object(), "{pong}");

        events
            .append_for(
                PrincipalId::from_uuid(NOTIFY_PRINCIPAL_A),
                Event::new("command.outcome", json!({"commandId": "denied-1"})),
            )
            .await;

        let mut leak_line = String::new();
        let leaked = tokio::time::timeout(
            std::time::Duration::from_millis(200),
            reader.read_line(&mut leak_line),
        )
        .await;
        assert!(
            leaked.is_err(),
            "event notification must not be sent without SubscribeEvents: {leak_line}"
        );

        server.notify_tools_list_changed();
        let mut control_line = String::new();
        reader
            .read_line(&mut control_line)
            .await
            .expect("control frame reads");
        serde_json::from_str::<Value>(control_line.trim()).expect("one JSON object per line")
    };

    let control = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::select! {
            result = server.serve(server_read, server_write) => {
                panic!("serve returned before control frame arrived: {result:?}")
            }
            control = driver => control,
        }
    })
    .await
    .expect("control frame reaches stdout");

    assert_eq!(control["method"], "notifications/tools/list_changed");
}

#[tokio::test]
async fn the_stdio_transport_stops_emitting_events_after_revocation() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let events = EventStore::new(64);
    let (authority, server) = notify_fixture_with(
        NOTIFY_PRINCIPAL_A,
        events.clone(),
        [Capability::SessionRead],
    )
    .await;
    let principal = PrincipalId::from_uuid(NOTIFY_PRINCIPAL_A);
    let (client, server_io) = tokio::io::duplex(64 * 1024);
    let (server_read, server_write) = tokio::io::split(server_io);
    let (client_read, mut client_write) = tokio::io::split(client);
    let mut reader = BufReader::new(client_read);

    let driver = async {
        client_write
            .write_all(format!("{}\n", request(61, "ping", json!({}))).as_bytes())
            .await
            .expect("ping writes");

        let mut line = String::new();
        reader.read_line(&mut line).await.expect("pong reads");
        let pong: Value = serde_json::from_str(line.trim()).expect("one JSON object per line");
        assert_eq!(pong["id"], json!(61));

        // Prove events flow before revocation.
        events
            .append_for(
                principal.clone(),
                Event::new("command.outcome", json!({"commandId": "before-revoke"})),
            )
            .await;
        let mut before_line = String::new();
        reader
            .read_line(&mut before_line)
            .await
            .expect("event before revocation reads");
        let before: Value =
            serde_json::from_str(before_line.trim()).expect("one JSON object per line");
        assert_eq!(before["method"], "notifications/bobby/event");
        assert_eq!(before["params"]["payload"]["commandId"], "before-revoke");

        // Revoke while `serve_connection` is blocked on the notification subscription.
        authority.revoke(&principal).await.unwrap();
        events
            .append_for(
                principal,
                Event::new("command.outcome", json!({"commandId": "after-revoke"})),
            )
            .await;

        let mut leak_line = String::new();
        let leaked = tokio::time::timeout(
            std::time::Duration::from_millis(200),
            reader.read_line(&mut leak_line),
        )
        .await;
        assert!(
            leaked.is_err(),
            "event notification must not be sent after revocation: {leak_line}"
        );

        server.notify_tools_list_changed();
        let mut control_line = String::new();
        reader
            .read_line(&mut control_line)
            .await
            .expect("control frame reads");
        serde_json::from_str::<Value>(control_line.trim()).expect("one JSON object per line")
    };

    let control = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::select! {
            result = server.serve(server_read, server_write) => {
                panic!("serve returned before control frame arrived: {result:?}")
            }
            control = driver => control,
        }
    })
    .await
    .expect("control frame reaches stdout");

    assert_eq!(control["method"], "notifications/tools/list_changed");
}

#[tokio::test]
async fn the_stdio_transport_drops_queued_event_writes_if_revoked_before_output_lock() {
    use std::pin::Pin;
    use std::sync::{Arc, Mutex};
    use std::task::{Context, Poll, Waker};
    use tokio::io::{AsyncWrite, AsyncWriteExt};

    struct SharedWriterState {
        hold_first: bool,
        first_entered: bool,
        waker: Option<Waker>,
        bytes: Vec<u8>,
    }

    #[derive(Clone)]
    struct GatedWriter {
        state: Arc<Mutex<SharedWriterState>>,
        entered: Arc<tokio::sync::Notify>,
    }

    impl AsyncWrite for GatedWriter {
        fn poll_write(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            let mut state = self.state.lock().unwrap();
            if state.hold_first {
                if !state.first_entered {
                    state.first_entered = true;
                    self.entered.notify_one();
                }
                state.waker = Some(cx.waker().clone());
                return Poll::Pending;
            }
            state.bytes.extend_from_slice(buf);
            Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    let events = EventStore::new(64);
    let (authority, server) = notify_fixture_with(
        NOTIFY_PRINCIPAL_A,
        events.clone(),
        [Capability::SessionRead],
    )
    .await;
    let principal = PrincipalId::from_uuid(NOTIFY_PRINCIPAL_A);
    let (mut client_write, server_read) = tokio::io::duplex(4096);
    let state = Arc::new(Mutex::new(SharedWriterState {
        hold_first: true,
        first_entered: false,
        waker: None,
        bytes: Vec::new(),
    }));
    let entered = Arc::new(tokio::sync::Notify::new());
    let writer = GatedWriter {
        state: Arc::clone(&state),
        entered: Arc::clone(&entered),
    };

    let server_task = tokio::spawn(async move { server.serve(server_read, writer).await });

    // First response acquires `output.lock()` and stalls inside `poll_write`.
    client_write
        .write_all(format!("{}\n", request(71, "ping", json!({}))).as_bytes())
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), entered.notified())
        .await
        .expect("pong write acquires output lock");

    // Queue an event notification while `events_authorized()` is still true;
    // it stalls waiting for `output.lock()`.
    events
        .append_for(
            principal.clone(),
            Event::new(
                "command.outcome",
                json!({"commandId": "queued-before-revoke"}),
            ),
        )
        .await;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    // Revoke before the lock is released.
    authority.revoke(&principal).await.unwrap();
    {
        let mut guard = state.lock().unwrap();
        guard.hold_first = false;
        if let Some(waker) = guard.waker.take() {
            waker.wake();
        }
    }

    // Wait for the pong response and verify the queued event was dropped.
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    drop(client_write);
    server_task.await.unwrap().unwrap();

    let output = String::from_utf8(state.lock().unwrap().bytes.clone()).unwrap();
    let frames: Vec<Value> = output
        .lines()
        .map(|line| serde_json::from_str(line).expect("one JSON object per line"))
        .collect();
    assert!(
        frames.iter().any(|frame| frame["id"] == json!(71)),
        "pong response missing: {output}"
    );
    assert!(
        frames
            .iter()
            .all(|frame| frame["method"] != "notifications/bobby/event"),
        "queued event notification must not be written after revocation: {output}"
    );
}

/// A subscription starts at the store's tail, so another principal's traffic
/// wrapping retention before it opens does not gap it.
#[tokio::test]
async fn a_subscription_opened_after_retention_wrapped_still_receives_new_events() {
    let events = EventStore::new(2);
    let server = notify_fixture(NOTIFY_PRINCIPAL_A, events.clone()).await;

    // Another principal's traffic wraps retention, exactly as a busy broker's does.
    for index in 0..5 {
        events
            .append_for(
                PrincipalId::from_uuid(NOTIFY_PRINCIPAL_B),
                Event::new("command.outcome", json!({"index": index})),
            )
            .await;
    }

    let mut notifications = server.notifications().subscribe().await;

    events
        .append_for(
            PrincipalId::from_uuid(NOTIFY_PRINCIPAL_A),
            Event::new("command.outcome", json!({"commandId": "c-1"})),
        )
        .await;

    let frame = next_notification(&mut notifications).await;
    assert_eq!(
        frame["params"]["kind"], "command.outcome",
        "a subscription opened against a wrapped store must deliver new events, \
         not gap against history it never asked for: {frame}"
    );
    assert_eq!(frame["params"]["payload"]["commandId"], "c-1", "{frame}");
}

#[tokio::test]
async fn caller_pinned_command_and_attempt_ids_are_threaded_and_echoed() {
    let server = Server::new(Arc::new(authenticated_with_intents().await));
    initialize(&server).await;

    let command_id = CommandId::new().0.to_string();
    let attempt_id = AttemptId::new().0.to_string();
    let outcome = server
        .handle_message(request(
            76,
            "tools/call",
            json!({
                "name":"intent_locate",
                "arguments":{
                    "sessionId":SessionId::new().0.to_string(),
                    "pageId":types::PageId::new().0.to_string(),
                    "commandId":command_id,
                    "attemptId":attempt_id,
                    "purpose":"the search box"
                }
            }),
        ))
        .await
        .unwrap();
    // A Boundary command's pre-action checkpoint must name the exact ids the
    // submit will carry, so the server threads caller-pinned ids through
    // unchanged and echoes the attempt id for the checkpoint's attemptId.
    assert!(outcome["error"].is_null(), "{outcome}");
    assert_eq!(
        outcome["result"]["structuredContent"]["commandId"],
        json!(command_id),
        "{outcome}"
    );
    assert_eq!(
        outcome["result"]["structuredContent"]["attemptId"],
        json!(attempt_id),
        "{outcome}"
    );
}

#[tokio::test]
async fn static_resources_are_readable_without_artifact_read() {
    let server = fixture_server(vec![Capability::SessionRead]).await;

    let listed = server
        .handle_message(request(2, "resources/list", json!({})))
        .await
        .unwrap();
    assert!(listed["error"].is_null(), "{listed}");
    let uris: Vec<String> = listed["result"]["resources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|resource| resource["uri"].as_str().unwrap().to_owned())
        .collect();
    for expected in [
        "bobby://capabilities",
        "bobby://failure-taxonomy",
        "bobby://intents",
        "bobby://primitives",
        "bobby://job-handlers",
    ] {
        assert!(uris.contains(&expected.to_owned()), "{expected} not listed");
        let read = server
            .handle_message(request(3, "resources/read", json!({"uri":expected})))
            .await
            .unwrap();
        assert!(
            read["result"]["contents"][0]["text"]
                .as_str()
                .is_some_and(|text| !text.is_empty()),
            "{expected} read returned no text: {read}"
        );
    }
    // A principal without artifact:read sees no live artifact entries, and
    // reading one is still denied -- only the repair docs are ungated.
    assert!(
        !uris.iter().any(|uri| uri.starts_with("artifact://")),
        "artifact entries leaked to a principal without artifact:read"
    );
    let denied = server
        .handle_message(request(
            4,
            "resources/read",
            json!({"uri":"artifact://deadbeef"}),
        ))
        .await
        .unwrap();
    assert_eq!(
        denied["error"]["data"]["interfaceError"]["code"], "missingCapability",
        "{denied}"
    );
}

#[tokio::test]
async fn download_url_requires_and_threads_a_page_id() {
    let server = fixture_server(vec![Capability::BrowserMutate, Capability::FileDownload]).await;

    // The advertised schema names pageId: the executor requires one, so the
    // gateway must thread it through.
    let listed = server
        .handle_message(request(2, "tools/list", json!({})))
        .await
        .unwrap();
    let tool = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "download_url")
        .expect("download_url is advertised");
    assert_advertised_scope(
        tool,
        json!({"url":"https://example.test/file","maxBytes":1}),
        true,
    );
    // `saveAs` is declared once, in the schema's own top-level `properties`;
    // it applies under both scope forms without being restated in
    // either (see `apply_workflow_scope_advertisement`).
    assert_eq!(
        tool["inputSchema"]["properties"]["saveAs"],
        json!({"type":["string","null"],"minLength":1,"maxLength":4096,"description":"Absolute path to save the file to."}),
        "download_url must advertise optional saveAs: {tool}"
    );

    let outcome = server
        .handle_message(request(
            3,
            "tools/call",
            json!({
                "name":"download_url",
                "arguments":{
                    "sessionId":SessionId::new().0.to_string(),
                    "pageId":types::PageId::new().0.to_string(),
                    "url":"https://example.test/file",
                    "maxBytes":1024,
                    "saveAs":"/allowed/downloads/file"
                }
            }),
        ))
        .await
        .unwrap();
    // Downstream failure (unknown session) is fine; the old defect failed
    // every call with "pageId is required" before anything ran.
    assert!(
        !outcome.to_string().contains("pageId is required"),
        "{outcome}"
    );
    assert!(
        !outcome.to_string().contains("malformedArguments"),
        "{outcome}"
    );
}

#[tokio::test]
async fn context_neighbors_is_gated_on_context_read() {
    let page_reader = fixture_server(vec![Capability::PageRead]).await;
    let listed = page_reader
        .handle_message(request(80, "tools/list", json!({})))
        .await
        .unwrap();
    let names: Vec<&str> = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert!(
        !names.contains(&"context_ask"),
        "context_ask must stay hidden without context:read: {names:?}"
    );
    assert!(
        !names.contains(&"context_neighbors"),
        "context_neighbors must be hidden without context:read: {names:?}"
    );
    let denied = page_reader
        .handle_message(request(81, "tools/call", json!({
            "name":"context_neighbors",
            "arguments":{"sessionId":SessionId::new().0.to_string(),"pageId":types::PageId::new().0.to_string(),"description":"Email address"}
        })))
        .await
        .unwrap();
    assert_eq!(denied["error"]["code"], -32601, "{denied}");

    let context_reader = fixture_server(vec![Capability::PageRead, Capability::ContextRead]).await;
    let listed = context_reader
        .handle_message(request(82, "tools/list", json!({})))
        .await
        .unwrap();
    let names: Vec<&str> = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert!(
        names.contains(&"context_neighbors"),
        "context_neighbors must be visible with context:read: {names:?}"
    );
}

/// An idempotent retry replays over MCP: the digest excludes the per-dispatch
/// `deadline`, `commandId` and `attemptId`, so a retry matches its first try
/// instead of returning `idempotencyConflict`.
#[tokio::test]
async fn a_retry_under_one_idempotency_key_replays_instead_of_dispatching_again() {
    let runtime = Arc::new(authenticated_with_intents().await);
    let server = Server::new(runtime.clone());
    initialize(&server).await;

    let session_id = SessionId::new().0.to_string();
    let page_id = types::PageId::new().0.to_string();
    let locate = |id: u64, purpose: &str| {
        request(
            id,
            "tools/call",
            json!({
                "name":"intent_locate",
                "arguments":{
                    "sessionId":session_id,
                    "pageId":page_id,
                    "purpose":purpose,
                    "idempotencyKey":"retry-after-timeout"
                }
            }),
        )
    };

    let first = server
        .handle_message(locate(80, "the search box"))
        .await
        .unwrap();
    assert!(first["error"].is_null(), "{first}");
    let dispatches_after_first = runtime.submit_dispatch_count();

    let retry = server
        .handle_message(locate(81, "the search box"))
        .await
        .unwrap();
    assert!(retry["error"].is_null(), "retry was rejected: {retry}");
    assert_eq!(
        retry["result"]["structuredContent"]["commandId"],
        first["result"]["structuredContent"]["commandId"],
        "the retry ran a new command instead of replaying the first"
    );
    assert_eq!(
        retry["result"]["structuredContent"]["status"],
        first["result"]["structuredContent"]["status"],
        "the retry returned a different outcome"
    );
    // A replay is the original attempt's outcome, so this call's workflow and
    // attempt ids must not be stamped onto it.
    assert!(
        retry["result"]["structuredContent"]["attemptId"].is_null(),
        "a replay claimed an attempt id that never ran: {retry}"
    );
    assert_eq!(
        runtime.submit_dispatch_count(),
        dispatches_after_first,
        "the retry dispatched a second time instead of replaying"
    );

    // The safety property survives: the same key over a different command is
    // still a conflict, because identity covers the command itself.
    let conflict = server
        .handle_message(locate(82, "the login button"))
        .await
        .unwrap();
    let code = conflict["error"]["data"]["interfaceError"]["code"]
        .as_str()
        .unwrap_or_default();
    assert_eq!(
        code, "idempotencyConflict",
        "a different command under the same key must still conflict: {conflict}"
    );
}

/// `recovery_status` takes exactly one key, and says so when it does not.
///
/// An agent that was compacted has no `workflowId` left, so it asks by
/// `sessionId` instead. Both keys at once are two different questions in one
/// call and neither is not a question at all; the validator's schema subset
/// cannot express exactly-one-of, so the handler enforces it by name rather
/// than picking a silent precedence.
#[tokio::test]
async fn recovery_status_requires_exactly_one_of_workflow_id_or_session_id() {
    let server = fixture_server(vec![Capability::RecoveryRead]).await;

    for (case, arguments) in [
        ("neither", json!({})),
        (
            "both",
            json!({
                "workflowId":types::WorkflowId::new().0.to_string(),
                "sessionId":SessionId::new().0.to_string()
            }),
        ),
    ] {
        let response = server
            .handle_message(request(
                90,
                "tools/call",
                json!({"name":"recovery_status","arguments":arguments}),
            ))
            .await
            .unwrap();
        assert_eq!(response["error"]["code"], -32602, "{case}: {response}");
        assert_eq!(
            response["error"]["data"]["reason"], "exactlyOneOfWorkflowIdOrSessionId",
            "{case}: {response}"
        );
    }

    // Asking by session is accepted as a shape -- it reaches the runtime
    // instead of being refused at the argument boundary.
    let by_session = server
        .handle_message(request(
            91,
            "tools/call",
            json!({
                "name":"recovery_status",
                "arguments":{"sessionId":SessionId::new().0.to_string()}
            }),
        ))
        .await
        .unwrap();
    assert_ne!(
        by_session["error"]["code"], -32602,
        "asking by sessionId must not be an argument error: {by_session}"
    );
}

/// `autoCheckpoint` mints the checkpoint the boundary gate demands.
///
/// The manual sequence is three calls -- pin commandId/attemptId,
/// `checkpoint_save` naming those exact ids, then submit. The gateway cannot
/// collapse it on its own: a `WorkflowCheckpoint` needs `restartUrl` and
/// `currentUrl`, and nothing on the runtime interface exposes live page state.
/// So the runtime mints it, and the saved checkpoint must match the envelope
/// on every field `Executor::validate` compares, or the gate rejects it.
#[tokio::test]
async fn auto_checkpoint_saves_a_checkpoint_matching_the_boundary_command() {
    let root = tempfile::tempdir().unwrap();
    let journal = Arc::new(
        JsonlJournal::open(root.path().join("journal.jsonl"))
            .await
            .unwrap(),
    );
    let workers = Arc::new(WorkerPool::new(4, Arc::new(MinimalFactory)));
    let checkpoint_store = checkpoint_store::CheckpointStore::open(root.path().join("checkpoints"))
        .await
        .unwrap();
    let runtime_service = RuntimeService::with_recovery(
        SessionManager::new(workers.clone()),
        PageRuntime::new_with_checkpoints(journal, workers, checkpoint_store.clone()),
        page_runtime::RecoveryCoordinator::new(checkpoint_store.clone()),
    );
    let authority = AuthorityStore::with_capacity(1);
    let token = authority
        .issue(
            PrincipalId::from_uuid(uuid!("10000000-0000-0000-0000-0000000000c1")),
            [
                Capability::SessionWrite,
                Capability::PageWrite,
                Capability::BrowserMutate,
                Capability::IntentExecute,
                Capability::RecoveryWrite,
            ],
            types::WireTimestamp::now() + Duration::from_hours(1),
        )
        .await
        .unwrap();
    let handle = authority.verify(&token.expose_once()).await.unwrap();
    let server = Server::new(Arc::new(AuthenticatedRuntime::new(runtime_service, handle)));
    initialize(&server).await;

    let session = server
        .handle_message(request(
            100,
            "tools/call",
            json!({"name":"session_create","arguments":{"profile":"fixture"}}),
        ))
        .await
        .unwrap();
    let session_id = session_id_from_structured_content(&session);
    let page = server
        .handle_message(request(
            101,
            "tools/call",
            json!({
                "name":"page_open",
                "arguments":{"sessionId":session_id.0.to_string()}
            }),
        ))
        .await
        .unwrap();
    assert_eq!(page["result"]["isError"], false, "{page}");
    let page_id = page["result"]["structuredContent"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let workflow_id = types::WorkflowId::new().0.to_string();
    let submitted = server
        .handle_message(request(
            102,
            "tools/call",
            json!({
                "name":"intent_submit_and_verify",
                "arguments":{
                    "sessionId":session_id.0.to_string(),
                    "pageId":page_id,
                    "workflowId":workflow_id,
                    "purpose":"submit the application",
                    "expectedState":{
                        "condition":{"kind":"document","ready":"interactive"},
                        "timeoutMs":1000
                    },
                    "autoCheckpoint":true
                }
            }),
        ))
        .await
        .unwrap();
    assert!(submitted["error"].is_null(), "{submitted}");
    let structured = &submitted["result"]["structuredContent"];
    assert!(
        structured["checkpointId"].is_string(),
        "the minted checkpoint must be nameable to workflow_recover: {submitted}"
    );

    // The five fields `Executor::validate` compares, plus the class. A
    // checkpoint that misses any one of them is refused by the gate, so this
    // is what makes the one-call form work rather than merely return.
    let saved = checkpoint_store
        .load(&types::WorkflowId(workflow_id.parse().unwrap()))
        .await
        .expect("autoCheckpoint must persist a checkpoint under the envelope's workflow");
    assert_eq!(saved.session_id, session_id);
    assert_eq!(saved.page_id.0.to_string(), page_id);
    assert_eq!(saved.recovery_class, types::CommandClass::Boundary);
    assert_eq!(
        saved
            .boundary_command_id
            .as_ref()
            .map(|id| id.0.to_string()),
        structured["commandId"].as_str().map(str::to_owned),
        "the checkpoint must name the command it guards"
    );
    assert_eq!(
        saved.attempt_id.0.to_string(),
        structured["attemptId"].as_str().unwrap(),
        "the checkpoint must name the attempt that ran"
    );
}

#[tokio::test]
async fn boundary_wait_tools_save_checkpoints_matching_their_commands() {
    let root = tempfile::tempdir().unwrap();
    let upload_path = root.path().join("resume.pdf");
    tokio::fs::write(&upload_path, b"fixture").await.unwrap();
    let journal = Arc::new(
        JsonlJournal::open(root.path().join("journal.jsonl"))
            .await
            .unwrap(),
    );
    let workers = Arc::new(WorkerPool::new(4, Arc::new(MinimalFactory)));
    let checkpoint_store = checkpoint_store::CheckpointStore::open(root.path().join("checkpoints"))
        .await
        .unwrap();
    let runtime_service = RuntimeService::with_recovery(
        SessionManager::new(workers.clone()),
        PageRuntime::new_with_checkpoints(journal, workers, checkpoint_store.clone()),
        page_runtime::RecoveryCoordinator::new(checkpoint_store.clone()),
    );
    let authority = AuthorityStore::with_capacity(1);
    let token = authority
        .issue(
            PrincipalId::from_uuid(uuid!("10000000-0000-0000-0000-0000000000c2")),
            [
                Capability::SessionWrite,
                Capability::PageWrite,
                Capability::BrowserMutate,
                Capability::FileDownload,
                Capability::FileUpload,
                Capability::RecoveryWrite,
            ],
            types::WireTimestamp::now() + Duration::from_hours(1),
        )
        .await
        .unwrap();
    let handle = authority.verify(&token.expose_once()).await.unwrap();
    let server = Server::new(Arc::new(AuthenticatedRuntime::new(runtime_service, handle)));
    initialize(&server).await;

    let session = server
        .handle_message(request(
            100,
            "tools/call",
            json!({"name":"session_create","arguments":{"profile":"fixture"}}),
        ))
        .await
        .unwrap();
    let session_id = session_id_from_structured_content(&session);
    let page = server
        .handle_message(request(
            101,
            "tools/call",
            json!({
                "name":"page_open",
                "arguments":{"sessionId":session_id.0.to_string()}
            }),
        ))
        .await
        .unwrap();
    assert_eq!(page["result"]["isError"], false, "{page}");
    let page_id = page["result"]["structuredContent"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let workflow_id = types::WorkflowId::new().0.to_string();
    let submitted = server
        .handle_message(request(
            102,
            "tools/call",
            json!({
                "name":"click_and_wait_for_popup",
                "arguments":{
                    "sessionId":session_id.0.to_string(),
                    "pageId":page_id,
                    "workflowId":workflow_id,
                    "target":{"role":"button","accessibleName":"Connect"},
                    "timeoutMs":1000
                }
            }),
        ))
        .await
        .unwrap();
    // MinimalFactory has no real popup; the gate under test is the checkpoint
    // mint, which must happen before browser dispatch either way.
    let structured = &submitted["result"]["structuredContent"];
    assert!(
        structured["checkpointId"].is_string(),
        "click_and_wait_for_popup must autoCheckpoint by default: {submitted}"
    );
    let saved = checkpoint_store
        .load(&types::WorkflowId(workflow_id.parse().unwrap()))
        .await
        .expect("autoCheckpoint must persist a checkpoint under the envelope's workflow");
    assert_eq!(saved.recovery_class, types::CommandClass::Boundary);
    assert_eq!(
        saved
            .boundary_command_id
            .as_ref()
            .map(|id| id.0.to_string()),
        structured["commandId"].as_str().map(str::to_owned),
        "the checkpoint must name the popup command it guards"
    );

    let workflow_id = types::WorkflowId::new().0.to_string();
    let submitted = server
        .handle_message(request(
            103,
            "tools/call",
            json!({
                "name":"click_and_wait_for_download",
                "arguments":{
                    "sessionId":session_id.0.to_string(),
                    "pageId":page_id,
                    "workflowId":workflow_id,
                    "target":{"role":"link","accessibleName":"Download"},
                    "timeoutMs":1000
                }
            }),
        ))
        .await
        .unwrap();
    let structured = &submitted["result"]["structuredContent"];
    assert!(
        structured["checkpointId"].is_string(),
        "click_and_wait_for_download must autoCheckpoint by default: {submitted}"
    );
    let saved = checkpoint_store
        .load(&types::WorkflowId(workflow_id.parse().unwrap()))
        .await
        .expect("autoCheckpoint must persist a checkpoint under the envelope's workflow");
    assert_eq!(saved.recovery_class, types::CommandClass::Boundary);
    assert_eq!(
        saved
            .boundary_command_id
            .as_ref()
            .map(|id| id.0.to_string()),
        structured["commandId"].as_str().map(str::to_owned),
        "the checkpoint must name the download command it guards"
    );

    let workflow_id = types::WorkflowId::new().0.to_string();
    let submitted = server
        .handle_message(request(
            104,
            "tools/call",
            json!({
                "name":"upload_files",
                "arguments":{
                    "sessionId":session_id.0.to_string(),
                    "pageId":page_id,
                    "workflowId":workflow_id,
                    "selector":"#resume",
                    "paths":[upload_path.to_string_lossy()],
                    "expectedState":{
                        "condition":{"kind":"document","ready":"interactive"},
                        "timeoutMs":1000
                    }
                }
            }),
        ))
        .await
        .unwrap();
    let structured = &submitted["result"]["structuredContent"];
    assert!(
        structured["checkpointId"].is_string(),
        "upload_files with expectedState must autoCheckpoint by default: {submitted}"
    );
    let saved = checkpoint_store
        .load(&types::WorkflowId(workflow_id.parse().unwrap()))
        .await
        .expect("autoCheckpoint must persist a checkpoint under the envelope's workflow");
    assert_eq!(saved.recovery_class, types::CommandClass::Boundary);
    assert_eq!(
        saved
            .boundary_command_id
            .as_ref()
            .map(|id| id.0.to_string()),
        structured["commandId"].as_str().map(str::to_owned),
        "the checkpoint must name the upload command it guards"
    );
}

/// `autoCheckpoint` is sugar over the boundary gate, never a way around it.
///
/// Without a recovery coordinator there is nowhere to save a checkpoint, so
/// the call must fail rather than run the Boundary command unprotected. The
/// same runtime accepts the identical command with `autoCheckpoint` absent,
/// which is what makes this a statement about the checkpoint and not about
/// the fixture.
#[tokio::test]
async fn auto_checkpoint_refuses_the_submit_when_the_checkpoint_cannot_be_saved() {
    let server = Server::new(Arc::new(authenticated_with_intents().await));
    initialize(&server).await;

    let arguments = |auto: bool| {
        json!({
            "name":"intent_submit_and_verify",
            "arguments":{
                "sessionId":SessionId::new().0.to_string(),
                "pageId":types::PageId::new().0.to_string(),
                "purpose":"submit the application",
                "expectedState":{
                    "condition":{"kind":"document","ready":"interactive"},
                    "timeoutMs":1000
                },
                "autoCheckpoint":auto
            }
        })
    };

    let refused = server
        .handle_message(request(110, "tools/call", arguments(true)))
        .await
        .unwrap();
    assert!(
        !refused["error"].is_null(),
        "a checkpoint that cannot be saved must fail the submit: {refused}"
    );

    // Same command, same runtime, no autoCheckpoint: reaches dispatch. The
    // failure above is the checkpoint, not the fixture.
    let without = server
        .handle_message(request(111, "tools/call", arguments(false)))
        .await
        .unwrap();
    assert!(without["error"].is_null(), "{without}");
}

/// Boundary-once, per (workflow, control): after a completed submit, a second
/// `intent_submit_and_verify` against the SAME control is refused with
/// `boundaryAlreadyExecuted` (naming the prior commandId), unless the caller
/// passes `reSubmit: true`. A different control in the same workflow (a
/// search submit, then a save) is a legitimate distinct Boundary and passes.
#[tokio::test]
async fn a_second_boundary_submit_against_the_same_control_is_refused() {
    let server = Server::new(Arc::new(authenticated_with_intents().await));
    initialize(&server).await;

    let workflow = types::WorkflowId::new();
    let prior = types::CommandId::new();
    server
        .record_boundary_execution_for_test(
            &workflow,
            serde_json::json!({"role": "button", "accessibleName": "Save priority"}),
            &prior,
        )
        .await;

    let submit = |re_submit: Option<bool>, hints: serde_json::Value| {
        let mut arguments = json!({
            "sessionId":SessionId::new().0.to_string(),
            "pageId":types::PageId::new().0.to_string(),
            "workflowId":workflow.0.to_string(),
            "purpose":"submit the application",
            "hints":hints,
            "expectedState":{
                "condition":{"kind":"document","ready":"interactive"},
                "timeoutMs":1000
            }
        });
        if let Some(value) = re_submit {
            arguments["reSubmit"] = json!(value);
        }
        json!({"name":"intent_submit_and_verify","arguments":arguments})
    };
    let save_hints = json!({"role": "button", "accessibleName": "Save priority"});
    let search_hints = json!({"role": "button", "accessibleName": "Search"});

    let refused = server
        .handle_message(request(120, "tools/call", submit(None, save_hints.clone())))
        .await
        .unwrap();
    let outcome = &refused["result"]["structuredContent"];
    assert_eq!(outcome["status"], "failed", "{refused}");
    assert_eq!(
        outcome["error"]["code"], "boundaryAlreadyExecuted",
        "{refused}"
    );
    assert_eq!(
        outcome["error"]["priorCommandId"],
        prior.0.to_string(),
        "the refusal must name the prior submit so the agent inspects it: {refused}"
    );
    assert_eq!(refused["result"]["isError"], json!(true), "{refused}");
    assert!(
        refused["result"]["structuredContent"]["error"]["repair"]["action"]
            .as_str()
            .unwrap_or_default()
            .contains("reSubmit"),
        "the repair must point at the reSubmit escape hatch: {refused}"
    );

    // reSubmit acknowledges the prior submit and proceeds: it reaches the
    // runtime, whose own failure (no such page/session) is NOT a refusal.
    let acknowledged = server
        .handle_message(request(121, "tools/call", submit(Some(true), save_hints)))
        .await
        .unwrap();
    let outcome = &acknowledged["result"]["structuredContent"];
    assert_ne!(
        outcome["error"]["code"], "boundaryAlreadyExecuted",
        "reSubmit must clear the guard: {acknowledged}"
    );

    // A different workflow was never recorded: the guard does not fire.
    let other = server
        .handle_message(request(122, "tools/call", submit_other_workflow()))
        .await
        .unwrap();
    let outcome = &other["result"]["structuredContent"];
    assert_ne!(
        outcome["error"]["code"], "boundaryAlreadyExecuted",
        "the guard is workflow-scoped: {other}"
    );

    // A different control in the SAME workflow is a legitimate second
    // Boundary submit (search, then save): the guard does not fire.
    let search = server
        .handle_message(request(123, "tools/call", submit(None, search_hints)))
        .await
        .unwrap();
    let outcome = &search["result"]["structuredContent"];
    assert_ne!(
        outcome["error"]["code"], "boundaryAlreadyExecuted",
        "one workflow may hold several Boundary submits against different controls: {search}"
    );
}

fn submit_other_workflow() -> serde_json::Value {
    json!({
        "name":"intent_submit_and_verify",
        "arguments":{
            "sessionId":SessionId::new().0.to_string(),
            "pageId":types::PageId::new().0.to_string(),
            "workflowId":types::WorkflowId::new().0.to_string(),
            "purpose":"submit an unrelated form",
            "expectedState":{
                "condition":{"kind":"document","ready":"interactive"},
                "timeoutMs":1000
            }
        }
    })
}

/// Hints-less submits carry no control identity: they are neither guarded
/// nor recorded, so two hints-less submits in one workflow both complete
/// (the search-then-save flow without named controls).
#[tokio::test]
async fn hints_less_submits_are_neither_guarded_nor_recorded() {
    let server = Server::new(Arc::new(authenticated_with_intents().await));
    initialize(&server).await;

    let arguments = json!({
        "name":"intent_submit_and_verify",
        "arguments":{
            "sessionId":SessionId::new().0.to_string(),
            "pageId":types::PageId::new().0.to_string(),
            "workflowId":types::WorkflowId::new().0.to_string(),
            "purpose":"submit whatever form is here",
            "expectedState":{
                "condition":{"kind":"document","ready":"interactive"},
                "timeoutMs":1000
            }
        }
    });

    for (index, id) in [130u64, 131, 132].into_iter().enumerate() {
        let response = server
            .handle_message(request(id, "tools/call", arguments.clone()))
            .await
            .unwrap();
        let outcome = &response["result"]["structuredContent"];
        assert_ne!(
            outcome["error"]["code"], "boundaryAlreadyExecuted",
            "hints-less submit #{index} must not be refused: {response}"
        );
        continue;
    }
}

#[tokio::test]
async fn full_toolset_wait_for_and_recovery_status_eval_fixture_schemas() {
    let authority = AuthorityStore::in_memory();
    let token = authority
        .issue(
            PrincipalId::from_uuid(uuid!("10000000-0000-4000-0000-000000000077")),
            Capability::ALL.to_vec(),
            types::WireTimestamp::now() + Duration::from_mins(5),
        )
        .await
        .unwrap()
        .expose_once();
    let handle = authority.verify(&token).await.unwrap();
    let live = common::live_server_eval_fixture(handle).await;
    initialize(&live.server).await;

    live.server
        .handle_message(request(
            200,
            "tools/call",
            json!({"name": "toolset_select", "arguments": {"toolset": "full"}}),
        ))
        .await
        .unwrap();

    let sessions = live
        .server
        .handle_message(request(
            201,
            "tools/call",
            json!({"name": "session_list", "arguments": {}}),
        ))
        .await
        .unwrap();
    let fixture_session = sessions["result"]["structuredContent"]["sessions"][0]["id"]
        .as_str()
        .expect("eval fixture session")
        .to_owned();

    let listed = live
        .server
        .handle_message(request(202, "tools/list", json!({})))
        .await
        .unwrap();
    let tools = listed["result"]["tools"].as_array().expect("tools array");
    let find_schema = |name: &str| {
        tools
            .iter()
            .find(|tool| tool["name"] == name)
            .unwrap_or_else(|| panic!("{name} must be advertised on full toolset"))["inputSchema"]
            .clone()
    };

    let wait_for = find_schema("wait_for");
    assert_eq!(
        wait_for["properties"]["timeoutMs"]["examples"],
        json!([1000])
    );
    assert!(
        wait_for.get("oneOf").is_none(),
        "wait_for must avoid root oneOf so sibling fields stay visible"
    );
    let wait_validator =
        jsonschema::validator_for(&wait_for).expect("wait_for schema must compile");
    let duration_call = json!({"durationMs": 10});
    assert!(wait_validator.is_valid(&duration_call));
    let condition_call = json!({
        "condition": wait_for["properties"]["condition"]["examples"][0].clone(),
        "timeoutMs": wait_for["properties"]["timeoutMs"]["examples"][0].clone()
    });
    assert!(wait_validator.is_valid(&condition_call));
    assert!(!wait_validator.is_valid(&json!({})));
    assert!(!wait_validator.is_valid(&json!({"condition": condition_call["condition"].clone()})));
    assert!(!wait_validator.is_valid(&json!({"durationMs": 10, "timeoutMs": 1000})));
    for (id, args) in [(203u64, duration_call), (204u64, condition_call)] {
        let response = live
            .server
            .handle_message(request(
                id,
                "tools/call",
                json!({"name": "wait_for", "arguments": args}),
            ))
            .await
            .unwrap();
        assert_ne!(
            response["error"]["code"], -32602,
            "wait_for call synthesized from advertised schema must not fail with -32602: {response}"
        );
        assert_ne!(
            response["result"]["structuredContent"]["reason"], "schemaViolation",
            "{response}"
        );
    }

    let wait_for_state = find_schema("intent_wait_for_state");
    assert_eq!(
        wait_for_state["properties"]["timeoutMs"]["examples"],
        json!([1000])
    );

    let recovery_status = find_schema("recovery_status");
    let session_prop = &recovery_status["properties"]["sessionId"];
    assert_eq!(session_prop["format"], json!("uuid"));
    assert_eq!(session_prop["default"], json!(fixture_session));
    assert_eq!(session_prop["examples"], json!([fixture_session]));
    let recovery_validator =
        jsonschema::validator_for(&recovery_status).expect("recovery_status schema must compile");
    assert!(recovery_validator.is_valid(&json!({"sessionId": fixture_session})));
    assert!(!recovery_validator.is_valid(&json!({})));
    assert!(!recovery_validator.is_valid(&json!({
        "sessionId": fixture_session,
        "workflowId": "10000000-0000-4000-8000-000000000002"
    })));
    let recovery_response = live
        .server
        .handle_message(request(
            205,
            "tools/call",
            json!({
                "name": "recovery_status",
                "arguments": {"sessionId": fixture_session}
            }),
        ))
        .await
        .unwrap();
    assert!(
        recovery_response.get("error").is_none(),
        "recovery_status with advertised fixture sessionId must succeed: {recovery_response}"
    );
}
