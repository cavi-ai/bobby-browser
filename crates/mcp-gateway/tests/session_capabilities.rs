mod common;

use interface_core::AuthorityStore;
use jiff::SignedDuration as Duration;
use mcp_gateway::Server;
use sdk_core::{AuthenticatedRuntime, RuntimeService};
use serde_json::{json, Value};
use std::sync::Arc;
use types::{Capability, PrincipalId};

async fn rpc(server: &Server, id: u64, method: &str, params: Value) -> Value {
    server
        .handle_message(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
        .await
        .unwrap()
}

fn listed_session_id_schema(tools: &Value) -> &Value {
    &tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "session_capabilities")
        .expect("tools/list should advertise session_capabilities")["inputSchema"]["properties"]
        ["sessionId"]
}

#[tokio::test]
async fn session_capabilities_is_a_read_only_tool_with_a_validated_output() {
    let authority = AuthorityStore::in_memory();
    let token = authority
        .issue(
            PrincipalId::from_uuid(uuid::Uuid::new_v4()),
            [Capability::SessionRead, Capability::SessionWrite],
            types::WireTimestamp::now() + Duration::from_mins(5),
        )
        .await
        .unwrap()
        .expose_once();
    let handle = authority.verify(&token).await.unwrap();
    let server = Server::new(Arc::new(AuthenticatedRuntime::new(
        RuntimeService::default(),
        handle,
    )));
    rpc(&server, 1, "initialize", json!({"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"capability-contract","version":"1"}})).await;
    server
        .handle_message(json!({"jsonrpc":"2.0","method":"notifications/initialized","params":{}}))
        .await;
    let created = rpc(
        &server,
        2,
        "tools/call",
        json!({"name":"session_create","arguments":{"profile":"capabilities"}}),
    )
    .await;
    let session = &created["result"]["structuredContent"]["id"];
    assert!(session.is_string(), "{created}");
    let response = rpc(
        &server,
        3,
        "tools/call",
        json!({"name":"session_capabilities","arguments":{"sessionId":session}}),
    )
    .await;
    let report: types::SessionCapabilities =
        serde_json::from_value(response["result"]["structuredContent"].clone())
            .unwrap_or_else(|_| panic!("capability response: {response}"));
    assert_eq!(serde_json::to_value(report.session_id).unwrap(), *session);
    assert!(report.engine.is_none());
    assert!(!report.features.iter().any(|f| f.available));
    let listed = rpc(&server, 4, "tools/list", json!({})).await;
    assert!(listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .any(|t| t["name"] == "session_capabilities"));
    let listed = rpc(
        &server,
        5,
        "tools/call",
        json!({"name":"session_list","arguments":{}}),
    )
    .await;
    assert_eq!(
        listed["result"]["structuredContent"]["sessions"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(listed["result"]["structuredContent"]["sessions"][0]
        .get("features")
        .is_none());
}

// mcpeval synthesizes sessionId from the advertised schema. After the eval
// fixture opens a live session, tools/list must name that session so a
// schema-built session_capabilities call succeeds.
#[tokio::test]
async fn eval_fixture_session_capabilities_uses_the_live_session() {
    let authority = AuthorityStore::in_memory();
    let token = authority
        .issue(
            PrincipalId::from_uuid(uuid::Uuid::new_v4()),
            Capability::ALL.to_vec(),
            types::WireTimestamp::now() + Duration::from_mins(5),
        )
        .await
        .unwrap()
        .expose_once();
    let handle = authority.verify(&token).await.unwrap();
    let live = common::live_server_eval_fixture(handle).await;
    common::initialize(&live.server).await;

    let listed = rpc(
        &live.server,
        2,
        "tools/call",
        json!({"name":"session_list","arguments":{}}),
    )
    .await;
    let session = listed["result"]["structuredContent"]["sessions"][0]["id"]
        .as_str()
        .expect("session_list should return the fixture ID")
        .to_owned();

    let tools = rpc(&live.server, 3, "tools/list", json!({})).await;
    let schema = listed_session_id_schema(&tools);
    let advertised = schema["examples"]
        .as_array()
        .and_then(|examples| examples.first())
        .and_then(Value::as_str)
        .or_else(|| schema["default"].as_str())
        .expect("sessionId should have a fixture example or default");
    assert!(
        advertised == session,
        "the advertised ID should match the fixture ID"
    );

    let response = rpc(
        &live.server,
        4,
        "tools/call",
        json!({"name":"session_capabilities","arguments":{"sessionId": advertised}}),
    )
    .await;
    assert!(
        response.get("error").is_none(),
        "session_capabilities should succeed"
    );
    assert!(
        response["result"]["structuredContent"]["sessionId"] == session,
        "session_capabilities should return the fixture ID"
    );

    let other_connection = Server::new(Arc::new(AuthenticatedRuntime::new(
        live.runtime.clone(),
        live.handle.clone(),
    )));
    common::initialize(&other_connection).await;
    let closed = rpc(
        &other_connection,
        2,
        "tools/call",
        json!({"name":"session_close","arguments":{"sessionId":session}}),
    )
    .await;
    assert!(
        closed["result"]["structuredContent"]["closed"].as_bool() == Some(true),
        "the other connection should close the fixture"
    );

    let tools = rpc(&live.server, 5, "tools/list", json!({})).await;
    let schema = listed_session_id_schema(&tools);
    assert!(
        schema["format"] == "uuid",
        "sessionId should keep its UUID format"
    );
    assert!(
        schema.get("default").is_none(),
        "sessionId should drop its fixture default"
    );
    assert!(
        schema.get("examples").is_none(),
        "sessionId should drop its fixture example"
    );
}

#[tokio::test]
async fn eval_fixture_keeps_a_page_without_browser_mutate() {
    let authority = AuthorityStore::in_memory();
    let token = authority
        .issue(
            PrincipalId::from_uuid(uuid::Uuid::new_v4()),
            [
                Capability::SessionRead,
                Capability::SessionWrite,
                Capability::PageWrite,
                Capability::PageRead,
            ],
            types::WireTimestamp::now() + Duration::from_mins(5),
        )
        .await
        .unwrap()
        .expose_once();
    let live = common::live_server_eval_fixture(authority.verify(&token).await.unwrap()).await;
    common::initialize(&live.server).await;

    let response = rpc(
        &live.server,
        2,
        "tools/call",
        json!({"name":"session_list","arguments":{}}),
    )
    .await;
    let sessions: Vec<types::SessionState> =
        serde_json::from_value(response["result"]["structuredContent"]["sessions"].clone())
            .unwrap();
    assert_eq!(sessions.len(), 1, "{response}");
    assert_eq!(sessions[0].profile, "eval-fixture");
    assert_eq!(sessions[0].page_ids.len(), 1, "{response}");

    let tools = rpc(&live.server, 3, "tools/list", json!({})).await;
    assert_eq!(
        listed_session_id_schema(&tools)["default"],
        json!(sessions[0].id)
    );
}
