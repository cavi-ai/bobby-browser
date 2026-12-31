use std::time::Duration;

use axum::body::Body;
use axum::http::StatusCode;
use broker::testing::{app_with_admin_and_quota, context_headers, issue_bearer};
use tower::ServiceExt;
use uuid::uuid;

const PRINCIPAL_A: uuid::Uuid = uuid!("00000000-0000-0000-0000-000000000021");
const PRINCIPAL_B: uuid::Uuid = uuid!("00000000-0000-0000-0000-000000000022");

fn get(uri: &str, bearer: &str) -> axum::http::Request<Body> {
    context_headers(axum::http::Request::get(uri), bearer)
        .body(Body::empty())
        .expect("get request builds")
}

/// One principal's saturated in-flight quota must not block a different principal:
/// A's long-poll GET /v1/events parks (empty store, `after=0` never satisfies a gap
/// or a match — see `interface_core::events::read_decision` — so it waits on the
/// store's `Notify` until the request deadline), holding A's sole per-principal
/// permit (quota = 1) for the duration. A's second request must then be rejected
/// with 429 while B, a different principal, still succeeds.
#[tokio::test]
async fn one_principals_saturation_does_not_starve_another() {
    let (app, _authority, admin_bearer) = app_with_admin_and_quota(4, 1).await;
    let bearer_a = issue_bearer(&app, &admin_bearer, PRINCIPAL_A, &["session:read"]).await;
    let bearer_b = issue_bearer(&app, &admin_bearer, PRINCIPAL_B, &["session:read"]).await;

    let held = tokio::spawn(
        app.clone()
            .oneshot(get("/v1/events?after=0&limit=1", &bearer_a)),
    );
    tokio::time::sleep(Duration::from_millis(100)).await;

    let second_a = app
        .clone()
        .oneshot(get("/v1/sessions", &bearer_a))
        .await
        .expect("router accepts second A request");
    assert_eq!(second_a.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(
        second_a.headers().contains_key("retry-after"),
        "principal quota exhaustion must carry a retry-after header"
    );

    let b_response = app
        .oneshot(get("/v1/sessions", &bearer_b))
        .await
        .expect("router accepts B's request");
    assert_eq!(
        b_response.status(),
        StatusCode::OK,
        "principal B must not be starved by principal A's saturated quota"
    );

    held.abort();
}

/// A permit released after a request completes must be available to that same
/// principal's next request.
#[tokio::test]
async fn quota_releases_when_request_completes() {
    let (app, _authority, admin_bearer) = app_with_admin_and_quota(4, 1).await;
    let bearer_a = issue_bearer(&app, &admin_bearer, PRINCIPAL_A, &["session:read"]).await;

    let first = app
        .clone()
        .oneshot(get("/v1/sessions", &bearer_a))
        .await
        .expect("router accepts first A request");
    assert_eq!(first.status(), StatusCode::OK);

    let second = app
        .oneshot(get("/v1/sessions", &bearer_a))
        .await
        .expect("router accepts second A request");
    assert_eq!(
        second.status(),
        StatusCode::OK,
        "the permit held by the first, now-completed request must have been released"
    );
}

fn mcp_initialize(bearer: &str) -> axum::http::Request<Body> {
    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": {"name": "quota-test", "version": "1"}
        }
    });
    context_headers(axum::http::Request::post("/v1/mcp"), bearer)
        .header("content-type", "application/json")
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .expect("mcp initialize request builds")
}

