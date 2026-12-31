use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    future::{poll_fn, Future},
    io,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    task::Poll,
    time::Duration as StdDuration,
};

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use futures_util::{stream::FuturesUnordered, FutureExt, StreamExt};
use interface_core::{AuthorizationGuard, CapabilityHandle, EventStore, RuntimeInterface};
use jiff::SignedDuration as Duration;
use sdk_core::AuthenticatedRuntime;
use serde::{de::DeserializeOwned, Deserialize};
use serde_json::{json, Value};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader},
    sync::{Mutex, Notify},
};

use crate::catalog::{
    descriptor, legacy_observation_grant, required_capabilities, required_operation,
    tool_annotations, tool_description, tool_title,
};
use crate::notify::{tools_list_changed_frame, NotificationSink, EVENT_METHOD};
use crate::protocol::{
    error, negotiate_protocol_version, success, INTERFACE_ERROR, INTERNAL_ERROR, INVALID_PARAMS,
    INVALID_REQUEST, MAX_EVENT_LIMIT, MAX_FRAME_BYTES, MAX_INPUT_BYTES, MAX_REQUEST_ID_BYTES,
    MCP_PROTOCOL_VERSION, METHOD_NOT_FOUND, NOT_INITIALIZED, PARSE_ERROR, REQUEST_CANCELLED,
};
use crate::resources::{static_resource_body, static_resources};
use crate::schema::{
    advertised_tool_output_schema, advertised_tool_schema_for_capabilities,
    apply_runtime_tool_limits, bind_eval_fixture_argument, requires_session_uuid,
    validate_tool_arguments, MAX_RECOVERABLE_WORKFLOWS,
};
use crate::tool_args::*;
use crate::workflow_handles::{WorkflowHandleError, WorkflowHandles};
use crate::ArtifactResources;

mod connection_sessions;
mod dispatch_agent_workflow;
mod dispatch_intents;
mod dispatch_lifecycle;
mod dispatch_page_ops;
mod dispatch_primitives;
mod dispatch_workflow;
mod dispatch_workflow_run;
mod tool_call_journal;
mod tool_dispatch;
mod workflow_outcome;

tokio::task_local! {
    static HTTP_WORKFLOW_CONTEXT: types::RequestContext;
}

const MAX_RESOURCE_ENCODED_BYTES: usize = 768 * 1024;
/// Marks an operator-actionable browser launch diagnostic.
pub(crate) const BROWSER_LAUNCH_DIAGNOSTIC_PREFIX: &str = "browser launch failed:";
const HEADLESS_REFUSAL_DIAGNOSTIC_PREFIX: &str = "executionPolicy.headless refused:";

/// Extract the allowlisted browser-launch diagnostic from an interface error
/// message. The marker is not always at index 0: `map_runtime_error` wraps the
/// runtime detail with a code-shaped lead-in ("runtime request is invalid: …"),
/// so an anchored match silently redacted the one diagnostic the allowlist
/// exists to pass. Everything before the marker is dropped, so only the
/// allowlisted sentence crosses.
pub(crate) fn browser_launch_diagnostic(message: &str) -> Option<String> {
    message
        .find(BROWSER_LAUNCH_DIAGNOSTIC_PREFIX)
        .map(|index| message[index..].to_owned())
}

/// Session validation writes this diagnostic at the start of the runtime detail.
/// Browser command errors can carry page text and use a different wrapper.
fn headless_refusal_diagnostic(error: &types::InterfaceError) -> Option<String> {
    if error.code != types::InterfaceErrorCode::InvalidRequest {
        return None;
    }
    error
        .message
        .strip_prefix("runtime request is invalid: ")
        .filter(|detail| detail.starts_with(HEADLESS_REFUSAL_DIAGNOSTIC_PREFIX))
        .map(str::to_owned)
}
const MAX_PENDING_CANCELLATIONS: usize = 1024;
/// How many notification frames `serve` may have queued for the writer before it
/// stops pulling more off the subscription. See the comment at its use site.
const MAX_PENDING_NOTIFICATION_WRITES: usize = 64;
/// In-flight bound shared by request handlers and queued notification writes
/// (both live in `pending`). Past the bound the read branch backpressures: it
/// stops pulling frames until a pending handler completes, exactly like the
/// notification branch, so one client pipelining `tools/call` frames without
/// reading responses cannot grow `pending` without limit.
const MAX_IN_FLIGHT_REQUESTS: usize = 64;
const STRUCTURED_ONLY_EXTENSION: &str = "cavi-ai.xyz/structuredOnly";
const COMPACT_TOOL_TEXT_EXTENSION: &str = "cavi-ai.xyz/compactToolText";

#[derive(Debug, PartialEq, Eq)]
enum Lifecycle {
    AwaitingInitialize,
    AwaitingInitializedNotification,
    Ready { fixture: Option<EvalFixture> },
}

const EVAL_FIXTURE_CONTROL: &str = "Check readiness";

#[derive(Clone, Debug, PartialEq, Eq)]
struct EvalFixture {
    session_id: types::SessionId,
    job_id: Option<String>,
    has_control: bool,
}

fn workflow_call_class(name: &str) -> observability::WorkflowCallClass {
    use observability::WorkflowCallClass;

    match name {
        "job_submit" | "job_status" | "job_cancel" => WorkflowCallClass::Job,
        "download_url" | "click_and_wait_for_download" | "pdf" | "screenshot" => {
            WorkflowCallClass::Artifact
        }
        "checkpoint_save" | "recovery_status" | "workflow_recover" => WorkflowCallClass::Recovery,
        "workflow_run"
        | "workflow_observe"
        | "intent_complete_form"
        | "intent_submit_and_verify"
        | "intent_follow"
        | "intent_extract"
        | "extract_structured" => WorkflowCallClass::CompositeWorkflow,
        "runtime_info" | "workflow_start" | "session_create" | "session_close" | "page_open"
        | "page_close" => WorkflowCallClass::Lifecycle,
        "session_list" | "page_list" | "toolset_select" => WorkflowCallClass::Discovery,
        "network_log" => WorkflowCallClass::Read,
        _ if crate::catalog::descriptor(name).is_some_and(|tool| tool.read_only) => {
            WorkflowCallClass::Read
        }
        _ => WorkflowCallClass::Mutation,
    }
}

/// The submit's control identity, from the caller's hints. `None` when the
/// caller supplied no usable hints — a purpose-text key would false-positive
/// on rephrasings and miss synonym targets, so hints-less submits fail open
/// (no guard, no record) and the taxonomy documents that.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct ControlIdentity {
    role: String,
    accessible_name: String,
    ordinal: Option<usize>,
}

fn control_identity(hints: &types::IntentHints) -> Option<ControlIdentity> {
    let role = hints.role.as_deref()?.trim();
    let accessible_name = hints.accessible_name.as_deref()?.trim();
    if role.is_empty() || accessible_name.is_empty() {
        return None;
    }
    Some(ControlIdentity {
        role: role.to_ascii_lowercase(),
        accessible_name: accessible_name.to_ascii_lowercase(),
        ordinal: hints.ordinal,
    })
}

/// True for a form-snapshot control id (`control-{index}`, minted in
/// `worker-pool/src/form_snapshot.rs` and `firefox-companion/src/worker.rs`):
/// the literal prefix followed by one or more ASCII digits.
fn looks_like_control_id(value: &str) -> bool {
    value
        .strip_prefix("control-")
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|byte| byte.is_ascii_digit()))
}

/// Every hint besides `accessibleName` is unset. Shared by the two callers:
/// `intent_complete_form` additionally requires `accessibleName` unset (a
/// field's `name` is the locator, not its hints); `intent_fill` instead reads
/// `accessibleName` itself as the possible control id.
fn hints_locator_empty_besides_name(hints: &types::IntentHints) -> bool {
    hints.role.is_none()
        && hints.attributes.is_empty()
        && hints.near_text.is_none()
        && hints.ordinal.is_none()
        && hints.frame_path.is_empty()
        && hints.shadow_path.is_empty()
        && !hints.allow_best_match
}

/// True when hints carry nothing the intent-engine compiler would use to
/// locate a control -- the same condition (mirrored, not shared, since it
/// lives in a different crate) as `targeting_hints_are_empty` in
/// `intent-engine/src/compiler.rs`, under which the compiler falls back to
/// `accessible_name = name`.
fn hints_are_empty(hints: &types::IntentHints) -> bool {
    hints.accessible_name.is_none() && hints_locator_empty_besides_name(hints)
}

/// Resolve a form-snapshot control id to the semantic target its snapshot
/// carries. Shared by `upload_files` (selector/target resolution) and the
/// intent dispatch arms (hint back-fill): both need the same
/// `controlId` -> `TargetSpec` lookup across `forms[].controls` and
/// `unowned_controls`.
fn control_target_from_snapshot(
    snapshot: &types::FormSnapshot,
    control_id: &str,
) -> Option<types::TargetSpec> {
    let control_target = snapshot
        .forms
        .iter()
        .flat_map(|form| form.controls.iter())
        .chain(snapshot.unowned_controls.iter())
        .find(|control| control.id == control_id)
        .and_then(|control| control.target.as_ref())?;
    Some(types::TargetSpec {
        role: Some(control_target.role.clone()),
        attributes: (*control_target.attributes).clone(),
        accessible_name: Some(control_target.accessible_name.clone()),
        ordinal: control_target.ordinal,
        frame_path: control_target
            .frame_path
            .iter()
            .map(|segment| {
                Box::new(types::TargetSpec {
                    role: Some(segment.role.clone()),
                    accessible_name: Some(segment.accessible_name.clone()),
                    ordinal: segment.ordinal,
                    ..Default::default()
                })
            })
            .collect(),
        shadow_path: control_target
            .shadow_path
            .iter()
            .map(|segment| {
                Box::new(types::TargetSpec {
                    role: Some(segment.role.clone()),
                    accessible_name: Some(segment.accessible_name.clone()),
                    ordinal: segment.ordinal,
                    ..Default::default()
                })
            })
            .collect(),
        ..Default::default()
    })
}

/// Copy a resolved control target onto intent hints, unboxing `TargetSpec`'s
/// frame/shadow segments to `IntentHints`'s own (unboxed) `Vec<TargetSpec>`.
fn apply_control_target(hints: &mut types::IntentHints, target: types::TargetSpec) {
    hints.role = target.role;
    hints.accessible_name = target.accessible_name;
    hints.attributes = target.attributes;
    hints.ordinal = target.ordinal;
    hints.frame_path = target
        .frame_path
        .into_iter()
        .map(|segment| *segment)
        .collect();
    hints.shadow_path = target
        .shadow_path
        .into_iter()
        .map(|segment| *segment)
        .collect();
}

/// MCP JSON-RPC server for one authenticated principal.
///
/// Holds the runtime interface, capability guard, event store, and tool catalog.
/// Construct with [`Self::new`] and drive I/O through [`Self::serve`] or
/// [`Self::handle_message`].
/// Ledger key: (workflow, control identity, page url without fragment). The
/// control identity is `None` for hints-less submits, which the ledger does
/// not guard; the url is `None` when the page list could not be read.
pub(crate) type BoundaryLedgerKey = (types::WorkflowId, Option<ControlIdentity>, Option<String>);

pub struct Server {
    runtime: Arc<dyn RuntimeInterface>,
    handle: CapabilityHandle,
    authorization: AuthorizationGuard,
    events: EventStore,
    resources: ArtifactResources,
    notifications: NotificationSink,
    lifecycle: Mutex<Lifecycle>,
    eval_fixture: bool,
    in_flight: Mutex<BTreeMap<String, Arc<Notify>>>,
    pending_cancellations: Mutex<BTreeSet<String>>,
    workflow_handles: Arc<WorkflowHandles>,
    /// `workflow_start` `callerKey` by the session it created.
    caller_keys: std::sync::Mutex<BTreeMap<String, String>>,
    /// Sessions this connection opened and has not closed; `serve` closes
    /// them when the connection ends.
    sessions: Arc<connection_sessions::ConnectionSessions>,
    /// Names this connection in the tool calls it journals.
    connection_id: String,
    /// Boundary submits that completed per (workflow, control) within the
    /// current handle generation: (workflowId, controlIdentity) ->
    /// [(generation, commandId)]. The control identity is the caller's
    /// submit hints (role + accessibleName + ordinal) — one workflow
    /// legitimately contains several Boundary submits against different
    /// controls (a search submit, then a save), so the ledger must not key
    /// on the workflow alone.
    boundary_executions: Mutex<HashMap<BoundaryLedgerKey, Vec<(u64, types::CommandId)>>>,
    shutting_down: AtomicBool,
    /// The phase this connection's `tools/list` is scoped to. Per connection,
    /// not per principal: two agents on the same bearer can be in different
    /// phases, and the phase is a view over the surface, not authority.
    /// `std::sync::Mutex` because `list_tools` is sync and the critical section
    /// is a single enum copy.
    toolset: std::sync::Mutex<crate::toolset::Toolset>,
    /// Optional job scheduler. When absent, job_* tools are not advertised.
    jobs: Option<Arc<dyn crate::jobs::JobPort>>,
    operational_metrics: Option<observability::OperationalMetrics>,
    /// Whether a completed form or submit intent attaches a screenshot when
    /// its call does not say.
    success_screenshots: bool,
    /// Directories `workflow_run` reads workflow files from.
    workflow_dirs: Vec<std::path::PathBuf>,
    /// Completed calls per session that `workflow_save` writes as steps.
    workflow_recorder: crate::workflow_save::Recorder,
    /// Recent file-workflow runs, for reruns with `runId` and `from`.
    workflow_runs:
        std::sync::Mutex<std::collections::VecDeque<Arc<dispatch_workflow_run::StoredRun>>>,
    http_workflow_requests:
        interface_core::IdempotencyStore<dispatch_workflow_run::HttpWorkflowOutcome>,
}

impl Server {
    /// Production wiring: default event store and artifact resources.
    pub fn new(runtime: Arc<AuthenticatedRuntime>) -> Self {
        Self::production(
            runtime,
            EventStore::new(16_384),
            ArtifactResources::default(),
        )
    }

    pub fn production(
        runtime: Arc<AuthenticatedRuntime>,
        events: EventStore,
        resources: ArtifactResources,
    ) -> Self {
        let handle = runtime.capability_handle();
        let operational_metrics = runtime.operational_metrics();
        Self::for_interface(runtime, handle, events, resources)
            .with_operational_metrics(Some(operational_metrics))
    }

    pub fn for_interface(
        runtime: Arc<dyn RuntimeInterface>,
        handle: CapabilityHandle,
        events: EventStore,
        resources: ArtifactResources,
    ) -> Self {
        // Built in the one constructor every transport funnels through, so no
        // `Server` can exist with its notification fan-out unwired.
        let notifications = NotificationSink::new(events.clone(), handle.principal_id().clone());
        Self {
            runtime,
            handle: handle.clone(),
            authorization: AuthorizationGuard::new(handle),
            events,
            resources,
            notifications,
            lifecycle: Mutex::new(Lifecycle::AwaitingInitialize),
            eval_fixture: false,
            in_flight: Mutex::new(BTreeMap::new()),
            pending_cancellations: Mutex::new(BTreeSet::new()),
            workflow_handles: Arc::new(WorkflowHandles::new()),
            caller_keys: std::sync::Mutex::default(),
            sessions: Arc::default(),
            connection_id: uuid::Uuid::new_v4().to_string(),
            boundary_executions: Mutex::new(HashMap::new()),
            shutting_down: AtomicBool::new(false),
            toolset: std::sync::Mutex::new(crate::toolset::Toolset::from_env().unwrap_or_default()),
            jobs: None,
            operational_metrics: None,
            success_screenshots: false,
            workflow_dirs: Vec::new(),
            workflow_recorder: Default::default(),
            workflow_runs: std::sync::Mutex::default(),
            http_workflow_requests: interface_core::IdempotencyStore::new(
                16,
                Duration::from_mins(15),
            ),
        }
    }

    /// Directories whose `<name>.json` files `workflow_run` runs by name.
    pub fn with_workflow_dirs(mut self, dirs: Vec<std::path::PathBuf>) -> Self {
        self.workflow_dirs = dirs;
        self
    }

    pub fn with_operational_metrics(
        mut self,
        metrics: Option<observability::OperationalMetrics>,
    ) -> Self {
        self.operational_metrics = metrics;
        self
    }

    /// Attach a compact screenshot to a completed `intent_complete_form` or
    /// `intent_submit_and_verify` whose call does not set `screenshot`.
    pub fn with_success_screenshots(mut self, enabled: bool) -> Self {
        self.success_screenshots = enabled;
        self
    }

    /// Attach a job port so `job_submit` / `job_status` / `job_cancel` advertise.
    pub fn with_jobs(mut self, jobs: Arc<dyn crate::jobs::JobPort>) -> Self {
        self.jobs = Some(jobs);
        self
    }

    /// Start on `toolset` unless `BOBBY_MCP_TOOLSET` already chose one, so
    /// the environment stays the operator's last word over the config file.
    /// Narrowing only changes what `tools/list` advertises; every tool stays
    /// callable and every capability gate stays in force.
    pub fn with_startup_toolset(self, toolset: crate::toolset::Toolset) -> Self {
        if crate::toolset::Toolset::from_env().is_none() {
            *self
                .toolset
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = toolset;
        }
        self
    }

