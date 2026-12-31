use std::{
    convert::Infallible,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};

use axum::body::{to_bytes, Body, Bytes};
use axum::http::{Request, StatusCode};
use broker::{router, AppState};
use config::InterfaceConfig;
use interface_core::{AuthorityStore, InterfaceResult, RuntimeInterface};
use jiff::SignedDuration as Duration;
use sdk_core::{AuthenticatedRuntime, RuntimeService};
use tower::ServiceExt;
use types::{
    Capability, CommandEnvelope, CommandOutcome, CreateSessionRequest, Evidence, OpenPageRequest,
    PageState, PrincipalId, RecoveryDecision, RequestContext, RuntimeInfo, SessionState,
    WorkflowCheckpoint, WorkflowId, CURRENT_INTERFACE_VERSION,
};
use uuid::uuid;

async fn authenticated_app(
    capabilities: impl IntoIterator<Item = Capability>,
    interface: InterfaceConfig,
) -> (axum::Router, String) {
    let authority = AuthorityStore::in_memory();
    let token = authority
        .issue(
            PrincipalId::from_uuid(uuid!("10000000-0000-0000-0000-000000000010")),
            capabilities,
            types::WireTimestamp::now() + Duration::from_mins(5),
        )
        .await
        .unwrap()
        .expose_once();
    let runtime = RuntimeService::default();
    let app = router(AppState::new(
        Arc::new(authority),
        move |handle| {
            Arc::new(AuthenticatedRuntime::new(runtime.clone(), handle))
                as Arc<dyn RuntimeInterface>
        },
        interface,
    ));
    (app, token)
}

#[derive(Clone)]
struct CountingRuntime {
    inner: AuthenticatedRuntime,
    calls: Arc<AtomicUsize>,
}

impl CountingRuntime {
    fn count(&self) {
        self.calls.fetch_add(1, Ordering::SeqCst);
    }
}

#[async_trait::async_trait]
impl RuntimeInterface for CountingRuntime {
    async fn runtime_info_for_engine(
        &self,
        ctx: RequestContext,
        engine: types::SkillBrowserEngine,
    ) -> InterfaceResult<RuntimeInfo> {
        self.count();
        self.inner.runtime_info_for_engine(ctx, engine).await
    }
    async fn runtime_info(&self, ctx: RequestContext) -> InterfaceResult<RuntimeInfo> {
        self.count();
        self.inner.runtime_info(ctx).await
    }

    async fn authorize_operation(
        &self,
        ctx: RequestContext,
        operation: types::InterfaceOperation,
    ) -> InterfaceResult<()> {
        self.inner.authorize_operation(ctx, operation).await
    }

    async fn list_sessions(&self, ctx: RequestContext) -> InterfaceResult<Vec<SessionState>> {
        self.count();
        self.inner.list_sessions(ctx).await
    }

    async fn create_session(
        &self,
        ctx: RequestContext,
        req: CreateSessionRequest,
    ) -> InterfaceResult<SessionState> {
        self.count();
        self.inner.create_session(ctx, req).await
    }

    async fn open_page(
        &self,
        ctx: RequestContext,
        req: OpenPageRequest,
    ) -> InterfaceResult<PageState> {
        self.count();
        self.inner.open_page(ctx, req).await
    }

    async fn recovery_status(
        &self,
        _: RequestContext,
        _: WorkflowId,
    ) -> InterfaceResult<types::RecoveryStatus> {
        unreachable!()
    }
    async fn workflows_for_session(
        &self,
        _: RequestContext,
        _: types::SessionId,
        _: usize,
    ) -> InterfaceResult<Vec<WorkflowId>> {
        unreachable!()
    }
    async fn submit_with_auto_checkpoint(
        &self,
        _: RequestContext,
        _: types::CommandEnvelope,
    ) -> InterfaceResult<(types::CommandOutcome, Option<types::CheckpointId>)> {
        unreachable!()
    }
    async fn delete_session(
        &self,
        ctx: RequestContext,
        session: types::SessionId,
    ) -> InterfaceResult<()> {
        self.count();
        self.inner.delete_session(ctx, session).await
    }

