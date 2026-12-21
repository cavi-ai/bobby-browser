use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use serde_json::Value;
use tower::ServiceExt;
use vision_proxy::{
    router, AppState, ExtractInput, ExtractResponse, ProposeInput, ProposeResponse, Upstream,
    UpstreamError, VisionAction,
};

struct MockUpstream {
    propose_calls: AtomicUsize,
    extract_calls: AtomicUsize,
    proposal: Mutex<Option<ProposeResponse>>,
    extract_response: Mutex<Option<ExtractResponse>>,
}

impl MockUpstream {
    fn new(proposal: ProposeResponse, extract: ExtractResponse) -> Self {
        Self {
            propose_calls: AtomicUsize::new(0),
            extract_calls: AtomicUsize::new(0),
            proposal: Mutex::new(Some(proposal)),
            extract_response: Mutex::new(Some(extract)),
        }
    }
}

#[async_trait]
impl Upstream for MockUpstream {
    async fn propose(&self, _input: ProposeInput) -> Result<ProposeResponse, UpstreamError> {
        self.propose_calls.fetch_add(1, Ordering::SeqCst);
        self.proposal
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| UpstreamError::Invalid("no proposal configured".into()))
    }

    async fn extract(&self, _input: ExtractInput) -> Result<ExtractResponse, UpstreamError> {
        self.extract_calls.fetch_add(1, Ordering::SeqCst);
        self.extract_response
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| UpstreamError::Invalid("no extract configured".into()))
    }
}

fn test_app(upstream: Arc<MockUpstream>) -> Router {
    router(AppState {
        path: "/vision".to_string(),
        bearer_token: "test-token".to_string(),
        upstream,
        text_upstream: None,
    })
}

struct ErrorUpstream {
    error: UpstreamError,
}

#[async_trait]
impl Upstream for ErrorUpstream {
    async fn propose(&self, _input: ProposeInput) -> Result<ProposeResponse, UpstreamError> {
        match &self.error {
            UpstreamError::Transport(message) => Err(UpstreamError::Transport(message.clone())),
            UpstreamError::Rejected(message) => Err(UpstreamError::Rejected(message.clone())),
            UpstreamError::Invalid(message) => Err(UpstreamError::Invalid(message.clone())),
        }
    }

    async fn extract(&self, _input: ExtractInput) -> Result<ExtractResponse, UpstreamError> {
        Err(UpstreamError::Invalid("extract not configured".into()))
    }
}

fn error_app(error: UpstreamError) -> Router {
    router(AppState {
        path: "/vision".to_string(),
        bearer_token: "test-token".to_string(),
        upstream: Arc::new(ErrorUpstream { error }),
        text_upstream: None,
    })
}

