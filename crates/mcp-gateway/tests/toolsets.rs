//! Phase selection cost, measured against a live `tools/list`.
//!
//! Tool count is a bad proxy: `runtime_info` is a few hundred bytes and
//! `intent_follow` is 6 KB. What matters is the payload an agent downloads
//! on connect.

#![allow(dead_code)]

use std::sync::Arc;

use interface_core::AuthorityStore;
use jiff::SignedDuration as Duration;
use mcp_gateway::{Server, Toolset, TOOLS_LIST_BYTE_BUDGET};
use sdk_core::{AuthenticatedRuntime, RuntimeService};
use serde_json::{json, Value};
use types::{Capability, PrincipalId};
use uuid::uuid;

fn all_capabilities() -> Vec<Capability> {
    Capability::ALL.to_vec()
}

async fn server() -> Server {
    let authority = AuthorityStore::with_capacity(1);
    let token = authority
        .issue(
            PrincipalId::from_uuid(uuid!("10000000-0000-0000-0000-000000000044")),
            all_capabilities(),
            types::WireTimestamp::now() + Duration::from_hours(1),
        )
        .await
        .expect("authority issues");
    let handle = authority
        .verify(&token.expose_once())
        .await
        .expect("bearer verifies");
    let server = Server::new(Arc::new(AuthenticatedRuntime::new(
        RuntimeService::default(),
        handle,
    )))
    .with_startup_toolset(Toolset::Full)
    .with_jobs({
        let (port, _scheduler) = mcp_gateway::InProcessJobPort::memory();
        Arc::new(port)
    });
    server
        .handle_message(json!({
            "jsonrpc":"2.0","id":1,"method":"initialize",
            "params":{"protocolVersion":"2025-11-25","capabilities":{},
                      "clientInfo":{"name":"toolsets","version":"1"}}
        }))
        .await
        .expect("initialize answers");
    server
        .handle_message(json!({"jsonrpc":"2.0","method":"notifications/initialized","params":{}}))
        .await;
    server
}

async fn list_tools(server: &Server) -> Vec<Value> {
    let response = server
        .handle_message(json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}))
        .await
        .expect("tools/list answers");
    response["result"]["tools"]
        .as_array()
        .expect("tools is an array")
        .clone()
}

async fn select(server: &Server, toolset: Toolset) -> Value {
    server
        .handle_message(json!({
            "jsonrpc":"2.0","id":3,"method":"tools/call",
            "params":{"name":"toolset_select","arguments":{"toolset":toolset.as_str()}}
        }))
        .await
        .expect("toolset_select answers")
}

fn bytes(tools: &[Value]) -> usize {
    serde_json::to_string(tools).expect("serializable").len()
}

#[tokio::test]
async fn the_default_is_explore() {
    let authority = AuthorityStore::with_capacity(1);
    let token = authority
        .issue(
            PrincipalId::from_uuid(uuid!("10000000-0000-0000-0000-000000000045")),
            all_capabilities(),
            types::WireTimestamp::now() + Duration::from_hours(1),
        )
        .await
        .expect("authority issues");
    let handle = authority
        .verify(&token.expose_once())
        .await
        .expect("bearer verifies");
    let server = Server::new(Arc::new(AuthenticatedRuntime::new(
        RuntimeService::default(),
        handle,
    )));
    server
        .handle_message(json!({
            "jsonrpc":"2.0","id":1,"method":"initialize",
            "params":{"protocolVersion":"2025-11-25","capabilities":{},
                      "clientInfo":{"name":"toolsets-default","version":"1"}}
        }))
        .await
        .expect("initialize answers");
    server
        .handle_message(json!({"jsonrpc":"2.0","method":"notifications/initialized","params":{}}))
        .await;
    let names: Vec<String> = list_tools(&server)
        .await
        .iter()
        .map(|tool| tool["name"].as_str().unwrap_or_default().to_owned())
        .collect();
    assert!(
        names.contains(&"click".to_owned())
            && names.contains(&"a11y_snapshot".to_owned())
            && names.contains(&"intent_follow".to_owned())
            && !names.contains(&"intent_fill".to_owned())
            && !names.contains(&"command_execute".to_owned()),
        "unset startup must advertise the explore loop, not the full surface: {names:?}"
    );
}

#[tokio::test]
async fn selecting_full_restores_the_full_surface() {
    let server = server().await;
    let full = list_tools(&server).await;
    select(&server, Toolset::Explore).await;
    select(&server, Toolset::Full).await;
    assert_eq!(
        bytes(&full),
        bytes(&list_tools(&server).await),
        "selecting `full` after explore must restore the full surface"
    );
}