    async fn submit(
        &self,
        ctx: RequestContext,
        envelope: CommandEnvelope,
    ) -> InterfaceResult<CommandOutcome> {
        self.count();
        self.inner.submit(ctx, envelope).await
    }

    async fn checkpoint(
        &self,
        ctx: RequestContext,
        checkpoint: WorkflowCheckpoint,
        evidence: Vec<Evidence>,
    ) -> InterfaceResult<WorkflowCheckpoint> {
        self.count();
        self.inner.checkpoint(ctx, checkpoint, evidence).await
    }

    async fn resolve_command_evidence(
        &self,
        ctx: RequestContext,
        command_ids: Vec<types::CommandId>,
    ) -> InterfaceResult<Vec<Evidence>> {
        self.count();
        self.inner.resolve_command_evidence(ctx, command_ids).await
    }

    async fn recover(
        &self,
        ctx: RequestContext,
        workflow: WorkflowId,
    ) -> InterfaceResult<RecoveryDecision> {
        self.count();
        self.inner.recover(ctx, workflow).await
    }
}

#[tokio::test]
async fn runtime_info_engine_scope_is_dispatched_without_a_session() {
    let (app, token, calls) =
        counted_app([Capability::SessionRead], InterfaceConfig::default()).await;
    let response = app
        .oneshot(authorized(
            "GET",
            "/v1/runtime?engine=firefox",
            &token,
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), 65536)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["engineScope"], "firefox");
    assert_eq!(body["active_sessions"], 0);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn runtime_info_only_exposes_lost_sessions_to_compatible_clients() {
    let root = tempfile::tempdir().unwrap();
    let ledger = root.path().join("sessions.json");
    let principal = PrincipalId::from_uuid(uuid!("10000000-0000-0000-0000-000000000010"));
    let session = types::SessionId::default();
    tokio::fs::write(
        &ledger,
        serde_json::to_vec(&serde_json::json!([{
            "sessionId": session,
            "owner": principal.as_uuid().to_string()
        }]))
        .unwrap(),
    )
    .await
    .unwrap();
    let authority = AuthorityStore::in_memory();
    let token = authority
        .issue(
            principal,
            [Capability::SessionRead],
            types::WireTimestamp::now() + Duration::from_mins(5),
        )
        .await
        .unwrap()
        .expose_once();
    let mut runtime = RuntimeService::default();
    runtime.sessions = runtime.sessions.with_ledger(ledger);
    let (_, recorder) = interface_core::SessionOwnershipRegistry::bounded(1);
    let app = router(AppState::new(
        Arc::new(authority),
        move |handle| {
            Arc::new(AuthenticatedRuntime::with_session_ownership(
                runtime.clone(),
                handle,
                recorder.clone(),
            )) as Arc<dyn RuntimeInterface>
        },
        InterfaceConfig::default(),
    ));

    for path in ["/v1/runtime", "/v1/runtime?engine=firefox"] {
        for opt_in in [false, true] {
            let mut request = authorized("GET", path, &token, Body::empty());
            if opt_in {
                request.headers_mut().insert(
                    "x-bobby-include-lost-sessions",
                    axum::http::HeaderValue::from_static("true"),
                );
            }
            let response = app.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = to_bytes(response.into_body(), 65536).await.unwrap();
            let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
            if opt_in {
                assert_eq!(
                    json["lostSessions"][0]["sessionId"],
                    serde_json::json!(session)
                );
            } else {
                assert!(json.get("lostSessions").is_none(), "{json}");
            }
        }
    }
}

