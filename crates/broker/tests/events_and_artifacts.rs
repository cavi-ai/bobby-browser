use std::sync::Arc;

use artifact_store::ArtifactStore;
use axum::body::{to_bytes, Body};
use axum::http::{Request, StatusCode};
use broker::{router, AppState, ArtifactCatalog};
use config::InterfaceConfig;
use interface_core::{
    ArtifactOwnershipLimits, ArtifactReader, AuthorityStore, Event, EventStore, RuntimeInterface,
    SessionOwnershipRecorder, SessionOwnershipRegistry,
};
use jiff::SignedDuration as Duration;
use sdk_core::{AuthenticatedRuntime, RuntimeService};
use serde_json::json;
use tempfile::TempDir;
use tower::ServiceExt;
use types::{Capability, PageId, PrincipalId, SessionId, CURRENT_INTERFACE_VERSION};
use uuid::Uuid;

fn authorized(method: &str, uri: &str, token: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {token}"))
        .header("x-interface-version", CURRENT_INTERFACE_VERSION)
        .header("x-correlation-id", "10000000-0000-0000-0000-000000000021")
        .header(
            "x-deadline",
            (types::WireTimestamp::now() + Duration::from_mins(2)).rfc3339_millis(),
        )
        .body(Body::empty())
        .unwrap()
}

fn app(
    authority: AuthorityStore,
    interface: InterfaceConfig,
    events: EventStore,
    artifacts: ArtifactCatalog,
) -> axum::Router {
    let runtime = RuntimeService::default();
    router(
        AppState::new(
            Arc::new(authority),
            move |handle| {
                Arc::new(AuthenticatedRuntime::new(runtime.clone(), handle))
                    as Arc<dyn RuntimeInterface>
            },
            interface,
        )
        .with_boundaries(events, artifacts),
    )
}

async fn issue(
    authority: &AuthorityStore,
    principal: u128,
    capabilities: impl IntoIterator<Item = Capability>,
) -> String {
    authority
        .issue(
            PrincipalId::from_uuid(Uuid::from_u128(principal)),
            capabilities,
            types::WireTimestamp::now() + Duration::from_mins(5),
        )
        .await
        .unwrap()
        .expose_once()
}

#[tokio::test]
async fn event_gap_and_query_bounds_survive_the_authenticated_route() {
    let authority = AuthorityStore::in_memory();
    let token = issue(&authority, 1, [Capability::SessionRead]).await;
    let events = EventStore::new(2);
    let reader = PrincipalId::from_uuid(Uuid::from_u128(1));
    for sequence in 1..=3 {
        events
            .append_for(
                reader.clone(),
                Event::new("sequence", json!({ "sequence": sequence })),
            )
            .await;
    }
    let interface = InterfaceConfig {
        max_event_batch: 2,
        max_event_retention: 2,
        ..InterfaceConfig::default()
    };
    let app = app(authority, interface, events, ArtifactCatalog::default());

    let gap = app
        .clone()
        .oneshot(authorized("GET", "/v1/events?after=0&limit=2", &token))
        .await
        .unwrap();
    assert_eq!(gap.status(), StatusCode::CONFLICT);
    assert_eq!(
        gap.headers()["x-correlation-id"],
        "10000000-0000-0000-0000-000000000021"
    );
    let body = to_bytes(gap.into_body(), 16 * 1024).await.unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["error"]["code"], "invalidRequest");
    assert_eq!(
        json["error"]["correlationId"],
        "10000000-0000-0000-0000-000000000021"
    );
    assert_eq!(json["gap"]["reason"], "historyLost");
    assert_eq!(json["gap"]["earliestAvailable"], 2);

    for query in [
        "/v1/events?after=1&limit=3",
        "/v1/events?after=1&after=2&limit=1",
        "/v1/events?after=1&limit=1&owner=caller",
    ] {
        let response = app
            .clone()
            .oneshot(authorized("GET", query, &token))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        if query.contains("after=1&after=2") {
            let body = to_bytes(response.into_body(), 16 * 1024).await.unwrap();
            let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(
                json["error"]["correlationId"],
                "10000000-0000-0000-0000-000000000021"
            );
        }
    }
}