    /// Apply the connecting client's phase after its environment/config
    /// precedence has been resolved by the shared transport.
    pub fn with_connection_toolset(self, toolset: crate::toolset::Toolset) -> Self {
        *self
            .toolset
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = toolset;
        self
    }

    /// Open a retained workflow for this evaluation connection only.
    pub fn with_eval_fixture(mut self, enabled: bool) -> Self {
        self.eval_fixture = enabled;
        self
    }

    /// This principal's outbound notification fan-out. A transport subscribes
    /// here to learn what to push to the client without being asked.
    pub fn notifications(&self) -> &NotificationSink {
        &self.notifications
    }

    /// Tells every subscribed client that this principal's capability set, and
    /// therefore the tool list `tools/list` returns, has changed.
    ///
    /// Call only from whoever observes the change: over streamable HTTP that is
    /// `McpServers` detecting a rotated `CapabilityHandle`. A stdio session's
    /// capabilities are frozen by its bootstrap credential.
    pub fn notify_tools_list_changed(&self) {
        self.notifications.publish(tools_list_changed_frame());
    }

    pub async fn handle_message(&self, message: Value) -> Option<Value> {
        self.handle_message_with_text_default(message, false, false)
            .await
    }

    async fn handle_message_with_text_default(
        &self,
        message: Value,
        compact_default: bool,
        stdio: bool,
    ) -> Option<Value> {
        let Some(object) = message.as_object() else {
            return Some(error(Value::Null, INVALID_REQUEST, "Invalid Request", None));
        };
        let id = object.get("id").cloned();
        let response_id = id.clone().unwrap_or(Value::Null);
        if id
            .as_ref()
            .is_some_and(|id| !id.is_string() && !id.is_number())
        {
            return Some(error(Value::Null, INVALID_REQUEST, "Invalid Request", None));
        }
        if id.as_ref().is_some_and(|id| {
            serde_json::to_vec(id).map_or(true, |bytes| bytes.len() > MAX_REQUEST_ID_BYTES)
        }) {
            return Some(error(Value::Null, INVALID_REQUEST, "Invalid Request", None));
        }
        if object.get("jsonrpc") != Some(&Value::String("2.0".to_owned())) {
            return Some(error(response_id, INVALID_REQUEST, "Invalid Request", None));
        }
        let Some(method) = object.get("method").and_then(Value::as_str) else {
            return Some(error(response_id, INVALID_REQUEST, "Invalid Request", None));
        };
        if object
            .keys()
            .any(|key| !matches!(key.as_str(), "jsonrpc" | "id" | "method" | "params"))
        {
            return id.map(|id| error(id, INVALID_REQUEST, "Invalid Request", None));
        }
        let params = object.get("params").cloned().unwrap_or_else(|| json!({}));
        let probe = (method == "tools/call" && id.is_some())
            .then(|| tool_call_journal::ToolCallProbe::new(&params));
        let response = self
            .handle_request(id, method, params, compact_default, probe.as_ref())
            .await?;
        if let Some(probe) = probe {
            let fallback = (stdio
                && crate::response_projection::exceeds(&response, MAX_FRAME_BYTES))
            .then(|| oversized_response(&response));
            self.runtime
                .record_tool_call(probe.finish(
                    &self.connection_id,
                    fallback.as_ref().unwrap_or(&response),
                    &response["result"]["structuredContent"],
                ))
                .await;
            return Some(fallback.unwrap_or(response));
        }
        Some(response)
    }

    async fn handle_request(
        &self,
        id: Option<Value>,
        method: &str,
        params: Value,
        compact_default: bool,
        probe: Option<&tool_call_journal::ToolCallProbe>,
    ) -> Option<Value> {
        let mut lifecycle = self.lifecycle.lock().await;

        if method == "initialize" {
            id.as_ref()?;
            if !params
                .get("capabilities")
                .is_some_and(bounded_client_capabilities_value)
            {
                return id.map(|id| error(id, INVALID_PARAMS, "Invalid params", None));
            }
            let parsed = serde_json::from_value::<InitializeParams>(params);
            let Ok(parsed) = parsed else {
                return id.map(|id| error(id, INVALID_PARAMS, "Invalid params", None));
            };
            if !bounded_client_capabilities(&parsed.capabilities) {
                return id.map(|id| {
                    error(
                        id,
                        INVALID_PARAMS,
                        "Invalid params",
                        Some(json!({"supportedProtocolVersion": MCP_PROTOCOL_VERSION})),
                    )
                });
            }
            let negotiated = negotiate_protocol_version(&parsed.protocol_version);
            // A re-`initialize` is a session reset, not a protocol error: MCP
            // clients over streamable HTTP call `initialize` on every
            // reconnect. The reset clears stale cancellation state; in-flight
            // work from the previous session runs to completion. A connection
            // that already completed its handshake stays ready.
            self.pending_cancellations.lock().await.clear();
            self.workflow_handles.reset();
            self.workflow_runs
                .lock()
                .expect("workflow runs lock")
                .retain(|run| run.generation.is_none());
            self.boundary_executions.lock().await.clear();
            if let Lifecycle::Ready { fixture } = &mut *lifecycle {
                // A ready client need not send another initialized notification.
                self.seed_eval_fixture(fixture).await;
            } else {
                *lifecycle = Lifecycle::AwaitingInitializedNotification;
            }
            return id.map(|id| {
                success(
                    id,
                    json!({
                        "protocolVersion": negotiated,
                        "capabilities": {
                            "experimental": {
                                (STRUCTURED_ONLY_EXTENSION): {},
                                (COMPACT_TOOL_TEXT_EXTENSION): {}
                            },
                            "tools": {"listChanged": true},
                            "resources": {"subscribe": false, "listChanged": false},
                            "prompts": {"listChanged": false}
                        },
                        "serverInfo": {
                            "name": "automation-runtime",
                            "version": env!("CARGO_PKG_VERSION")
                        },
                        "instructions": crate::INITIALIZE_INSTRUCTIONS
                    }),
                )
            });
        }

        if *lifecycle == Lifecycle::AwaitingInitialize {
            return id.map(|id| error(id, NOT_INITIALIZED, "Server not initialized", None));
        }
        if method == "notifications/initialized" {
            if id.is_some()
                || *lifecycle != Lifecycle::AwaitingInitializedNotification
                || bounded_parse::<NotificationParams>(params).is_err()
            {
                return id.map(|id| error(id, INVALID_REQUEST, "Invalid Request", None));
            }
            let mut fixture = None;
            self.seed_eval_fixture(&mut fixture).await;
            *lifecycle = Lifecycle::Ready { fixture };
            return None;
        }
        if !matches!(*lifecycle, Lifecycle::Ready { .. }) {
            return id.map(|id| error(id, NOT_INITIALIZED, "Server not initialized", None));
        }

        drop(lifecycle);

        if method == "notifications/cancelled" && id.is_none() {
            let cancellation: Cancellation = match bounded_parse(params) {
                Ok(cancellation) => cancellation,
                Err(()) => return None,
            };
            let key = request_key(&cancellation.request_id);
            if let Some(notification) = self.in_flight.lock().await.get(&key).cloned() {
                notification.notify_one();
            } else {
                let mut pending = self.pending_cancellations.lock().await;
                if pending.len() < MAX_PENDING_CANCELLATIONS {
                    pending.insert(key);
                }
            }
            return None;
        }

        id.as_ref()?;
        let id = id.expect("request id checked above");
        let key = request_key(&id);
        let cancelled = Arc::new(Notify::new());
        if self.shutting_down.load(Ordering::Acquire)
            || self.pending_cancellations.lock().await.remove(&key)
        {
            return Some(error(id, REQUEST_CANCELLED, "Request cancelled", None));
        }
        {
            let mut in_flight = self.in_flight.lock().await;
            if in_flight.contains_key(&key) {
                return Some(error(
                    id,
                    INVALID_REQUEST,
                    "Invalid Request",
                    Some(json!({
                        "diagnostic": format!("request id {key} is already in flight"),
                        "repair": crate::repair::duplicate_request_id_repair(),
                    })),
                ));
            }
            in_flight.insert(key.clone(), cancelled.clone());
        }
        // Close the race where cancellation observes no in-flight request after the
        // request's first pending check but immediately before registration.
        if self.pending_cancellations.lock().await.remove(&key) {
            cancelled.notify_one();
        }
        if self.shutting_down.load(Ordering::Acquire) {
            cancelled.notify_one();
        }
        let meta = params.get("_meta");
        let enabled = |key| meta.and_then(|meta| meta.get(key)).and_then(Value::as_bool);
        let is_workflow = method == "tools/call" && params["name"] == "workflow_run";
        let full_text = params["arguments"]["evidenceDetail"] == "full";
        let tool_text = (method == "tools/call"
            && enabled(STRUCTURED_ONLY_EXTENSION) != Some(true))
        .then(|| {
            use crate::response_projection::TextMode;
            if enabled(COMPACT_TOOL_TEXT_EXTENSION).unwrap_or(compact_default) {
                TextMode::Summary
            } else if full_text {
                TextMode::Full
            } else {
                TextMode::Agent
            }
        });
        let mut response = tokio::select! {
            biased;
            response = self.dispatch_request(id.clone(), method, params, probe) => response,
            () = cancelled.notified() => error(
                id,
                REQUEST_CANCELLED,
                "Request cancelled",
                None,
            ),
        };
        self.in_flight.lock().await.remove(&key);
        crate::response_projection::apply_text(&mut response, tool_text);
        if is_workflow && crate::response_projection::exceeds(&response, MAX_FRAME_BYTES) {
            let details = self.workflow_details_uri(&response["result"]["structuredContent"]);
            crate::response_projection::limit_workflow(&mut response, details, tool_text);
        }
        Some(response)
    }

    async fn dispatch_request(
        &self,
        id: Value,
        method: &str,
        params: Value,
        probe: Option<&tool_call_journal::ToolCallProbe>,
    ) -> Value {
        let context = self.request_context();
        if let Err(interface_error) = self.authorization.validate(&context) {
            return interface_error_response(id, interface_error);
        }
        match method {
            "ping" if empty_object(&params) => self.authenticated_empty(id, json!({})),
            "ping" => error(id, INVALID_PARAMS, "Invalid params", None),
            "tools/list" => self.list_tools(id, params).await,
            "tools/call" => {
                self.call_tool(id, params, self.operational_metrics.as_ref(), probe)
                    .await
            }
            "resources/list" => self.list_resources(id, params).await,
            "resources/read" => self.read_resource(id, params).await,
            "prompts/list" => self.list_prompts(id, params),
            "prompts/get" => self.get_prompt(id, params),
            "resources/templates/list" if valid_initial_list_params(&params) => {
                match self.authorize_response(id.clone(), types::InterfaceOperation::ReadArtifact) {
                    Ok(()) => success(id, json!({"resourceTemplates": []})),
                    Err(response) => response,
                }
            }
            "resources/templates/list" => error(id, INVALID_PARAMS, "Invalid params", None),
            _ => error(id, METHOD_NOT_FOUND, "Method not found", None),
        }
    }

    fn authenticated_empty(&self, id: Value, result: Value) -> Value {
        let context = self.request_context();
        match self.authorization.validate(&context) {
            Ok(()) => success(id, result),
            Err(error) => interface_error_response(id, error),
        }
    }

    fn authorize_response(
        &self,
        id: Value,
        operation: types::InterfaceOperation,
    ) -> Result<(), Value> {
        let context = self.request_context();
        self.authorization
            .authorize(&context, operation)
            .map_err(|error| interface_error_response(id, error))
    }

    fn request_context(&self) -> types::RequestContext {
        HTTP_WORKFLOW_CONTEXT
            .try_with(Clone::clone)
            .unwrap_or_else(|_| {
                self.handle
                    .context(types::WireTimestamp::now() + Duration::from_mins(1), None)
            })
    }

    /// Read newline-delimited JSON-RPC from `input` and write responses to
    /// `output` until the client disconnects or the server shuts down. The
    /// sessions this connection opened and had not closed are closed on every
    /// way out, including this future being dropped.
    pub async fn serve<R, W>(&self, input: R, output: W) -> io::Result<()>
    where
        R: AsyncRead + Unpin + Send,
        W: AsyncWrite + Unpin + Send,
    {
        self.sessions.activate();
        let guard = connection_sessions::DisconnectGuard::new(
            Arc::clone(&self.runtime),
            self.handle.clone(),
            Arc::clone(&self.sessions),
        );
        let result = self.serve_connection(input, output).await;
        guard.finish().await;
        result
    }

    fn events_authorized(&self) -> bool {
        let now = types::WireTimestamp::now();
        self.handle.is_valid_at(now)
            && types::InterfaceOperation::SubscribeEvents
                .required()
                .iter()
                .all(|capability| self.handle.capabilities().contains(*capability))
    }