async fn counted_app(
    capabilities: impl IntoIterator<Item = Capability>,
    interface: InterfaceConfig,
) -> (axum::Router, String, Arc<AtomicUsize>) {
    let authority = AuthorityStore::in_memory();
    let token = authority
        .issue(
            PrincipalId::from_uuid(uuid!("10000000-0000-0000-0000-000000000010")),
            capabilities,
            types::WireTimestamp::now() + Duration::from_mins(5),
        )
        .await
        .unwrap()
        .expose_once();
    let runtime = RuntimeService::default();
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = calls.clone();
    let app = router(AppState::new(
        Arc::new(authority),
        move |handle| {
            Arc::new(CountingRuntime {
                inner: AuthenticatedRuntime::new(runtime.clone(), handle),
                calls: observed.clone(),
            }) as Arc<dyn RuntimeInterface>
        },
        interface,
    ));
    (app, token, calls)
}

fn authorized(method: &str, uri: &str, token: &str, body: Body) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {token}"))
        .header("x-interface-version", CURRENT_INTERFACE_VERSION)
        .header("x-correlation-id", "10000000-0000-0000-0000-000000000011")
        .header(
            "x-deadline",
            (types::WireTimestamp::now() + Duration::from_mins(2)).rfc3339_millis(),
        )
        .header("content-type", "application/json")
        .body(body)
        .unwrap()
}