#[tokio::test]
async fn event_route_returns_only_the_authenticated_principals_events() {
    let authority = AuthorityStore::in_memory();
    let owner_id = PrincipalId::from_uuid(Uuid::from_u128(1));
    let other_id = PrincipalId::from_uuid(Uuid::from_u128(2));
    let owner_token = issue(&authority, 1, [Capability::SessionRead]).await;
    let other_token = issue(&authority, 2, [Capability::SessionRead]).await;
    let events = EventStore::new(4);
    events
        .append_for(owner_id, Event::new("owner", json!({ "owner": true })))
        .await;
    events
        .append_for(other_id, Event::new("other", json!({ "other": true })))
        .await;
    let app = app(
        authority,
        InterfaceConfig::default(),
        events,
        ArtifactCatalog::default(),
    );

    let owner_response = app
        .clone()
        .oneshot(authorized(
            "GET",
            "/v1/events?after=0&limit=4",
            &owner_token,
        ))
        .await
        .unwrap();
    assert_eq!(owner_response.status(), StatusCode::OK);
    let owner_body = to_bytes(owner_response.into_body(), 16 * 1024)
        .await
        .unwrap();
    let owner_json: serde_json::Value = serde_json::from_slice(&owner_body).unwrap();
    assert_eq!(owner_json["events"].as_array().unwrap().len(), 1);
    assert_eq!(owner_json["events"][0]["kind"], "owner");

    let other_response = app
        .oneshot(authorized(
            "GET",
            "/v1/events?after=0&limit=4",
            &other_token,
        ))
        .await
        .unwrap();
    assert_eq!(other_response.status(), StatusCode::OK);
    let other_body = to_bytes(other_response.into_body(), 16 * 1024)
        .await
        .unwrap();
    let other_json: serde_json::Value = serde_json::from_slice(&other_body).unwrap();
    assert_eq!(other_json["events"].as_array().unwrap().len(), 1);
    assert_eq!(other_json["events"][0]["kind"], "other");
}

struct ArtifactFixture {
    _root: TempDir,
    app: axum::Router,
    owner_token: String,
    other_token: String,
    artifact_id: String,
}

async fn artifact_fixture() -> ArtifactFixture {
    let root = tempfile::tempdir().unwrap();
    let store = ArtifactStore::new(root.path(), 4096, 4096);
    let authority = AuthorityStore::in_memory();
    let owner_token = issue(
        &authority,
        10,
        [Capability::ArtifactRead, Capability::ArtifactCapture],
    )
    .await;
    let other_token = issue(&authority, 11, [Capability::ArtifactRead]).await;
    let owner_handle = authority.verify(&owner_token).await.unwrap();
    let owner_context =
        owner_handle.context(types::WireTimestamp::now() + Duration::from_mins(2), None);
    let session = SessionId::new();
    let (ownership, recorder): (_, SessionOwnershipRecorder) = SessionOwnershipRegistry::bounded(2);
    recorder
        .record_authenticated_session(owner_context.principal_id.clone(), session.clone())
        .unwrap();
    let reader = ArtifactReader::new(
        store.clone(),
        ownership,
        4096,
        ArtifactOwnershipLimits {
            max_records: 4,
            max_bytes: 16 * 1024,
        },
    )
    .unwrap();
    let record = store
        .put(
            &session,
            &PageId::new(),
            "application/octet-stream",
            "bin",
            b"bounded artifact bytes",
            4096,
        )
        .await
        .unwrap();
    let reference = reader
        .register(&owner_handle, &owner_context, &session, &record)
        .await
        .unwrap();
    let artifact_id = reference.artifact_id().to_owned();
    let catalog = ArtifactCatalog::new(reader.clone(), 1);
    catalog
        .register_trusted(session.clone(), reference)
        .await
        .unwrap();

    let second_record = store
        .put(
            &session,
            &PageId::new(),
            "application/octet-stream",
            "bin",
            b"second artifact",
            4096,
        )
        .await
        .unwrap();
    let second_reference = reader
        .register(&owner_handle, &owner_context, &session, &second_record)
        .await
        .unwrap();
    assert!(catalog
        .register_trusted(session, second_reference)
        .await
        .is_err());

    ArtifactFixture {
        _root: root,
        app: app(
            authority,
            InterfaceConfig::default(),
            EventStore::new(2),
            catalog,
        ),
        owner_token,
        other_token,
        artifact_id,
    }
}

