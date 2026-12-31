//! Every `tools/call` a client sends leaves one record in the journal, whether
//! it ran a command, only read memory or was refused. The record names what
//! happened and never what was on the page or in the arguments.

mod common;

use common::{initialize, live_server, request, LiveServer};
use interface_core::AuthorityStore;
use jiff::SignedDuration as Duration;
use mcp_gateway::protocol::{
    INTERNAL_ERROR, INVALID_REQUEST, MAX_FRAME_BYTES, NOT_INITIALIZED, REQUEST_CANCELLED,
};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use types::{Capability, PrincipalId};
use uuid::uuid;

async fn live() -> LiveServer {
    let live = uninitialized_live().await;
    initialize(&live.server).await;
    live
}

async fn uninitialized_live() -> LiveServer {
    let authority = AuthorityStore::with_capacity(1);
    let token = authority
        .issue(
            PrincipalId::from_uuid(uuid!("10000000-0000-0000-0000-0000000000c7")),
            Capability::ALL.to_vec(),
            types::WireTimestamp::now() + Duration::from_hours(1),
        )
        .await
        .unwrap();
    live_server(authority.verify(&token.expose_once()).await.unwrap()).await
}

async fn call(live: &LiveServer, id: u64, name: &str, arguments: Value) -> Value {
    live.server
        .handle_message(request(
            id,
            "tools/call",
            json!({"name":name,"arguments":arguments}),
        ))
        .await
        .unwrap()
}

#[tokio::test]
async fn a_session_leaves_one_record_per_call() {
    let live = live().await;
    let started = call(&live, 1, "workflow_start", json!({"profile":"calls"})).await;
    let started = &started["result"]["structuredContent"];
    let handle = &started["workflowHandle"];
    let session = &started["sessionId"];
    let secret = "typed-secret-value";
    let calls = [
        ("a11y_snapshot", json!({"workflowHandle":handle})),
        (
            "context_ask",
            json!({"workflowHandle":handle,"description":secret}),
        ),
        (
            "workflow_observe",
            json!({"workflowHandle":handle,"goal":secret}),
        ),
        ("workflow_observe", json!({"workflowHandle":handle})),
        (
            "type_text",
            json!({"workflowHandle":handle,"selector":"#email","value":secret}),
        ),
        ("press_key", json!({"workflowHandle":handle,"key":secret})),
        ("click", json!({"workflowHandle":handle})),
        (
            "click",
            json!({"workflowHandle":"wf_unknown","selector":"#x"}),
        ),
        ("no_such_tool", json!({"text":secret})),
        ("toolset_select", json!({"toolset":"act"})),
        ("session_list", json!({})),
        ("session_close", json!({"sessionId":session})),
    ];
    for (id, (name, arguments)) in (2..).zip(calls.clone()) {
        call(&live, id, name, arguments).await;
    }

    let recorded = live.journal.tool_calls().await;
    let seen: Vec<_> = recorded
        .iter()
        .map(|call| {
            (
                call.tool.as_deref().unwrap(),
                call.status.as_str(),
                call.reason.as_deref(),
                call.lookup.as_deref(),
            )
        })
        .collect();
    assert_eq!(
        seen,
        [
            ("workflow_start", "completed", None, None),
            ("a11y_snapshot", "completed", None, None),
            (
                "context_ask",
                "completed",
                Some("notRemembered"),
                Some("miss")
            ),
            ("workflow_observe", "completed", None, Some("miss")),
            ("workflow_observe", "completed", None, None),
            ("type_text", "completed", None, None),
            ("press_key", "rejected", Some("schemaViolation"), None),
            ("click", "rejected", Some("schemaViolation"), None),
            ("click", "rejected", Some("unknownWorkflowHandle"), None),
            ("no_such_tool", "rejected", Some("unknownTool"), None),
            ("toolset_select", "completed", None, None),
            ("session_list", "completed", None, None),
            ("session_close", "completed", None, None),
        ]
    );

    let session: types::SessionId = serde_json::from_value(session.clone()).unwrap();
    let with_session: Vec<_> = recorded
        .iter()
        .filter(|call| call.session_id == Some(session.clone()))
        .map(|call| call.tool.as_deref().unwrap())
        .collect();
    assert_eq!(
        with_session,
        [
            "workflow_start",
            "a11y_snapshot",
            "context_ask",
            "workflow_observe",
            "workflow_observe",
            "type_text",
            "press_key",
            "click",
            "session_close"
        ]
    );
    assert!(recorded
        .iter()
        .all(|call| call.connection_id == recorded[0].connection_id && call.result_bytes > 0));
    let text = serde_json::to_string(&recorded).unwrap();
    assert!(!text.contains(secret), "{text}");

    let typed = recorded[5].command_id.clone().expect("linked command");
    let observed = recorded[4].command_id.clone().expect("linked observation");
    assert!(live
        .journal
        .records()
        .await
        .iter()
        .any(|record| record.command_id == typed && record.envelope.is_some()));
    assert!(live
        .journal
        .records()
        .await
        .iter()
        .any(|record| record.command_id == observed && record.envelope.is_some()));
}