/// Each narrow phase has to buy back real bytes, or the round trip to select
/// one is pure cost.
#[tokio::test]
async fn every_narrow_phase_is_materially_cheaper_than_full() {
    let server = server().await;
    let full = bytes(&list_tools(&server).await);
    println!(
        "full: {full} bytes ({}% of budget)",
        full * 100 / TOOLS_LIST_BYTE_BUDGET
    );

    for phase in Toolset::NARROW {
        select(&server, phase).await;
        let narrowed = bytes(&list_tools(&server).await);
        let saved = full.saturating_sub(narrowed);
        println!(
            "{phase}: {narrowed} bytes, {saved} saved ({}% of full)",
            narrowed * 100 / full
        );
        // Two thirds, not half: `intent` is the largest narrow phase because
        // the ten `intent_*` schemas are 4-6 KB each and cannot be dropped
        // from it. The other two phases land well under half.
        assert!(
            narrowed * 3 <= full * 2,
            "{phase} is {narrowed} bytes against {full} full — not a material reduction"
        );
    }
}

/// The budget is nearly consumed at `full`, so no phase may make a view larger.
#[tokio::test]
async fn no_phase_exceeds_the_budget() {
    let server = server().await;
    for phase in Toolset::ALL {
        select(&server, phase).await;
        let observed = bytes(&list_tools(&server).await);
        assert!(
            observed <= TOOLS_LIST_BYTE_BUDGET,
            "{phase} is {observed} bytes, over the {TOOLS_LIST_BYTE_BUDGET} budget"
        );
    }
}

/// `full` is within a couple of KB of the cap, so the next tool added to the
/// default surface may not fit. Fails with the remedy in the message.
#[tokio::test]
async fn the_full_surface_has_room_for_at_least_one_more_small_tool() {
    let server = server().await;
    let full = bytes(&list_tools(&server).await);
    let headroom = TOOLS_LIST_BYTE_BUDGET.saturating_sub(full);
    println!("full: {full} bytes, {headroom} bytes of headroom");
    assert!(
        headroom >= 1_024,
        "the full surface has {headroom} bytes left. A new tool does not fit. \
         Either narrow an advertised schema, or make the tool phase-scoped so \
         it is not charged to every principal on connect."
    );
}

/// Byte ceilings for the catalog an agent downloads on every `tools/list`,
/// including one short description per parameter.
const EXPLORE_BYTE_CEILING: usize = 35 * 1024;
const FULL_BYTE_CEILING: usize = 86 * 1024;

