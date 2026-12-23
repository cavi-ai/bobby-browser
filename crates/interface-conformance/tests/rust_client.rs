use std::sync::Arc;

use bobby_browser_client::{
    BrowserRuntimeClient, ClientError, EventBatch, EventCursor, EventGap, EventGapReason,
    IssuePrincipalRequest,
};
use broker::{router, AppState, ArtifactCatalog};
use config::InterfaceConfig;
use interface_core::{AuthorityStore, Event, EventStore, RuntimeInterface};
use jiff::SignedDuration;
use sdk_core::{AuthenticatedRuntime, RuntimeService};
use serde_json::{json, Value};
use tokio::net::TcpListener;
use types::{Capability, PrincipalId};
use uuid::Uuid;

fn reader() -> PrincipalId {
    PrincipalId::from_uuid(Uuid::from_u128(1))
}

/// Serves a broker router on loopback and returns its base URL.
async fn serve(app: axum::Router) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{address}")
}

/// Serves the broker router over `events` and returns a client for `reader`.
async fn client_for(events: EventStore) -> BrowserRuntimeClient {
    let authority = AuthorityStore::in_memory();
    let token = authority
        .issue(
            reader(),
            [Capability::SessionRead],
            types::WireTimestamp::now() + SignedDuration::from_mins(5),
        )
        .await
        .unwrap()
        .expose_once();
    let runtime = RuntimeService::default();
    let app = router(
        AppState::new(
            Arc::new(authority),
            move |handle| {
                Arc::new(AuthenticatedRuntime::new(runtime.clone(), handle))
                    as Arc<dyn RuntimeInterface>
            },
            InterfaceConfig::default(),
        )
        .with_boundaries(events, ArtifactCatalog::default()),
    );
    BrowserRuntimeClient::new(serve(app).await, token).unwrap()
}

async fn append_three(events: &EventStore) {
    for (kind, payload) in [
        ("page.opened", json!({ "step": 1 })),
        ("command.completed", json!({ "step": 2, "ok": true })),
        ("page.closed", json!({ "step": 3 })),
    ] {
        events.append_for(reader(), Event::new(kind, payload)).await;
    }
}

fn contents(batch: &EventBatch) -> Vec<(u64, &str, &Value)> {
    batch
        .events
        .iter()
        .map(|event| (event.cursor.0, event.kind.as_str(), &event.payload))
        .collect()
}

#[tokio::test]
async fn the_rust_client_reads_a_principals_events_after_a_cursor() {
    let events = EventStore::new(8);
    append_three(&events).await;
    let client = client_for(events).await;

    let first = client.events(EventCursor::ZERO, 2, None).await.unwrap();
    assert_eq!(
        contents(&first),
        [
            (1, "page.opened", &json!({ "step": 1 })),
            (2, "command.completed", &json!({ "step": 2, "ok": true })),
        ]
    );
    assert_eq!(first.latest_available, EventCursor(3));

    let rest = client.events(EventCursor(2), 2, None).await.unwrap();
    assert_eq!(contents(&rest), [(3, "page.closed", &json!({ "step": 3 }))]);
    assert_eq!(rest.latest_available, EventCursor(3));
}

#[tokio::test]
async fn a_cursor_behind_retained_history_returns_the_gap_and_resumes_cleanly() {
    let events = EventStore::new(2);
    append_three(&events).await;
    let client = client_for(events).await;

    let gap: EventGap = match client.events(EventCursor::ZERO, 10, None).await {
        Err(ClientError::EventGap(gap)) => gap,
        other => panic!("expected an event gap, got {other:?}"),
    };
    assert_eq!(gap.reason, EventGapReason::HistoryLost);
    assert_eq!(gap.earliest_available, EventCursor(2));

    let resumed = client
        .events(EventCursor(gap.earliest_available.0 - 1), 10, None)
        .await
        .unwrap();
    assert_eq!(
        contents(&resumed),
        [
            (2, "command.completed", &json!({ "step": 2, "ok": true })),
            (3, "page.closed", &json!({ "step": 3 })),
        ]
    );
}

#[tokio::test]
async fn an_admin_client_issues_and_revokes_a_scoped_principal() {
    use bobby_browser_client::{Capability, PrincipalId, WireTimestamp};

    let (app, _authority, admin_bearer) = broker::testing::app_with_admin(8).await;
    let base_url = serve(app).await;
    let admin = BrowserRuntimeClient::new(base_url.clone(), admin_bearer).unwrap();
    let principal_id = PrincipalId::from_uuid(Uuid::from_u128(0x51));
    let expiry = (WireTimestamp::now() + SignedDuration::from_mins(10)).rfc3339_millis();
    let request = IssuePrincipalRequest {
        principal_id: principal_id.clone(),
        capabilities: vec![Capability::SessionRead],
        expires_at: WireTimestamp::parse_rfc3339(&expiry).unwrap(),
    };

    let issued = admin.issue_principal(&request, None).await.unwrap();
    assert!(!issued.bearer.is_empty());
    assert_eq!(issued.principal_id, principal_id);
    assert_eq!(issued.capabilities, [Capability::SessionRead]);
    assert_eq!(issued.expires_at, request.expires_at);
    assert!(!format!("{issued:?}").contains(&issued.bearer));

    let scoped = BrowserRuntimeClient::new(base_url, issued.bearer).unwrap();
    scoped.list_sessions(None).await.unwrap();
    let other = IssuePrincipalRequest {
        principal_id: PrincipalId::from_uuid(Uuid::from_u128(0x52)),
        ..request.clone()
    };
    let refused = scoped.issue_principal(&other, None).await;
    assert!(
        matches!(refused, Err(ClientError::Http { status: 403, .. })),
        "{refused:?}"
    );

    admin.revoke_principal(&principal_id, None).await.unwrap();
    let revoked = scoped.list_sessions(None).await;
    assert!(
        matches!(revoked, Err(ClientError::Http { status: 401, .. })),
        "{revoked:?}"
    );

    let empty = IssuePrincipalRequest {
        capabilities: Vec::new(),
        ..other
    };
    let refused = admin.issue_principal(&empty, None).await;
    assert!(
        matches!(refused, Err(ClientError::Protocol(_))),
        "{refused:?}"
    );
}

#[tokio::test]
async fn an_out_of_bounds_event_read_is_refused_before_any_request() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    let client = BrowserRuntimeClient::new(format!("http://{address}"), "token").unwrap();

    for (after, limit) in [
        (EventCursor::ZERO, 0),
        (EventCursor::ZERO, 257),
        (EventCursor(1 << 53), 1),
    ] {
        let result = client.events(after, limit, None).await;
        assert!(
            matches!(result, Err(ClientError::Protocol(_))),
            "after {after:?}, limit {limit}: {result:?}"
        );
    }
}