async fn post(app: &mut Router, auth: Option<&str>, body: &str) -> (StatusCode, String) {
    let mut req = Request::builder()
        .method("POST")
        .uri("/vision")
        .header("content-type", "application/json");
    if let Some(token) = auth {
        req = req.header("authorization", format!("Bearer {token}"));
    }
    let response = app
        .oneshot(req.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

fn tiered_app(image: Arc<MockUpstream>, text: Option<Arc<MockUpstream>>) -> Router {
    router(AppState {
        path: "/vision".to_string(),
        bearer_token: "test-token".to_string(),
        upstream: image,
        text_upstream: text.map(|text| text as Arc<dyn Upstream>),
    })
}

fn answering(action: VisionAction) -> Arc<MockUpstream> {
    Arc::new(MockUpstream::new(
        ProposeResponse {
            confidence: 0.95,
            action,
        },
        ExtractResponse {
            value: serde_json::json!("ok"),
        },
    ))
}

const NAMED_WINDOW: &str = r#"{"purpose":"Continue","intentKind":"locate","stuck":"targetAmbiguous","context":{"candidates":[{"role":"button","name":"Continue"}]}}"#;

#[tokio::test]
async fn requests_cannot_choose_a_site_adapter_or_assert_profile_scope() {
    let image = answering(VisionAction::Click { x: 1.0, y: 2.0 });
    let text = answering(VisionAction::ClickCandidate { index: 0 });
    let mut app = tiered_app(image.clone(), Some(text.clone()));
    for field in ["profileId", "siteId", "origin", "adapter"] {
        for nested in [false, true] {
            let mut request: serde_json::Value = serde_json::from_str(NAMED_WINDOW).unwrap();
            let object = if nested {
                &mut request["context"]
            } else {
                &mut request
            };
            object[field] = serde_json::json!("different");
            let (status, body) = post(&mut app, Some("test-token"), &request.to_string()).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{field}: {body}");
        }
    }
    assert_eq!(text.propose_calls.load(Ordering::SeqCst), 0);
    assert_eq!(image.propose_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_named_window_goes_to_the_text_tier_and_the_rest_to_the_image_tier() {
    let image = answering(VisionAction::Click { x: 1.0, y: 2.0 });
    let text = answering(VisionAction::ClickCandidate { index: 0 });
    let mut app = tiered_app(image.clone(), Some(text.clone()));

    let (status, body) = post(&mut app, Some("test-token"), NAMED_WINDOW).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(text.propose_calls.load(Ordering::SeqCst), 1);
    assert_eq!(image.propose_calls.load(Ordering::SeqCst), 0);

    let (status, body) = post(
        &mut app,
        Some("test-token"),
        r#"{"purpose":"Continue","intentKind":"locate","stuck":"targetMissing","screenshotPng":"abc"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = post(
        &mut app,
        Some("test-token"),
        r#"{"schema":{"type":"object"},"content":"Example","purpose":null}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(image.propose_calls.load(Ordering::SeqCst), 1);
    assert_eq!(image.extract_calls.load(Ordering::SeqCst), 1);
    assert_eq!(text.propose_calls.load(Ordering::SeqCst), 1);
    assert_eq!(text.extract_calls.load(Ordering::SeqCst), 0);
}

/// An extract reads its value off the screen, so it goes to the image tier
/// even with a candidate window.
#[tokio::test]
async fn an_extract_goes_to_the_image_tier_despite_a_window() {
    let image = answering(VisionAction::ExtractValue {
        value: "Other".into(),
    });
    let text = answering(VisionAction::ExtractFromCandidate { index: 0 });
    let mut app = tiered_app(image.clone(), Some(text.clone()));

    let (status, body) = post(
        &mut app,
        Some("test-token"),
        r#"{"purpose":"selected referral source","intentKind":"extract","stuck":"targetMissing","screenshotPng":"abc","context":{"candidates":[{"role":"button","name":"Apply"}]}}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("Other"), "{body}");
    assert_eq!(image.propose_calls.load(Ordering::SeqCst), 1);
    assert_eq!(text.propose_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn without_a_text_tier_a_window_needs_a_screenshot() {
    let image = answering(VisionAction::ClickCandidate { index: 0 });
    let mut app = tiered_app(image.clone(), None);

    let (status, body) = post(&mut app, Some("test-token"), NAMED_WINDOW).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.contains("screenshotPng is required"), "{body}");
    assert_eq!(image.propose_calls.load(Ordering::SeqCst), 0);

    let with_screenshot =
        NAMED_WINDOW.replace(r#""context""#, r#""screenshotPng":"abc","context""#);
    let (status, body) = post(&mut app, Some("test-token"), &with_screenshot).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(image.propose_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn status_reports_a_text_tier_only_when_one_is_configured() {
    for (text, expected) in [
        (
            Some(answering(VisionAction::ClickCandidate { index: 0 })),
            Some("ready"),
        ),
        (None, None),
    ] {
        let response = tiered_app(answering(VisionAction::Click { x: 1.0, y: 2.0 }), text)
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/vision")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get(intent_engine::VISION_TEXT_TIER_HEADER)
                .map(|value| value.to_str().unwrap()),
            expected
        );
    }
}

#[tokio::test]
async fn get_vision_identifies_the_bobby_service_without_calling_upstream() {
    let upstream = Arc::new(MockUpstream::new(
        ProposeResponse {
            confidence: 0.9,
            action: VisionAction::Click { x: 1.0, y: 2.0 },
        },
        ExtractResponse {
            value: serde_json::json!("ok"),
        },
    ));
    let response = test_app(upstream.clone())
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/vision")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers().get("x-bobby-vision").unwrap(), "ready");
    assert_eq!(upstream.propose_calls.load(Ordering::SeqCst), 0);
    assert_eq!(upstream.extract_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn missing_bearer_returns_401_without_calling_upstream() {
    let upstream = Arc::new(MockUpstream::new(
        ProposeResponse {
            confidence: 0.9,
            action: VisionAction::Click { x: 1.0, y: 2.0 },
        },
        ExtractResponse {
            value: serde_json::json!("ok"),
        },
    ));
    let mut app = test_app(upstream.clone());

    let (status, _) = post(
        &mut app,
        None,
        r#"{"purpose":"p","intentKind":"k","stuck":"s","screenshotPng":"abc"}"#,
    )
    .await;

    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(upstream.propose_calls.load(Ordering::SeqCst), 0);
    assert_eq!(upstream.extract_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn wrong_bearer_returns_401_without_calling_upstream() {
    let upstream = Arc::new(MockUpstream::new(
        ProposeResponse {
            confidence: 0.9,
            action: VisionAction::Click { x: 1.0, y: 2.0 },
        },
        ExtractResponse {
            value: serde_json::json!("ok"),
        },
    ));
    let mut app = test_app(upstream.clone());

    let (status, _) = post(
        &mut app,
        Some("wrong"),
        r#"{"purpose":"p","intentKind":"k","stuck":"s","screenshotPng":"abc"}"#,
    )
    .await;

    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(upstream.propose_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn propose_shaped_body_returns_validated_proposal() {
    let upstream = Arc::new(MockUpstream::new(
        ProposeResponse {
            confidence: 0.85,
            action: VisionAction::Click { x: 10.0, y: 20.0 },
        },
        ExtractResponse {
            value: serde_json::json!(null),
        },
    ));
    let mut app = test_app(upstream.clone());

    let (status, body) = post(
        &mut app,
        Some("test-token"),
        r#"{"purpose":"find button","intentKind":"click","stuck":"none","screenshotPng":"aGVsbG8="}"#,
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(upstream.propose_calls.load(Ordering::SeqCst), 1);
    assert_eq!(upstream.extract_calls.load(Ordering::SeqCst), 0);
    let parsed: ProposeResponse = serde_json::from_str(&body).unwrap();
    assert!((parsed.confidence - 0.85).abs() < f32::EPSILON);
    match parsed.action {
        VisionAction::Click { x, y } => {
            assert!((x - 10.0).abs() < f64::EPSILON);
            assert!((y - 20.0).abs() < f64::EPSILON);
        }
        _ => panic!("expected click action"),
    }
}

#[tokio::test]
async fn extract_shaped_body_returns_value() {
    let upstream = Arc::new(MockUpstream::new(
        ProposeResponse {
            confidence: 0.9,
            action: VisionAction::Click { x: 0.0, y: 0.0 },
        },
        ExtractResponse {
            value: serde_json::json!({"title": "Example"}),
        },
    ));
    let mut app = test_app(upstream.clone());

    let (status, body) = post(
        &mut app,
        Some("test-token"),
        r#"{"schema":{"type":"object"},"content":"page text","purpose":"extract title"}"#,
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(upstream.extract_calls.load(Ordering::SeqCst), 1);
    assert_eq!(upstream.propose_calls.load(Ordering::SeqCst), 0);
    let parsed: ExtractResponse = serde_json::from_str(&body).unwrap();
    assert_eq!(parsed.value, serde_json::json!({"title": "Example"}));
}

#[tokio::test]
async fn body_with_both_shapes_returns_400() {
    let upstream = Arc::new(MockUpstream::new(
        ProposeResponse {
            confidence: 0.9,
            action: VisionAction::Click { x: 0.0, y: 0.0 },
        },
        ExtractResponse {
            value: serde_json::json!(null),
        },
    ));
    let mut app = test_app(upstream.clone());

    let (status, _) = post(
        &mut app,
        Some("test-token"),
        r#"{"purpose":"title","intentKind":"locate","stuck":"targetNotFound","schema":{"type":"object"},"content":"text"}"#,
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(upstream.propose_calls.load(Ordering::SeqCst), 0);
    assert_eq!(upstream.extract_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn empty_body_returns_400() {
    let upstream = Arc::new(MockUpstream::new(
        ProposeResponse {
            confidence: 0.9,
            action: VisionAction::Click { x: 0.0, y: 0.0 },
        },
        ExtractResponse {
            value: serde_json::json!(null),
        },
    ));
    let mut app = test_app(upstream.clone());

    for body in ["{}", r#"[{"type":"object"},"text",null]"#] {
        let (status, _) = post(&mut app, Some("test-token"), body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
    assert_eq!(upstream.propose_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn bad_confidence_from_upstream_returns_502() {
    let upstream = Arc::new(MockUpstream::new(
        ProposeResponse {
            confidence: 1.5,
            action: VisionAction::Click { x: 1.0, y: 2.0 },
        },
        ExtractResponse {
            value: serde_json::json!(null),
        },
    ));
    let mut app = test_app(upstream.clone());

    let (status, body) = post(
        &mut app,
        Some("test-token"),
        r#"{"purpose":"p","intentKind":"k","stuck":"s","screenshotPng":"abc"}"#,
    )
    .await;

    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert!(body.contains("error"));
    assert_eq!(upstream.propose_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn http_vision_assist_contract_over_bound_proxy() {
    use intent_engine::{HttpVisionAssist, StuckKind, VisionAssist, VisionProposeRequest};
    use vision_proxy::{router, AppState, ProxyConfig};

    let upstream = Arc::new(MockUpstream::new(
        ProposeResponse {
            confidence: 0.77,
            action: VisionAction::Click { x: 5.0, y: 6.0 },
        },
        ExtractResponse {
            value: serde_json::json!(null),
        },
    ));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let config = ProxyConfig {
        bind: addr,
        path: "/vision".to_string(),
        bearer_token: "contract-token".to_string(),
        // Unused here: this test drives `router` with an explicit upstream
        // trait object rather than letting `serve` build one from the kind.
        upstream_kind: vision_proxy::UpstreamKind::OpenAi,
    };
    let state = AppState {
        path: config.path.clone(),
        bearer_token: config.bearer_token.clone(),
        upstream: upstream.clone(),
        text_upstream: None,
    };
    let app = router(state);
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let assist = HttpVisionAssist::new(
        format!("http://{addr}/vision"),
        Some("contract-token".into()),
        std::time::Duration::from_secs(5),
    )
    .unwrap();

    let proposal = assist
        .propose(VisionProposeRequest {
            purpose: "Continue".into(),
            intent_kind: "locate".into(),
            screenshot_png: Some(b"png-bytes".to_vec()),
            corpus_screenshot_png: None,
            stuck: StuckKind::TargetMissing,
            context: None,
        })
        .await
        .unwrap();

    assert_eq!(proposal.confidence, 0.77);
    assert!(matches!(
        proposal.action,
        intent_engine::VisionAction::Click { x: 5.0, y: 6.0 }
    ));
    assert_eq!(upstream.propose_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn candidate_action_is_rejected_when_request_context_or_intent_does_not_authorize_it() {
    for (intent, context, action) in [
        (
            "fill",
            r#"{"candidates":[]}"#,
            VisionAction::TypeIntoCandidate { index: 0 },
        ),
        (
            "fill",
            r#"{"candidates":[{"role":"textbox","name":"Email"}]}"#,
            VisionAction::TypeIntoCandidate { index: 1 },
        ),
        (
            "extract",
            r#"{"candidates":[{"role":"textbox","name":"Email"}]}"#,
            VisionAction::TypeIntoCandidate { index: 0 },
        ),
    ] {
        let upstream = Arc::new(MockUpstream::new(
            ProposeResponse {
                confidence: 0.9,
                action,
            },
            ExtractResponse {
                value: serde_json::json!(null),
            },
        ));
        let mut app = test_app(upstream);
        let body = format!(
            r#"{{"purpose":"p","intentKind":"{intent}","stuck":"s","screenshotPng":"abc","context":{context}}}"#
        );
        let (status, response) = post(&mut app, Some("test-token"), &body).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{response}");
    }
}

#[test]
fn provider_response_rejects_unknown_fields_without_echoing_values() {
    let secret = "runtime-secret-unknown-field";
    let raw = format!(
        r#"{{"confidence":0.9,"action":{{"kind":"typeIntoCandidate","index":0,"text":"{secret}"}}}}"#
    );
    let error = serde_json::from_str::<ProposeResponse>(&raw)
        .unwrap_err()
        .to_string();
    assert!(!error.contains(secret));
}

#[tokio::test]
async fn http_vision_assist_maps_candidate_actions_over_the_bound_proxy() {
    use intent_engine::{HttpVisionAssist, StuckKind, VisionAssist, VisionProposeRequest};

    for expected in [
        VisionAction::TypeIntoCandidate { index: 1 },
        VisionAction::ExtractFromCandidate { index: 1 },
    ] {
        let (intent_kind, context) = match &expected {
            VisionAction::TypeIntoCandidate { .. } => (
                "fill",
                intent_engine::VisionPromptContext {
                    url: None,
                    candidates: vec![
                        intent_engine::VisionPromptCandidate {
                            role: "textbox".into(),
                            name: "First name".into(),
                            ordinal: Some(0),
                        },
                        intent_engine::VisionPromptCandidate {
                            role: "textbox".into(),
                            name: "Last name".into(),
                            ordinal: Some(1),
                        },
                    ],
                    recent_command_kinds: vec!["fill".into()],
                },
            ),
            VisionAction::ExtractFromCandidate { .. } => (
                "extract",
                intent_engine::VisionPromptContext {
                    url: None,
                    candidates: vec![
                        intent_engine::VisionPromptCandidate {
                            role: "textbox".into(),
                            name: "First name".into(),
                            ordinal: Some(0),
                        },
                        intent_engine::VisionPromptCandidate {
                            role: "textbox".into(),
                            name: "Last name".into(),
                            ordinal: Some(1),
                        },
                    ],
                    recent_command_kinds: vec!["extract".into()],
                },
            ),
            _ => unreachable!("only candidate actions are exercised"),
        };
        let upstream = Arc::new(MockUpstream::new(
            ProposeResponse {
                confidence: 0.77,
                action: expected.clone(),
            },
            ExtractResponse {
                value: serde_json::json!(null),
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = router(AppState {
            path: "/vision".to_string(),
            bearer_token: "contract-token".to_string(),
            upstream: upstream.clone(),
            text_upstream: None,
        });
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let assist = HttpVisionAssist::new(
            format!("http://{addr}/vision"),
            Some("contract-token".into()),
            std::time::Duration::from_secs(5),
        )
        .unwrap();
        let proposal = assist
            .propose(VisionProposeRequest {
                purpose: "Continue".into(),
                intent_kind: intent_kind.into(),
                screenshot_png: Some(b"png-bytes".to_vec()),
                corpus_screenshot_png: None,
                stuck: StuckKind::TargetMissing,
                context: Some(context),
            })
            .await
            .unwrap();

        assert_eq!(proposal.confidence, 0.77);
        match (expected, proposal.action) {
            (
                VisionAction::TypeIntoCandidate { index: expected },
                intent_engine::VisionAction::TypeIntoCandidate { index: actual },
            )
            | (
                VisionAction::ExtractFromCandidate { index: expected },
                intent_engine::VisionAction::ExtractFromCandidate { index: actual },
            ) => assert_eq!(actual, expected),
            (_, actual) => panic!("unexpected mapped action: {actual:?}"),
        }
        assert_eq!(upstream.propose_calls.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn wrong_bearer_returns_bounded_auth_diagnostic() {
    let upstream = Arc::new(MockUpstream::new(
        ProposeResponse {
            confidence: 0.9,
            action: VisionAction::Click { x: 0.0, y: 0.0 },
        },
        ExtractResponse {
            value: serde_json::json!(null),
        },
    ));
    let mut app = test_app(upstream);

    let (status, body) = post(&mut app, Some("wrong"), "{").await;

    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let parsed: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(parsed["error"]["code"], "visionAuthRejected");
    assert_eq!(parsed["error"]["kind"], "auth");
}

#[tokio::test]
async fn transport_error_returns_transport_diagnostic() {
    let mut app = error_app(UpstreamError::Transport("connection refused".into()));

    let (status, body) = post(
        &mut app,
        Some("test-token"),
        r#"{"purpose":"p","intentKind":"k","stuck":"s","screenshotPng":"abc"}"#,
    )
    .await;

    assert_eq!(status, StatusCode::BAD_GATEWAY);
    let parsed: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(parsed["error"]["code"], "visionUpstreamTransport");
    assert_eq!(parsed["error"]["kind"], "transport");
}

#[tokio::test]
async fn invalid_model_reply_returns_bounded_diagnostic() {
    let leaked_marker = "MODEL_OR_UPSTREAM_SECRET";
    let mut app = error_app(UpstreamError::Invalid(format!(
        "{}{}",
        leaked_marker,
        "x".repeat(900)
    )));

    let (status, body) = post(
        &mut app,
        Some("test-token"),
        r#"{"purpose":"p","intentKind":"k","stuck":"s","screenshotPng":"abc"}"#,
    )
    .await;

    assert_eq!(status, StatusCode::BAD_GATEWAY);
    let parsed: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(parsed["error"]["code"], "visionInvalidModelReply");
    assert_eq!(parsed["error"]["kind"], "invalid-model-reply");
    assert!(parsed["error"]["message"].as_str().unwrap().len() <= 512);
    assert!(
        !parsed["error"]["message"]
            .as_str()
            .unwrap()
            .contains(leaked_marker),
        "diagnostic leaked model/upstream content: {body}"
    );
}

#[tokio::test]
async fn unsafe_challenge_action_is_refused_by_request_validation() {
    let upstream = Arc::new(MockUpstream::new(
        ProposeResponse {
            confidence: 0.9,
            action: VisionAction::ChallengeSolved,
        },
        ExtractResponse {
            value: serde_json::json!(null),
        },
    ));
    let mut app = test_app(upstream);

    let (status, body) = post(
        &mut app,
        Some("test-token"),
        r#"{"purpose":"p","intentKind":"locate","stuck":"s","screenshotPng":"abc"}"#,
    )
    .await;

    assert_eq!(status, StatusCode::BAD_GATEWAY);
    let parsed: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(parsed["error"]["code"], "visionInvalidModelReply");
    assert!(parsed["error"]["message"]
        .as_str()
        .unwrap()
        .contains("challengeSolved"));
}
