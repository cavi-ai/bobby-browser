//! Every `tools/call` a client sends leaves one record in the journal, whether
//! it ran a command, only read memory or was refused. The record names what
//! happened and never what was on the page or in the arguments.

mod common;

use common::{initialize, live_server, request, LiveServer};
use interface_core::AuthorityStore;
use jiff::SignedDuration as Duration;
use serde_json::{json, Value};
use types::{Capability, PrincipalId};
use uuid::uuid;

async fn live() -> LiveServer {
    let authority = AuthorityStore::with_capacity(1);
    let token = authority
        .issue(
            PrincipalId::from_uuid(uuid!("10000000-0000-0000-0000-0000000000c7")),
            Capability::ALL.to_vec(),
            types::WireTimestamp::now() + Duration::from_hours(1),
        )
        .await
        .unwrap();
    let live = live_server(authority.verify(&token.expose_once()).await.unwrap()).await;
    initialize(&live.server).await;
    live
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
    assert!(live
        .journal
        .records()
        .await
        .iter()
        .any(|record| record.command_id == typed && record.envelope.is_some()));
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