#[tokio::test]
async fn validation_journals_only_schema_owned_keys() {
    let live = live().await;
    let secret = "typed-secret-key";
    let top_level = call(&live, 2, "session_list", json!({secret: true})).await;
    assert_eq!(
        top_level["result"]["structuredContent"]["pointer"],
        "/typed-secret-key"
    );
    let started = call(&live, 3, "workflow_start", json!({"profile":"keys"})).await;
    let handle = &started["result"]["structuredContent"]["workflowHandle"];
    let map = call(
        &live,
        4,
        "control_action",
        json!({
            "workflowHandle": handle,
            "target": {"role":"textbox","accessibleName":"Email","attributes":{secret: true}},
            "action":{"kind":"activate"}
        }),
    )
    .await;
    assert_eq!(
        map["result"]["structuredContent"]["pointer"],
        "/target/attributes/typed-secret-key"
    );
    let recorded = live.journal.tool_calls().await;
    assert_eq!(recorded[0].pointer.as_deref(), Some("/?"));
    assert_eq!(recorded[2].pointer.as_deref(), Some("/target/attributes/?"));
    assert!(!serde_json::to_string(&recorded).unwrap().contains(secret));
}

#[tokio::test]
async fn early_rejections_and_pending_cancellation_are_recorded() {
    let live = uninitialized_live().await;
    let incomplete = call(&live, 2, "session_list", json!({})).await;
    assert_eq!(incomplete["error"]["code"], NOT_INITIALIZED);
    initialize(&live.server).await;
    live.server
        .handle_message(json!({
            "jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":3}
        }))
        .await;
    let cancelled = call(&live, 3, "session_list", json!({})).await;
    assert_eq!(cancelled["error"]["code"], REQUEST_CANCELLED);
    let recorded = live.journal.tool_calls().await;
    assert_eq!(recorded.len(), 2);
    assert_eq!(recorded[0].status, "rejected");
    assert_eq!(recorded[1].status, "cancelled");

    let started = call(&live, 4, "workflow_start", json!({"profile":"duplicate"})).await;
    let handle = &started["result"]["structuredContent"]["workflowHandle"];
    live.probe
        .block_accessibility
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let entered = live.probe.accessibility_entered.notified();
    let duplicate = async {
        entered.await;
        let duplicate = call(&live, 5, "session_list", json!({})).await;
        live.probe.accessibility_release.notify_one();
        duplicate
    };
    let (_, duplicate) = tokio::join!(
        call(&live, 5, "a11y_snapshot", json!({"workflowHandle":handle})),
        duplicate
    );
    assert_eq!(duplicate["error"]["code"], INVALID_REQUEST);
    let recorded = live.journal.tool_calls().await;
    assert_eq!(recorded.len(), 5);
    assert_eq!(recorded[3].tool.as_deref(), Some("session_list"));
    assert_eq!(recorded[3].status, "rejected");
}

#[tokio::test]
async fn an_observation_failure_keeps_the_memory_lookup_result() {
    let live = live().await;
    let started = call(&live, 2, "workflow_start", json!({"profile":"lookup"})).await;
    let handle = &started["result"]["structuredContent"]["workflowHandle"];
    live.probe
        .accessibility_failures_remaining
        .store(1, std::sync::atomic::Ordering::SeqCst);
    let observed = call(
        &live,
        3,
        "workflow_observe",
        json!({"workflowHandle":handle,"goal":"unknown control"}),
    )
    .await;
    assert_eq!(observed["result"]["structuredContent"]["status"], "failed");
    let recorded = live.journal.tool_calls().await;
    assert_eq!(recorded[1].lookup.as_deref(), Some("miss"));
}