#[tokio::test]
async fn mcp_sse_stream_permits_are_per_principal_independent_of_rpcs_and_release_on_drop() {
    let (app, _authority, admin_bearer) = app_with_admin_and_quota(4, 1).await;
    let bearer_a = issue_bearer(&app, &admin_bearer, PRINCIPAL_A, &["session:read"]).await;
    let bearer_b = issue_bearer(&app, &admin_bearer, PRINCIPAL_B, &["session:read"]).await;

    let stream_a = app
        .clone()
        .oneshot(get("/v1/mcp", &bearer_a))
        .await
        .expect("first A mcp stream succeeds");
    assert_eq!(stream_a.status(), StatusCode::OK);

    let excess_a = app
        .clone()
        .oneshot(get("/v1/mcp", &bearer_a))
        .await
        .expect("second A mcp stream returns response");
    assert_eq!(excess_a.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(
        excess_a.headers().contains_key("retry-after"),
        "stream quota exhaustion must carry a retry-after header"
    );

    let rpc_a = app
        .clone()
        .oneshot(mcp_initialize(&bearer_a))
        .await
        .expect("A POST /v1/mcp succeeds while SSE stream is open");
    assert_eq!(rpc_a.status(), StatusCode::OK);

    let rest_a = app
        .clone()
        .oneshot(get("/v1/sessions", &bearer_a))
        .await
        .expect("A GET /v1/sessions succeeds while SSE stream is open");
    assert_eq!(rest_a.status(), StatusCode::OK);

    let stream_b = app
        .clone()
        .oneshot(get("/v1/mcp", &bearer_b))
        .await
        .expect("B mcp stream is not starved by A");
    assert_eq!(stream_b.status(), StatusCode::OK);

    drop(stream_a);
    let reopened_a = app
        .oneshot(get("/v1/mcp", &bearer_a))
        .await
        .expect("A can reopen mcp stream after disconnect");
    assert_eq!(reopened_a.status(), StatusCode::OK);
}

#[tokio::test]
async fn event_sse_stream_permits_are_per_principal_independent_of_rpcs_and_release_on_drop() {
    let (app, _authority, admin_bearer) = app_with_admin_and_quota(4, 1).await;
    let bearer_a = issue_bearer(&app, &admin_bearer, PRINCIPAL_A, &["session:read"]).await;
    let bearer_b = issue_bearer(&app, &admin_bearer, PRINCIPAL_B, &["session:read"]).await;

    let stream_a = app
        .clone()
        .oneshot(get("/v1/events?stream=1&after=0", &bearer_a))
        .await
        .expect("first A event stream succeeds");
    assert_eq!(stream_a.status(), StatusCode::OK);

    let excess_event_a = app
        .clone()
        .oneshot(get("/v1/events?stream=1&after=0", &bearer_a))
        .await
        .expect("second A event stream returns response");
    assert_eq!(excess_event_a.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(
        excess_event_a.headers().contains_key("retry-after"),
        "stream quota exhaustion must carry a retry-after header"
    );

    let excess_mcp_a = app
        .clone()
        .oneshot(get("/v1/mcp", &bearer_a))
        .await
        .expect("A mcp stream shares dedicated stream quota");
    assert_eq!(excess_mcp_a.status(), StatusCode::TOO_MANY_REQUESTS);

    let rest_a = app
        .clone()
        .oneshot(get("/v1/sessions", &bearer_a))
        .await
        .expect("A GET /v1/sessions succeeds while event SSE stream is open");
    assert_eq!(rest_a.status(), StatusCode::OK);

    let stream_b = app
        .clone()
        .oneshot(get("/v1/events?stream=1&after=0", &bearer_b))
        .await
        .expect("B event stream is not starved by A");
    assert_eq!(stream_b.status(), StatusCode::OK);

    drop(stream_a);
    let reopened_a = app
        .oneshot(get("/v1/events?stream=1&after=0", &bearer_a))
        .await
        .expect("A can reopen event stream after disconnect");
    assert_eq!(reopened_a.status(), StatusCode::OK);
}

#[tokio::test]
async fn stream_permit_eviction_never_drops_a_principal_with_held_permits() {
    let (app, _authority, admin_bearer) = app_with_admin_and_quota(2, 1).await;
    let bearer_a = issue_bearer(&app, &admin_bearer, PRINCIPAL_A, &["session:read"]).await;
    let bearer_b = issue_bearer(&app, &admin_bearer, PRINCIPAL_B, &["session:read"]).await;

    let stream_a = app
        .clone()
        .oneshot(get("/v1/mcp", &bearer_a))
        .await
        .expect("A stream admitted");
    assert_eq!(stream_a.status(), StatusCode::OK);

    let stream_b = app
        .clone()
        .oneshot(get("/v1/mcp", &bearer_b))
        .await
        .expect("B stream admitted");
    assert_eq!(stream_b.status(), StatusCode::OK);

    // Map now holds `max_principals` (2) active entries; opening a stream as the
    // bootstrap admin principal triggers eviction checks.
    let stream_admin = app
        .clone()
        .oneshot(get("/v1/mcp", &admin_bearer))
        .await
        .expect("admin stream admitted");
    assert_eq!(stream_admin.status(), StatusCode::OK);

    let excess_a = app
        .clone()
        .oneshot(get("/v1/mcp", &bearer_a))
        .await
        .expect("excess A stream returns response");
    assert_eq!(
        excess_a.status(),
        StatusCode::TOO_MANY_REQUESTS,
        "A's held stream permit semaphore must not have been evicted"
    );

    let excess_b = app
        .oneshot(get("/v1/mcp", &bearer_b))
        .await
        .expect("excess B stream returns response");
    assert_eq!(
        excess_b.status(),
        StatusCode::TOO_MANY_REQUESTS,
        "B's held stream permit semaphore must not have been evicted"
    );

    drop((stream_a, stream_b, stream_admin));
}