    async fn serve_connection<R, W>(&self, input: R, output: W) -> io::Result<()>
    where
        R: AsyncRead + Unpin + Send,
        W: AsyncWrite + Unpin + Send,
    {
        let mut input = BufReader::new(input);
        // Every frame, response or notification, goes through `write_response`,
        // which writes the frame and its newline while holding this lock. That
        // is what stops a notification interleaving into a response and killing
        // the session with an unparseable line.
        let output = Arc::new(Mutex::new(output));
        let mut pending: FuturesUnordered<
            Pin<Box<dyn Future<Output = io::Result<()>> + Send + '_>>,
        > = FuturesUnordered::new();
        let mut notifications = self.notifications.subscribe().await;
        if !self.events_authorized() {
            notifications = notifications.control_only();
        }
        let mut notifications_open = true;
        let mut compact_tool_text = false;
        // Notification writes are queued, not awaited inline, so a client that
        // stops draining stdout cannot stall the read loop and deadlock the
        // session. Notifications arrive unbidden, so they need the cap that the
        // client's own request volume already puts on responses: past
        // MAX_PENDING_NOTIFICATION_WRITES the branch is disabled and nothing is
        // pulled off the subscription until a write lands. Frames missed while
        // stalled are not lost: the subscription resumes from its cursor and
        // reports a gap if retention passed it.
        let outstanding = Arc::new(AtomicUsize::new(0));
        let mut frame = FrameBuffer::default();
        loop {
            notifications.set_events_open(self.events_authorized());
            tokio::select! {
                notification = notifications.recv(),
                    if notifications_open
                        && outstanding.load(Ordering::Acquire) < MAX_PENDING_NOTIFICATION_WRITES =>
                {
                    match notification {
                        // `write_response`'s oversized-frame fallback is
                        // unreachable here: an `EventStore` payload is
                        // sanitized to 16 KiB and a kind to 128 B, three orders
                        // of magnitude under `MAX_FRAME_BYTES`.
                        Some(notification) => {
                            let is_event = notification.get("method").and_then(Value::as_str)
                                == Some(EVENT_METHOD);
                            if is_event && !self.events_authorized() {
                                notifications.set_events_open(false);
                                continue;
                            }
                            let output = output.clone();
                            let outstanding = outstanding.clone();
                            outstanding.fetch_add(1, Ordering::Release);
                            pending.push(Box::pin(async move {
                                let result = if is_event {
                                    write_response_if(&output, Some(notification), || {
                                        self.events_authorized()
                                    })
                                    .await
                                } else {
                                    write_response(&output, Some(notification)).await
                                };
                                outstanding.fetch_sub(1, Ordering::Release);
                                result
                            }));
                        }
                        None => notifications_open = false,
                    }
                }
                status = read_bounded_frame(&mut input, &mut frame),
                    if pending.len() < MAX_IN_FLIGHT_REQUESTS =>
                {
                    let response = match status? {
                        FrameStatus::Eof => break,
                        FrameStatus::Oversized => Some(error(
                            Value::Null,
                            INVALID_REQUEST,
                            "Invalid Request",
                            Some(json!({
                                "reason":"frameTooLarge",
                                "maxBytes":MAX_FRAME_BYTES,
                                "repair":crate::repair::frame_too_large_repair()
                            })),
                        )),
                        FrameStatus::Complete => match serde_json::from_slice::<Value>(&frame.bytes) {
                            Ok(message) => {
                                // Handshake frames (and any traffic before Ready) must
                                // finish before the next frame is dispatched. Concurrent
                                // `pending` handlers otherwise let tools/call observe
                                // AwaitingInitializedNotification and return -32002 when
                                // the client wrote initialized + tools/call back-to-back.
                                let method = message
                                    .get("method")
                                    .and_then(Value::as_str)
                                    .unwrap_or("");
                                let initializing = method == "initialize";
                                let serialize = initializing
                                    || method == "notifications/initialized"
                                    || !matches!(*self.lifecycle.lock().await, Lifecycle::Ready { .. });
                                if serialize {
                                    let compact_requested = initializing
                                        && message["params"]["capabilities"]["experimental"]
                                            [COMPACT_TOOL_TEXT_EXTENSION]
                                            .is_object();
                                    let response = self
                                        .handle_message_with_text_default(message, compact_tool_text, true)
                                        .await;
                                    if initializing && response.as_ref().is_some_and(|r| r.get("result").is_some()) {
                                        compact_tool_text = compact_requested;
                                    }
                                    write_response(&output, response).await?;
                                    None
                                } else {
                                    let output = output.clone();
                                    pending.push(Box::pin(async move {
                                        let response = self
                                            .handle_message_with_text_default(message, compact_tool_text, true)
                                            .await;
                                        write_response(&output, response).await
                                    }));
                                    if let Some(Some(result)) = pending.next().now_or_never() {
                                        result?;
                                    }
                                    None
                                }
                            }
                            Err(_) => Some(error(Value::Null, PARSE_ERROR, "Parse error", None)),
                        },
                    };
                    if response.is_some() {
                        let output = output.clone();
                        pending.push(Box::pin(async move {
                            write_response(&output, response).await
                        }));
                    }
                }
                Some(result) = pending.next(), if !pending.is_empty() => result?,
            }
        }
        self.shutting_down.store(true, Ordering::Release);
        for notification in self.in_flight.lock().await.values() {
            notification.notify_one();
        }
        let drain = async {
            while let Some(result) = pending.next().await {
                result?;
            }
            Ok::<(), io::Error>(())
        };
        match tokio::time::timeout(StdDuration::from_millis(250), drain).await {
            Ok(result) => result?,
            Err(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "request drain timed out",
                ))
            }
        }
        let result = output.lock().await.flush().await;
        result
    }

    /// The phase this connection's `tools/list` is currently scoped to.
    fn current_toolset(&self) -> crate::toolset::Toolset {
        *self
            .toolset
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn set_toolset(&self, toolset: crate::toolset::Toolset) -> bool {
        let mut current = self
            .toolset
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let changed = *current != toolset;
        *current = toolset;
        changed
    }

    async fn list_tools(&self, id: Value, params: Value) -> Value {
        let context = self.request_context();
        if let Err(interface_error) = self.authorization.validate(&context) {
            return interface_error_response(id, interface_error);
        }
        if !valid_initial_list_params(&params) {
            return error(id, INVALID_PARAMS, "Invalid params", None);
        }
        let capabilities = self
            .handle
            .context(
                types::WireTimestamp::now() + jiff::SignedDuration::from_mins(1),
                None,
            )
            .capabilities;
        let fixture = match &*self.lifecycle.lock().await {
            Lifecycle::Ready { fixture } => fixture.clone(),
            _ => None,
        };
        let fixture = match fixture {
            Some(fixture) => self
                .runtime
                .list_sessions(context.clone())
                .await
                .ok()
                .and_then(|sessions| {
                    sessions
                        .iter()
                        .any(|session| session.id == fixture.session_id)
                        .then_some(fixture)
                }),
            None => None,
        };
        let mut tools = Vec::new();
        let mut descriptors = crate::catalog::DESCRIPTORS.iter().collect::<Vec<_>>();
        descriptors.sort_by_key(|tool| tool.catalog_order);
        for tool in descriptors {
            let name = tool.name;
            if crate::jobs::is_job_tool(name) && self.jobs.is_none() {
                continue;
            }
            let required = required_capabilities(name).expect("registered tool");
            if !self.current_toolset().advertises(name) {
                continue;
            }
            if required
                .iter()
                .all(|capability| capabilities.contains(*capability))
                || legacy_observation_grant(name, &capabilities)
            {
                let mut input_schema = advertised_tool_schema_for_capabilities(name, &capabilities);
                apply_runtime_tool_limits(
                    name,
                    &mut input_schema,
                    self.resources.max_download_bytes(),
                    self.resources.downloads_root(),
                );
                if let Some(fixture) = &fixture {
                    if requires_session_uuid(name) {
                        bind_eval_fixture_argument(
                            &mut input_schema,
                            "sessionId",
                            &fixture.session_id.0.to_string(),
                        );
                    }
                    match name {
                        "recovery_status" => {
                            input_schema["if"] = json!({
                                "properties": {"workflowId": false, "workflowHandle": false}
                            });
                            input_schema["then"] = json!({"required": ["sessionId"]});
                            input_schema["examples"] = json!([{"sessionId": fixture.session_id}]);
                        }
                        "wait_for" => {
                            if let Some(example) = input_schema
                                .pointer_mut("/examples/0")
                                .and_then(Value::as_object_mut)
                            {
                                example.remove("workflowHandle");
                            }
                        }
                        "intent_locate" if fixture.has_control => {
                            bind_eval_fixture_argument(
                                &mut input_schema,
                                "purpose",
                                EVAL_FIXTURE_CONTROL,
                            );
                            input_schema["properties"]["hints"]["default"] =
                                json!({"role": "button", "accessibleName": EVAL_FIXTURE_CONTROL});
                            input_schema["required"]
                                .as_array_mut()
                                .expect("tool schemas have required arrays")
                                .push(json!("hints"));
                        }
                        "intent_detect_challenge" => bind_eval_fixture_argument(
                            &mut input_schema,
                            "purpose",
                            "Check whether a verification challenge blocks this page",
                        ),
                        "job_status" => {
                            if let Some(job_id) = &fixture.job_id {
                                bind_eval_fixture_argument(&mut input_schema, "jobId", job_id);
                            }
                        }
                        _ => {}
                    }
                }
                tools.push(json!({
                    "name": name,
                    "title": tool_title(name),
                    "description": tool_description(name),
                    "inputSchema": input_schema,
                    "outputSchema": advertised_tool_output_schema(name),
                    "annotations": tool_annotations(name)
                }));
            }
        }
        // `toolset_select` needs no capability, so alone it would be the one
        // tool a principal holding nothing still sees. A principal with no
        // capabilities must be shown no surface at all.
        if tools.len() == 1 && tools[0]["name"] == "toolset_select" {
            tools.clear();
        }
        success(id, json!({"tools":tools}))
    }

    fn list_prompts(&self, id: Value, params: Value) -> Value {
        let context = self.request_context();
        if let Err(interface_error) = self.authorization.validate(&context) {
            return interface_error_response(id, interface_error);
        }
        if !valid_initial_list_params(&params) {
            return error(id, INVALID_PARAMS, "Invalid params", None);
        }
        success(id, crate::prompts::list_prompts())
    }

    fn get_prompt(&self, id: Value, params: Value) -> Value {
        let context = self.request_context();
        if let Err(interface_error) = self.authorization.validate(&context) {
            return interface_error_response(id, interface_error);
        }
        let input: PromptGetArgs = match bounded_parse(params) {
            Ok(input) => input,
            Err(()) => return error(id, INVALID_PARAMS, "Invalid params", None),
        };
        match crate::prompts::get_prompt(&input.name, &input.arguments) {
            Some(result) => success(id, result),
            // An unknown name and a known name missing a required argument
            // both collapse here rather than falling through to a prompt
            // with placeholder text an agent would then execute verbatim.
            None => error(id, INVALID_PARAMS, "Invalid params", None),
        }
    }

    async fn list_resources(&self, id: Value, params: Value) -> Value {
        let ListParams { cursor, .. } = match bounded_parse(params) {
            Ok(params) => params,
            Err(()) => return error(id, INVALID_PARAMS, "Invalid params", None),
        };
        // The static bobby:// documents (capabilities, failure taxonomy,
        // intents, primitives) are repair documentation: a principal that
        // merely lacks artifact:read still reads them, because an agent that
        // just hit missingCapability is exactly the one that needs them. A
        // principal that fails to authenticate at all (revoked, expired) is
        // denied like anywhere else. Live artifact:// entries stay gated.
        let context = self.request_context();
        let (artifact_ids, next_cursor) = match self
            .authorization
            .authorize(&context, types::InterfaceOperation::ReadArtifact)
        {
            Ok(()) => match self
                .resources
                .list_page(self.handle.principal_id(), cursor.as_deref())
                .await
            {
                Some(page) => page,
                None => return error(id, INVALID_PARAMS, "Invalid params", None),
            },
            Err(error)
                if error.code == types::InterfaceErrorCode::MissingCapability
                    && cursor.is_none() =>
            {
                (Vec::new(), None)
            }
            Err(error) => return interface_error_response(id, error),
        };
        let mut resources = Vec::new();
        if cursor.is_none() {
            resources.extend(static_resources().iter().map(
                |(uri, name, description)| json!({"uri":uri,"name":name,"description":description}),
            ));
            resources.extend([
                json!({"uri":crate::workflows::WORKFLOWS_URI,"name":"Workflows",
                       "description":"Built-in and file workflows with their inputs; workflow_run runs one by name."}),
                json!({"uri":crate::workflows::WORKFLOW_SCHEMA_URI,"name":"Workflow file schema",
                       "description":"The JSON Schema of a workflow file."}),
            ]);
        }
        resources.extend(artifact_ids.into_iter().map(|id| {
            json!({
                "uri":format!("artifact://{id}"),
                "name":format!("artifact-{id}"),
                "description":"Authenticated runtime artifact"
            })
        }));
        let mut result = json!({"resources":resources});
        if let Some(cursor) = next_cursor {
            result["nextCursor"] = json!(cursor);
        }
        success(id, result)
    }

    async fn read_resource(&self, id: Value, params: Value) -> Value {
        let input: ResourceReadArgs = match bounded_parse(params) {
            Ok(input) => input,
            Err(()) => return error(id, INVALID_PARAMS, "Invalid params", None),
        };
        if let Some(page) = self.workflow_details(&input.uri) {
            return success(
                id,
                json!({"contents":[{"uri":input.uri,"mimeType":"application/json","text":page.to_string()}]}),
            );
        }
        if let Some(text) = crate::workflows::resource_text(&self.workflow_dirs, &input.uri) {
            let context = self.request_context();
            if let Err(error) = self
                .authorization
                .authorize(&context, types::InterfaceOperation::ReadArtifact)
            {
                if error.code != types::InterfaceErrorCode::MissingCapability {
                    return interface_error_response(id, error);
                }
            }
            return success(
                id,
                json!({"contents":[{"uri":input.uri,"mimeType":"application/json","text":text}]}),
            );
        }
        if let Some(text) = static_resource_body(&input.uri) {
            let context = self.request_context();
            // Repair docs are readable by any authenticated principal, even
            // one missing artifact:read; a revoked/expired principal (any
            // other authorization failure) is denied like anywhere else.
            match self
                .authorization
                .authorize(&context, types::InterfaceOperation::ReadArtifact)
            {
                Ok(()) => {}
                Err(error) if error.code == types::InterfaceErrorCode::MissingCapability => {}
                Err(error) => return interface_error_response(id, error),
            }
            return success(
                id,
                json!({"contents":[{"uri":input.uri,"mimeType":"text/markdown","text":text}]}),
            );
        }
        let Some(artifact_id) = parse_artifact_uri(&input.uri) else {
            return error(id, INVALID_PARAMS, "Invalid params", None);
        };
        let context = self.request_context();
        if let Err(error) = self
            .authorization
            .authorize(&context, types::InterfaceOperation::ReadArtifact)
        {
            return interface_error_response(id, error);
        }
        let content = match self
            .resources
            .read(&self.handle, &context, artifact_id)
            .await
        {
            Ok(Some(content)) => content,
            Ok(None) => {
                return error(
                    id,
                    INTERFACE_ERROR,
                    "Runtime interface error: notFound",
                    Some(json!({
                        "interfaceError":not_found_error(&context),
                        "resource":{"uri":input.uri},
                        "repair":crate::repair::artifact_not_found_repair()
                    })),
                )
            }
            Err(interface_error) => return interface_error_response(id, interface_error),
        };
        if content.bytes.len() > MAX_RESOURCE_ENCODED_BYTES {
            return resource_too_large(id, input.uri);
        }
        let body = if textual_media_type(&content.media_type) {
            match String::from_utf8(content.bytes) {
                Ok(text) => json!({
                    "uri":input.uri,"mimeType":content.media_type,"text":text
                }),
                Err(error) => {
                    let bytes = error.into_bytes();
                    let blob = BASE64.encode(bytes);
                    if blob.len() > MAX_RESOURCE_ENCODED_BYTES {
                        return resource_too_large(id, input.uri);
                    }
                    json!({"uri":input.uri,"mimeType":content.media_type,"blob":blob})
                }
            }
        } else {
            let blob = BASE64.encode(content.bytes);
            if blob.len() > MAX_RESOURCE_ENCODED_BYTES {
                return resource_too_large(id, input.uri);
            }
            json!({"uri":input.uri,"mimeType":content.media_type,"blob":blob})
        };
        let response = success(id.clone(), json!({"contents":[body]}));
        if serde_json::to_vec(&response).map_or(true, |bytes| bytes.len() > MAX_FRAME_BYTES) {
            return resource_too_large(id, input.uri);
        }
        response
    }

    /// `metrics` and `probe` are `None` for a call the gateway makes itself.
    async fn call_tool(
        &self,
        id: Value,
        params: Value,
        metrics: Option<&observability::OperationalMetrics>,
        probe: Option<&tool_call_journal::ToolCallProbe>,
    ) -> Value {
        let context = self.request_context();
        if let Err(interface_error) = self.authorization.validate(&context) {
            return interface_error_response(id, interface_error);
        }
        let mut call: ToolCall = match bounded_parse(params) {
            Ok(call) => call,
            Err(()) => return invalid_params_reason(id, "malformedArguments"),
        };
        if call.name.len() > 64 || !self.tool_available(&call.name) {
            return error(id, METHOD_NOT_FOUND, "Method not found", None);
        }
        // `toolset_select` is the one tool with no `InterfaceOperation`: it
        // authorizes nothing, only changing which tools this connection sees.
        // Handle it before the operation lookup; a `required_operation` that
        // tolerated `None` would un-gate any tool someone forgets to map.
        if call.name == "toolset_select" {
            if let Err(violation) = validate_tool_arguments(&call.name, &call.arguments) {
                if let Some(probe) = probe {
                    probe.schema_violation(&violation);
                }
                return invalid_params(
                    id,
                    &call.name,
                    &call.arguments,
                    Some(violation),
                    self.workflow_handles.live_binding_count(),
                );
            }
            let input: ToolsetSelectArgs = match bounded_parse(call.arguments) {
                Ok(input) => input,
                Err(()) => return invalid_params_reason(id, "malformedArguments"),
            };
            let Some(toolset) = crate::toolset::Toolset::parse(&input.toolset) else {
                return invalid_params_reason(id, "malformedArguments");
            };
            if let Some(metrics) = metrics {
                metrics.record_workflow_call(workflow_call_class(&call.name));
            }
            // Only notify on a real change: a client re-selecting the phase it
            // is already in should not be told to re-read an unchanged list.
            if self.set_toolset(toolset) {
                self.notify_tools_list_changed();
            }
            return match to_json(json!({"toolset": toolset.as_str()})) {
                Ok(value) => self.tool_success(id, value).await,
                Err(interface_error) => interface_error_response(id, interface_error),
            };
        }
        let operation = if legacy_observation_grant(&call.name, &context.capabilities) {
            types::InterfaceOperation::SubmitCommand
        } else {
            required_operation(&call.name).expect("availability checked above")
        };
        if let Err(interface_error) = self.authorization.authorize(&context, operation) {
            return interface_error_response(id, interface_error);
        }
        let (handle, defaulted_handle) = match self
            .workflow_handles
            .normalize_arguments(&call.name, &call.arguments)
        {
            Ok((arguments, handle, defaulted_handle)) => {
                call.arguments = arguments;
                (handle, defaulted_handle)
            }
            Err(WorkflowHandleError::BindingConflict) => {
                return invalid_params_reason(id, "workflowBindingConflict")
            }
            Err(
                WorkflowHandleError::Unknown
                | WorkflowHandleError::Malformed
                | WorkflowHandleError::GenerationChanged,
            ) => return invalid_params_reason(id, "unknownWorkflowHandle"),
            Err(WorkflowHandleError::CapacityExhausted | WorkflowHandleError::SupervisorLost) => {
                return invalid_params_reason(id, "unknownWorkflowHandle")
            }
        };
        if let Some(probe) = probe {
            let session = if call.name == "command_execute" {
                call.arguments.pointer("/envelope/sessionId")
            } else {
                call.arguments.get("sessionId")
            };
            probe.resolved_session(session.and_then(Value::as_str));
        }
        if let Err(violation) = validate_tool_arguments(&call.name, &call.arguments) {
            if let Some(probe) = probe {
                probe.schema_violation(&violation);
            }
            return invalid_params(
                id,
                &call.name,
                &call.arguments,
                Some(violation),
                self.workflow_handles.live_binding_count(),
            );
        }
        call.expand_control_snapshot_ref();
        if let Some(metrics) = metrics {
            metrics.record_workflow_call(workflow_call_class(&call.name));
        }
        // Only the MCP presentation changes: execution and journal persistence
        // have already completed. Preserve the explicit diagnostic paths.
        let compact = call.name != "command_execute"
            && call.arguments.get("evidenceDetail").and_then(Value::as_str) != Some("full");
        let tool_name = call.name.clone();
        let recorded_args =
            crate::workflow_save::records(&call.name).then(|| call.arguments.clone());
        let caller_key = call
            .arguments
            .get("callerKey")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let session_arg = call
            .arguments
            .get("sessionId")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let mut response = self
            .dispatch_named_tool(id, call, context, handle, defaulted_handle, probe)
            .await;
        if tool_name == "session_close" {
            if let Some(session) = &session_arg {
                self.workflow_recorder.forget(session);
            }
        }
        if let (Some(args), Some(result)) = (
            &recorded_args,
            response.pointer("/result/structuredContent"),
        ) {
            self.workflow_recorder.record(&tool_name, args, result);
        }
        self.apply_caller_key(&tool_name, caller_key, session_arg, &mut response);
        if compact {
            crate::response_projection::compact_tool_response(&mut response);
        }
        response
    }

    /// Records a `workflow_start` `callerKey` for the session it created, and
    /// stamps keyed results of that session with `evidenceKey`.
    fn apply_caller_key(
        &self,
        tool: &str,
        caller_key: Option<String>,
        session_arg: Option<String>,
        response: &mut Value,
    ) {
        let Ok(mut keys) = self.caller_keys.lock() else {
            return;
        };
        let outcome = response
            .get("result")
            .and_then(|result| result.get("structuredContent"));
        let session = session_arg.or_else(|| {
            let outcome = outcome?;
            outcome
                .get("sessionId")
                .or_else(|| first_screenshot(outcome)?.get("sessionId"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        });
        match tool {
            "workflow_start" => {
                let completed = outcome
                    .and_then(|outcome| outcome.get("status"))
                    .and_then(Value::as_str)
                    == Some("completed");
                if let (Some(key), Some(session), true) = (caller_key, session, completed) {
                    if keys.len() >= MAX_CALLER_KEYS {
                        keys.pop_first();
                    }
                    keys.insert(session, key);
                }
            }
            "session_close" => {
                if let Some(session) = session {
                    keys.remove(&session);
                }
            }
            "screenshot" | "checkpoint_save" | "intent_submit_and_verify" => {
                if let Some(key) = session.and_then(|session| keys.get(&session)) {
                    attach_evidence_key(response, key);
                }
            }
            _ => {}
        }
    }

    /// Saves the screenshot a completed `screenshot` result names to `save_as`,
    /// under `download_url` `saveAs` rules; a refused path fails the call.
    async fn save_screenshot_as(&self, outcome: &mut Value, save_as: &str) {
        if outcome.get("status").and_then(Value::as_str) != Some("completed") {
            return;
        }
        let Some(artifact_id) = first_screenshot(outcome)
            .and_then(|shot| shot.get("artifactId"))
            .and_then(Value::as_str)
            .map(str::to_owned)
        else {
            return;
        };
        let context = self.request_context();
        let artifact = self
            .resources
            .read(&self.handle, &context, &artifact_id)
            .await;
        let saved = match (self.resources.downloads_root(), artifact) {
            (Some(root), Ok(Some(artifact))) => {
                page_runtime::save_file_as(root, save_as, &types::CommandId::new(), &artifact.bytes)
                    .await
            }
            _ => Err(types::CommandError {
                code: types::ErrorCode::PolicyDenied,
                message: "saveAs needs a configured downloads directory and a readable screenshot"
                    .into(),
                layer: types::ErrorLayer::Interface,
                retryable: false,
            }),
        };
        match saved {
            Ok(()) => outcome["savedTo"] = json!(save_as),
            Err(error) => {
                outcome["status"] = json!("failed");
                outcome["error"] = json!(error);
            }
        }
    }

    async fn tool_success(&self, id: Value, value: Value) -> Value {
        self.tool_success_with_images(id, value, true).await
    }

    async fn tool_success_with_images(
        &self,
        id: Value,
        mut value: Value,
        inline_images: bool,
    ) -> Value {
        crate::resources::redact_mcp_download_paths(&mut value);
        crate::observation_text::dedupe_snapshot_text(&mut value);
        // Attach a machine-readable repair hint to failures before the value
        // is frozen into `content` text, so both representations carry it.
        // `needsReconciliation` always overrides the code's general repair:
        // retrying that outcome can double-apply a side effect.
        let status = value.get("status").and_then(Value::as_str);
        let candidate_limit = value
            .get("error")
            .and_then(|error| error.get("message"))
            .and_then(Value::as_str)
            .is_some_and(|message| message.starts_with("candidate limit exceeded:"));
        let navigation_aborted = value
            .get("error")
            .and_then(|error| error.get("message"))
            .and_then(Value::as_str)
            .is_some_and(|message| {
                message.starts_with("navigation to ")
                    && message.contains("was aborted by the browser")
            });
        // The closed-page rule already attached `popupClosed` evidence to a
        // failed mutating call before it reached here; this is the one
        // place that turns it into the specific repair, the same way
        // `candidate_limit`/`navigation_aborted` override the code's general
        // one above. A successful read-only retry also carries the evidence
        // but never `status: "failed"`, so it never takes this branch.
        let popup_closed_opener = (status == Some("failed"))
            .then(|| {
                value
                    .get("evidence")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .find(|item| item.get("kind").and_then(Value::as_str) == Some("popupClosed"))
                    .and_then(|item| item.get("openerPageId"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .flatten();
        // `IntentActionMismatch` on a resolved file control
        // (`file_control_failure` in intent-engine): the generic per-code
        // repair says "re-check the role", which is wrong here, so this
        // message prefix earns its own repair the same way candidateLimit
        // and an aborted navigation do above.
        let file_control = value
            .get("error")
            .and_then(|error| error.get("message"))
            .and_then(Value::as_str)
            .is_some_and(|message| message.starts_with("target resolves to a file input;"));
        let repair = if status == Some("needsReconciliation")
            && value["error"]["reconciliationRequired"] == true
        {
            Some(crate::repair::unresolved_outcome_repair())
        } else if status == Some("needsReconciliation") {
            Some(crate::repair::reconciliation_repair())
        } else if candidate_limit {
            Some(crate::repair::candidate_limit_repair())
        } else if navigation_aborted {
            Some(crate::repair::navigation_aborted_repair())
        } else if let Some(opener_page_id) = popup_closed_opener.as_deref() {
            Some(crate::repair::popup_closed_repair(opener_page_id))
        } else if file_control {
            Some(crate::repair::file_control_repair())
        } else {
            crate::repair::repair_for_outcome(&value)
        };
        if let (Some(repair), Some(error)) = (repair, value.get_mut("error")) {
            if error.is_object() {
                error["repair"] = repair;
            }
        }
        let mut referenced = BTreeSet::new();
        collect_artifact_ids(&value, &mut referenced);
        let admitted_referenced = self
            .resources
            .filter_admitted(self.handle.principal_id(), &referenced)
            .await;
        let screenshot_artifacts = value
            .get("evidence")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|item| item.get("kind").and_then(Value::as_str) == Some("screenshot"))
            .filter_map(|item| item.get("artifactId").and_then(Value::as_str))
            .collect::<BTreeSet<_>>();
        let mut content = Vec::new();
        let mut images: Vec<Vec<Value>> = Vec::new();
        for artifact_id in &admitted_referenced {
            content.push(json!({
                "type":"resource_link",
                "uri":format!("artifact://{artifact_id}"),
                "name":format!("artifact-{artifact_id}"),
                "description":"Authenticated runtime artifact"
            }));
            if inline_images && screenshot_artifacts.contains(artifact_id.as_str()) {
                let context = self.request_context();
                if let Ok(Some(artifact)) = self
                    .resources
                    .read(&self.handle, &context, artifact_id)
                    .await
                {
                    if screenshot_artifacts.contains(artifact_id.as_str())
                        && artifact.media_type.starts_with("image/")
                    {
                        if artifact.bytes.len().div_ceil(3) * 4 <= MAX_RESOURCE_ENCODED_BYTES {
                            images.push(vec![json!({
                                "type":"image",
                                "data":BASE64.encode(&artifact.bytes),
                                "mimeType":artifact.media_type
                            })]);
                        } else if artifact.media_type == "image/png" {
                            // Too large to inline: a downscaled preview, with
                            // its scale, and the full image stays the artifact.
                            let bytes = artifact.bytes;
                            let preview = tokio::task::spawn_blocking(move || {
                                crate::screenshot_preview::downscaled(
                                    &bytes,
                                    MAX_RESOURCE_ENCODED_BYTES,
                                )
                            })
                            .await
                            .ok()
                            .flatten();
                            if let Some(preview) = preview {
                                images.push(vec![
                                    json!({
                                        "type":"image",
                                        "data":BASE64.encode(&preview.png),
                                        "mimeType":"image/png"
                                    }),
                                    json!({
                                        "type":"text",
                                        "text":format!(
                                            "Preview at 1/{} scale ({}x{}); full size: artifact://{artifact_id}",
                                            preview.factor, preview.width, preview.height
                                        )
                                    }),
                                ]);
                            }
                        }
                    }
                }
            }
        }
        // MCP `isError` mirrors the command status: a failed command is a
        // failed tool call, not a successful one carrying a failure payload.
        // `restarted`/`resumed` are recovery decisions, not failures, and
        // tools whose result has no `status` never fail this way.
        let is_error = matches!(
            value.get("status").and_then(Value::as_str),
            Some(
                "retryableFailure"
                    | "needsReconciliation"
                    | "policyDenied"
                    | "resourceExhausted"
                    | "failed"
            )
        );
        let mut response = success(
            id,
            json!({"content":[],"structuredContent":null,"isError":is_error}),
        );
        response["result"]["content"] = Value::Array(content);
        response["result"]["structuredContent"] = value;
        if images.is_empty() {
            return response;
        }
        crate::response_projection::prepend_json_text(&mut response);
        let mut room = MAX_FRAME_BYTES
            .saturating_sub(serde_json::to_vec(&response).map_or(usize::MAX, |bytes| bytes.len()));
        let content = response["result"]["content"]
            .as_array_mut()
            .expect("tool content array");
        content.remove(0);
        for group in images {
            let size = group
                .iter()
                .map(|item| serde_json::to_vec(item).map_or(usize::MAX, |bytes| bytes.len() + 1))
                .fold(0usize, usize::saturating_add);
            if size <= room {
                room -= size;
                content.extend(group);
            }
        }
        response
    }

    /// Record that a Boundary submit completed within a workflow at the
    /// current handle generation. Only completed outcomes are recorded: a
    /// rejected or failed submit leaves no effect to protect, so the
    /// fix-and-resubmit flow stays open.
    async fn record_boundary_execution(
        &self,
        key: &BoundaryLedgerKey,
        command_id: &types::CommandId,
    ) {
        let generation = self.workflow_handles.generation();
        self.boundary_executions
            .lock()
            .await
            .entry(key.clone())
            .or_default()
            .push((generation, command_id.clone()));
    }

    /// The most recent completed Boundary submit for this workflow in the
    /// current generation, if any. Records from earlier generations are
    /// invisible: a re-`initialize` invalidates the workflow handles those
    /// submits belonged to.
    async fn prior_boundary_execution(&self, key: &BoundaryLedgerKey) -> Option<types::CommandId> {
        let generation = self.workflow_handles.generation();
        self.boundary_executions
            .lock()
            .await
            .get(key)
            .and_then(|records| {
                records
                    .iter()
                    .rev()
                    .find(|(recorded_generation, _)| *recorded_generation == generation)
                    .map(|(_, command_id)| command_id.clone())
            })
    }

    /// The structured refusal for a second Boundary submit against a
    /// workflow whose first one already completed. Shaped like a command
    /// outcome so `tool_success` attaches the repair and marks `isError`.
    async fn boundary_already_executed_response(
        &self,
        id: Value,
        workflow_id: &types::WorkflowId,
        prior_command_id: &types::CommandId,
    ) -> Value {
        let command_id = types::CommandId::new();
        let failure = json!({
            "status": "failed",
            "commandId": command_id,
            "error": {
                "code": "boundaryAlreadyExecuted",
                "message": format!(
                    "a Boundary submit for workflow {} against this control already completed (commandId {}); its effect is on record and a second submit would double-apply it",
                    workflow_id.0,
                    prior_command_id.0
                ),
                "layer": "workflow",
                "retryable": false,
                "priorCommandId": prior_command_id,
            },
            "evidence": [],
        });
        self.tool_success(id, failure).await
    }

    /// Seed the boundary ledger directly. The recording path in the submit
    /// arm only fires for outcomes the executor produced, which needs a live
    /// browser journey; tests seed the ledger to exercise the guard and the
    /// refusal response. `None` control identity mirrors a hints-less submit
    /// (no guard, no record).
    #[doc(hidden)]
    pub async fn record_boundary_execution_for_test(
        &self,
        workflow_id: &types::WorkflowId,
        hints: serde_json::Value,
        command_id: &types::CommandId,
    ) {
        let hints: types::IntentHints = serde_json::from_value(hints).unwrap();
        self.record_boundary_execution(
            &(workflow_id.clone(), control_identity(&hints), None),
            command_id,
        )
        .await;
    }

    /// The page's current url without its fragment, read before a guarded
    /// submit so the same control on another page is a distinct Boundary.
    /// `None` when the page list cannot be read or does not hold the page.
    async fn boundary_page_url(
        &self,
        context: &types::RequestContext,
        session_id: &types::SessionId,
        page_id: &types::PageId,
    ) -> Option<String> {
        let context = types::RequestContext {
            idempotency_key: None,
            ..context.clone()
        };
        let (context, envelope) = primitive_envelope(
            context,
            session_id.clone(),
            None,
            None,
            types::PrimitiveCommand::ListPages(types::ListPagesCommand),
        );
        let listed = self.submit_envelope_once(context, envelope).await.ok()?;
        let page_id = serde_json::to_value(page_id).ok()?;
        listed["evidence"]
            .as_array()?
            .iter()
            .filter(|item| item["kind"] == "pages")
            .filter_map(|item| item["pages"].as_array())
            .flatten()
            .find(|page| page["pageId"] == page_id)
            .and_then(|page| page["url"].as_str())
            .map(|url| url.split('#').next().unwrap_or(url).to_owned())
    }

    /// One call for a Boundary command: mint the checkpoint, then run it.
    ///
    /// The gate in `Executor::validate` is unchanged and still matches on all
    /// five fields. A checkpoint that fails to save fails the call, so this is
    /// never a way to reach a Boundary action without one.
    /// Boundary commands (`click` with `boundary: true`, and
    /// `click_and_wait_for_popup`) are always mutating, so a closed popup
    /// never earns a retry here -- only the fail-with-`popupClosed`-evidence
    /// branch of the closed-page rule applies. `handle` is the workflow
    /// handle the caller resolved, when it used one; a raw-id call passes
    /// `None` and this is a plain pass-through.
    async fn submit_envelope_with_auto_checkpoint(
        &self,
        context: types::RequestContext,
        envelope: types::CommandEnvelope,
        handle: Option<&str>,
    ) -> interface_core::InterfaceResult<Value> {
        let result = self
            .submit_envelope_with_auto_checkpoint_once(context, envelope)
            .await;
        let Some(handle) = handle else {
            return result;
        };
        let Ok(mut value) = result else {
            return result;
        };
        if !is_page_not_open_failure(&value) {
            return Ok(value);
        }
        let Some((popup_page_id, opener_page_id)) = self.workflow_handles.rebind_to_opener(handle)
        else {
            return Ok(value);
        };
        push_evidence(
            &mut value,
            popup_closed_evidence(popup_page_id, opener_page_id),
        );
        Ok(value)
    }

    async fn submit_envelope_with_auto_checkpoint_once(
        &self,
        context: types::RequestContext,
        envelope: types::CommandEnvelope,
    ) -> interface_core::InterfaceResult<Value> {
        let registration_context = context.clone();
        let (outcome, checkpoint_id) = self
            .runtime
            .submit_with_auto_checkpoint(context, envelope.clone())
            .await?;
        let admission = self
            .resources
            .register_outcome(&self.handle, &registration_context, &envelope, &outcome)
            .await;
        let mut value = command_outcome_to_mcp(outcome)?;
        admission.apply_to_mcp_value(&mut value, &envelope.command_id);
        // An idempotent replay ran nothing and saved no checkpoint: it returns
        // the original attempt's outcome, so, as in `submit_envelope_once`,
        // this envelope's workflow and attempt ids are not echoed onto it.
        if let (Some(object), Some(checkpoint_id)) = (value.as_object_mut(), checkpoint_id) {
            object.insert("workflowId".to_owned(), json!(envelope.workflow_id.clone()));
            object.insert("attemptId".to_owned(), json!(envelope.attempt_id.clone()));
            // So the caller can still name this checkpoint to `workflow_recover`.
            object.insert("checkpointId".to_owned(), json!(checkpoint_id));
        }
        self.events
            .append_for(
                registration_context.principal_id.clone(),
                interface_core::Event::new("command.outcome", value.clone()),
            )
            .await;
        admission.attach_download_previews(&mut value);
        Ok(value)
    }

    // A file workflow enters the dispatcher again for every step. Keep the
    // submission future off the dispatcher stack, including in debug builds
    // where each intent arm reserves its own submission slot.
    fn submit_envelope<'a>(
        &'a self,
        context: types::RequestContext,
        envelope: types::CommandEnvelope,
        handle: Option<&'a str>,
        tool: &str,
    ) -> Pin<Box<impl Future<Output = interface_core::InterfaceResult<Value>> + Send + 'a>> {
        let retry_on_opener = descriptor(tool).is_some_and(|tool| tool.read_only);
        Box::pin(self.submit_envelope_with_popup_retry(context, envelope, handle, retry_on_opener))
    }

    /// The closed-page rule: when `handle` names a workflow binding and this
    /// envelope's command fails because its page is no longer open (a popup
    /// the handle followed, since closed), fall back to the recorded opener.
    /// Read-only invocations replay there once and report `popupClosed`
    /// evidence on the retry. Mutating invocations fail with the same evidence
    /// to avoid applying an effect to the opener. Raw-id calls bypass this rule.
    async fn submit_envelope_with_popup_retry(
        &self,
        context: types::RequestContext,
        envelope: types::CommandEnvelope,
        handle: Option<&str>,
        retry_on_opener: bool,
    ) -> interface_core::InterfaceResult<Value> {
        // Only a handle-resolved call can ever need the retry below, which
        // is the only reason to keep a second copy of either argument
        // around; a raw-id call passes both straight through uncloned.
        let Some(handle) = handle else {
            return self.submit_envelope_once(context, envelope).await;
        };
        let result = self
            .submit_envelope_once(context.clone(), envelope.clone())
            .await;
        let Ok(value) = result else {
            return result;
        };
        if !is_page_not_open_failure(&value) {
            return Ok(value);
        }
        let Some((popup_page_id, opener_page_id)) = self.workflow_handles.rebind_to_opener(handle)
        else {
            return Ok(value);
        };
        let evidence = popup_closed_evidence(popup_page_id, opener_page_id.clone());
        if retry_on_opener {
            let mut retry_envelope = envelope;
            retry_envelope.page_id = Some(opener_page_id);
            retry_envelope.command_id = types::CommandId::new();
            retry_envelope.attempt_id = types::AttemptId::new();
            let retried = self.submit_envelope_once(context, retry_envelope).await;
            return match retried {
                Ok(mut retried_value) => {
                    push_evidence(&mut retried_value, evidence);
                    Ok(retried_value)
                }
                Err(error) => Err(error),
            };
        }
        let mut value = value;
        push_evidence(&mut value, evidence);
        Ok(value)
    }

    async fn submit_envelope_once(
        &self,
        context: types::RequestContext,
        envelope: types::CommandEnvelope,
    ) -> interface_core::InterfaceResult<Value> {
        let registration_context = context.clone();
        match self.runtime.submit(context, envelope.clone()).await {
            Ok(outcome) => {
                let admission = self
                    .resources
                    .register_outcome(&self.handle, &registration_context, &envelope, &outcome)
                    .await;
                match command_outcome_to_mcp(outcome) {
                    Ok(mut value) => {
                        admission.apply_to_mcp_value(&mut value, &envelope.command_id);
                        // `CommandOutcome` carries only `commandId`, so the
                        // workflow and attempt ids are echoed here. Callers
                        // pass workflowId back to stay in the same workflow,
                        // and the pair (commandId, attemptId) is what a
                        // Boundary command's pre-action checkpoint must name.
                        //
                        // Only when the outcome belongs to this envelope. An
                        // idempotent replay returns the *original* attempt's
                        // outcome, whose `commandId` is not this envelope's;
                        // echoing this envelope's workflow and attempt ids
                        // there would hand back a pair that never ran, and a
                        // checkpoint naming it would fail the boundary gate.
                        // The returned `commandId` stays the caller's handle.
                        let is_this_attempt = value
                            .get("commandId")
                            .is_some_and(|id| *id == json!(envelope.command_id.clone()));
                        if let Some(object) = value.as_object_mut().filter(|_| is_this_attempt) {
                            object.insert(
                                "workflowId".to_owned(),
                                json!(envelope.workflow_id.clone()),
                            );
                            object
                                .insert("attemptId".to_owned(), json!(envelope.attempt_id.clone()));
                        }
                        self.events
                            .append_for(
                                registration_context.principal_id.clone(),
                                interface_core::Event::new("command.outcome", value.clone()),
                            )
                            .await;
                        admission.attach_download_previews(&mut value);
                        Ok(value)
                    }
                    Err(error) => Err(error),
                }
            }
            Err(error) => Err(error),
        }
    }

    fn tool_available(&self, name: &str) -> bool {
        if crate::jobs::is_job_tool(name) && self.jobs.is_none() {
            return false;
        }
        let capabilities = self
            .handle
            .context(types::WireTimestamp::now() + Duration::from_mins(1), None)
            .capabilities;
        required_capabilities(name).is_some_and(|required| {
            required
                .iter()
                .all(|capability| capabilities.contains(*capability))
                || legacy_observation_grant(name, &capabilities)
        })
    }

    /// The closed-page rule for a direct `RuntimeInterface` call that
    /// bypasses `submit_envelope` (`form_snapshot` and control-ID lookups
    /// before mutations): `error` is what the call already failed with on
    /// the handle-resolved page. `None` for an unrelated error, a raw-id
    /// call (`handle: None`), or a handle with no opener left to fall back
    /// to -- the caller keeps its original error in every one of those
    /// cases. On a match, rebinds `handle` to the opener (the same mutating
    /// side effect `submit_envelope`'s rule has, regardless of whether the
    /// caller retries there or fails outright) and returns it with the
    /// `popupClosed` evidence to attach.
    fn closed_page_fallback(
        &self,
        handle: Option<&str>,
        error: &types::InterfaceError,
    ) -> Option<(types::PageId, types::Evidence)> {
        if !is_interface_page_not_open_failure(error) {
            return None;
        }
        let (popup_page_id, opener_page_id) = self.workflow_handles.rebind_to_opener(handle?)?;
        let evidence = types::Evidence::PopupClosed {
            popup_page_id,
            opener_page_id: opener_page_id.clone(),
        };
        Some((opener_page_id, evidence))
    }

    /// Rebind the handle after a closed-page lookup without attempting the mutation.
    async fn finish_control_lookup_error(
        &self,
        id: Value,
        error: types::InterfaceError,
        handle: Option<&str>,
        defaulted_handle: Option<&str>,
        name: &str,
    ) -> Value {
        let result = self
            .closed_page_fallback(handle, &error)
            .map(|(_, evidence)| closed_page_prerequisite_failure(evidence))
            .ok_or(error);
        self.finish_tool(id, result, defaulted_handle, name).await
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct InitializeParams {
    protocol_version: String,
    capabilities: ClientCapabilities,
    #[serde(rename = "clientInfo")]
    _client_info: Implementation,
    #[serde(default, rename = "_meta")]
    _meta: Option<Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClientCapabilities {
    #[serde(default)]
    experimental: Option<BTreeMap<String, serde_json::Map<String, Value>>>,
    #[serde(default)]
    roots: Option<RootsCapability>,
    #[serde(default)]
    sampling: Option<SamplingCapability>,
    #[serde(default)]
    elicitation: Option<ElicitationCapability>,
    #[serde(default)]
    tasks: Option<TasksCapability>,
    #[serde(flatten)]
    extensions: BTreeMap<String, Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RootsCapability {
    #[serde(default)]
    list_changed: bool,
    #[serde(flatten)]
    extensions: BTreeMap<String, Value>,
}

#[derive(Deserialize)]
struct CapabilityMarker {
    #[serde(flatten)]
    extensions: BTreeMap<String, Value>,
}

#[derive(Deserialize)]
struct SamplingCapability {
    #[serde(default)]
    context: Option<CapabilityMarker>,
    #[serde(default)]
    tools: Option<CapabilityMarker>,
    #[serde(flatten)]
    extensions: BTreeMap<String, Value>,
}

#[derive(Deserialize)]
struct ElicitationCapability {
    #[serde(default)]
    form: Option<CapabilityMarker>,
    #[serde(default)]
    url: Option<CapabilityMarker>,
    #[serde(flatten)]
    extensions: BTreeMap<String, Value>,
}

#[derive(Deserialize)]
struct TasksCapability {
    #[serde(default)]
    list: Option<CapabilityMarker>,
    #[serde(default)]
    cancel: Option<CapabilityMarker>,
    #[serde(default)]
    requests: Option<TaskRequestsCapability>,
    #[serde(flatten)]
    extensions: BTreeMap<String, Value>,
}

#[derive(Deserialize)]
struct TaskRequestsCapability {
    #[serde(default)]
    sampling: Option<SamplingTaskCapability>,
    #[serde(default)]
    elicitation: Option<ElicitationTaskCapability>,
    #[serde(flatten)]
    extensions: BTreeMap<String, Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SamplingTaskCapability {
    #[serde(default)]
    create_message: Option<CapabilityMarker>,
    #[serde(flatten)]
    extensions: BTreeMap<String, Value>,
}

#[derive(Deserialize)]
struct ElicitationTaskCapability {
    #[serde(default)]
    create: Option<CapabilityMarker>,
    #[serde(flatten)]
    extensions: BTreeMap<String, Value>,
}

fn bounded_client_capabilities(capabilities: &ClientCapabilities) -> bool {
    let mut observed =
        capabilities.experimental.as_ref().map_or(0, BTreeMap::len) + capabilities.extensions.len();
    if let Some(roots) = &capabilities.roots {
        let _ = roots.list_changed;
        observed += roots.extensions.len();
    }
    if let Some(sampling) = &capabilities.sampling {
        observed += marker_size(sampling.context.as_ref())
            + marker_size(sampling.tools.as_ref())
            + sampling.extensions.len();
    }
    if let Some(elicitation) = &capabilities.elicitation {
        observed += marker_size(elicitation.form.as_ref())
            + marker_size(elicitation.url.as_ref())
            + elicitation.extensions.len();
    }
    if let Some(tasks) = &capabilities.tasks {
        observed += marker_size(tasks.list.as_ref())
            + marker_size(tasks.cancel.as_ref())
            + tasks.extensions.len();
        if let Some(requests) = &tasks.requests {
            observed += requests.extensions.len();
            if let Some(sampling) = &requests.sampling {
                observed +=
                    marker_size(sampling.create_message.as_ref()) + sampling.extensions.len();
            }
            if let Some(elicitation) = &requests.elicitation {
                observed += marker_size(elicitation.create.as_ref()) + elicitation.extensions.len();
            }
        }
    }
    observed <= 256
}

fn marker_size(marker: Option<&CapabilityMarker>) -> usize {
    marker.map_or(0, |marker| marker.extensions.len())
}

fn bounded_client_capabilities_value(value: &Value) -> bool {
    let Some(capabilities) = value.as_object() else {
        return false;
    };
    if capabilities.len() > 32
        || serde_json::to_vec(value).map_or(true, |bytes| bytes.len() > 16 * 1024)
        || capabilities.values().any(|value| !value.is_object())
    {
        return false;
    }
    if capabilities
        .get("experimental")
        .and_then(Value::as_object)
        .is_some_and(|experimental| experimental.values().any(|value| !value.is_object()))
    {
        return false;
    }
    if !valid_marker_fields(capabilities.get("sampling"), &["context", "tools"])
        || !valid_marker_fields(capabilities.get("elicitation"), &["form", "url"])
        || !valid_tasks_capability(capabilities.get("tasks"))
    {
        return false;
    }
    let mut nodes = 0usize;
    bounded_json_value(value, 0, &mut nodes)
}

fn valid_marker_fields(value: Option<&Value>, fields: &[&str]) -> bool {
    let Some(value) = value else {
        return true;
    };
    let Some(object) = value.as_object() else {
        return false;
    };
    fields
        .iter()
        .all(|field| object.get(*field).is_none_or(Value::is_object))
}

fn valid_tasks_capability(value: Option<&Value>) -> bool {
    let Some(value) = value else {
        return true;
    };
    let Some(tasks) = value.as_object() else {
        return false;
    };
    if ["list", "cancel"]
        .iter()
        .any(|field| tasks.get(*field).is_some_and(|value| !value.is_object()))
    {
        return false;
    }
    let Some(requests) = tasks.get("requests") else {
        return true;
    };
    let Some(requests) = requests.as_object() else {
        return false;
    };
    valid_marker_fields(requests.get("sampling"), &["createMessage"])
        && valid_marker_fields(requests.get("elicitation"), &["create"])
}

fn bounded_json_value(value: &Value, depth: usize, nodes: &mut usize) -> bool {
    *nodes = nodes.saturating_add(1);
    if depth > 8 || *nodes > 256 {
        return false;
    }
    match value {
        Value::String(value) => value.len() <= 4096,
        Value::Array(values) => {
            values.len() <= 64
                && values
                    .iter()
                    .all(|value| bounded_json_value(value, depth + 1, nodes))
        }
        Value::Object(values) => {
            values.len() <= 64
                && values.iter().all(|(key, value)| {
                    key.len() <= 128 && bounded_json_value(value, depth + 1, nodes)
                })
        }
        _ => true,
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Implementation {
    #[serde(rename = "name")]
    _name: String,
    #[serde(rename = "version")]
    _version: String,
    #[serde(default)]
    #[serde(rename = "title")]
    _title: Option<String>,
    #[serde(default, rename = "description")]
    _description: Option<String>,
    #[serde(default, rename = "websiteUrl")]
    _website_url: Option<String>,
    #[serde(default, rename = "icons")]
    _icons: Vec<Icon>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Icon {
    #[serde(rename = "src")]
    _src: String,
    #[serde(default, rename = "mimeType")]
    _mime_type: Option<String>,
    #[serde(default, rename = "sizes")]
    _sizes: Vec<String>,
    #[serde(default, rename = "theme")]
    _theme: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Cancellation {
    request_id: Value,
    #[serde(default, rename = "reason")]
    _reason: Option<String>,
    #[serde(default, rename = "_meta")]
    _meta: Option<Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NotificationParams {
    #[serde(default, rename = "_meta")]
    _meta: Option<Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListParams {
    #[serde(default)]
    cursor: Option<String>,
    #[serde(default, rename = "_meta")]
    _meta: Option<Value>,
}

fn empty_object(value: &Value) -> bool {
    value.as_object().is_some_and(serde_json::Map::is_empty)
}

fn valid_initial_list_params(value: &Value) -> bool {
    bounded_parse::<ListParams>(value.clone()).is_ok_and(|params| params.cursor.is_none())
}

fn request_key(id: &Value) -> String {
    serde_json::to_string(id).unwrap_or_else(|_| "null".to_owned())
}

fn bounded_parse<T: DeserializeOwned>(value: Value) -> Result<T, ()> {
    if serde_json::to_vec(&value).map_or(true, |bytes| bytes.len() > MAX_INPUT_BYTES) {
        return Err(());
    }
    serde_json::from_value(value).map_err(|_| ())
}

fn to_json<T: serde::Serialize>(value: T) -> interface_core::InterfaceResult<Value> {
    serde_json::to_value(value).map_err(|error| types::InterfaceError {
        code: types::InterfaceErrorCode::Internal,
        layer: types::ErrorLayer::Interface,
        message: format!("failed to serialize runtime response: {error}"),
        correlation_id: types::CorrelationId::new(),
        command_id: None,
        retryable: false,
        retry_after_ms: None,
        reconciliation_required: false,
        required_capability: None,
    })
}

/// True for the runtime's "a resource named inside an already-accepted
/// command turns out to be stale" failure, specifically for a page id --
/// almost always a popup that closed between a handle resolving it and the
/// command reaching the browser (`bobby://failure-taxonomy`, `notFound`).
/// Gated on both the code and this exact message: a page-scoped command can
/// fail `notFound` for other reasons, and only this one names the condition
/// the closed-page rule may act on.
fn is_page_not_open_failure(value: &Value) -> bool {
    value.get("status").and_then(Value::as_str) == Some("failed")
        && value.get("error").is_some_and(|error| {
            error.get("code").and_then(Value::as_str) == Some("notFound")
                && error
                    .get("message")
                    .and_then(Value::as_str)
                    .is_some_and(|message| message.contains("browser page is not open"))
        })
}

/// Direct form reads bypass `submit_envelope`. Match the worker's closed-page
/// error after interface mapping, since other resources can also be missing.
fn is_interface_page_not_open_failure(error: &types::InterfaceError) -> bool {
    error.code == types::InterfaceErrorCode::NotFound
        && error.layer == types::ErrorLayer::Driver
        && error.message == "browser command failed: browser page is not open"
}

/// `CommandOutcome::Failed`-shaped, for a control-ID lookup that hit the
/// closed-page rule. Never retried --
/// it is a prerequisite of a mutating command -- but built with the same
/// `code`/`message` a real closed target's `notFound` carries and the
/// `popupClosed` evidence attached, so `tool_success`'s existing scan
/// attaches `popup_closed_repair` exactly like a failed mutating envelope
/// would.
fn closed_page_prerequisite_failure(evidence: types::Evidence) -> Value {
    to_json(types::CommandOutcome::Failed {
        command_id: types::CommandId::new(),
        error: types::CommandError {
            code: types::ErrorCode::NotFound,
            message: "browser page is not open".to_owned(),
            layer: types::ErrorLayer::Driver,
            retryable: false,
        },
        evidence: vec![evidence],
    })
    .expect("CommandOutcome always serializes")
}

/// `Evidence::PopupClosed` as MCP output JSON, built from the real type so
/// its shape can never drift from the wire schema.
fn popup_closed_evidence(popup_page_id: types::PageId, opener_page_id: types::PageId) -> Value {
    serde_json::to_value(types::Evidence::PopupClosed {
        popup_page_id,
        opener_page_id,
    })
    .expect("Evidence always serializes")
}

/// `{"kind":"configuration","name":"workflowHandleDefaulted","value":handle}`
/// evidence for a call that named no scope at all and was resolved against
/// this connection's one live workflow binding
/// (`WorkflowHandles::normalize_arguments`'s `default_scope`). `handle` is
/// server-minted, never caller data, so this discloses no more than
/// `workflow_start` already returned.
fn workflow_handle_defaulted_evidence(handle: &str) -> Value {
    json!({
        "kind": "configuration",
        "name": "workflowHandleDefaulted",
        "value": handle,
    })
}

/// Appends one evidence item to a command-outcome-shaped `Value`, creating
/// the array if the outcome variant did not already carry one.
fn push_evidence(value: &mut Value, evidence: Value) {
    match value.get_mut("evidence").and_then(Value::as_array_mut) {
        Some(array) => array.push(evidence),
        None => {
            if let Some(object) = value.as_object_mut() {
                object.insert("evidence".to_owned(), json!([evidence]));
            }
        }
    }
}

/// The agent-facing `-32602` message: hosts (Claude Code among them) render
/// only `error.message`, so a `reason` parked in `data` alone reaches no one.
/// The reason is always named, and the repair action follows it: the
/// reason's own from `repair_for_protocol_reason`, else the `-32602` general
/// one. Built only from the canned reason
/// string and repair action -- never from caller-supplied argument values,
/// ids, or paths (`crates/mcp-gateway/tests/redaction.rs` is the gate).
fn invalid_params_message(reason: &str, repair: Option<&Value>) -> String {
    match repair.and_then(|repair| repair["action"].as_str()) {
        Some(action) => format!("Invalid params ({reason}): {action}"),
        None => format!("Invalid params ({reason})"),
    }
}

/// Tool rejection with the schema keyword and JSON Pointer that rejected the call.
///
/// `pointer` and `constraint` must describe the schema, never the submitted
/// value, so they disclose nothing `tools/list` does not. `tool` and
/// `arguments` are used only to detect a pre-0.11.0 `FillValue` marker and
/// append its migration mapping to the repair action -- a canned string, not
/// an echo of what was sent, so this does not weaken that guarantee.
///
/// Choice-style keywords (`oneOf`, `anyOf`, `enum`, `const`) get a
/// keyword-specific action: the generic "fix the value" line does not tell
/// an agent reading `error.message` that the answer is a fixed variant list
/// in `tools/list` (e.g. a `FillValue` needs its `kind` discriminator).
fn invalid_params(
    id: Value,
    tool: &str,
    arguments: &Value,
    violation: Option<crate::schema::SchemaViolation>,
    live_workflow_handles: usize,
) -> Value {
    let mut message = None;
    let data = violation.map(|violation| {
        let mut data = json!({
            "reason":"schemaViolation",
            "pointer":violation.pointer,
            "constraint":violation.constraint
        });
        let repair =
            crate::repair::repair_for_protocol_reason("schemaViolation").map(|mut repair| {
                let union = crate::schema::union_repair(tool, arguments, &violation);
                if let Some(action) = repair["action"].as_str() {
                    let hint = match &union {
                        Some(union) => Some(union.hint.clone()),
                        None if violation.constraint == "anyOf"
                            && violation.pointer == "/"
                            && crate::schema::tool_requires_locator(tool) =>
                        {
                            Some(if tool == "upload_files" {
                                "Provide a non-empty CSS selector, a snapshot target, or a form_snapshot controlId."
                            } else {
                                "Provide a non-empty CSS selector or a target from a fresh snapshot."
                            }.to_owned())
                        }
                        None => choice_constraint_hint(violation.constraint).map(str::to_owned),
                    };
                    if let Some(hint) = hint {
                        repair["action"] = json!(format!("{action} {hint}"));
                    }
                }
                if let Some(union) = &union {
                    repair["allowedKinds"] = json!(union.allowed_kinds);
                }
                if let Some(example) = crate::schema::tool_example_arguments(tool) {
                    repair["example"] = example;
                }
                if let Some(migration) = crate::repair::legacy_fill_shape_migration(tool, arguments)
                {
                    if let Some(action) = repair["action"].as_str() {
                        repair["action"] = json!(format!("{action} {migration}"));
                    }
                }
                if let Some(hint) =
                    missing_scope_hint(tool, arguments, &violation, live_workflow_handles)
                {
                    if let Some(action) = repair["action"].as_str() {
                        repair["action"] = json!(format!("{hint} {action}"));
                    }
                }
                repair
            });
        let reason = format!(
            "schemaViolation at {}: {}",
            violation.pointer, violation.constraint
        );
        message = Some(invalid_params_message(&reason, repair.as_ref()));
        if let Some(repair) = repair {
            data["repair"] = repair;
        }
        data
    });
    let (mut data, message) = match (data, message) {
        (Some(data), Some(message)) => (data, message),
        _ => {
            let repair = crate::repair::repair_for_rpc_code(INVALID_PARAMS);
            let action = repair["action"].as_str().unwrap_or_default();
            let message = format!("Invalid params; repair: {action}");
            (json!({"repair":repair}), message)
        }
    };
    data["status"] = json!("rejected");
    success(
        id,
        json!({
            "isError": true,
            "content": [{"type": "text", "text": message}],
            "structuredContent": data,
        }),
    )
}

/// The targeted repair prefix for a call to a `WORKFLOW_SCOPE_TOOLS` tool
/// that named no scope at all. `normalize_arguments` already tried the
/// single-live-handle default (`workflow_handles.rs`'s `default_scope`) and
/// only reaches schema validation when it could not, so `live_workflow_handles`
/// here is always 0 or 2-or-more -- never the 1-handle case the default
/// already resolved. Gated on `arguments` carrying none of the four scope
/// keys so the fixed wording ("names no workflowHandle and no
/// sessionId/pageId") is never printed for a call that in fact named one of
/// them (a `pageId`-only call still fails `required` on `sessionId`, but it
/// did name scope, so this hint must not fire for it).
fn choice_constraint_hint(constraint: &str) -> Option<&'static str> {
    match constraint {
        "oneOf" => {
            Some("the value must match exactly one variant of the schema's oneOf list; \
                  re-read the tool's inputSchema $defs and include each variant's `kind` discriminator")
        }
        "anyOf" => Some("the value must match at least one variant of the schema's anyOf list; re-read the tool's inputSchema"),
        "enum" => Some(
            "the value must be one of the schema's enum members; re-read the tool's inputSchema",
        ),
        "const" => Some(
            "the value must equal the schema's const; re-read the tool's inputSchema",
        ),
        _ => None,
    }
}

fn missing_scope_hint(
    tool: &str,
    arguments: &Value,
    violation: &crate::schema::SchemaViolation,
    live_workflow_handles: usize,
) -> Option<String> {
    if violation.constraint != "required"
        || (violation.pointer != "/sessionId" && violation.pointer != "/pageId")
    {
        return None;
    }
    crate::workflow_handles::workflow_scope_for_tool(tool)?;
    let object = arguments.as_object()?;
    if ["workflowHandle", "sessionId", "pageId", "workflowId"]
        .iter()
        .any(|key| object.contains_key(*key))
    {
        return None;
    }
    Some(format!(
        "This call names no workflowHandle and no sessionId/pageId; pass the workflowHandle \
         from workflow_start ({live_workflow_handles} live workflow handles on this connection)."
    ))
}

/// `-32602` for a rejection with no single offending field: a body that passed
/// the schema but failed to deserialize, an expired deadline, a malformed
/// idempotency key.
fn invalid_params_reason(id: Value, reason: &'static str) -> Value {
    let repair = crate::repair::repair_for_protocol_reason(reason)
        .unwrap_or_else(|| crate::repair::repair_for_rpc_code(INVALID_PARAMS));
    let message = invalid_params_message(reason, Some(&repair));
    let data = json!({"reason":reason,"repair":repair});
    let mut response = error(id, INVALID_PARAMS, "Invalid params", Some(data));
    response["error"]["message"] = json!(message);
    response
}

fn job_port_error_response(id: Value, port_error: crate::jobs::JobPortError) -> Value {
    match port_error {
        crate::jobs::JobPortError::Integrity => error(
            id,
            INTERFACE_ERROR,
            "Runtime interface error: idempotencyConflict",
            Some(
                json!({"code":"idempotencyConflict","message":port_error.message(),"retryable":false,"reconciliationRequired":true}),
            ),
        ),
        crate::jobs::JobPortError::InvalidName | crate::jobs::JobPortError::InvalidPriority => {
            invalid_params_reason(id, "malformedArguments")
        }
        crate::jobs::JobPortError::NotFound => error(
            id,
            INTERFACE_ERROR,
            "Runtime interface error: notFound",
            Some(json!({
                "code":"notFound",
                "message": port_error.message(),
                "repair": crate::repair::job_not_found_repair(),
            })),
        ),
        crate::jobs::JobPortError::MissingCapability(capability) => error(
            id,
            INTERFACE_ERROR,
            "Runtime interface error: missingCapability",
            Some(json!({
                "code":"missingCapability",
                "message": port_error.message(),
                "requiredCapability": capability.as_str(),
                "repair": crate::repair::repair_for_code("missingCapability"),
            })),
        ),
        crate::jobs::JobPortError::Unavailable(detail) => error(
            id,
            INTERFACE_ERROR,
            "Runtime interface error: internal",
            Some(json!({
                "code":"internal",
                "message": detail,
                "repair": crate::repair::repair_for_code("internal"),
            })),
        ),
    }
}

fn interface_error_response(id: Value, mut interface_error: types::InterfaceError) -> Value {
    let code = serde_json::to_value(interface_error.code)
        .ok()
        .and_then(|value| value.as_str().map(ToOwned::to_owned))
        .unwrap_or_else(|| "internal".to_owned());
    let diagnostic = match interface_error.required_capability {
        Some(capability) => format!(
            "Runtime interface error: {code} (requires {})",
            capability.as_str()
        ),
        None => format!("Runtime interface error: {code}"),
    };
    // MCP clients are external agents: the message may carry secrets, so only
    // an allowlisted, operator-actionable diagnostic crosses this boundary.
    let launch_diagnostic = browser_launch_diagnostic(&interface_error.message);
    let launch_failed = launch_diagnostic.is_some();
    let safe_diagnostic =
        launch_diagnostic.or_else(|| headless_refusal_diagnostic(&interface_error));
    interface_error.message = "runtime interface request failed".to_owned();
    let repair = if interface_error.reconciliation_required {
        crate::repair::unresolved_outcome_repair()
    } else if launch_failed {
        crate::repair::browser_launch_repair()
    } else {
        crate::repair::repair_for_code(&code)
            .unwrap_or_else(|| crate::repair::repair_for_rpc_code(INTERFACE_ERROR))
    };
    let repair_action = repair["action"].as_str().map(ToOwned::to_owned);
    let mut data = json!({"interfaceError":interface_error});
    if let Some(diagnostic) = &safe_diagnostic {
        data["diagnostic"] = json!(diagnostic);
    }
    data["repair"] = repair;
    let message = interface_error_message(
        &diagnostic,
        safe_diagnostic.as_deref(),
        repair_action.as_deref(),
    );
    let mut response = error(id, INTERFACE_ERROR, "Runtime interface error", Some(data));
    response["error"]["message"] = json!(message);
    response
}

/// Caps the agent-facing message at `MAX_INTERFACE_ERROR_MESSAGE_BYTES`,
/// truncating the diagnostic detail first so the repair action -- the part
/// that tells the agent what to actually do -- always survives intact.
const MAX_INTERFACE_ERROR_MESSAGE_BYTES: usize = 1024;

fn interface_error_message(
    diagnostic: &str,
    safe_diagnostic: Option<&str>,
    repair_action: Option<&str>,
) -> String {
    let suffix = repair_action
        .map(|action| format!("; repair: {action}"))
        .unwrap_or_default();
    let detail = safe_diagnostic
        .map(|detail| {
            let budget = MAX_INTERFACE_ERROR_MESSAGE_BYTES
                .saturating_sub(diagnostic.len())
                .saturating_sub(suffix.len())
                .saturating_sub(2);
            format!(": {}", truncate_at_char_boundary(detail, budget))
        })
        .unwrap_or_default();
    let message = format!("{diagnostic}{detail}{suffix}");
    truncate_at_char_boundary(&message, MAX_INTERFACE_ERROR_MESSAGE_BYTES).to_owned()
}

fn truncate_at_char_boundary(value: &str, max_bytes: usize) -> &str {
    if value.len() <= max_bytes {
        return value;
    }
    let mut end = max_bytes;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    &value[..end]
}

/// Sessions whose `callerKey` the server keeps; the oldest is dropped first.
const MAX_CALLER_KEYS: usize = 1024;

fn first_screenshot(outcome: &Value) -> Option<&Value> {
    outcome
        .get("evidence")?
        .as_array()?
        .iter()
        .find(|item| item["kind"] == "screenshot")
}

/// `evidenceKey`: the caller key with the URL and digest of the result's
/// screenshot, or the checkpoint, post-state, or URL wait when it has none.
fn attach_evidence_key(response: &mut Value, caller_key: &str) {
    let Some(outcome) = response
        .get_mut("result")
        .and_then(|result| result.get_mut("structuredContent"))
        .filter(|outcome| outcome.is_object())
    else {
        return;
    };
    let shot = first_screenshot(outcome);
    let url = shot
        .and_then(|shot| shot["url"].as_str())
        .or_else(|| outcome["currentUrl"].as_str())
        .or_else(|| outcome["postState"]["url"].as_str())
        .or_else(|| {
            outcome["evidence"]
                .as_array()?
                .iter()
                .rev()
                .filter(|item| item["kind"] == "wait" && item["condition"]["kind"] == "url")
                .find_map(|item| item["observed"].as_str())
        });
    let sha256 = shot
        .and_then(|shot| shot.get("sha256"))
        .cloned()
        .unwrap_or(Value::Null);
    outcome["evidenceKey"] = json!({"callerKey": caller_key, "url": url, "sha256": sha256});
}

fn collect_artifact_ids(value: &Value, found: &mut BTreeSet<String>) {
    match value {
        Value::Array(values) => {
            for value in values {
                collect_artifact_ids(value, found);
            }
        }
        Value::Object(values) => {
            for (key, value) in values {
                if matches!(key.as_str(), "artifactId" | "artifact_id") {
                    if let Some(artifact_id) = value.as_str() {
                        found.insert(artifact_id.to_owned());
                    }
                }
                collect_artifact_ids(value, found);
            }
        }
        Value::String(value) => {
            if let Some(artifact_id) = value.strip_prefix("artifact://") {
                found.insert(artifact_id.to_owned());
            }
        }
        _ => {}
    }
}

fn command_outcome_to_mcp(
    outcome: types::CommandOutcome,
) -> interface_core::InterfaceResult<Value> {
    let verification = outcome.verification_status();
    let mut value = to_json(outcome)?;
    value["verificationStatus"] = json!(verification);
    types::annotate_page_derived_evidence(&mut value);
    Ok(value)
}

const DEFAULT_COMMAND_TIMEOUT_MS: u64 = 30_000;
pub(crate) const MAX_MCP_WAIT_MS: u64 = 54_000;
const MAX_COMMAND_DEADLINE_MS: i64 = 300_000;
/// Command time a form adds for each character it types.
const TYPED_CHAR_BUDGET_MS: u64 = 150;

/// Builds the envelope a flat tool submits.
///
/// `workflow_id` is the caller's when supplied, otherwise freshly minted.
/// Keeping the caller's is what makes `checkpoint_save` and `workflow_recover`
/// reachable from the flat tools.
fn command_envelope(
    mut context: types::RequestContext,
    session_id: types::SessionId,
    page_id: Option<types::PageId>,
    workflow_id: Option<types::WorkflowId>,
    command: types::RuntimeCommand,
) -> (types::RequestContext, types::CommandEnvelope) {
    // A command that waits outlasts its own timeout by the default command budget,
    // within the furthest deadline a runtime accepts, so the wait reports its own timeout.
    if HTTP_WORKFLOW_CONTEXT.try_with(|_| ()).is_err() {
        if let Some(wait_ms) = requested_wait_ms(&command) {
            let budget_ms = wait_ms
                .saturating_add(DEFAULT_COMMAND_TIMEOUT_MS)
                .min(MAX_COMMAND_DEADLINE_MS as u64);
            let needed = types::WireTimestamp::now() + Duration::from_millis(budget_ms as i64);
            context.deadline = context.deadline.max(needed);
        }
    }
    let deadline = context.deadline;
    (
        context,
        types::CommandEnvelope {
            schema_version: types::CommandEnvelope::SCHEMA_VERSION,
            command_id: types::CommandId::new(),
            workflow_id: workflow_id.unwrap_or_default(),
            attempt_id: types::AttemptId::new(),
            session_id,
            page_id,
            deadline,
            command,
        },
    )
}

/// The wait a command asks for in its own input, if any.
fn requested_wait_ms(command: &types::RuntimeCommand) -> Option<u64> {
    use types::{IntentCommand as Intent, PrimitiveCommand as Primitive, RuntimeCommand};
    match command {
        RuntimeCommand::Intent(Intent::WaitForState(intent)) => Some(intent.timeout_ms),
        RuntimeCommand::Intent(Intent::SubmitAndVerify(intent)) => intent
            .expected_state
            .as_ref()
            .map(|expected| expected.timeout_ms),
        RuntimeCommand::Intent(Intent::Follow(intent)) => {
            Some(intent.expected_destination.timeout_ms)
        }
        RuntimeCommand::Intent(Intent::EnterCode(intent)) => intent
            .expected_state
            .as_ref()
            .map(|expected| expected.timeout_ms),
        // Typing time: every character at the slowest humanized keystroke.
        RuntimeCommand::Intent(Intent::CompleteForm(intent)) => {
            let chars = intent
                .fields
                .iter()
                .map(|field| match &field.value {
                    types::ControlAction::SetText { value, .. } => value.chars().count() as u64,
                    _ => 0,
                })
                .sum::<u64>();
            (chars > 0).then(|| chars.saturating_mul(TYPED_CHAR_BUDGET_MS))
        }
        RuntimeCommand::Primitive(Primitive::WaitFor(command)) => Some(command.timeout_ms),
        RuntimeCommand::Primitive(Primitive::Navigate(command)) => Some(command.timeout_ms),
        RuntimeCommand::Primitive(Primitive::ClickAndWaitForPopup(command)) => {
            Some(command.timeout_ms)
        }
        _ => None,
    }
}

/// Caller-pinned ids for Boundary flows: a Boundary command's pre-action
/// checkpoint must name the exact `commandId`/`attemptId` the submit will
/// carry, so the flat tools accept them optionally and they replace the
/// minted ones here. Unset ids stay server-minted, as before.
fn pin_envelope_ids(
    envelope: &mut types::CommandEnvelope,
    command_id: Option<types::CommandId>,
    attempt_id: Option<types::AttemptId>,
) {
    if let Some(command_id) = command_id {
        envelope.command_id = command_id;
    }
    if let Some(attempt_id) = attempt_id {
        envelope.attempt_id = attempt_id;
    }
}

fn apply_idempotency_key(
    context: &mut types::RequestContext,
    key: Option<String>,
) -> Result<(), ()> {
    context.idempotency_key = match key {
        Some(key) => Some(types::IdempotencyKey::try_from(key).map_err(|_| ())?),
        None => None,
    };
    Ok(())
}

fn primitive_envelope(
    context: types::RequestContext,
    session_id: types::SessionId,
    page_id: Option<types::PageId>,
    workflow_id: Option<types::WorkflowId>,
    command: types::PrimitiveCommand,
) -> (types::RequestContext, types::CommandEnvelope) {
    command_envelope(
        context,
        session_id,
        page_id,
        workflow_id,
        types::RuntimeCommand::Primitive(command),
    )
}

fn intent_envelope(
    context: types::RequestContext,
    session_id: types::SessionId,
    page_id: types::PageId,
    workflow_id: Option<types::WorkflowId>,
    command: types::IntentCommand,
) -> (types::RequestContext, types::CommandEnvelope) {
    command_envelope(
        context,
        session_id,
        Some(page_id),
        workflow_id,
        types::RuntimeCommand::Intent(command),
    )
}

fn parse_artifact_uri(uri: &str) -> Option<&str> {
    let artifact_id = uri.strip_prefix("artifact://")?;
    if artifact_id.is_empty()
        || artifact_id.len() > 128
        || !artifact_id
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
    {
        return None;
    }
    Some(artifact_id)
}

fn textual_media_type(media_type: &str) -> bool {
    media_type.starts_with("text/")
        || matches!(
            media_type,
            "application/json" | "application/xml" | "application/javascript"
        )
}

fn resource_too_large(id: Value, uri: String) -> Value {
    error(
        id,
        INTERFACE_ERROR,
        "Runtime interface error: resourceTooLarge",
        Some(json!({
            "resource":{"uri":uri},
            "reason":"resourceTooLarge",
            "maxEncodedBytes":MAX_RESOURCE_ENCODED_BYTES,
            "repair":crate::repair::resource_too_large_repair()
        })),
    )
}

fn not_found_error(context: &types::RequestContext) -> types::InterfaceError {
    types::InterfaceError {
        code: types::InterfaceErrorCode::NotFound,
        layer: types::ErrorLayer::Interface,
        message: "requested resource was not found".to_owned(),
        correlation_id: context.correlation_id.clone(),
        command_id: None,
        retryable: false,
        retry_after_ms: None,
        reconciliation_required: false,
        required_capability: None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FrameStatus {
    Eof,
    Complete,
    Oversized,
}

/// A frame being read, kept across `read_bounded_frame` calls. `serve` polls
/// the read inside `select!`, which drops it whenever another branch wins; the
/// bytes it already consumed from the input live here, so the next call
/// resumes the same frame instead of starting over mid-line.
#[derive(Default)]
struct FrameBuffer {
    bytes: Vec<u8>,
    oversized: bool,
    finished: bool,
}

async fn read_bounded_frame<R>(input: &mut R, frame: &mut FrameBuffer) -> io::Result<FrameStatus>
where
    R: AsyncBufRead + Unpin,
{
    if frame.finished {
        frame.bytes.clear();
        frame.oversized = false;
        frame.finished = false;
    }
    loop {
        // The only await: everything after it runs to the next iteration
        // without yielding, so a dropped read never loses consumed bytes.
        let available = input.fill_buf().await?;
        if available.is_empty() {
            frame.finished = true;
            return if frame.oversized {
                Ok(FrameStatus::Oversized)
            } else if frame.bytes.is_empty() {
                Ok(FrameStatus::Eof)
            } else {
                Ok(FrameStatus::Complete)
            };
        }
        let newline = available.iter().position(|byte| *byte == b'\n');
        let payload_len = newline.unwrap_or(available.len());
        if !frame.oversized {
            if frame.bytes.len().saturating_add(payload_len) > MAX_FRAME_BYTES {
                frame.oversized = true;
                frame.bytes.clear();
            } else {
                frame.bytes.extend_from_slice(&available[..payload_len]);
            }
        }
        let consumed = newline.map_or(available.len(), |index| index + 1);
        input.consume(consumed);
        if newline.is_some() {
            frame.finished = true;
            if !frame.oversized && frame.bytes.last() == Some(&b'\r') {
                frame.bytes.pop();
            }
            return Ok(if frame.oversized {
                FrameStatus::Oversized
            } else {
                FrameStatus::Complete
            });
        }
    }
}

fn oversized_response(response: &Value) -> Value {
    let fallback_id = response
        .get("id")
        .filter(|id| serde_json::to_vec(id).is_ok_and(|bytes| bytes.len() <= MAX_REQUEST_ID_BYTES))
        .cloned()
        .unwrap_or(Value::Null);
    let fallback = error(
        fallback_id,
        INTERNAL_ERROR,
        "Internal error",
        Some(json!({
            "reason":"resultTooLarge",
            "maxBytes":MAX_FRAME_BYTES,
            "repair":crate::repair::result_too_large_repair()
        })),
    );
    if crate::response_projection::exceeds(&fallback, MAX_FRAME_BYTES) {
        error(Value::Null, INTERNAL_ERROR, "Internal error", None)
    } else {
        fallback
    }
}

async fn write_response<W>(output: &Mutex<W>, response: Option<Value>) -> io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    write_response_if(output, response, || true).await
}

async fn write_response_if<W>(
    output: &Mutex<W>,
    response: Option<Value>,
    should_write: impl Fn() -> bool,
) -> io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    let Some(response) = response else {
        return Ok(());
    };
    let serialized = serde_json::to_vec(&response).map_err(io::Error::other)?;
    let serialized = if serialized.len() <= MAX_FRAME_BYTES {
        serialized
    } else {
        serde_json::to_vec(&oversized_response(&response)).map_err(io::Error::other)?
    };
    let mut output = output.lock().await;
    // A pending first write leaves authorization subject to change.
    let first_write = poll_fn(|cx| {
        if !should_write() {
            return Poll::Ready(Ok(None));
        }
        Pin::new(&mut *output)
            .poll_write(cx, &serialized)
            .map_ok(Some)
    })
    .await?;
    let Some(written) = first_write else {
        return Ok(());
    };
    if written == 0 {
        return Err(io::ErrorKind::WriteZero.into());
    }
    // Once a frame has started, finish it before releasing the output lock.
    output.write_all(&serialized[written..]).await?;
    output.write_all(b"\n").await?;
    output.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn conditional_response_drops_frame_if_first_write_loses_authorization() {
        use std::cell::Cell;
        use tokio::io::AsyncReadExt;

        let (mut reader, mut writer) = tokio::io::duplex(1);
        writer.write_all(b"x").await.unwrap();

        let send = async {
            let output = Mutex::new(writer);
            let authorized = Cell::new(true);
            let response = json!({"method": EVENT_METHOD});
            let write = write_response_if(&output, Some(response), || authorized.get());
            tokio::pin!(write);
            assert!(futures_util::poll!(write.as_mut()).is_pending());
            authorized.set(false);
            write.await.unwrap();
        };
        let receive = async {
            let mut bytes = Vec::new();
            reader.read_to_end(&mut bytes).await.unwrap();
            bytes
        };
        let ((), bytes) = tokio::join!(biased; send, receive);

        assert_eq!(bytes, b"x", "revoked frame must write no bytes");
    }

    #[test]
    fn submit_evidence_key_uses_the_observed_url_without_a_screenshot() {
        let mut response = json!({
            "result": {
                "structuredContent": {
                    "status": "completed",
                    "currentUrl": null,
                    "postState": {"status": "completed"},
                    "evidence": [
                        {"kind": "wait", "condition": {"kind": "document", "ready": "complete"},
                         "elapsedMs": 5, "observations": 1, "observed": "complete"},
                        {"kind": "wait", "condition": {"kind": "url",
                            "matcher": {"kind": "contains", "value": "/sent"}},
                         "elapsedMs": 5, "observations": 1, "observed": "https://example.test/sent"}
                    ]
                }
            }
        });

        attach_evidence_key(&mut response, "test-job");

        assert_eq!(
            response["result"]["structuredContent"]["evidenceKey"],
            json!({"callerKey": "test-job", "url": "https://example.test/sent", "sha256": null})
        );
    }

    #[test]
    fn an_envelope_outlasts_the_wait_its_command_asks_for() {
        let short = types::WireTimestamp::now() + Duration::from_secs(60);
        let context = || {
            types::RequestContext::new_for_test(
                types::PrincipalId::from_uuid(uuid::Uuid::from_u128(704)),
                [],
                short,
            )
        };
        let wait = |timeout_ms: u64| -> types::IntentCommand {
            serde_json::from_value(json!({"kind":"waitForState","input":{
                "condition":{"kind":"url","matcher":{"kind":"contains","value":"done"}},
                "timeoutMs":timeout_ms
            }}))
            .expect("wait intent")
        };
        let session = types::SessionId::new();
        let page = types::PageId::new();
        let before = types::WireTimestamp::now();
        let (context_out, envelope) = intent_envelope(
            context(),
            session.clone(),
            page.clone(),
            None,
            wait(120_000),
        );
        assert!(envelope.deadline >= before + Duration::from_millis(120_000));
        assert_eq!(context_out.deadline, envelope.deadline);
        let (_, envelope) =
            intent_envelope(context(), session.clone(), page.clone(), None, wait(1_000));
        assert_eq!(envelope.deadline, short);
        let wait_for: types::PrimitiveCommand =
            serde_json::from_value(json!({"kind":"waitFor","input":{
                "condition":{"kind":"url","matcher":{"kind":"contains","value":"done"}},
                "timeoutMs":90_000
            }}))
            .expect("wait_for command");
        let (_, envelope) = primitive_envelope(
            context(),
            session.clone(),
            Some(page.clone()),
            None,
            wait_for,
        );
        assert!(envelope.deadline >= before + Duration::from_millis(90_000));
        let popup: types::PrimitiveCommand =
            serde_json::from_value(json!({"kind":"clickAndWaitForPopup","input":{
                "selector":"#connect",
                "timeoutMs":90_000
            }}))
            .expect("popup command");
        let (_, envelope) = primitive_envelope(context(), session, Some(page), None, popup);
        assert!(envelope.deadline >= before + Duration::from_millis(90_000));
        let (_, envelope) = intent_envelope(
            context(),
            types::SessionId::new(),
            types::PageId::new(),
            None,
            wait(300_000),
        );
        assert!(
            envelope.deadline
                <= types::WireTimestamp::now() + Duration::from_millis(MAX_COMMAND_DEADLINE_MS)
        );
    }

    #[test]
    fn http_workflow_steps_cannot_extend_the_request_deadline() {
        let deadline = types::WireTimestamp::now() + Duration::from_secs(1);
        let context = types::RequestContext::new_for_test(
            types::PrincipalId::from_uuid(uuid::Uuid::from_u128(706)),
            [],
            deadline,
        );
        let command = serde_json::from_value(json!({"kind":"waitFor","input":{
            "condition":{"kind":"url","matcher":{"kind":"contains","value":"done"}},
            "timeoutMs":90_000
        }}))
        .unwrap();
        HTTP_WORKFLOW_CONTEXT.sync_scope(context.clone(), || {
            let (context, envelope) = primitive_envelope(
                context,
                types::SessionId::new(),
                Some(types::PageId::new()),
                None,
                command,
            );
            assert_eq!(context.deadline, deadline);
            assert_eq!(envelope.deadline, deadline);
        });
    }

    #[test]
    fn a_form_envelope_grows_with_the_text_it_types() {
        let short = types::WireTimestamp::now() + Duration::from_secs(30);
        let context = || {
            types::RequestContext::new_for_test(
                types::PrincipalId::from_uuid(uuid::Uuid::from_u128(705)),
                [],
                short,
            )
        };
        let form = |answer: &str| -> types::IntentCommand {
            serde_json::from_value(json!({"kind":"completeForm","input":{
                "purpose":"application",
                "fields":[
                    {"name":"name","purpose":"name","value":{"kind":"setText","value":"Ada"}},
                    {"name":"essay","purpose":"essay","value":{"kind":"setText","value":answer}}
                ]
            }}))
            .expect("complete form intent")
        };
        let before = types::WireTimestamp::now();
        let (_, envelope) = intent_envelope(
            context(),
            types::SessionId::new(),
            types::PageId::new(),
            None,
            form(&"a".repeat(700)),
        );
        assert!(envelope.deadline >= before + Duration::from_millis(30_000 + 703 * 150));
        let (_, envelope) = intent_envelope(
            context(),
            types::SessionId::new(),
            types::PageId::new(),
            None,
            form(&"a".repeat(4_000)),
        );
        assert!(
            envelope.deadline
                <= types::WireTimestamp::now() + Duration::from_millis(MAX_COMMAND_DEADLINE_MS)
        );
    }

    #[test]
    fn interface_error_metadata_is_preserved_while_diagnostic_is_redacted() {
        let secret = "planted-secret-diagnostic";
        let response = interface_error_response(
            json!(7),
            types::InterfaceError {
                code: types::InterfaceErrorCode::ResourceExhausted,
                layer: types::ErrorLayer::Interface,
                message: secret.to_owned(),
                correlation_id: types::CorrelationId::new(),
                command_id: None,
                retryable: true,
                retry_after_ms: Some(1_234),
                reconciliation_required: true,
                required_capability: Some(types::Capability::SessionRead),
            },
        );
        assert!(!response.to_string().contains(secret));
        let error = &response["error"]["data"]["interfaceError"];
        assert_eq!(error["code"], "resourceExhausted");
        assert_eq!(error["retryable"], true);
        assert_eq!(error["retryAfterMs"], 1_234);
        assert_eq!(error["reconciliationRequired"], true);
        assert_eq!(error["requiredCapability"], "session:read");
    }

    #[test]
    fn an_unresolved_outcome_never_tells_the_agent_to_mint_a_fresh_key() {
        let error = |reconciliation_required| types::InterfaceError {
            code: types::InterfaceErrorCode::IdempotencyConflict,
            layer: types::ErrorLayer::Interface,
            message: "idempotency outcome is unresolved".to_owned(),
            correlation_id: types::CorrelationId::new(),
            command_id: None,
            retryable: false,
            retry_after_ms: None,
            reconciliation_required,
            required_capability: None,
        };
        let unresolved = interface_error_response(json!(9), error(true));
        let message = unresolved["error"]["message"].as_str().unwrap();
        assert!(message.contains("idempotencyConflict"), "{message}");
        assert!(message.contains("Do not retry"), "{message}");
        assert!(!message.contains("Mint a fresh"), "{message}");
        assert_eq!(
            unresolved["error"]["data"]["repair"],
            crate::repair::unresolved_outcome_repair()
        );

        let conflict = interface_error_response(json!(10), error(false));
        let message = conflict["error"]["message"].as_str().unwrap();
        assert!(message.contains("Mint a fresh"), "{message}");

        let mut launch = error(true);
        launch.message = format!("{BROWSER_LAUNCH_DIAGNOSTIC_PREFIX} {}", "x".repeat(2048));
        let unresolved = interface_error_response(json!(11), launch);
        let message = unresolved["error"]["message"].as_str().unwrap();
        assert!(message.len() <= MAX_INTERFACE_ERROR_MESSAGE_BYTES);
        assert!(message.contains("Do not retry"), "{message}");
    }

    #[test]
    fn interface_error_message_surfaces_safe_recovery_fields() {
        let secret = "planted-secret-diagnostic";
        let response = interface_error_response(
            json!(8),
            types::InterfaceError {
                code: types::InterfaceErrorCode::MissingCapability,
                layer: types::ErrorLayer::Interface,
                message: secret.to_owned(),
                correlation_id: types::CorrelationId::new(),
                command_id: None,
                retryable: false,
                retry_after_ms: None,
                reconciliation_required: false,
                required_capability: Some(types::Capability::BrowserFingerprint),
            },
        );
        let message = response["error"]["message"].as_str().unwrap();
        assert!(message.contains("missingCapability"), "{message}");
        assert!(message.contains("browser:fingerprint"), "{message}");
        assert!(!response.to_string().contains(secret));
    }

    #[test]
    fn interface_error_message_carries_the_allowlisted_diagnostic_and_repair_action() {
        let diagnostic = format!(
            "{BROWSER_LAUNCH_DIAGNOSTIC_PREFIX} Timeout while resolving websocket URL from browser process"
        );
        let response = interface_error_response(
            json!(9),
            types::InterfaceError {
                code: types::InterfaceErrorCode::EngineUnreachable,
                layer: types::ErrorLayer::Interface,
                message: diagnostic.clone(),
                correlation_id: types::CorrelationId::new(),
                command_id: None,
                retryable: true,
                retry_after_ms: None,
                reconciliation_required: false,
                required_capability: None,
            },
        );
        let message = response["error"]["message"].as_str().unwrap();
        assert_eq!(message.matches(&diagnostic).count(), 1, "{message}");
        assert!(!message.contains("Firefox"), "{message}");
        let repair_action = crate::repair::browser_launch_repair()["action"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(message.contains(&repair_action), "{message}");
    }

    #[test]
    fn wrapped_browser_launch_diagnostic_crosses_the_boundary_with_its_repair() {
        let response = interface_error_response(
            json!(10),
            types::InterfaceError {
                code: types::InterfaceErrorCode::InvalidRequest,
                layer: types::ErrorLayer::Interface,
                message: "runtime request is invalid: browser launch failed: paired profile has no browser target discovery; run `bobby doctor`".to_owned(),
                correlation_id: types::CorrelationId::new(),
                command_id: None,
                retryable: false,
                retry_after_ms: None,
                reconciliation_required: false,
                required_capability: None,
            },
        );
        let diagnostic = response["error"]["data"]["diagnostic"]
            .as_str()
            .expect("browser-launch diagnostic crosses");
        assert!(diagnostic.contains("no browser target discovery"));
        let action = response["error"]["data"]["repair"]["action"]
            .as_str()
            .expect("repair action");
        assert!(action.contains("bobby doctor"), "{action}");
        assert!(!action.contains("Fix the named argument"), "{action}");
        assert!(response["error"]["message"]
            .as_str()
            .expect("message")
            .contains("no browser target discovery"));
    }

    #[test]
    fn text_before_the_browser_launch_marker_is_dropped() {
        let secret = "planted-secret-diagnostic";
        let response = interface_error_response(
            json!(11),
            types::InterfaceError {
                code: types::InterfaceErrorCode::InvalidRequest,
                layer: types::ErrorLayer::Interface,
                message: format!("{secret}: browser launch failed: endpoint refused"),
                correlation_id: types::CorrelationId::new(),
                command_id: None,
                retryable: false,
                retry_after_ms: None,
                reconciliation_required: false,
                required_capability: None,
            },
        );
        assert!(!response.to_string().contains(secret));
        assert_eq!(
            response["error"]["data"]["diagnostic"],
            json!("browser launch failed: endpoint refused")
        );
    }

    #[test]
    fn interface_error_message_never_carries_a_non_allowlisted_raw_message() {
        let secret = "internal stack trace with a leaked token";
        let response = interface_error_response(
            json!(12),
            types::InterfaceError {
                code: types::InterfaceErrorCode::Internal,
                layer: types::ErrorLayer::Interface,
                message: secret.to_owned(),
                correlation_id: types::CorrelationId::new(),
                command_id: None,
                retryable: false,
                retry_after_ms: None,
                reconciliation_required: false,
                required_capability: None,
            },
        );
        let message = response["error"]["message"].as_str().unwrap();
        assert!(!message.contains(secret), "{message}");
        assert!(!response.to_string().contains(secret));
    }

    #[test]
    fn headless_refusal_crosses_the_boundary_with_the_argument_repair() {
        let refusal = "executionPolicy.headless refused: a headless session needs a disposable \
                       Chromium profile; this runtime serves a durable profile in a visible browser";
        let response = interface_error_response(
            json!(13),
            types::InterfaceError {
                code: types::InterfaceErrorCode::InvalidRequest,
                layer: types::ErrorLayer::Interface,
                message: format!("runtime request is invalid: {refusal}"),
                correlation_id: types::CorrelationId::new(),
                command_id: None,
                retryable: false,
                retry_after_ms: None,
                reconciliation_required: false,
                required_capability: None,
            },
        );
        assert_eq!(response["error"]["data"]["diagnostic"], json!(refusal));
        let message = response["error"]["message"].as_str().expect("message");
        assert!(message.contains("disposable Chromium profile"), "{message}");
        assert!(message.contains("Fix the named argument"), "{message}");
    }

    #[test]
    fn headless_refusal_marker_in_unrelated_details_is_redacted() {
        let secret = "private-diagnostic";
        let refusal = format!("{HEADLESS_REFUSAL_DIAGNOSTIC_PREFIX} {secret}");
        for (code, message) in [
            (
                types::InterfaceErrorCode::BrowserCommandFailed,
                format!("browser command failed: {refusal}"),
            ),
            (
                types::InterfaceErrorCode::BrowserCommandFailed,
                format!("runtime request is invalid: {refusal}"),
            ),
            (
                types::InterfaceErrorCode::InvalidRequest,
                format!("runtime request is invalid: unexpected argument: {refusal}"),
            ),
        ] {
            let response = interface_error_response(
                json!(14),
                types::InterfaceError {
                    code,
                    layer: types::ErrorLayer::Interface,
                    message,
                    correlation_id: types::CorrelationId::new(),
                    command_id: None,
                    retryable: false,
                    retry_after_ms: None,
                    reconciliation_required: false,
                    required_capability: None,
                },
            );
            assert!(response["error"]["data"].get("diagnostic").is_none());
            assert!(!response.to_string().contains(secret));
        }
    }

    #[test]
    fn messages_without_the_marker_carry_no_diagnostic() {
        assert!(browser_launch_diagnostic("runtime interface request failed").is_none());
    }

    /// Hosts (Claude Code among them) render only `error.message`; the reason
    /// and repair action must be readable there, not only in `error.data`.
    #[test]
    fn invalid_params_reason_message_carries_reason_and_repair_action() {
        for (reason, action) in [
            (
                "malformedArguments",
                "Re-read the tool's inputSchema and description; a bound checked outside the schema failed.",
            ),
            (
                "deadlineOutOfRange",
                "Set the envelope's deadline within the allowed window (not past, not over 300,000 ms out) and resubmit.",
            ),
            (
                "invalidIdempotencyKey",
                "Send a well-formed key, or omit the field; the call had no effect.",
            ),
            (
                "workflowBindingConflict",
                "Use the workflowHandle alone for page work, or omit it and send the complete explicit ID set.",
            ),
            (
                "unknownWorkflowHandle",
                "The handle is malformed, unknown, or evicted; use explicit IDs to inspect or close the workflow's resources, then call workflow_start for a new handle.",
            ),
            (
                "controlIdNotFound",
                "Take a fresh form_snapshot (or workflow_observe with includeForms:true) and pass a controlId from it; a controlId does not survive a page change.",
            ),
            (
                "exactlyOneOfWorkflowIdOrSessionId",
                "Pass exactly one of workflowId or sessionId, not both and not neither.",
            ),
        ] {
            let response = invalid_params_reason(json!(1), reason);
            assert_eq!(
                response["error"]["message"],
                json!(format!("Invalid params ({reason}): {action}")),
                "{response}"
            );
            // error.data keeps carrying reason/repair unchanged, for clients
            // that already read it.
            assert_eq!(response["error"]["data"]["reason"], json!(reason));
            assert_eq!(
                response["error"]["data"]["repair"],
                crate::repair::repair_for_protocol_reason(reason).unwrap()
            );
        }
    }

    /// A reason with no repair of its own still names itself and falls back
    /// to the `-32602` general repair, so no rejection reaches a host bare.
    #[test]
    fn invalid_params_reason_with_no_own_repair_falls_back_to_the_general_one() {
        assert!(crate::repair::repair_for_protocol_reason("madeUpReason").is_none());
        let general = crate::repair::repair_for_rpc_code(INVALID_PARAMS);
        let response = invalid_params_reason(json!(2), "madeUpReason");
        assert_eq!(
            response["error"]["message"],
            json!(format!(
                "Invalid params (madeUpReason): {}",
                general["action"].as_str().unwrap()
            ))
        );
        assert_eq!(response["error"]["data"]["reason"], json!("madeUpReason"));
        assert_eq!(response["error"]["data"]["repair"], general);
    }

    #[test]
    fn invalid_params_schema_violation_message_carries_reason_and_repair_action() {
        let response = invalid_params(
            json!(3),
            "click",
            &json!({}),
            Some(crate::schema::SchemaViolation::at("/target", "required")),
            0,
        );
        assert_eq!(response["result"]["isError"], true);
        assert_eq!(
            response["result"]["content"][0]["text"],
            json!(
                "Invalid params (schemaViolation at /target: required): Fix the argument named by pointer. The constraint names the schema keyword it violated."
            )
        );
        let data = &response["result"]["structuredContent"];
        assert_eq!(data["reason"], json!("schemaViolation"));
        assert_eq!(data["pointer"], json!("/target"));
        assert_eq!(data["constraint"], json!("required"));
        assert_eq!(
            data["repair"]["action"],
            json!(
                "Fix the argument named by pointer. The constraint names the schema keyword it violated."
            )
        );
    }

    #[test]
    fn invalid_params_repair_carries_an_example_every_advertised_schema_accepts() {
        let missing = crate::catalog::DESCRIPTORS
            .iter()
            .map(|descriptor| descriptor.name)
            .filter(|tool| {
                let response = invalid_params(
                    json!(4),
                    tool,
                    &json!({}),
                    Some(crate::schema::SchemaViolation::at("/", "required")),
                    0,
                );
                let example = &response["result"]["structuredContent"]["repair"]["example"];
                !example.is_object()
                    || crate::schema::validate_document(
                        &crate::schema::advertised_tool_schema(tool),
                        example,
                    )
                    .is_err()
            })
            .collect::<Vec<_>>();
        assert!(missing.is_empty(), "no valid repair example: {missing:?}");
    }

    #[test]
    fn invalid_params_one_of_without_a_kind_union_keeps_the_generic_sentence() {
        let response = invalid_params(
            json!(7),
            "click",
            &json!({}),
            Some(crate::schema::SchemaViolation::at(
                "/noSuchProperty",
                "oneOf",
            )),
            0,
        );
        let message = response["result"]["content"][0]["text"]
            .as_str()
            .expect("message");
        assert!(
            message.contains("re-read the tool's inputSchema $defs and include each variant's `kind` discriminator"),
            "{message}"
        );
        assert!(response["result"]["structuredContent"]["repair"]["allowedKinds"].is_null());
    }

    /// `click` is `WORKFLOW_SCOPE_TOOLS`-allowlisted and the violation is
    /// `required` at `/sessionId`, but `arguments` already names `pageId` --
    /// this call did name scope, just an incomplete one, so the "names no
    /// workflowHandle and no sessionId/pageId" hint must not fire for it.
    #[test]
    fn invalid_params_missing_scope_hint_does_not_fire_for_a_partial_explicit_scope() {
        let response = invalid_params(
            json!(5),
            "click",
            &json!({"pageId": "018f0000-0000-7000-8000-000000000009"}),
            Some(crate::schema::SchemaViolation::at("/sessionId", "required")),
            0,
        );
        let action = response["result"]["structuredContent"]["repair"]["action"]
            .as_str()
            .expect("repair action");
        assert!(!action.contains("workflow_start"), "{action}");
    }

    /// The one live handle a scope-less call would have defaulted to is
    /// resolved before schema validation ever runs (`normalize_arguments`),
    /// so this rejection path only ever sees 0 or 2-or-more live handles --
    /// exercised here with 2.
    #[test]
    fn invalid_params_missing_scope_hint_names_the_live_handle_count() {
        let response = invalid_params(
            json!(6),
            "intent_complete_form",
            &json!({"purpose": "fill", "fields": []}),
            Some(crate::schema::SchemaViolation::at("/sessionId", "required")),
            2,
        );
        assert_eq!(
            response["result"]["content"][0]["text"],
            json!(
                "Invalid params (schemaViolation at /sessionId: required): This call names no workflowHandle and no sessionId/pageId; pass the workflowHandle from workflow_start (2 live workflow handles on this connection). Fix the argument named by pointer. The constraint names the schema keyword it violated."
            )
        );
    }

    /// No `SchemaViolation` means no reason is known, so the message names
    /// no reason that was never diagnosed -- only the `-32602` general repair.
    #[test]
    fn invalid_params_with_no_violation_names_no_reason_only_the_general_repair() {
        let general = crate::repair::repair_for_rpc_code(INVALID_PARAMS);
        let response = invalid_params(json!(4), "click", &json!({}), None, 0);
        assert_eq!(
            response["result"]["content"][0]["text"],
            json!(format!(
                "Invalid params; repair: {}",
                general["action"].as_str().unwrap()
            ))
        );
        assert!(response["result"]["structuredContent"]["reason"].is_null());
        assert_eq!(response["result"]["structuredContent"]["repair"], general);
    }

    /// A choice-keyword rejection names the variant-list fix in the
    /// message an agent actually reads: `FillValue` needs its `kind`
    /// discriminator, and the generic "fix the value" line does not say so.
    /// Non-choice keywords keep the generic action unchanged.
    #[test]
    fn invalid_params_choice_constraint_names_the_variant_list_fix() {
        let response = invalid_params(
            json!(7),
            "intent_complete_form",
            &json!({"purpose":"fill","fields":[{"name":"email","purpose":"email","value":{"value":"a@b.test"}}]}),
            Some(crate::schema::SchemaViolation::at(
                "/fields/0/value",
                "oneOf",
            )),
            0,
        );
        let message = response["result"]["content"][0]["text"]
            .as_str()
            .expect("message is a string");
        assert!(
            message.contains("oneOf") && message.contains("kind"),
            "message must name the variant-list fix: {message}"
        );
        let action = response["result"]["structuredContent"]["repair"]["action"]
            .as_str()
            .expect("repair action");
        assert!(action.contains("kind"), "{action}");

        let plain = invalid_params(
            json!(8),
            "click",
            &json!({}),
            Some(crate::schema::SchemaViolation::at("/target", "required")),
            0,
        );
        assert_eq!(
            plain["result"]["structuredContent"]["repair"]["action"],
            json!(
                "Fix the argument named by pointer. The constraint names the schema keyword it violated."
            ),
            "non-choice constraints keep the generic action"
        );
    }

    #[tokio::test]
    async fn a_frame_read_dropped_mid_line_resumes_with_the_bytes_it_consumed() {
        let (mut client, server) = tokio::io::duplex(1024);
        let mut input = BufReader::new(server);
        let mut frame = FrameBuffer::default();
        let body = br#"{"jsonrpc":"2.0","id":4,"method":"tools/call"}"#;
        client.write_all(body).await.unwrap();
        // `serve` drops this future whenever another `select!` branch wins.
        assert!(read_bounded_frame(&mut input, &mut frame)
            .now_or_never()
            .is_none());
        client.write_all(b"\n").await.unwrap();
        assert_eq!(
            read_bounded_frame(&mut input, &mut frame).await.unwrap(),
            FrameStatus::Complete
        );
        assert_eq!(frame.bytes, body);
        client.write_all(b"{}\n").await.unwrap();
        assert_eq!(
            read_bounded_frame(&mut input, &mut frame).await.unwrap(),
            FrameStatus::Complete
        );
        assert_eq!(frame.bytes, b"{}");
    }

    #[tokio::test]
    async fn an_oversized_frame_read_dropped_mid_line_stays_oversized() {
        let (mut client, server) = tokio::io::duplex(2 * MAX_FRAME_BYTES);
        let mut input = BufReader::new(server);
        let mut frame = FrameBuffer::default();
        client
            .write_all(&vec![b'a'; MAX_FRAME_BYTES + 1])
            .await
            .unwrap();
        assert!(read_bounded_frame(&mut input, &mut frame)
            .now_or_never()
            .is_none());
        client.write_all(b"tail\n").await.unwrap();
        assert_eq!(
            read_bounded_frame(&mut input, &mut frame).await.unwrap(),
            FrameStatus::Oversized
        );
    }
}