#[tokio::test]
async fn stdio_journals_its_oversized_result_error() {
    let live = live().await;
    let started = call(&live, 2, "workflow_start", json!({"profile":"stdio"})).await;
    let scope = &started["result"]["structuredContent"];
    let command = |input| {
        json!({
            "envelope": {
                "schemaVersion":2,
                "commandId":uuid::Uuid::new_v4(),
                "workflowId":uuid::Uuid::new_v4(),
                "attemptId":uuid::Uuid::new_v4(),
                "sessionId":scope["sessionId"],
                "pageId":scope["pageId"],
                "deadline":(types::WireTimestamp::now() + Duration::from_secs(60)).rfc3339(),
                "command":{"kind":"primitive","input":input}
            }
        })
    };
    let small = call(
        &live,
        3,
        "command_execute",
        command(json!({"kind":"inspect","input":{"selector":"#email","includeHtml":false}})),
    )
    .await;
    assert_eq!(
        small["result"]["structuredContent"]["status"], "completed",
        "{small}"
    );

    *live.probe.last_typed_text.lock().unwrap() = Some("x".repeat(MAX_FRAME_BYTES));
    let message = request(
        4,
        "tools/call",
        json!({"name":"command_execute","arguments":
            command(json!({"kind":"inspect","input":{"selector":"#email","includeHtml":false}}))
        }),
    );
    let (client, server) = tokio::io::duplex(8192);
    let (reader, writer) = tokio::io::split(server);
    let send = async {
        let mut client = BufReader::new(client);
        client
            .write_all(format!("{message}\n").as_bytes())
            .await
            .unwrap();
        loop {
            let mut line = String::new();
            assert_ne!(client.read_line(&mut line).await.unwrap(), 0);
            let response: Value = serde_json::from_str(&line).unwrap();
            if response["id"] == 4 {
                break response;
            }
        }
    };
    let (served, response) = tokio::time::timeout(std::time::Duration::from_secs(15), async {
        tokio::join!(live.server.serve(reader, writer), send)
    })
    .await
    .unwrap();
    served.unwrap();
    assert_eq!(response["error"]["code"], INTERNAL_ERROR);
    assert_eq!(response["error"]["data"]["reason"], "resultTooLarge");
    let recorded = live.journal.tool_calls().await;
    assert_eq!(recorded[2].reason.as_deref(), Some("resultTooLarge"));
    assert_eq!(recorded[2].status, "rejected");
    assert_eq!(recorded[2].text_bytes, 0);
    assert_eq!(
        recorded[2].result_bytes,
        serde_json::to_vec(&response["error"]).unwrap().len() as u64
    );
    assert_eq!(
        recorded[1].session_id,
        Some(serde_json::from_value(scope["sessionId"].clone()).unwrap())
    );
}

#[tokio::test]
async fn a_cancelled_call_is_recorded_once_as_cancelled() {
    let live = live().await;
    let started = call(&live, 1, "workflow_start", json!({"profile":"cancel"})).await;
    let handle = started["result"]["structuredContent"]["workflowHandle"].clone();
    live.probe
        .block_accessibility
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let entered = live.probe.accessibility_entered.notified();
    let cancel = async {
        entered.await;
        live.server
            .handle_message(json!({
                "jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":2}
            }))
            .await;
    };
    tokio::join!(
        call(&live, 2, "a11y_snapshot", json!({"workflowHandle":handle})),
        cancel
    );
    let calls = live.journal.tool_calls().await;
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1].status, "cancelled");
}

#[tokio::test]
async fn steps_of_a_workflow_belong_to_the_call_that_ran_it() {
    let live = live().await;
    let started = call(&live, 1, "workflow_start", json!({"profile":"steps"})).await;
    let handle = &started["result"]["structuredContent"]["workflowHandle"];
    let ran = call(
        &live,
        2,
        "workflow_run",
        json!({"workflowHandle":handle,"workflow":"collectLinks","inputs":{"list":{"selector":"#links"}}}),
    )
    .await;
    assert!(
        ran["result"]["structuredContent"]["steps"]
            .as_array()
            .is_some_and(|steps| !steps.is_empty()),
        "{ran}"
    );
    let calls = live.journal.tool_calls().await;
    assert_eq!(calls.len(), 2, "{ran}");
    assert_eq!(calls[1].tool.as_deref(), Some("workflow_run"));
}