#[tokio::test]
async fn artifact_route_is_bounded_range_free_and_principal_isolated() {
    let fixture = artifact_fixture().await;
    let uri = format!("/v1/artifacts/{}", fixture.artifact_id);
    let response = fixture
        .app
        .clone()
        .oneshot(authorized("GET", &uri, &fixture.owner_token))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()["content-type"],
        "application/octet-stream"
    );
    assert_eq!(response.headers()["content-length"], "22");
    let body = to_bytes(response.into_body(), 4096).await.unwrap();
    assert_eq!(body.as_ref(), b"bounded artifact bytes");

    let denied = fixture
        .app
        .clone()
        .oneshot(authorized("GET", &uri, &fixture.other_token))
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::NOT_FOUND);
    let body = to_bytes(denied.into_body(), 16 * 1024).await.unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["error"]["code"], "artifactDenied");

    let mut range = authorized("GET", &uri, &fixture.owner_token);
    range
        .headers_mut()
        .insert("range", "bytes=0-3".parse().unwrap());
    assert_eq!(
        fixture.app.clone().oneshot(range).await.unwrap().status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );

    let caller_owned = format!("{uri}?sessionId={}", SessionId::new().0);
    assert_eq!(
        fixture
            .app
            .oneshot(authorized("GET", &caller_owned, &fixture.owner_token))
            .await
            .unwrap()
            .status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
}