#[tokio::test]
async fn explore_and_full_catalogs_stay_under_the_diet_ceilings() {
    let server = server().await;
    let full = bytes(&list_tools(&server).await);

    select(&server, Toolset::Explore).await;
    let explore_tools = list_tools(&server).await;
    let explore = bytes(&explore_tools);

    // Breakdown computed unconditionally (cheap, small N) so a failure message
    // names the offenders instead of just the totals.
    let mut sizes = explore_tools
        .iter()
        .map(|tool| {
            (
                serde_json::to_string(tool).expect("serializable").len(),
                tool["name"].as_str().unwrap_or("?").to_owned(),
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
    println!(
        "explore: {explore} bytes (ceiling {EXPLORE_BYTE_CEILING}); \
         full: {full} bytes (ceiling {FULL_BYTE_CEILING})"
    );

    assert!(
        explore <= EXPLORE_BYTE_CEILING,
        "explore tools/list is {explore} bytes, over the {EXPLORE_BYTE_CEILING} byte \
         ceiling: {breakdown}"
    );
    assert!(
        full <= FULL_BYTE_CEILING,
        "full tools/list is {full} bytes, over the {FULL_BYTE_CEILING} byte ceiling"
    );
}

#[tokio::test]
async fn selecting_a_phase_changes_what_is_advertised() {
    let server = server().await;
    select(&server, Toolset::Explore).await;
    let names: Vec<String> = list_tools(&server)
        .await
        .iter()
        .map(|tool| tool["name"].as_str().unwrap_or_default().to_owned())
        .collect();
    assert!(names.contains(&"a11y_snapshot".to_owned()));
    assert!(names.contains(&"click".to_owned()));
    assert!(names.contains(&"intent_follow".to_owned()));
    for name in ["form_snapshot", "inspect", "intent_dismiss_obstruction"] {
        assert!(
            names.iter().any(|tool| tool == name),
            "explore omits {name}"
        );
    }
    for name in ["session_create", "page_open", "page_activate", "page_list"] {
        assert!(
            !names.iter().any(|tool| tool == name),
            "explore lists {name}"
        );
    }
    assert!(
        !names.contains(&"intent_fill".to_owned())
            && !names.contains(&"command_execute".to_owned()),
        "the explore phase advertised the intent family or an escape hatch: {names:?}"
    );
}

#[tokio::test]
async fn every_phase_advertises_workflow_controls_and_intent_can_checkpoint() {
    let server = server().await;
    for phase in Toolset::ALL {
        select(&server, phase).await;
        let names = list_tools(&server)
            .await
            .into_iter()
            .map(|tool| tool["name"].as_str().unwrap_or_default().to_owned())
            .collect::<Vec<_>>();
        for workflow_tool in ["workflow_start", "workflow_observe"] {
            assert!(
                names.iter().any(|name| name == workflow_tool),
                "{phase} startup catalog omitted {workflow_tool}: {names:?}"
            );
        }
        if phase == Toolset::Intent {
            assert!(
                names.iter().any(|name| name == "checkpoint_save"),
                "intent omitted checkpoint_save: {names:?}"
            );
        }
    }
}

/// Narrowing hides a tool; it must not deny it. Enforcement belongs to the
/// capability gates alone.
#[tokio::test]
async fn a_tool_hidden_by_the_current_phase_is_still_callable() {
    let server = server().await;
    select(&server, Toolset::Explore).await;
    let names: Vec<String> = list_tools(&server)
        .await
        .iter()
        .map(|tool| tool["name"].as_str().unwrap_or_default().to_owned())
        .collect();
    // Something `explore` genuinely hides, so the dispatch below is really
    // reaching a tool that is not advertised.
    assert!(
        !names.contains(&"checkpoint_save".to_owned()),
        "explore advertises checkpoint_save, so this proves nothing"
    );
    let response = server
        .handle_message(json!({
            "jsonrpc":"2.0","id":9,"method":"tools/call",
            "params":{"name":"checkpoint_save","arguments":{"checkpoint":{},"evidenceRefs":[]}}
        }))
        .await
        .expect("tools/call answers");
    // It fails on its arguments, not on being unavailable: an "unknown tool"
    // or "method not found" here would mean the phase became an enforcement
    // boundary.
    let message = response["error"]["message"].as_str().unwrap_or_default();
    assert!(
        !message.contains("Tool not available") && !message.contains("Method not found"),
        "a hidden tool was refused rather than dispatched: {response}"
    );
}

#[tokio::test]
async fn an_unknown_phase_name_is_rejected() {
    let server = server().await;
    let response = server
        .handle_message(json!({
            "jsonrpc":"2.0","id":4,"method":"tools/call",
            "params":{"name":"toolset_select","arguments":{"toolset":"everything"}}
        }))
        .await
        .expect("tools/call answers");
    assert_eq!(response["result"]["isError"], true, "{response}");
    assert_eq!(
        response["result"]["structuredContent"]["pointer"], "/toolset",
        "{response}"
    );
}

/// An agent that narrows must be able to get back out, whatever phase it is in.
#[tokio::test]
async fn every_phase_can_return_to_full() {
    let server = server().await;
    let full = bytes(&list_tools(&server).await);
    for phase in Toolset::NARROW {
        select(&server, phase).await;
        select(&server, Toolset::Full).await;
        assert_eq!(
            bytes(&list_tools(&server).await),
            full,
            "could not return to the full surface from {phase}"
        );
    }
}

/// `toolset_select` requires no capability, so without the guard in
/// `list_tools` it would be the single tool a principal holding nothing still
/// sees.
#[tokio::test]
async fn a_principal_holding_nothing_is_shown_nothing() {
    let authority = AuthorityStore::with_capacity(1);
    let token = authority
        .issue(
            PrincipalId::from_uuid(uuid!("10000000-0000-0000-0000-000000000045")),
            Vec::<Capability>::new(),
            types::WireTimestamp::now() + Duration::from_hours(1),
        )
        .await
        .expect("authority issues");
    let handle = authority
        .verify(&token.expose_once())
        .await
        .expect("bearer verifies");
    let server = Server::new(Arc::new(AuthenticatedRuntime::new(
        RuntimeService::default(),
        handle,
    )));
    server
        .handle_message(json!({
            "jsonrpc":"2.0","id":1,"method":"initialize",
            "params":{"protocolVersion":"2025-11-25","capabilities":{},
                      "clientInfo":{"name":"toolsets","version":"1"}}
        }))
        .await
        .expect("initialize answers");
    server
        .handle_message(json!({"jsonrpc":"2.0","method":"notifications/initialized","params":{}}))
        .await;
    let response = server
        .handle_message(json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}))
        .await
        .expect("tools/list answers");
    assert!(
        response["result"]["tools"]
            .as_array()
            .is_some_and(|tools| tools.is_empty()),
        "a principal with no capabilities was shown a tool: {response}"
    );
}
