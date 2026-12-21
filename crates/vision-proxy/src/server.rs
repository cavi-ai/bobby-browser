use std::io;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::extract::{rejection::JsonRejection, FromRequest, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde::de::{MapAccess, Visitor};
use serde::Deserialize;

use crate::auth;
use crate::upstream::{ExtractInput, ProposeInput, Upstream, UpstreamError};
use crate::validate::{validate_extract, validate_proposal_for_request, ValidateError};
use crate::wire::{ExtractRequest, ProposeRequest};

/// Upstream provider type for the vision proxy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpstreamKind {
    OpenAi,
    Ollama,
    Mlx,
}

#[derive(Clone, Debug)]
pub struct ProxyConfig {
    pub bind: SocketAddr,
    pub path: String,
    pub bearer_token: String,
    pub upstream_kind: UpstreamKind,
}

#[derive(Clone)]
pub struct AppState {
    pub path: String,
    pub bearer_token: String,
    pub upstream: Arc<dyn Upstream>,
    /// Answers candidate windows from their labels; everything else, and
    /// every extract, stays on `upstream`.
    pub text_upstream: Option<Arc<dyn Upstream>>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum VisionRequest {
    Propose(ProposeRequest),
    Extract(ExtractRequest),
}

#[derive(Deserialize)]
#[serde(transparent)]
struct VisionBody(#[serde(deserialize_with = "request_object")] VisionRequest);

fn request_object<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<VisionRequest, D::Error> {
    struct Object;

    impl<'de> Visitor<'de> for Object {
        type Value = VisionRequest;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a vision request object")
        }

        fn visit_map<M: MapAccess<'de>>(self, map: M) -> Result<VisionRequest, M::Error> {
            VisionRequest::deserialize(serde::de::value::MapAccessDeserializer::new(map))
        }
    }

    deserializer.deserialize_map(Object)
}

fn error_response(
    status: StatusCode,
    code: &str,
    kind: &str,
    message: impl Into<String>,
) -> Response {
    (
        status,
        Json(serde_json::json!({
            "error": {
                "code": code,
                "kind": kind,
                "message": bound_diagnostic(message.into()),
                "retryable": status.is_server_error(),
            }
        })),
    )
        .into_response()
}

fn bad_request(message: &str) -> Response {
    error_response(
        StatusCode::BAD_REQUEST,
        "visionInvalidRequest",
        "request",
        message,
    )
}

fn bad_gateway(error: UpstreamError) -> Response {
    let (code, kind, message) = upstream_error_diagnostic(error);
    error_response(StatusCode::BAD_GATEWAY, code, kind, message)
}

fn validation_failed(error: ValidateError) -> Response {
    error_response(
        StatusCode::BAD_GATEWAY,
        "visionInvalidModelReply",
        "invalid-model-reply",
        error.to_string(),
    )
}

fn bound_diagnostic(message: String) -> String {
    message.chars().take(512).collect()
}

async fn handle_vision(State(state): State<AppState>, request: Request) -> Response {
    if !auth::authorize(request.headers(), &state.bearer_token) {
        return error_response(
            StatusCode::UNAUTHORIZED,
            "visionAuthRejected",
            "auth",
            "missing or invalid bearer token",
        );
    }

    match Json::<VisionBody>::from_request(request, &state).await {
        Ok(Json(VisionBody(VisionRequest::Propose(request)))) => {
            handle_propose(&state, request).await
        }
        Ok(Json(VisionBody(VisionRequest::Extract(request)))) => {
            handle_extract(&state, request).await
        }
        Err(JsonRejection::JsonDataError(_)) => {
            bad_request("ambiguous or unsupported request body")
        }
        Err(error) => error.into_response(),
    }
}

async fn handle_propose(state: &AppState, request: ProposeRequest) -> Response {
    let intent_kind = request.intent_kind.clone();
    let candidate_count = request
        .context
        .as_ref()
        .map_or(0, |context| context.candidates.len());
    let upstream = match state
        .text_upstream
        .as_ref()
        .filter(|_| intent_engine::text_tier_answers(&intent_kind, candidate_count))
    {
        Some(text) => text,
        None if request.screenshot_png.is_none() => {
            return bad_request("screenshotPng is required unless a text tier answers the request")
        }
        None => &state.upstream,
    };
    let input = ProposeInput {
        purpose: request.purpose,
        intent_kind: request.intent_kind,
        stuck: request.stuck,
        screenshot_png_b64: request.screenshot_png,
        corpus_screenshot_png_b64: request.corpus_screenshot_png,
        context: request.context,
    };

    let proposal = match upstream.propose(input).await {
        Ok(proposal) => proposal,
        Err(error) => return bad_gateway(error),
    };

    if let Err(error) = validate_proposal_for_request(&proposal, &intent_kind, candidate_count) {
        return validation_failed(error);
    }

    Json(proposal).into_response()
}

async fn handle_extract(state: &AppState, request: ExtractRequest) -> Response {
    let input = ExtractInput {
        schema: request.schema,
        content: request.content,
        purpose: request.purpose,
    };

    let response = match state.upstream.extract(input).await {
        Ok(response) => response,
        Err(error) => return bad_gateway(error),
    };

    if let Err(error) = validate_extract(&response) {
        return validation_failed(error);
    }

    Json(response).into_response()
}

fn upstream_error_diagnostic(error: UpstreamError) -> (&'static str, &'static str, String) {
    match error {
        UpstreamError::Transport(message) => ("visionUpstreamTransport", "transport", message),
        UpstreamError::Rejected(message) => {
            ("visionUpstreamRejected", "upstream-rejected", message)
        }
        UpstreamError::Invalid(_) => (
            "visionInvalidModelReply",
            "invalid-model-reply",
            "upstream returned an invalid model reply".to_string(),
        ),
    }
}

async fn handle_status(State(state): State<AppState>) -> Response {
    let mut response = ([("x-bobby-vision", "ready")], StatusCode::OK).into_response();
    if state.text_upstream.is_some() {
        response.headers_mut().insert(
            intent_engine::VISION_TEXT_TIER_HEADER,
            axum::http::HeaderValue::from_static("ready"),
        );
    }
    response
}

pub fn router(state: AppState) -> Router {
    let path = state.path.clone();
    Router::new()
        .route(&path, get(handle_status).post(handle_vision))
        .with_state(state)
}

pub async fn serve(
    config: ProxyConfig,
    upstream: Arc<dyn Upstream>,
    text_upstream: Option<Arc<dyn Upstream>>,
) -> io::Result<()> {
    serve_with_ready(config, upstream, text_upstream, |_| {}).await
}

/// Like [`serve`], reporting the bound address once listening, so a caller
/// binding port 0 learns the port the OS picked.
pub async fn serve_with_ready(
    config: ProxyConfig,
    upstream: Arc<dyn Upstream>,
    text_upstream: Option<Arc<dyn Upstream>>,
    ready: impl FnOnce(std::net::SocketAddr),
) -> io::Result<()> {
    let state = AppState {
        path: config.path,
        bearer_token: config.bearer_token,
        upstream,
        text_upstream,
    };
    let app = router(state);
    let listener = tokio::net::TcpListener::bind(config.bind).await?;
    ready(listener.local_addr()?);
    axum::serve(listener, app).await?;
    Ok(())
}