#[tokio::test]
async fn event_stream_emits_sse_frames_with_cursor_ids() {
    use futures_util::StreamExt;

    let authority = AuthorityStore::in_memory();
    let owner_id = PrincipalId::from_uuid(Uuid::from_u128(1));
    let owner_token = issue(&authority, 1, [Capability::SessionRead]).await;
    let events = EventStore::new(8);
    events
        .append_for(owner_id.clone(), Event::new("first", json!({ "n": 1 })))
        .await;
    events
        .append_for(owner_id, Event::new("second", json!({ "n": 2 })))
        .await;
    let app = app(
        authority,
        InterfaceConfig::default(),
        events,
        ArtifactCatalog::default(),
    );

    let response = app
        .oneshot(authorized(
            "GET",
            "/v1/events?stream=1&after=0",
            &owner_token,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok()),
        Some("text/event-stream")
    );
    let mut stream = response.into_body().into_data_stream();
    let mut collected = String::new();
    while !collected.contains("event: second") {
        let frame = tokio::time::timeout(std::time::Duration::from_secs(2), stream.next())
            .await
            .expect("stream frame arrived")
            .expect("stream is open")
            .unwrap();
        collected.push_str(std::str::from_utf8(&frame).unwrap());
    }
    let text = collected;
    assert!(text.contains("event: first"), "{text}");
    assert!(text.contains("event: second"), "{text}");
    assert!(text.contains("id: 1"), "{text}");
    assert!(text.contains("id: 2"), "{text}");
    assert!(text.contains(r#"data: {"n":2}"#), "{text}");
}

#[tokio::test]
async fn event_stream_closes_on_mid_stream_revocation_without_emitting_buffered_or_new_events() {
    use futures_util::{poll, StreamExt};

    let authority = AuthorityStore::in_memory();
    let admin_token = issue(&authority, 99, [Capability::AuthorityAdmin]).await;
    let subscriber_uuid = Uuid::from_u128(42);
    let subscriber_id = PrincipalId::from_uuid(subscriber_uuid);
    let subscriber_token = issue(&authority, 42, [Capability::SessionRead]).await;
    let events = EventStore::new(8);
    // Append two events up front so the first poll pulls both into `cursor.pending`
    // and emits only event 1, leaving event 2 buffered across revocation.
    events
        .append_for(
            subscriber_id.clone(),
            Event::new("first", json!({ "n": 1 })),
        )
        .await;
    events
        .append_for(
            subscriber_id.clone(),
            Event::new("buffered", json!({ "n": 2 })),
        )
        .await;
    let app = app(
        authority,
        InterfaceConfig::default(),
        events.clone(),
        ArtifactCatalog::default(),
    );

    let response = app
        .clone()
        .oneshot(authorized(
            "GET",
            "/v1/events?stream=1&after=0&limit=8",
            &subscriber_token,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut stream = response.into_body().into_data_stream();

    let first = tokio::time::timeout(std::time::Duration::from_secs(2), stream.next())
        .await
        .expect("first frame arrived")
        .expect("stream is open")
        .unwrap();
    let first_text = std::str::from_utf8(&first).unwrap();
    assert!(first_text.contains("event: first"), "{first_text}");

    let idle_response = app
        .clone()
        .oneshot(authorized(
            "GET",
            "/v1/events?stream=1&after=2&limit=8",
            &subscriber_token,
        ))
        .await
        .unwrap();
    assert_eq!(idle_response.status(), StatusCode::OK);
    let mut idle = idle_response.into_body().into_data_stream();
    let mut idle_next = std::pin::pin!(idle.next());
    assert!(poll!(idle_next.as_mut()).is_pending());

    let revoke = app
        .oneshot(authorized(
            "DELETE",
            &format!("/v1/principals/{subscriber_uuid}"),
            &admin_token,
        ))
        .await
        .unwrap();
    assert_eq!(revoke.status(), StatusCode::NO_CONTENT);

    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(2), idle_next)
            .await
            .expect("idle stream closed promptly after revocation")
            .is_none()
    );

    // Also append a post-revocation event to ensure neither buffered nor new events leak.
    events
        .append_for(subscriber_id, Event::new("post_revoke", json!({ "n": 3 })))
        .await;

    let next = tokio::time::timeout(std::time::Duration::from_secs(2), stream.next())
        .await
        .expect("stream closed promptly after revocation");
    assert!(
        next.is_none(),
        "expected closed stream after revocation, got {next:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn event_stream_closes_after_credential_expiry() {
    use futures_util::{poll, StreamExt};

    let authority = AuthorityStore::in_memory();
    let subscriber_id = PrincipalId::from_uuid(Uuid::from_u128(43));
    let lifetime = Duration::from_mins(5);
    let subscriber_token = authority
        .issue(
            subscriber_id.clone(),
            [Capability::SessionRead],
            types::WireTimestamp::now() + lifetime,
        )
        .await
        .unwrap()
        .expose_once();
    let events = EventStore::new(8);
    events
        .append_for(
            subscriber_id.clone(),
            Event::new("first", json!({ "n": 1 })),
        )
        .await;
    let app = app(
        authority,
        InterfaceConfig::default(),
        events.clone(),
        ArtifactCatalog::default(),
    );

    let response = app
        .clone()
        .oneshot(authorized(
            "GET",
            "/v1/events?stream=1&after=0&limit=8",
            &subscriber_token,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut stream = response.into_body().into_data_stream();

    let first = tokio::time::timeout(std::time::Duration::from_secs(2), stream.next())
        .await
        .expect("first frame arrived")
        .expect("stream is open")
        .unwrap();
    assert!(std::str::from_utf8(&first)
        .unwrap()
        .contains("event: first"));

    let idle_response = app
        .oneshot(authorized(
            "GET",
            "/v1/events?stream=1&after=1&limit=8",
            &subscriber_token,
        ))
        .await
        .unwrap();
    assert_eq!(idle_response.status(), StatusCode::OK);
    let mut idle = idle_response.into_body().into_data_stream();
    let mut idle_next = std::pin::pin!(idle.next());
    let idle_window = std::time::Duration::from_secs(10);
    tokio::time::advance(std::time::Duration::try_from(lifetime).unwrap() - idle_window).await;
    assert!(poll!(idle_next.as_mut()).is_pending());

    tokio::time::advance(idle_window).await;
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(2), idle_next)
            .await
            .expect("idle stream closed promptly after expiry")
            .is_none()
    );

    events
        .append_for(subscriber_id, Event::new("after_expiry", json!({ "n": 2 })))
        .await;

    let next = tokio::time::timeout(std::time::Duration::from_secs(2), stream.next())
        .await
        .expect("stream closed promptly after expiry");
    assert!(
        next.is_none(),
        "expected closed stream after expiry, got {next:?}"
    );
}