#[tokio::test]
async fn healthz_is_minimal_and_legacy_routes_do_not_exist() {
    let (app, _) = authenticated_app([], InterfaceConfig::default()).await;
    let health = app
        .clone()
        .oneshot(Request::get("/healthz").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(health.status(), StatusCode::OK);
    let body = to_bytes(health.into_body(), 1024).await.unwrap();
    assert_eq!(body.as_ref(), br#"{"ok":true}"#);

    for path in ["/runtime", "/sessions", "/pages", "/navigate", "/commands"] {
        let response = app
            .clone()
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
    }
}

#[tokio::test]
async fn form_snapshot_query_is_validated_before_runtime_dispatch() {
    let (app, token, calls) = counted_app([Capability::PageRead], InterfaceConfig::default()).await;
    let session = uuid!("20000000-0000-0000-0000-000000000020");
    let page = uuid!("30000000-0000-0000-0000-000000000030");

    for query in [
        "maxControls=0",
        "maxControls=513",
        "unknown=1",
        "maxControls=1&maxControls=2",
    ] {
        let uri = format!("/v1/sessions/{session}/pages/{page}/forms?{query}");
        let response = app
            .clone()
            .oneshot(authorized("GET", &uri, &token, Body::empty()))
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "{query}"
        );
    }

    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn body_limit_runs_before_deserialization_and_runtime_dispatch() {
    let interface = InterfaceConfig {
        max_request_bytes: 64,
        ..InterfaceConfig::default()
    };
    let (app, token, calls) = counted_app([Capability::SessionWrite], interface).await;
    let body = serde_json::json!({
        "profile": "x".repeat(256),
        "proxy": null
    });

    let response = app
        .oneshot(authorized(
            "POST",
            "/v1/sessions",
            &token,
            Body::from(serde_json::to_vec(&body).unwrap()),
        ))
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let body = to_bytes(response.into_body(), 16 * 1024).await.unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["error"]["code"], "invalidRequest");
    assert_eq!(
        json["error"]["correlationId"],
        "10000000-0000-0000-0000-000000000011"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn streamed_oversize_bodies_are_rejected_before_runtime_dispatch() {
    let interface = InterfaceConfig {
        max_request_bytes: 64,
        ..InterfaceConfig::default()
    };
    let (app, token, calls) = counted_app([Capability::SessionWrite], interface).await;
    let chunks = futures_util::stream::iter([
        Ok::<_, Infallible>("{\"profile\":\"".to_owned()),
        Ok::<_, Infallible>("x".repeat(128)),
        Ok::<_, Infallible>("\",\"proxy\":null}".to_owned()),
    ]);
    let response = app
        .oneshot(authorized(
            "POST",
            "/v1/sessions",
            &token,
            Body::from_stream(chunks),
        ))
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test(start_paused = true)]
async fn body_collection_obeys_deadline_and_releases_the_in_flight_permit() {
    let interface = InterfaceConfig {
        max_connections: 1,
        ..InterfaceConfig::default()
    };
    let (app, token, calls) = counted_app(
        [Capability::SessionRead, Capability::SessionWrite],
        interface,
    )
    .await;
    let delayed = futures_util::stream::once(async {
        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        Ok::<_, Infallible>(Bytes::from_static(br#"{"profile":"late","proxy":null}"#))
    });
    let mut request = authorized("POST", "/v1/sessions", &token, Body::from_stream(delayed));
    request.headers_mut().insert(
        "x-deadline",
        (types::WireTimestamp::now() + Duration::from_secs(5))
            .rfc3339_millis()
            .parse()
            .unwrap(),
    );

    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
    assert_eq!(
        response.headers()["x-interface-version"],
        CURRENT_INTERFACE_VERSION
    );
    assert_eq!(
        response.headers()["x-correlation-id"],
        "10000000-0000-0000-0000-000000000011"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    let next = app
        .oneshot(authorized("GET", "/v1/runtime", &token, Body::empty()))
        .await
        .unwrap();
    assert_eq!(next.status(), StatusCode::OK);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn bodyless_routes_reject_declared_transferred_and_actual_bodies_before_dispatch() {
    let capabilities = [
        Capability::SessionRead,
        Capability::RecoveryRead,
        Capability::RecoveryWrite,
    ];
    let (app, token, calls) = counted_app(capabilities, InterfaceConfig::default()).await;
    let workflow = "10000000-0000-0000-0000-000000000099";

    let mut declared = authorized("GET", "/v1/sessions", &token, Body::empty());
    declared
        .headers_mut()
        .insert("content-length", "2".parse().unwrap());
    let mut transferred = authorized(
        "POST",
        &format!("/v1/recovery/{workflow}"),
        &token,
        Body::empty(),
    );
    transferred
        .headers_mut()
        .insert("transfer-encoding", "chunked".parse().unwrap());

    for request in [
        authorized("GET", "/v1/runtime", &token, Body::from("{}")),
        declared,
        transferred,
    ] {
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            response.headers()["x-interface-version"],
            CURRENT_INTERFACE_VERSION
        );
        assert_eq!(
            response.headers()["x-correlation-id"],
            "10000000-0000-0000-0000-000000000011"
        );
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn every_route_rejects_unexpected_duplicate_malformed_and_overlong_queries_before_dispatch() {
    let (app, token, calls) =
        counted_app([Capability::SessionRead], InterfaceConfig::default()).await;
    let overlong = format!("/v1/runtime?{}", "q".repeat(1025));

    for uri in [
        "/v1/runtime?unexpected=1".to_owned(),
        "/v1/sessions?a=1&a=2".to_owned(),
        "/v1/events?after=not-a-number".to_owned(),
        overlong,
    ] {
        let response = app
            .clone()
            .oneshot(authorized("GET", &uri, &token, Body::empty()))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY, "{uri}");
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn duplicate_protocol_headers_fail_closed() {
    let (app, token) =
        authenticated_app([Capability::SessionRead], InterfaceConfig::default()).await;

    for header in [
        "x-interface-version",
        "x-correlation-id",
        "x-deadline",
        "idempotency-key",
    ] {
        let mut request = authorized("GET", "/v1/runtime", &token, Body::empty());
        if header == "idempotency-key" {
            request
                .headers_mut()
                .append(header, "first".parse().unwrap());
        }
        request
            .headers_mut()
            .append(header, "duplicate".parse().unwrap());
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(
            response.status(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "{header}"
        );
        if header == "idempotency-key" {
            let body = to_bytes(response.into_body(), 16 * 1024).await.unwrap();
            let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(
                json["error"]["correlationId"],
                "10000000-0000-0000-0000-000000000011"
            );
        }
    }
}

#[tokio::test]
async fn invalid_json_is_a_structured_422_with_the_caller_correlation() {
    let (app, token) =
        authenticated_app([Capability::SessionWrite], InterfaceConfig::default()).await;
    let response = app
        .oneshot(authorized(
            "POST",
            "/v1/sessions",
            &token,
            Body::from("not-json"),
        ))
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body = to_bytes(response.into_body(), 16 * 1024).await.unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["error"]["code"], "invalidRequest");
    assert_eq!(
        json["error"]["correlationId"],
        "10000000-0000-0000-0000-000000000011"
    );
}

#[tokio::test]
async fn successful_responses_identify_the_interface_version_and_correlation() {
    let (app, token) =
        authenticated_app([Capability::SessionRead], InterfaceConfig::default()).await;
    let response = app
        .oneshot(authorized("GET", "/v1/runtime", &token, Body::empty()))
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()["x-interface-version"],
        CURRENT_INTERFACE_VERSION
    );
    assert_eq!(
        response.headers()["x-correlation-id"],
        "10000000-0000-0000-0000-000000000011"
    );
}

#[tokio::test]
async fn authenticated_request_capacity_errors_keep_protocol_headers() {
    let interface = InterfaceConfig {
        max_connections: 1,
        ..InterfaceConfig::default()
    };
    let (app, token) = authenticated_app([Capability::SessionRead], interface).await;
    let waiting = tokio::spawn(app.clone().oneshot(authorized(
        "GET",
        "/v1/events?after=0&limit=1",
        &token,
        Body::empty(),
    )));
    tokio::task::yield_now().await;

    let response = app
        .oneshot(authorized("GET", "/v1/runtime", &token, Body::empty()))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        response.headers()["x-interface-version"],
        CURRENT_INTERFACE_VERSION
    );
    assert_eq!(
        response.headers()["x-correlation-id"],
        "10000000-0000-0000-0000-000000000011"
    );
    waiting.abort();
}

#[tokio::test]
async fn deadlines_are_strictly_bounded_before_dispatch() {
    let (app, token) =
        authenticated_app([Capability::SessionRead], InterfaceConfig::default()).await;
    let mut request = authorized("GET", "/v1/runtime", &token, Body::empty());
    request.headers_mut().insert(
        "x-deadline",
        (types::WireTimestamp::now() + Duration::from_hours(24))
            .rfc3339_millis()
            .parse()
            .unwrap(),
    );

    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body = to_bytes(response.into_body(), 16 * 1024).await.unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["error"]["code"], "invalidRequest");
}

#[tokio::test]
async fn delete_session_route_removes_the_session_and_returns_204() {
    let (app, token) = authenticated_app(
        [Capability::SessionWrite, Capability::SessionRead],
        InterfaceConfig::default(),
    )
    .await;
    let created = app
        .clone()
        .oneshot(authorized(
            "POST",
            "/v1/sessions",
            &token,
            Body::from(r#"{"profile":"route-delete","proxy":null}"#),
        ))
        .await
        .unwrap();
    let body = to_bytes(created.into_body(), 8192).await.unwrap();
    let session: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let session_id = session["id"].as_str().unwrap();

    let deleted = app
        .clone()
        .oneshot(authorized(
            "DELETE",
            &format!("/v1/sessions/{session_id}"),
            &token,
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(deleted.status(), StatusCode::NO_CONTENT);

    let listed = app
        .clone()
        .oneshot(authorized("GET", "/v1/sessions", &token, Body::empty()))
        .await
        .unwrap();
    let body = to_bytes(listed.into_body(), 8192).await.unwrap();
    let sessions: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(sessions.as_array().unwrap().len(), 0);

    let missing = app
        .oneshot(authorized(
            "DELETE",
            &format!("/v1/sessions/{session_id}"),
            &token,
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn context_routes_require_context_read_and_validate_ids() {
    let (app, token) = authenticated_app([Capability::PageRead], InterfaceConfig::default()).await;
    let session = uuid!("20000000-0000-0000-0000-000000000020");
    let page = uuid!("30000000-0000-0000-0000-000000000030");

    let denied_ask = app
        .clone()
        .oneshot(authorized(
            "GET",
            &format!("/v1/context/ask?sessionId={session}&pageId={page}&description=Email"),
            &token,
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(denied_ask.status(), StatusCode::FORBIDDEN);

    let denied_site = app
        .clone()
        .oneshot(authorized(
            "GET",
            "/v1/context/site/https%3A%2F%2Fexample.test",
            &token,
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(denied_site.status(), StatusCode::FORBIDDEN);

    let (app, token) =
        authenticated_app([Capability::ContextRead], InterfaceConfig::default()).await;
    let malformed = app
        .clone()
        .oneshot(authorized(
            "GET",
            "/v1/context/ask?sessionId=nope&pageId=nope&description=Email",
            &token,
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(malformed.status(), StatusCode::UNPROCESSABLE_ENTITY);

    // RuntimeService::default() has no promotion sink: the store answers
    // null, and the call still succeeds — absence is an answer, not an error.
    let unknown_site = app
        .clone()
        .oneshot(authorized(
            "GET",
            "/v1/context/site/https%3A%2F%2Fexample.test",
            &token,
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(unknown_site.status(), StatusCode::OK);
    let body = to_bytes(unknown_site.into_body(), 16 * 1024).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
        serde_json::json!({ "site": null, "pageDerived": true })
    );
}

/// A `context_ask` miss carries the machine-readable miss shape
/// (`hit:false`, `reason:"notRemembered"`, the snapshot next step) instead
/// of a bare `null` answer, so an HTTP consumer gets the same repair
/// signal the MCP surface reports.
#[tokio::test]
async fn context_ask_miss_names_the_not_remembered_reason_and_next_step() {
    let (app, token) = authenticated_app(
        [Capability::ContextRead, Capability::PageRead],
        InterfaceConfig::default(),
    )
    .await;
    let session = uuid!("20000000-0000-0000-0000-000000000021");
    let page = uuid!("30000000-0000-0000-0000-000000000031");

    let response = app
        .clone()
        .oneshot(authorized(
            "GET",
            &format!("/v1/context/ask?sessionId={session}&pageId={page}&description=Email"),
            &token,
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), 16 * 1024).await.unwrap();
    let value = serde_json::from_slice::<serde_json::Value>(&body).unwrap();
    assert_eq!(value["answer"], serde_json::Value::Null);
    assert_eq!(value["hit"], serde_json::json!(false));
    assert_eq!(value["reason"], "notRemembered");
    assert_eq!(value["nextStep"], "a11y_snapshot");
}

#[tokio::test]
async fn context_neighbors_miss_names_the_not_remembered_reason_and_next_step() {
    let (app, token) = authenticated_app(
        [Capability::ContextRead, Capability::PageRead],
        InterfaceConfig::default(),
    )
    .await;
    let session = uuid!("20000000-0000-0000-0000-000000000022");
    let page = uuid!("30000000-0000-0000-0000-000000000032");

    let response = app
        .oneshot(authorized(
            "GET",
            &format!("/v1/context/neighbors?sessionId={session}&pageId={page}&description=Email"),
            &token,
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), 16 * 1024).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
        serde_json::json!({
            "neighbors": null,
            "hit": false,
            "reason": "notRemembered",
            "nextStep": "a11y_snapshot",
            "pageDerived": true
        })
    );
}

#[tokio::test]
async fn session_capability_route_returns_unknown_without_starting_a_worker() {
    let (app, token) = authenticated_app(
        [
            Capability::SessionRead,
            Capability::SessionWrite,
            Capability::BrowserMutate,
        ],
        InterfaceConfig::default(),
    )
    .await;
    let create = app
        .clone()
        .oneshot(authorized(
            "POST",
            "/v1/sessions",
            &token,
            Body::from(
                serde_json::to_vec(&CreateSessionRequest {
                    profile: "capabilities".into(),
                    proxy: None,
                    execution_policy: Default::default(),
                    zigzagzig: false,
                })
                .unwrap(),
            ),
        ))
        .await
        .unwrap();
    assert_eq!(create.status(), StatusCode::OK);
    let session: SessionState =
        serde_json::from_slice(&to_bytes(create.into_body(), 65536).await.unwrap()).unwrap();
    let path = format!("/v1/sessions/{}/capabilities", session.id.0);
    let response = app
        .oneshot(authorized("GET", &path, &token, Body::empty()))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let report: types::SessionCapabilities =
        serde_json::from_slice(&to_bytes(response.into_body(), 65536).await.unwrap()).unwrap();
    assert_eq!(report.session_id, session.id);
    assert_eq!(report.connection, types::SessionConnectionState::Unknown);
    assert!(report.engine.is_none());
    assert!(!report.features.is_empty());
    assert!(!report.features.iter().any(|f| f.available));
}

#[tokio::test]
async fn workflow_run_replays_a_keyed_http_request_and_rejects_changed_input() {
    let (app, token) = authenticated_app(
        [
            Capability::BrowserMutate,
            Capability::IntentExecute,
            Capability::SessionWrite,
            Capability::PageWrite,
        ],
        InterfaceConfig::default(),
    )
    .await;
    let request = |workflow: &str| {
        let mut request = authorized(
            "POST",
            "/v1/workflows/run",
            &token,
            Body::from(
                serde_json::json!({
                    "sessionId": "20000000-0000-0000-0000-000000000021",
                    "pageId": "30000000-0000-0000-0000-000000000031",
                    "workflow": workflow,
                    "inputs": {"fields":[]}
                })
                .to_string(),
            ),
        );
        request
            .headers_mut()
            .insert("idempotency-key", "workflow-retry".parse().unwrap());
        request
    };
    let first = app.clone().oneshot(request("fillForm")).await.unwrap();
    let replay = app.clone().oneshot(request("fillForm")).await.unwrap();
    assert_eq!(first.status(), StatusCode::OK);
    assert_eq!(replay.status(), StatusCode::OK);
    let first = to_bytes(first.into_body(), 65_536).await.unwrap();
    let replay = to_bytes(replay.into_body(), 65_536).await.unwrap();
    assert_eq!(first, replay);
    let conflict = app.oneshot(request("extractPage")).await.unwrap();
    assert_eq!(conflict.status(), StatusCode::CONFLICT);
}

#[tokio::test]
async fn workflow_run_reports_schema_repair_over_http() {
    let (app, token) = authenticated_app(
        [
            Capability::BrowserMutate,
            Capability::IntentExecute,
            Capability::SessionWrite,
            Capability::PageWrite,
        ],
        InterfaceConfig::default(),
    )
    .await;
    let response = app
        .oneshot(authorized(
            "POST",
            "/v1/workflows/run",
            &token,
            Body::from(
                serde_json::json!({
                    "sessionId": types::SessionId::new(),
                    "pageId": types::PageId::new(),
                    "workflow": "fillForm",
                    "inputs": []
                })
                .to_string(),
            ),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body: serde_json::Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 65_536).await.unwrap()).unwrap();
    assert_eq!(body["error"]["code"], "invalidRequest", "{body}");
    let message = body["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("schemaViolation at /inputs: type"),
        "{body}"
    );
    assert!(
        message.contains("Fix the argument named by pointer"),
        "{body}"
    );
}

#[tokio::test]
async fn workflow_run_requires_intent_capability_over_http() {
    let (app, token) =
        authenticated_app([Capability::BrowserMutate], InterfaceConfig::default()).await;
    let response = app
        .oneshot(authorized(
            "POST",
            "/v1/workflows/run",
            &token,
            Body::from(
                serde_json::json!({
                    "sessionId": types::SessionId::new(),
                    "pageId": types::PageId::new(),
                    "workflow": "fillForm",
                    "inputs": {"fields":[]}
                })
                .to_string(),
            ),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}
