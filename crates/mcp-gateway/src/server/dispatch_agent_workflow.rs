//! Retained agent-workflow lifecycle orchestration.
//!
//! The detached supervisor owns every fallible future after a setup slot is
//! reserved. The request handler receives ownership only of a setup-ready
//! reservation; cleanup remains armed until publication and supervisor disarm
//! are one registry-mutex decision.

use super::*;
use crate::workflow_handles::{WorkflowBinding, WorkflowHandleReservation};
use sdk_core::workflow::{WorkflowService, WorkflowSetupFailure};
use std::future::Future;
use tokio::sync::oneshot;

const CLEANUP_DEADLINE_SECONDS: i64 = 30;
const DEFAULT_WORKFLOW_OBSERVE_MAX_NODES: u32 = 256;
const COMPACT_POST_STATE_MAX_NODES: u32 = 48;
const DEFAULT_WORKFLOW_OBSERVE_MAX_CONTROLS: u32 = 128;

fn project_observation_outcome(mut outcome: Value, detail: EvidenceDetail) -> Value {
    if detail == EvidenceDetail::Full || outcome["status"] != "completed" {
        return outcome;
    }
    if let Some(evidence) = outcome.get_mut("evidence").and_then(Value::as_array_mut) {
        evidence.retain(|item| item.get("kind").and_then(Value::as_str) != Some("executionPath"));
    }
    outcome
}

/// [`Server::live_workflow_observation`]'s result: the compact outcome
/// object (`status`/`source`/`sessionId`/`pageId`/`workflowId`/
/// `retainedAnswer`/`observationOutcome`/`formSnapshot`/`workflowHandle`),
/// plus the pieces `dispatch_workflow_observe` still layers a caller-scoped
/// `formSnapshot` on top of afterward.
struct LiveObservation {
    status: String,
    active_page_id: types::PageId,
    outcome: Value,
}

fn apply_post_state(
    outcome: &mut Value,
    observation: sdk_core::workflow::PostActionObservation<LiveObservation, types::InterfaceError>,
) {
    match observation {
        sdk_core::workflow::PostActionObservation::Available(live)
            if live.outcome["status"] != "completed" =>
        {
            outcome["postStateStatus"] = json!({"status":"unavailable","code":"observationIncomplete","reconciliationRequired":false});
        }
        sdk_core::workflow::PostActionObservation::Available(live) => {
            outcome["postState"] = live.outcome;
            outcome["postStateStatus"] = json!({"status":"available"});
        }
        sdk_core::workflow::PostActionObservation::Unavailable(error) => {
            // Publish bounded codes; raw diagnostics may contain page values.
            outcome["postStateStatus"] = json!({"status":"unavailable","code":error.code,"reconciliationRequired":error.reconciliation_required});
        }
        sdk_core::workflow::PostActionObservation::NotRequested => {
            outcome["postStateStatus"] = json!({"status":"notRequested"});
        }
    }
}

/// The capability handle plus the connection's session record, so every
/// workflow cleanup also drops the session it deleted from the record.
#[derive(Clone)]
struct CleanupHandle {
    capability: CapabilityHandle,
    sessions: Arc<connection_sessions::ConnectionSessions>,
}

#[cfg(test)]
impl CleanupHandle {
    fn untracked(capability: CapabilityHandle) -> Self {
        Self {
            capability,
            sessions: Arc::default(),
        }
    }
}

#[derive(Clone, Debug)]
struct CleanupResult {
    page_closed: bool,
    session_deleted: bool,
    error_code: Option<String>,
}

impl CleanupResult {
    fn conservative(code: &str) -> Self {
        Self {
            page_closed: false,
            session_deleted: false,
            error_code: Some(code.to_owned()),
        }
    }

    fn succeeded(&self) -> bool {
        self.session_deleted
    }
}

struct SetupReady {
    reservation: WorkflowHandleReservation,
    session: types::SessionState,
    page: types::PageState,
    navigation_outcome: Option<types::CommandOutcome>,
    disposition: oneshot::Sender<SupervisorDisposition>,
}

enum SetupMessage {
    Ready(SetupReady),
    Failed(types::InterfaceError),
    Terminal {
        failure: WorkflowStartFailure,
        response_ack: oneshot::Sender<()>,
    },
}

enum SupervisorDisposition {
    Cleanup {
        reply: oneshot::Sender<CleanupReply>,
    },
    CommitPending {
        published: oneshot::Receiver<()>,
        cleanup_reply: oneshot::Sender<CleanupReply>,
    },
}

struct CleanupReply {
    result: CleanupResult,
    response_ack: oneshot::Sender<()>,
}

struct CleanupResponseGuard {
    result: CleanupResult,
    response_ack: Option<oneshot::Sender<()>>,
}

impl CleanupResponseGuard {
    fn supervised(reply: CleanupReply) -> Self {
        Self {
            result: reply.result,
            response_ack: Some(reply.response_ack),
        }
    }

    fn conservative(code: &str) -> Self {
        Self {
            result: CleanupResult::conservative(code),
            response_ack: None,
        }
    }

    fn result(&self) -> &CleanupResult {
        &self.result
    }

    async fn acknowledge_after(mut self, response: impl Future<Output = Value>) -> Value {
        let response = response.await;
        if let Some(response_ack) = self.response_ack.take() {
            let _ = response_ack.send(());
        }
        response
    }
}

#[derive(Clone)]
struct WorkflowStartFailure {
    reason: &'static str,
    session: types::SessionState,
    page: Option<types::PageState>,
    workflow_id: types::WorkflowId,
    navigation_outcome: Option<types::CommandOutcome>,
    cleanup: CleanupResult,
    /// The underlying error that drove the failure (`code: message`), so an
    /// opaque `pageOpenFailed` never reaches an agent without its cause.
    detail: Option<String>,
}

impl Server {
    pub(super) async fn dispatch_agent_workflow(
        &self,
        id: Value,
        call: ToolCall,
        context: types::RequestContext,
        handle: Option<&str>,
        defaulted_handle: Option<&str>,
        probe: Option<&tool_call_journal::ToolCallProbe>,
    ) -> Value {
        match call.name.as_str() {
            "workflow_start" => {
                self.dispatch_workflow_start(id, call.arguments, context)
                    .await
            }
            "workflow_observe" => {
                self.dispatch_workflow_observe(
                    id,
                    call.arguments,
                    context,
                    handle,
                    defaulted_handle,
                    probe,
                )
                .await
            }
            "workflow_run" => self.dispatch_workflow_run(id, call.arguments).await,
            "workflow_save" => self.dispatch_workflow_save(id, call.arguments).await,
            _ => unreachable!("dispatch_agent_workflow received a tool it does not own"),
        }
    }

    async fn dispatch_workflow_observe(
        &self,
        id: Value,
        arguments: Value,
        context: types::RequestContext,
        handle: Option<&str>,
        defaulted_handle: Option<&str>,
        probe: Option<&tool_call_journal::ToolCallProbe>,
    ) -> Value {
        let input: WorkflowObserveArgs = match bounded_parse(arguments) {
            Ok(input) => input,
            Err(()) => return invalid_params_reason(id, "malformedArguments"),
        };
        if !input.goal_within_scalar_bound() {
            return invalid_params_reason(id, "malformedArguments");
        }
        let evidence_detail = input.evidence_detail.unwrap_or(EvidenceDetail::Compact);

        let session_id = input.session_id.clone();
        let page_id = input.page_id.clone();
        let workflow_id = input.workflow_id.clone();
        let max_nodes = input
            .max_nodes
            .unwrap_or(DEFAULT_WORKFLOW_OBSERVE_MAX_NODES);
        let max_controls = input
            .max_controls
            .unwrap_or(DEFAULT_WORKFLOW_OBSERVE_MAX_CONTROLS);

        if input.include_forms {
            if let Err(error) = self
                .authorization
                .require_capability(&context, types::Capability::PageRead)
            {
                return interface_error_response(id, error);
            }
        }

        if let Some(goal) = input.goal.filter(|goal| !goal.is_empty()) {
            if context.capabilities.contains(types::Capability::PageRead)
                && context
                    .capabilities
                    .contains(types::Capability::ContextRead)
            {
                let answer = match self
                    .runtime
                    .context_ask(context.clone(), session_id.clone(), page_id.clone(), goal)
                    .await
                {
                    Ok(answer) => answer,
                    Err(error) => return interface_error_response(id, error),
                };
                if let Some(probe) = probe {
                    probe.memory_lookup(answer.is_some());
                }
                if let Some(answer) = answer {
                    let form_snapshot = if input.include_forms {
                        match self
                            .runtime
                            .form_snapshot(
                                context,
                                session_id.clone(),
                                page_id.clone(),
                                Some(max_controls),
                            )
                            .await
                        {
                            Ok(snapshot) => Some(snapshot),
                            Err(error) => return interface_error_response(id, error),
                        }
                    } else {
                        None
                    };
                    let mut outcome = json!({
                        "status":"completed",
                        "source":"retained",
                        "sessionId":session_id,
                        "pageId":page_id,
                        "workflowId":workflow_id,
                        "retainedAnswer":answer,
                        "observationOutcome":Value::Null,
                        "formSnapshot":form_snapshot,
                    });
                    if let Some(handle) = handle {
                        outcome["workflowHandle"] = json!(handle);
                    }
                    return self
                        .workflow_observe_success(id, outcome, defaulted_handle)
                        .await;
                }
            }
        }

        let live = match self
            .live_workflow_observation(
                context.clone(),
                session_id.clone(),
                page_id,
                workflow_id,
                handle,
                max_nodes,
                input.target,
                evidence_detail,
            )
            .await
        {
            Ok(live) => live,
            Err(error) => return interface_error_response(id, error),
        };
        let form_snapshot = if live.status == "completed" && input.include_forms {
            match self
                .runtime
                .form_snapshot(
                    context,
                    session_id.clone(),
                    live.active_page_id.clone(),
                    Some(max_controls),
                )
                .await
            {
                Ok(snapshot) => Some(snapshot),
                Err(error) => return interface_error_response(id, error),
            }
        } else {
            None
        };

        let mut outcome = live.outcome;
        outcome["formSnapshot"] = json!(form_snapshot);
        self.workflow_observe_success(id, outcome, defaulted_handle)
            .await
    }

    /// The compact observation an `AccessibilitySnapshot` against a handle's
    /// current page produces -- the same live path `dispatch_workflow_observe`
    /// runs when the caller supplies no `goal`. Shared with
    /// [`Server::attach_post_state`], so a mutating action's `postState` and a
    /// caller's next `workflow_observe` are built by one function.
    #[allow(clippy::too_many_arguments)]
    async fn live_workflow_observation(
        &self,
        context: types::RequestContext,
        session_id: types::SessionId,
        page_id: types::PageId,
        workflow_id: Option<types::WorkflowId>,
        handle: Option<&str>,
        max_nodes: u32,
        target: Option<types::TargetSpec>,
        evidence_detail: EvidenceDetail,
    ) -> interface_core::InterfaceResult<LiveObservation> {
        let dispatch_context = context.clone();
        let observation_outcome = WorkflowService::new(Arc::clone(&self.runtime))
            .observe_with(
                context.clone(),
                session_id.clone(),
                page_id.clone(),
                workflow_id.clone().unwrap_or_default(),
                max_nodes,
                target,
                |envelope| {
                    self.submit_envelope(dispatch_context, envelope, handle, "workflow_observe")
                },
            )
            .await?
            .outcome;
        let Some(status) = observation_outcome
            .get("status")
            .and_then(Value::as_str)
            .map(str::to_owned)
        else {
            return Err(workflow_internal_error(&context));
        };
        let active_page_id = handle
            .and_then(|handle| self.workflow_handles.resolve(handle).ok())
            .map(|binding| binding.page_id)
            .unwrap_or(page_id);
        let observation_outcome = project_observation_outcome(observation_outcome, evidence_detail);
        // Stamped here, not only in `workflow_observe_success`, so a mutating
        // action's `postState` (this same outcome, attached verbatim by
        // `attach_post_state`) carries it too: `postState` is page text,
        // same as a fresh `workflow_observe` would return for it.
        let mut outcome = json!({
            "status":status,
            "source":"live",
            "sessionId":session_id,
            "pageId":active_page_id,
            "workflowId":workflow_id,
            "retainedAnswer":Value::Null,
            "observationOutcome":observation_outcome,
            "formSnapshot":Value::Null,
            "pageDerived":true,
        });
        if let Some(handle) = handle {
            outcome["workflowHandle"] = json!(handle);
        }
        Ok(LiveObservation {
            status,
            active_page_id,
            outcome,
        })
    }

    /// Appends a viewport screenshot, at most
    /// [`artifact_store::image::COMPACT_MAX_EDGE`] px on its longest side, to
    /// a completed outcome when `requested` (or, unset, the server default)
    /// asks for one. A failed capture leaves the outcome as it was.
    pub(super) async fn attach_success_screenshot(
        &self,
        result: interface_core::InterfaceResult<Value>,
        context: types::RequestContext,
        session_id: types::SessionId,
        page_id: types::PageId,
        handle: Option<&str>,
        requested: Option<bool>,
    ) -> interface_core::InterfaceResult<Value> {
        let mut outcome = result?;
        if !requested.unwrap_or(self.success_screenshots) || outcome["status"] != "completed" {
            return Ok(outcome);
        }
        let workflow_id = outcome
            .get("workflowId")
            .cloned()
            .and_then(|value| serde_json::from_value::<types::WorkflowId>(value).ok());
        let context = types::RequestContext {
            idempotency_key: None,
            ..context
        };
        let (context, envelope) = primitive_envelope(
            context,
            session_id,
            Some(page_id),
            workflow_id,
            types::PrimitiveCommand::CaptureScreenshot(types::CaptureScreenshotCommand {
                mode: types::ScreenshotMode::Viewport,
                max_edge: Some(artifact_store::image::COMPACT_MAX_EDGE),
            }),
        );
        let Ok(shot) = self
            .submit_envelope(context, envelope, handle, "screenshot")
            .await
        else {
            return Ok(outcome);
        };
        if shot["status"] == "completed" {
            if let (Some(evidence), Some(captured)) = (
                outcome["evidence"].as_array_mut(),
                shot["evidence"].as_array(),
            ) {
                evidence.extend(
                    captured
                        .iter()
                        .filter(|item| item["kind"] == "screenshot")
                        .cloned(),
                );
            }
        }
        Ok(outcome)
    }

    /// Appends `postState` to a completed action or a landed follow/submit
    /// whose verification failed: the same compact
    /// observation `workflow_observe` would return for this handle's page
    /// right now, built by [`Server::live_workflow_observation`] with
    /// default bounds -- so the caller can skip the redundant re-observe.
    /// Other failed action outcomes are returned
    /// with `postStateStatus: notRequested`; observation failure adds only a
    /// bounded `unavailable` diagnostic. Optional state never changes action success.
    ///
    /// `workflowId` is read back from the action outcome, not threaded in
    /// by the caller: an omitted `workflowId` argument mints a fresh one
    /// inside `intent_envelope`/`primitive_envelope`, and only the outcome
    /// (`submit_envelope_once` echoes `envelope.workflow_id` onto it) ever
    /// names the one the action actually ran under.
    pub(super) async fn attach_post_state(
        &self,
        result: interface_core::InterfaceResult<Value>,
        context: types::RequestContext,
        session_id: types::SessionId,
        page_id: types::PageId,
        handle: Option<&str>,
    ) -> interface_core::InterfaceResult<Value> {
        self.attach_post_state_with_detail(
            result,
            context,
            session_id,
            page_id,
            handle,
            EvidenceDetail::Compact,
        )
        .await
    }

    pub(super) async fn attach_post_state_with_detail(
        &self,
        result: interface_core::InterfaceResult<Value>,
        context: types::RequestContext,
        session_id: types::SessionId,
        page_id: types::PageId,
        handle: Option<&str>,
        detail: EvidenceDetail,
    ) -> interface_core::InterfaceResult<Value> {
        let max_nodes = match detail {
            EvidenceDetail::Compact => COMPACT_POST_STATE_MAX_NODES,
            EvidenceDetail::Full => DEFAULT_WORKFLOW_OBSERVE_MAX_NODES,
        };
        let workflow_id = result
            .as_ref()
            .ok()
            .and_then(|outcome| outcome.get("workflowId"))
            .cloned()
            .and_then(|value| serde_json::from_value::<types::WorkflowId>(value).ok());
        // The action's idempotency key names the action; the observation is a
        // separate read and must not replay or conflict with it.
        let context = types::RequestContext {
            idempotency_key: None,
            ..context
        };
        let (mut outcome, observation) = WorkflowService::new(Arc::clone(&self.runtime))
            .post_action_report_with(
                result,
                |outcome| {
                    // A landed activation still needs a safe recovery read
                    // when its caller's expectation failed. Keep the failure
                    // and its evidence; this read never verifies or replays it.
                    outcome["status"] == "completed"
                        || (outcome["status"] == "failed"
                            && matches!(
                                outcome["error"]["code"].as_str(),
                                Some("verificationFailed" | "confirmedOutsideExpectedState")
                            )
                            && outcome["evidence"].as_array().is_some_and(|evidence| {
                                evidence.iter().any(|item| {
                                    item["kind"] == "intentExecution"
                                        && matches!(
                                            item["record"]["intentKind"].as_str(),
                                            Some("submitAndVerify" | "follow")
                                        )
                                        && matches!(
                                            item["record"]["verification"].as_str(),
                                            Some("verifyFailed" | "dialogOpened")
                                        )
                                })
                            }))
                },
                || {
                    self.live_workflow_observation(
                        context,
                        session_id,
                        page_id,
                        workflow_id,
                        handle,
                        max_nodes,
                        None,
                        detail,
                    )
                },
            )
            .await?;
        apply_post_state(&mut outcome, observation);
        Ok(outcome)
    }

    async fn workflow_observe_success(
        &self,
        id: Value,
        mut value: Value,
        defaulted_handle: Option<&str>,
    ) -> Value {
        let is_error = value.get("status").and_then(Value::as_str) != Some("completed");
        // Every `workflow_observe` result carries text read from the page
        // (node names/labels, form values); the catalog marks it page-derived.
        value["pageDerived"] = json!(true);
        let mut response = if let Some(handle) = defaulted_handle {
            push_evidence(&mut value, workflow_handle_defaulted_evidence(handle));
            self.tool_success(id, value).await
        } else {
            self.tool_success(id, value).await
        };
        if let Some(result) = response.get_mut("result").and_then(Value::as_object_mut) {
            result.insert("isError".to_owned(), json!(is_error));
        }
        response
    }

    /// Only replace the fixture we opened. Other sessions belong to the caller.
    pub(super) async fn seed_eval_fixture(&self, fixture: &mut Option<EvalFixture>) {
        if !self.eval_fixture {
            return;
        }
        let mut job_id = None;
        if let Some(previous) = fixture {
            if !connection_sessions::delete_session_quietly(
                &self.runtime,
                &self.handle,
                previous.session_id.clone(),
            )
            .await
            {
                return;
            }
            self.sessions.forget(&previous.session_id);
            job_id = previous.job_id.take();
            *fixture = None;
        }
        let context = self.request_context();
        let has_control = context
            .capabilities
            .contains(types::Capability::BrowserMutate);
        let vision_assist = context
            .capabilities
            .contains(types::Capability::VisionAssist)
            && self.runtime.runtime_info(context).await.is_ok_and(|info| {
                info.capabilities
                    .iter()
                    .any(|name| name == "vision-provider")
            });
        let mut arguments = json!({
            "profile":"eval-fixture",
            "executionPolicy":{"visionAssist":vision_assist}
        });
        if has_control {
            arguments["url"] = json!(format!(
                "data:text/html,<button>{EVAL_FIXTURE_CONTROL}</button>"
            ));
        }
        let response = self
            .call_tool(
                json!("eval-fixture"),
                json!({"name":"workflow_start","arguments":arguments}),
                None,
                None,
            )
            .await;
        let outcome = &response["result"]["structuredContent"];
        if outcome["status"] != "completed" {
            tracing::warn!("mcp eval fixture workflow_start failed");
            return;
        }
        let Ok(session_id) = serde_json::from_value(outcome["sessionId"].clone()) else {
            tracing::warn!("mcp eval fixture did not return a session ID");
            return;
        };
        if job_id.is_none() && self.tool_available("job_submit") {
            let response = self
                .call_tool(
                    json!("eval-fixture-job"),
                    json!({"name":"job_submit","arguments":{"name":"echo","payload":{}}}),
                    None,
                    None,
                )
                .await;
            job_id = response["result"]["structuredContent"]["jobId"]
                .as_str()
                .map(str::to_owned);
        }
        *fixture = Some(EvalFixture {
            session_id,
            job_id,
            has_control,
        });
    }

    async fn dispatch_workflow_start(
        &self,
        id: Value,
        arguments: Value,
        context: types::RequestContext,
    ) -> Value {
        let input: WorkflowStartArgs = match bounded_parse(arguments) {
            Ok(input) => input,
            Err(()) => return invalid_params_reason(id, "malformedArguments"),
        };
        if input.profile.trim().is_empty()
            || input.profile.len() > 128
            || input.proxy.as_ref().is_some_and(|proxy| proxy.len() > 2048)
        {
            return invalid_params_reason(id, "malformedArguments");
        }
        if input.url.is_some() {
            if let Err(error) = self
                .authorization
                .require_capability(&context, types::Capability::BrowserMutate)
            {
                return interface_error_response(id, error);
            }
        }

        let sessions = match self.runtime.list_sessions(context.clone()).await {
            Ok(sessions) => sessions,
            Err(error) => return interface_error_response(id, error),
        };
        self.workflow_handles.reconcile_sessions(&sessions);

        let reservation = match self.workflow_handles.reserve() {
            Ok(reservation) => reservation,
            Err(WorkflowHandleError::CapacityExhausted) => {
                return interface_error_response(id, workflow_capacity_error(&context))
            }
            Err(_) => return interface_error_response(id, workflow_internal_error(&context)),
        };
        let workflow_id = types::WorkflowId::new();
        let handle = reservation.handle().to_owned();
        let runtime = Arc::clone(&self.runtime);
        let capability_handle = CleanupHandle {
            capability: self.handle.clone(),
            sessions: Arc::clone(&self.sessions),
        };
        let supervisor_runtime = Arc::clone(&runtime);
        let supervisor_handle = capability_handle.clone();
        let supervisor_workflow_id = workflow_id.clone();
        let correlation_id = context.correlation_id.clone();
        let handler_correlation_id = correlation_id.clone();
        let create_request = types::CreateSessionRequest {
            profile: input.profile,
            proxy: input.proxy,
            execution_policy: input.execution_policy,
            zigzagzig: input.zigzagzig,
        };
        let (setup_sender, setup_receiver) = oneshot::channel();
        let observation_context = types::RequestContext {
            idempotency_key: None,
            ..context.clone()
        };

        tokio::spawn(async move {
            supervise_start(
                supervisor_runtime,
                supervisor_handle,
                context,
                reservation,
                create_request,
                input.url,
                supervisor_workflow_id,
                correlation_id,
                setup_sender,
            )
            .await;
        });

        let ready = match setup_receiver.await {
            Ok(SetupMessage::Ready(ready)) => ready,
            Ok(SetupMessage::Failed(error)) => return interface_error_response(id, error),
            Ok(SetupMessage::Terminal {
                failure,
                response_ack,
            }) => {
                let response = self.workflow_start_failure_response(id, failure).await;
                let _ = response_ack.send(());
                return response;
            }
            Err(_) => {
                return interface_error_response(
                    id,
                    workflow_internal_error_with_correlation(handler_correlation_id),
                )
            }
        };
        let SetupReady {
            reservation,
            mut session,
            mut page,
            navigation_outcome,
            disposition,
        } = ready;

        if let Some(types::CommandOutcome::Completed { evidence, .. }) = &navigation_outcome {
            if let Some(types::Evidence::Navigation { url, .. }) = evidence.first() {
                page.url = Some(url.clone());
                page.ready_state = "interactive".to_owned();
            }
        }
        if !session.page_ids.contains(&page.id) {
            session.page_ids.push(page.id.clone());
        }

        if !reservation.generation_is_current() {
            let cleanup = request_supervisor_cleanup(
                disposition,
                Arc::clone(&runtime),
                capability_handle.clone(),
                session.id.clone(),
                Some(page.id.clone()),
                workflow_id.clone(),
                handler_correlation_id.clone(),
            )
            .await;
            let failure = WorkflowStartFailure {
                reason: "workflowGenerationChanged",
                session,
                page: Some(page),
                workflow_id,
                navigation_outcome,
                cleanup: cleanup.result().clone(),
                detail: None,
            };
            return cleanup
                .acknowledge_after(self.workflow_start_failure_response(id, failure))
                .await;
        }

        let generation = reservation.generation();
        let mut success_value = json!({
            "status":"completed",
            "workflowHandle":handle,
            "sessionId":session.id,
            "pageId":page.id,
            "workflowId":workflow_id,
            "session":session,
            "page":page,
            "navigationOutcome":navigation_outcome
        });
        // The supervisor retains cleanup ownership until the report is built
        // and the binding is published. A cancelled read cannot strand setup.
        // This read uses explicit IDs: the handle is not published yet.
        if input.include_post_state {
            let observation = match self
                .live_workflow_observation(
                    observation_context,
                    session.id.clone(),
                    page.id.clone(),
                    Some(workflow_id.clone()),
                    None,
                    COMPACT_POST_STATE_MAX_NODES,
                    None,
                    EvidenceDetail::Compact,
                )
                .await
            {
                Ok(mut live) => {
                    live.outcome["workflowHandle"] = json!(handle);
                    sdk_core::workflow::PostActionObservation::Available(live)
                }
                Err(error) => sdk_core::workflow::PostActionObservation::Unavailable(error),
            };
            apply_post_state(&mut success_value, observation);
            success_value["pageDerived"] = json!(true);
        }
        let success_response = self.tool_success(id.clone(), success_value).await;
        let supervisor_lost_response = self
            .workflow_start_failure_response(
                id.clone(),
                WorkflowStartFailure {
                    reason: "workflowSupervisorLost",
                    session: session.clone(),
                    page: Some(page.clone()),
                    workflow_id: workflow_id.clone(),
                    navigation_outcome: navigation_outcome.clone(),
                    cleanup: CleanupResult::conservative("workflowSupervisorLost"),
                    detail: None,
                },
            )
            .await;

        let (published_sender, published_receiver) = oneshot::channel();
        let (cleanup_reply, cleanup_receiver) = oneshot::channel();
        if disposition
            .send(SupervisorDisposition::CommitPending {
                published: published_receiver,
                cleanup_reply,
            })
            .is_err()
        {
            spawn_fallback_cleanup(
                runtime,
                capability_handle,
                session.id,
                Some(page.id),
                workflow_id,
                handler_correlation_id.clone(),
            );
            return supervisor_lost_response;
        }

        let binding = WorkflowBinding {
            generation,
            session_id: session.id.clone(),
            page_id: page.id.clone(),
            workflow_id: workflow_id.clone(),
            opener_page_id: None,
        };
        match reservation.publish_with_supervisor(binding, published_sender) {
            Ok(()) => success_response,
            Err(WorkflowHandleError::GenerationChanged) => {
                let cleanup = receive_supervisor_cleanup(
                    cleanup_receiver,
                    Arc::clone(&runtime),
                    capability_handle.clone(),
                    session.id.clone(),
                    Some(page.id.clone()),
                    workflow_id.clone(),
                    handler_correlation_id.clone(),
                )
                .await;
                let failure = WorkflowStartFailure {
                    reason: "workflowGenerationChanged",
                    session,
                    page: Some(page),
                    workflow_id,
                    navigation_outcome,
                    cleanup: cleanup.result().clone(),
                    detail: None,
                };
                cleanup
                    .acknowledge_after(self.workflow_start_failure_response(id, failure))
                    .await
            }
            Err(WorkflowHandleError::SupervisorLost) => {
                spawn_fallback_cleanup(
                    runtime,
                    capability_handle,
                    session.id,
                    Some(page.id),
                    workflow_id,
                    handler_correlation_id,
                );
                supervisor_lost_response
            }
            Err(
                WorkflowHandleError::BindingConflict
                | WorkflowHandleError::Unknown
                | WorkflowHandleError::Malformed
                | WorkflowHandleError::CapacityExhausted,
            ) => {
                let cleanup = receive_supervisor_cleanup(
                    cleanup_receiver,
                    Arc::clone(&runtime),
                    capability_handle.clone(),
                    session.id.clone(),
                    Some(page.id.clone()),
                    workflow_id.clone(),
                    handler_correlation_id.clone(),
                )
                .await;
                let failure = WorkflowStartFailure {
                    reason: "workflowSupervisorLost",
                    session,
                    page: Some(page),
                    workflow_id,
                    navigation_outcome,
                    cleanup: cleanup.result().clone(),
                    detail: None,
                };
                cleanup
                    .acknowledge_after(self.workflow_start_failure_response(id, failure))
                    .await
            }
        }
    }

    async fn workflow_start_failure_response(
        &self,
        id: Value,
        failure: WorkflowStartFailure,
    ) -> Value {
        let page_id = failure.page.as_ref().map(|page| page.id.clone());
        self.tool_success(
            id,
            json!({
                "status":"failed",
                "workflowHandle":Value::Null,
                "sessionId":failure.session.id,
                "workflowId":failure.workflow_id,
                "session":failure.session,
                "pageId":page_id,
                "page":failure.page,
                "navigationOutcome":failure.navigation_outcome,
                "reason":failure.reason,
                "detail":failure.detail,
                "pageClosed":failure.cleanup.page_closed,
                "sessionDeleted":failure.cleanup.session_deleted,
                "cleanupErrorCode":failure.cleanup.error_code
            }),
        )
        .await
    }
}

#[allow(clippy::too_many_arguments)]
async fn supervise_start(
    runtime: Arc<dyn RuntimeInterface>,
    handle: CleanupHandle,
    context: types::RequestContext,
    reservation: WorkflowHandleReservation,
    create_request: types::CreateSessionRequest,
    url: Option<String>,
    workflow_id: types::WorkflowId,
    correlation_id: types::CorrelationId,
    setup_sender: oneshot::Sender<SetupMessage>,
) {
    let setup = WorkflowService::new(Arc::clone(&runtime))
        .prepare(context.clone(), create_request, || {
            !setup_sender.is_closed()
        })
        .await;
    let (session, page) = match setup {
        Ok(setup) => {
            if !handle.sessions.record(&setup.session.id) {
                // The connection ended while the session was being created;
                // nothing was recorded, so the creator deletes it.
                let cleanup = cleanup_workflow(
                    &runtime,
                    &handle,
                    setup.session.id.clone(),
                    Some(setup.page.id.clone()),
                    workflow_id,
                )
                .await;
                warn_cancel_cleanup(
                    &cleanup,
                    &correlation_id,
                    &setup.session.id,
                    Some(&setup.page.id),
                );
                return;
            }
            (setup.session, setup.page)
        }
        Err(WorkflowSetupFailure::Session(error)) => {
            let _ = setup_sender.send(SetupMessage::Failed(error));
            return;
        }
        Err(WorkflowSetupFailure::Cancelled { session, page }) => {
            let cleanup = cleanup_workflow(
                &runtime,
                &handle,
                session.id.clone(),
                page.as_ref().map(|page| page.id.clone()),
                workflow_id,
            )
            .await;
            warn_cancel_cleanup(
                &cleanup,
                &correlation_id,
                &session.id,
                page.as_ref().map(|page| &page.id),
            );
            return;
        }
        Err(WorkflowSetupFailure::Page { session, error }) => {
            let detail = format!(
                "{}: {}",
                serde_json::to_value(error.code)
                    .ok()
                    .and_then(|code| code.as_str().map(str::to_owned))
                    .unwrap_or_else(|| format!("{:?}", error.code)),
                error.message
            );
            let cleanup = cleanup_workflow(
                &runtime,
                &handle,
                session.id.clone(),
                None,
                workflow_id.clone(),
            )
            .await;
            let failure = WorkflowStartFailure {
                reason: "pageOpenFailed",
                session: *session,
                page: None,
                workflow_id,
                navigation_outcome: None,
                cleanup: cleanup.clone(),
                detail: Some(detail),
            };
            deliver_terminal(setup_sender, failure, &correlation_id).await;
            return;
        }
    };

    if !reservation.generation_is_current() {
        finish_generation_change(
            runtime,
            handle,
            reservation,
            setup_sender,
            session,
            page,
            workflow_id,
            None,
            correlation_id,
        )
        .await;
        return;
    }

    let navigation = WorkflowService::new(Arc::clone(&runtime))
        .navigate_optional(
            context,
            session.id.clone(),
            page.id.clone(),
            workflow_id.clone(),
            url,
            DEFAULT_COMMAND_TIMEOUT_MS,
        )
        .await;
    let navigation_outcome = if let Some((command_id, result)) = navigation {
        let outcome = result.unwrap_or_else(|error| interface_failure_outcome(command_id, error));
        if !reservation.generation_is_current() {
            finish_generation_change(
                runtime,
                handle,
                reservation,
                setup_sender,
                session,
                page,
                workflow_id,
                Some(outcome),
                correlation_id,
            )
            .await;
            return;
        }
        if !matches!(outcome, types::CommandOutcome::Completed { .. }) {
            let cleanup = cleanup_workflow(
                &runtime,
                &handle,
                session.id.clone(),
                Some(page.id.clone()),
                workflow_id.clone(),
            )
            .await;
            let failure = WorkflowStartFailure {
                reason: "navigationFailed",
                session: session.clone(),
                page: Some(page.clone()),
                workflow_id,
                navigation_outcome: Some(outcome),
                cleanup: cleanup.clone(),
                detail: None,
            };
            deliver_terminal(setup_sender, failure, &correlation_id).await;
            return;
        }
        Some(outcome)
    } else {
        None
    };

    if !reservation.generation_is_current() {
        finish_generation_change(
            runtime,
            handle,
            reservation,
            setup_sender,
            session,
            page,
            workflow_id,
            navigation_outcome,
            correlation_id,
        )
        .await;
        return;
    }

    let (disposition, disposition_receiver) = oneshot::channel();
    let ready = SetupReady {
        reservation,
        session: session.clone(),
        page: page.clone(),
        navigation_outcome,
        disposition,
    };
    if let Err(ready) = setup_sender.send(SetupMessage::Ready(ready)) {
        let SetupMessage::Ready(ready) = ready else {
            unreachable!("sent ready variant")
        };
        let _reservation = ready.reservation;
        drop(ready.disposition);
        let cleanup = cleanup_workflow(
            &runtime,
            &handle,
            session.id.clone(),
            Some(page.id.clone()),
            workflow_id,
        )
        .await;
        warn_cancel_cleanup(&cleanup, &correlation_id, &session.id, Some(&page.id));
        return;
    }

    match disposition_receiver.await {
        Ok(SupervisorDisposition::Cleanup { reply }) => {
            let cleanup = cleanup_workflow(
                &runtime,
                &handle,
                session.id.clone(),
                Some(page.id.clone()),
                workflow_id,
            )
            .await;
            deliver_cleanup_reply(reply, cleanup, &correlation_id, &session.id, Some(&page.id))
                .await;
        }
        Ok(SupervisorDisposition::CommitPending {
            published,
            cleanup_reply,
        }) => {
            if published.await.is_err() {
                let cleanup = cleanup_workflow(
                    &runtime,
                    &handle,
                    session.id.clone(),
                    Some(page.id.clone()),
                    workflow_id,
                )
                .await;
                deliver_cleanup_reply(
                    cleanup_reply,
                    cleanup,
                    &correlation_id,
                    &session.id,
                    Some(&page.id),
                )
                .await;
            }
        }
        Err(_) => {
            let cleanup = cleanup_workflow(
                &runtime,
                &handle,
                session.id.clone(),
                Some(page.id.clone()),
                workflow_id,
            )
            .await;
            warn_cancel_cleanup(&cleanup, &correlation_id, &session.id, Some(&page.id));
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn finish_generation_change(
    runtime: Arc<dyn RuntimeInterface>,
    handle: CleanupHandle,
    reservation: WorkflowHandleReservation,
    setup_sender: oneshot::Sender<SetupMessage>,
    session: types::SessionState,
    page: types::PageState,
    workflow_id: types::WorkflowId,
    navigation_outcome: Option<types::CommandOutcome>,
    correlation_id: types::CorrelationId,
) {
    let _reservation = reservation;
    let cleanup = cleanup_workflow(
        &runtime,
        &handle,
        session.id.clone(),
        Some(page.id.clone()),
        workflow_id.clone(),
    )
    .await;
    let failure = WorkflowStartFailure {
        reason: "workflowGenerationChanged",
        session: session.clone(),
        page: Some(page.clone()),
        workflow_id,
        navigation_outcome,
        cleanup: cleanup.clone(),
        detail: None,
    };
    deliver_terminal(setup_sender, failure, &correlation_id).await;
}

async fn deliver_terminal(
    setup_sender: oneshot::Sender<SetupMessage>,
    failure: WorkflowStartFailure,
    correlation_id: &types::CorrelationId,
) {
    let cleanup = failure.cleanup.clone();
    let session_id = failure.session.id.clone();
    let page_id = failure.page.as_ref().map(|page| page.id.clone());
    let (response_ack, acknowledged) = oneshot::channel();
    if setup_sender
        .send(SetupMessage::Terminal {
            failure,
            response_ack,
        })
        .is_err()
    {
        warn_cancel_cleanup(&cleanup, correlation_id, &session_id, page_id.as_ref());
        return;
    }
    if acknowledged.await.is_err() {
        warn_cancel_cleanup(&cleanup, correlation_id, &session_id, page_id.as_ref());
    }
}

async fn deliver_cleanup_reply(
    reply: oneshot::Sender<CleanupReply>,
    cleanup: CleanupResult,
    correlation_id: &types::CorrelationId,
    session_id: &types::SessionId,
    page_id: Option<&types::PageId>,
) {
    let (response_ack, acknowledged) = oneshot::channel();
    if reply
        .send(CleanupReply {
            result: cleanup.clone(),
            response_ack,
        })
        .is_err()
    {
        warn_cancel_cleanup(&cleanup, correlation_id, session_id, page_id);
        return;
    }
    if acknowledged.await.is_err() {
        warn_cancel_cleanup(&cleanup, correlation_id, session_id, page_id);
    }
}

async fn request_supervisor_cleanup(
    disposition: oneshot::Sender<SupervisorDisposition>,
    runtime: Arc<dyn RuntimeInterface>,
    handle: CleanupHandle,
    session_id: types::SessionId,
    page_id: Option<types::PageId>,
    workflow_id: types::WorkflowId,
    correlation_id: types::CorrelationId,
) -> CleanupResponseGuard {
    let (reply, receiver) = oneshot::channel();
    if disposition
        .send(SupervisorDisposition::Cleanup { reply })
        .is_err()
    {
        spawn_fallback_cleanup(
            runtime,
            handle,
            session_id,
            page_id,
            workflow_id,
            correlation_id,
        );
        return CleanupResponseGuard::conservative("workflowSupervisorLost");
    }
    receive_supervisor_cleanup(
        receiver,
        runtime,
        handle,
        session_id,
        page_id,
        workflow_id,
        correlation_id,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn receive_supervisor_cleanup(
    receiver: oneshot::Receiver<CleanupReply>,
    runtime: Arc<dyn RuntimeInterface>,
    handle: CleanupHandle,
    session_id: types::SessionId,
    page_id: Option<types::PageId>,
    workflow_id: types::WorkflowId,
    correlation_id: types::CorrelationId,
) -> CleanupResponseGuard {
    match receiver.await {
        Ok(reply) => CleanupResponseGuard::supervised(reply),
        Err(_) => {
            spawn_fallback_cleanup(
                runtime,
                handle,
                session_id,
                page_id,
                workflow_id,
                correlation_id,
            );
            CleanupResponseGuard::conservative("workflowSupervisorLost")
        }
    }
}

async fn cleanup_workflow(
    runtime: &Arc<dyn RuntimeInterface>,
    handle: &CleanupHandle,
    session_id: types::SessionId,
    page_id: Option<types::PageId>,
    workflow_id: types::WorkflowId,
) -> CleanupResult {
    let cleanup = WorkflowService::new(Arc::clone(runtime))
        .cleanup(
            || {
                handle.capability.context(
                    types::WireTimestamp::now() + Duration::from_secs(CLEANUP_DEADLINE_SECONDS),
                    None,
                )
            },
            session_id.clone(),
            page_id,
            workflow_id,
        )
        .await;
    // A session that is gone, deleted here or already closed elsewhere, must
    // not stay recorded for the disconnect cleanup. A failed delete stays
    // recorded so the disconnect cleanup retries it.
    if matches!(&cleanup.session_delete, Ok(()))
        || matches!(&cleanup.session_delete, Err(error) if error.code == types::InterfaceErrorCode::NotFound)
    {
        handle.sessions.forget(&session_id);
    }
    let mut result = CleanupResult {
        page_closed: false,
        session_deleted: false,
        error_code: None,
    };

    if let Some(close) = cleanup.page_close {
        match close {
            Ok(types::CommandOutcome::Completed { .. }) => result.page_closed = true,
            Ok(outcome) => result.error_code = outcome_error_code(&outcome),
            Err(error) => result.error_code = Some(interface_error_code(&error)),
        }
    }
    match cleanup.session_delete {
        Ok(()) => result.session_deleted = true,
        Err(error) => {
            if result.error_code.is_none() {
                result.error_code = Some(interface_error_code(&error));
            }
        }
    }
    result
}

fn spawn_fallback_cleanup(
    runtime: Arc<dyn RuntimeInterface>,
    handle: CleanupHandle,
    session_id: types::SessionId,
    page_id: Option<types::PageId>,
    workflow_id: types::WorkflowId,
    correlation_id: types::CorrelationId,
) {
    tokio::spawn(async move {
        let cleanup = cleanup_workflow(
            &runtime,
            &handle,
            session_id.clone(),
            page_id.clone(),
            workflow_id,
        )
        .await;
        warn_cancel_cleanup(&cleanup, &correlation_id, &session_id, page_id.as_ref());
    });
}

fn warn_cancel_cleanup(
    cleanup: &CleanupResult,
    correlation_id: &types::CorrelationId,
    session_id: &types::SessionId,
    page_id: Option<&types::PageId>,
) {
    if cleanup.succeeded() {
        return;
    }
    tracing::warn!(
        correlation_id = %correlation_id.as_uuid(),
        session_id = %session_id.0,
        page_id = page_id.map(|id| id.0.to_string()).as_deref().unwrap_or("none"),
        cleanup_error_code = cleanup.error_code.as_deref().unwrap_or("unknown"),
        "workflow_start detached cleanup failed"
    );
}

fn interface_failure_outcome(
    command_id: types::CommandId,
    error: types::InterfaceError,
) -> types::CommandOutcome {
    types::CommandOutcome::Failed {
        command_id,
        error: types::CommandError {
            code: command_error_code(error.code),
            // Navigation runs after session creation. Only launch diagnostics
            // from this path cross the MCP boundary verbatim.
            message: super::browser_launch_diagnostic(&error.message)
                .unwrap_or_else(|| "runtime interface request failed".into()),
            layer: types::ErrorLayer::Interface,
            retryable: error.retryable,
        },
        evidence: Vec::new(),
    }
}

/// Canonical mapping from the interface error canon to the command error
/// canon; codes without a command-side counterpart collapse to the nearest
/// classification, never to a blanket `Internal`.
fn command_error_code(code: types::InterfaceErrorCode) -> types::ErrorCode {
    use types::{ErrorCode, InterfaceErrorCode};
    match code {
        InterfaceErrorCode::InvalidRequest
        | InterfaceErrorCode::UnsupportedInterfaceVersion
        | InterfaceErrorCode::InvalidIdempotencyKey
        | InterfaceErrorCode::IdempotencyConflict => ErrorCode::InvalidRequest,
        InterfaceErrorCode::DeadlineExceeded => ErrorCode::DeadlineExceeded,
        InterfaceErrorCode::NotFound => ErrorCode::NotFound,
        InterfaceErrorCode::ResourceExhausted => ErrorCode::ResourceExhausted,
        InterfaceErrorCode::MissingCapability
        | InterfaceErrorCode::AuthenticationFailed
        | InterfaceErrorCode::TokenExpired
        | InterfaceErrorCode::MalformedScope
        | InterfaceErrorCode::ArtifactDenied
        | InterfaceErrorCode::UnsupportedOperation => ErrorCode::PolicyDenied,
        InterfaceErrorCode::EngineUnreachable => ErrorCode::BrowserLaunchFailed,
        InterfaceErrorCode::BrowserCommandFailed => ErrorCode::BrowserCommandFailed,
        InterfaceErrorCode::Internal => ErrorCode::Internal,
    }
}

fn outcome_error_code(outcome: &types::CommandOutcome) -> Option<String> {
    let value = serde_json::to_value(outcome).ok()?;
    value.get("error")?.get("code")?.as_str().map(str::to_owned)
}

fn interface_error_code(error: &types::InterfaceError) -> String {
    serde_json::to_value(error.code)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_else(|| "internal".into())
}

fn workflow_capacity_error(context: &types::RequestContext) -> types::InterfaceError {
    types::InterfaceError {
        code: types::InterfaceErrorCode::ResourceExhausted,
        layer: types::ErrorLayer::Interface,
        message: "runtime interface request failed".into(),
        correlation_id: context.correlation_id.clone(),
        command_id: None,
        retryable: false,
        retry_after_ms: None,
        reconciliation_required: true,
        required_capability: None,
    }
}

fn workflow_internal_error(context: &types::RequestContext) -> types::InterfaceError {
    types::InterfaceError {
        code: types::InterfaceErrorCode::Internal,
        layer: types::ErrorLayer::Interface,
        message: "runtime interface request failed".into(),
        correlation_id: context.correlation_id.clone(),
        command_id: None,
        retryable: false,
        retry_after_ms: None,
        reconciliation_required: true,
        required_capability: None,
    }
}

pub(super) fn workflow_internal_error_with_correlation(
    correlation_id: types::CorrelationId,
) -> types::InterfaceError {
    types::InterfaceError {
        code: types::InterfaceErrorCode::Internal,
        layer: types::ErrorLayer::Interface,
        message: "runtime interface request failed".into(),
        correlation_id,
        command_id: None,
        retryable: false,
        retry_after_ms: None,
        reconciliation_required: true,
        required_capability: None,
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeMap,
        sync::{Arc as StdArc, Mutex as StdMutex},
    };

    use super::*;
    use interface_core::AuthorityStore;
    use tokio::sync::Mutex;
    use tracing::{
        field::{Field, Visit},
        span::{Attributes, Id, Record},
        Event, Metadata, Subscriber,
    };

    #[test]
    fn compact_observation_keeps_accessibility_and_drops_transport_evidence() {
        let raw = json!({
            "status":"completed",
            "commandId":"018f0000-0000-7000-8000-000000000010",
            "evidence":[
                {"kind":"accessibilitySnapshot","pageId":"018f0000-0000-7000-8000-000000000011","nodes":[],"truncated":false},
                {"kind":"executionPath","path":"chromium","reason":"ineligibleCommand","stateVersion":0,"elapsedMs":2,"bytes":null,"sha256":null}
            ]
        });

        let compact = project_observation_outcome(raw, EvidenceDetail::Compact);

        assert_eq!(compact["status"], "completed");
        assert_eq!(compact["evidence"].as_array().expect("evidence").len(), 1);
        assert_eq!(compact["evidence"][0]["kind"], "accessibilitySnapshot");
    }

    #[test]
    fn compact_observation_preserves_failures_and_full_mode() {
        let failed = json!({
            "status":"failed",
            "evidence":[{"kind":"executionPath","path":"chromium"}]
        });
        let completed = json!({
            "status":"completed",
            "evidence":[{"kind":"executionPath","path":"chromium"}]
        });

        assert_eq!(
            project_observation_outcome(failed.clone(), EvidenceDetail::Compact),
            failed
        );
        assert_eq!(
            project_observation_outcome(completed.clone(), EvidenceDetail::Full),
            completed
        );
    }

    #[derive(Debug)]
    struct RecordedWarning {
        level: tracing::Level,
        fields: BTreeMap<String, String>,
    }

    struct WarningSubscriber {
        events: StdArc<StdMutex<Vec<RecordedWarning>>>,
    }

    #[derive(Default)]
    struct WarningVisitor {
        fields: BTreeMap<String, String>,
    }

    impl Visit for WarningVisitor {
        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            self.fields
                .insert(field.name().to_owned(), format!("{value:?}"));
        }
    }

    impl Subscriber for WarningSubscriber {
        fn enabled(&self, metadata: &Metadata<'_>) -> bool {
            *metadata.level() <= tracing::Level::WARN
        }

        fn new_span(&self, _: &Attributes<'_>) -> Id {
            Id::from_u64(1)
        }

        fn record(&self, _: &Id, _: &Record<'_>) {}

        fn record_follows_from(&self, _: &Id, _: &Id) {}

        fn event(&self, event: &Event<'_>) {
            let mut visitor = WarningVisitor::default();
            event.record(&mut visitor);
            self.events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(RecordedWarning {
                    level: *event.metadata().level(),
                    fields: visitor.fields,
                });
        }

        fn enter(&self, _: &Id) {}

        fn exit(&self, _: &Id) {}
    }

    struct ExpiredRequestRuntime {
        session: types::SessionState,
        page: Option<types::PageState>,
        delete_contexts: Mutex<Vec<types::RequestContext>>,
        fail_delete: bool,
    }

    fn unused<T>() -> T {
        panic!("unused RuntimeInterface method in workflow cleanup test")
    }

    #[async_trait::async_trait]
    impl RuntimeInterface for ExpiredRequestRuntime {
        async fn runtime_info(
            &self,
            _: types::RequestContext,
        ) -> interface_core::InterfaceResult<types::RuntimeInfo> {
            unused()
        }

        async fn list_sessions(
            &self,
            _: types::RequestContext,
        ) -> interface_core::InterfaceResult<Vec<types::SessionState>> {
            Ok(vec![self.session.clone()])
        }

        async fn delete_session(
            &self,
            context: types::RequestContext,
            _: types::SessionId,
        ) -> interface_core::InterfaceResult<()> {
            self.delete_contexts.lock().await.push(context);
            if self.fail_delete {
                return Err(types::InterfaceError {
                    code: types::InterfaceErrorCode::Internal,
                    layer: types::ErrorLayer::Interface,
                    message: "injected cleanup failure with secret-profile and secret-url".into(),
                    correlation_id: types::CorrelationId::new(),
                    command_id: None,
                    retryable: false,
                    retry_after_ms: None,
                    reconciliation_required: true,
                    required_capability: None,
                });
            }
            Ok(())
        }

        async fn create_session(
            &self,
            _: types::RequestContext,
            _: types::CreateSessionRequest,
        ) -> interface_core::InterfaceResult<types::SessionState> {
            Ok(self.session.clone())
        }

        async fn open_page(
            &self,
            context: types::RequestContext,
            _: types::OpenPageRequest,
        ) -> interface_core::InterfaceResult<types::PageState> {
            if let Some(page) = &self.page {
                return Ok(page.clone());
            }
            Err(types::InterfaceError {
                code: types::InterfaceErrorCode::Internal,
                layer: types::ErrorLayer::Interface,
                message: "injected page-open failure".into(),
                correlation_id: context.correlation_id,
                command_id: None,
                retryable: false,
                retry_after_ms: None,
                reconciliation_required: false,
                required_capability: None,
            })
        }

        async fn submit(
            &self,
            _: types::RequestContext,
            envelope: types::CommandEnvelope,
        ) -> interface_core::InterfaceResult<types::CommandOutcome> {
            Ok(types::CommandOutcome::Completed {
                command_id: envelope.command_id,
                evidence: Vec::new(),
            })
        }

        async fn checkpoint(
            &self,
            _: types::RequestContext,
            _: types::WorkflowCheckpoint,
            _: Vec<types::Evidence>,
        ) -> interface_core::InterfaceResult<types::WorkflowCheckpoint> {
            unused()
        }

        async fn resolve_command_evidence(
            &self,
            _: types::RequestContext,
            _: Vec<types::CommandId>,
        ) -> interface_core::InterfaceResult<Vec<types::Evidence>> {
            unused()
        }

        async fn recover(
            &self,
            _: types::RequestContext,
            _: types::WorkflowId,
        ) -> interface_core::InterfaceResult<types::RecoveryDecision> {
            unused()
        }

        async fn recovery_status(
            &self,
            _: types::RequestContext,
            _: types::WorkflowId,
        ) -> interface_core::InterfaceResult<types::RecoveryStatus> {
            unused()
        }

        async fn submit_with_auto_checkpoint(
            &self,
            _: types::RequestContext,
            _: types::CommandEnvelope,
        ) -> interface_core::InterfaceResult<(types::CommandOutcome, Option<types::CheckpointId>)>
        {
            unused()
        }

        async fn workflows_for_session(
            &self,
            _: types::RequestContext,
            _: types::SessionId,
            _: usize,
        ) -> interface_core::InterfaceResult<Vec<types::WorkflowId>> {
            unused()
        }
    }

    #[tokio::test]
    async fn a_submit_confirmed_outside_expected_state_keeps_its_post_state() {
        let authority = AuthorityStore::with_capacity(1);
        let now = types::WireTimestamp::now();
        let token = authority
            .issue(
                types::PrincipalId::from_uuid(uuid::Uuid::from_u128(702)),
                [types::Capability::SessionRead, types::Capability::PageRead],
                now + Duration::from_hours(1),
            )
            .await
            .unwrap();
        let handle = authority.verify(&token.expose_once()).await.unwrap();
        let session_id = types::SessionId::new();
        let page_id = types::PageId::new();
        let runtime = Arc::new(ExpiredRequestRuntime {
            session: types::SessionState {
                id: session_id.clone(),
                profile: "post-state".into(),
                proxy: None,
                page_ids: vec![page_id.clone()],
                created_at: now,
                last_used_at: now,
                execution_policy: types::ExecutionPolicy::default(),
                zigzagzig: false,
            },
            page: None,
            delete_contexts: Mutex::default(),
            fail_delete: false,
        });
        let server = Server::for_interface(
            runtime,
            handle,
            EventStore::new(8),
            ArtifactResources::default(),
        );
        let failure = json!({
            "status": "failed",
            "error": {"code": "confirmedOutsideExpectedState"},
            "evidence": [{
                "kind": "intentExecution",
                "record": {"intentKind": "submitAndVerify", "verification": "verifyFailed"}
            }]
        });

        let outcome = server
            .attach_post_state(
                Ok(failure.clone()),
                server.request_context(),
                session_id,
                page_id.clone(),
                None,
            )
            .await
            .unwrap();

        assert_eq!(outcome["status"], "failed", "{outcome}");
        assert_eq!(outcome["error"], failure["error"], "{outcome}");
        assert_eq!(
            outcome["postStateStatus"]["status"], "available",
            "{outcome}"
        );
        assert_eq!(outcome["postState"]["pageId"], json!(page_id), "{outcome}");
    }

    #[tokio::test]
    async fn cleanup_after_expired_request_uses_fresh_bounded_context_from_same_handle() {
        let authority = AuthorityStore::with_capacity(1);
        let token = authority
            .issue(
                types::PrincipalId::from_uuid(uuid::Uuid::from_u128(700)),
                [
                    types::Capability::SessionRead,
                    types::Capability::SessionWrite,
                    types::Capability::PageWrite,
                ],
                types::WireTimestamp::now() + Duration::from_hours(1),
            )
            .await
            .unwrap();
        let handle = authority.verify(&token.expose_once()).await.unwrap();
        let original = handle.context(types::WireTimestamp::now() - Duration::from_secs(1), None);
        let original_correlation = original.correlation_id.clone();
        let now = types::WireTimestamp::now();
        let session = types::SessionState {
            id: types::SessionId::new(),
            profile: "expired-request".into(),
            proxy: None,
            page_ids: Vec::new(),
            created_at: now,
            last_used_at: now,
            execution_policy: types::ExecutionPolicy::default(),
            zigzagzig: false,
        };
        let runtime = Arc::new(ExpiredRequestRuntime {
            session,
            page: None,
            delete_contexts: Mutex::new(Vec::new()),
            fail_delete: false,
        });
        let registry = Arc::new(crate::workflow_handles::WorkflowHandles::new());
        let reservation = registry.reserve().unwrap();
        let (sender, receiver) = oneshot::channel();

        let supervisor = tokio::spawn(supervise_start(
            runtime.clone(),
            CleanupHandle::untracked(handle.clone()),
            original.clone(),
            reservation,
            types::CreateSessionRequest {
                profile: "expired-request".into(),
                proxy: None,
                execution_policy: types::ExecutionPolicy::default(),
                zigzagzig: false,
            },
            None,
            types::WorkflowId::new(),
            original.correlation_id,
            sender,
        ));

        let SetupMessage::Terminal {
            failure,
            response_ack,
        } = receiver.await.unwrap()
        else {
            panic!("page-open failure returns a stable terminal setup result")
        };
        assert!(failure.cleanup.session_deleted);
        response_ack.send(()).unwrap();
        supervisor.await.unwrap();
        let contexts = runtime.delete_contexts.lock().await;
        assert_eq!(contexts.len(), 1);
        let cleanup = &contexts[0];
        assert!(cleanup.deadline > types::WireTimestamp::now() + Duration::from_secs(25));
        assert!(cleanup.deadline <= types::WireTimestamp::now() + Duration::from_secs(31));
        assert_eq!(cleanup.principal_id, *handle.principal_id());
        assert_ne!(cleanup.correlation_id, original_correlation);
        for capability in [
            types::Capability::SessionRead,
            types::Capability::SessionWrite,
            types::Capability::PageWrite,
        ] {
            assert!(cleanup.capabilities.contains(capability));
        }
    }

    #[test]
    fn cancellation_cleanup_warning_is_single_bounded_and_sanitized() {
        let events = StdArc::new(StdMutex::new(Vec::new()));
        let subscriber = WarningSubscriber {
            events: StdArc::clone(&events),
        };
        let correlation_id = types::CorrelationId::new();
        let session_id = types::SessionId(uuid::Uuid::from_u128(701));
        let page_id = types::PageId(uuid::Uuid::from_u128(702));

        tracing::subscriber::with_default(subscriber, || {
            warn_cancel_cleanup(
                &CleanupResult {
                    page_closed: true,
                    session_deleted: false,
                    error_code: Some("internal".into()),
                },
                &correlation_id,
                &session_id,
                Some(&page_id),
            );
            warn_cancel_cleanup(
                &CleanupResult {
                    page_closed: false,
                    session_deleted: true,
                    error_code: None,
                },
                &correlation_id,
                &session_id,
                Some(&page_id),
            );
        });

        let events = events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(events.len(), 1, "one failed cleanup emits one warning");
        let warning = &events[0];
        assert_eq!(warning.level, tracing::Level::WARN);
        assert_eq!(
            warning
                .fields
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            vec![
                "cleanup_error_code",
                "correlation_id",
                "message",
                "page_id",
                "session_id",
            ]
        );
        let rendered = warning
            .fields
            .values()
            .cloned()
            .collect::<Vec<_>>()
            .join(" ");
        assert!(rendered.contains(&correlation_id.as_uuid().to_string()));
        assert!(rendered.contains(&session_id.0.to_string()));
        assert!(rendered.contains(&page_id.0.to_string()));
        assert!(rendered.contains("internal"));
        assert!(rendered.contains("workflow_start detached cleanup failed"));
        for forbidden in ["profile", "proxy", "url", "page_content"] {
            assert!(!rendered.contains(forbidden), "warning leaked {forbidden}");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cancellation_during_terminal_response_construction_emits_one_cleanup_warning() {
        let events = StdArc::new(StdMutex::new(Vec::new()));
        let subscriber = WarningSubscriber {
            events: StdArc::clone(&events),
        };
        let dispatch = tracing::Dispatch::new(subscriber);
        let _guard = tracing::dispatcher::set_default(&dispatch);

        let authority = AuthorityStore::with_capacity(1);
        let token = authority
            .issue(
                types::PrincipalId::from_uuid(uuid::Uuid::from_u128(703)),
                types::Capability::ALL.iter().copied(),
                types::WireTimestamp::now() + Duration::from_hours(1),
            )
            .await
            .unwrap();
        let handle = authority.verify(&token.expose_once()).await.unwrap();
        let now = types::WireTimestamp::now();
        let session = types::SessionState {
            id: types::SessionId(uuid::Uuid::from_u128(704)),
            profile: "terminal-response-cancellation".into(),
            proxy: None,
            page_ids: Vec::new(),
            created_at: now,
            last_used_at: now,
            execution_policy: types::ExecutionPolicy::default(),
            zigzagzig: false,
        };
        let runtime = Arc::new(ExpiredRequestRuntime {
            session,
            page: None,
            delete_contexts: Mutex::new(Vec::new()),
            fail_delete: true,
        });
        let gate = Arc::new(crate::resources::ArtifactListTestGate::default());
        let server = Arc::new(Server::for_interface(
            runtime.clone(),
            handle,
            EventStore::new(16),
            crate::ArtifactResources::default().with_list_test_gate(Arc::clone(&gate)),
        ));
        server
            .handle_message(json!({
                "jsonrpc":"2.0","id":1,"method":"initialize",
                "params":{"protocolVersion":"2025-11-25","capabilities":{},
                          "clientInfo":{"name":"terminal-ack-test","version":"1"}}
            }))
            .await;
        server
            .handle_message(json!({
                "jsonrpc":"2.0","method":"notifications/initialized","params":{}
            }))
            .await;

        let request_server = Arc::clone(&server);
        let request = tokio::spawn(async move {
            request_server
                .handle_message(json!({
                    "jsonrpc":"2.0","id":9,"method":"tools/call",
                    "params":{"name":"workflow_start","arguments":{"profile":"ack-race"}}
                }))
                .await
                .expect("workflow_start answered")
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), gate.wait_until_entered())
            .await
            .expect("terminal response entered artifact enumeration");

        server
            .handle_message(json!({
                "jsonrpc":"2.0","method":"notifications/cancelled",
                "params":{"requestId":9}
            }))
            .await;
        let response = tokio::time::timeout(std::time::Duration::from_secs(5), request)
            .await
            .expect("cancelled terminal response completed")
            .unwrap();
        gate.release();
        assert!(
            response["error"]["message"]
                .as_str()
                .is_some_and(|message| message.starts_with("Request cancelled; repair: ")),
            "{response}"
        );

        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if !events
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .is_empty()
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("supervisor emitted its cancellation cleanup warning");
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        let delete_context_count = runtime.delete_contexts.lock().await.len();
        let events = events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(
            events.len(),
            1,
            "terminal handoff emits exactly one warning"
        );
        assert_eq!(events[0].level, tracing::Level::WARN);
        let rendered = events[0]
            .fields
            .values()
            .cloned()
            .collect::<Vec<_>>()
            .join(" ");
        assert!(rendered.contains("internal"));
        assert!(rendered.contains("workflow_start detached cleanup failed"));
        assert!(!rendered.contains("secret-profile"));
        assert!(!rendered.contains("secret-url"));
        assert_eq!(delete_context_count, 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cancellation_after_direct_cleanup_reply_emits_one_sanitized_warning() {
        let events = StdArc::new(StdMutex::new(Vec::new()));
        let dispatch = tracing::Dispatch::new(WarningSubscriber {
            events: StdArc::clone(&events),
        });
        let _guard = tracing::dispatcher::set_default(&dispatch);

        let authority = AuthorityStore::with_capacity(1);
        let token = authority
            .issue(
                types::PrincipalId::from_uuid(uuid::Uuid::from_u128(705)),
                types::Capability::ALL.iter().copied(),
                types::WireTimestamp::now() + Duration::from_hours(1),
            )
            .await
            .unwrap();
        let handle = authority.verify(&token.expose_once()).await.unwrap();
        let now = types::WireTimestamp::now();
        let session = types::SessionState {
            id: types::SessionId(uuid::Uuid::from_u128(706)),
            profile: "direct-cleanup-reply".into(),
            proxy: None,
            page_ids: Vec::new(),
            created_at: now,
            last_used_at: now,
            execution_policy: types::ExecutionPolicy::default(),
            zigzagzig: false,
        };
        let page = types::PageState {
            id: types::PageId(uuid::Uuid::from_u128(707)),
            session_id: session.id.clone(),
            url: None,
            mode: types::PageMode::Document,
            ready_state: "created".into(),
            pending_requests: 0,
        };
        let runtime = Arc::new(ExpiredRequestRuntime {
            session: session.clone(),
            page: Some(page.clone()),
            delete_contexts: Mutex::new(Vec::new()),
            fail_delete: true,
        });
        let registry = Arc::new(crate::workflow_handles::WorkflowHandles::new());
        let reservation = registry.reserve().unwrap();
        let uncommitted_handle = reservation.handle().to_owned();
        let workflow_id = types::WorkflowId::new();
        let correlation_id = types::CorrelationId::new();
        let (setup_sender, setup_receiver) = oneshot::channel();
        let supervisor = tokio::spawn(supervise_start(
            runtime.clone(),
            CleanupHandle::untracked(handle.clone()),
            handle.context(types::WireTimestamp::now() + Duration::from_mins(1), None),
            reservation,
            types::CreateSessionRequest {
                profile: "direct-cleanup-reply".into(),
                proxy: None,
                execution_policy: types::ExecutionPolicy::default(),
                zigzagzig: false,
            },
            None,
            workflow_id.clone(),
            correlation_id.clone(),
            setup_sender,
        ));
        let SetupMessage::Ready(ready) = setup_receiver.await.unwrap() else {
            panic!("successful setup reaches SetupReady")
        };
        let SetupReady {
            reservation,
            session,
            page,
            navigation_outcome,
            disposition,
        } = ready;
        let cleanup = request_supervisor_cleanup(
            disposition,
            runtime.clone(),
            CleanupHandle::untracked(handle.clone()),
            session.id.clone(),
            Some(page.id.clone()),
            workflow_id.clone(),
            correlation_id,
        )
        .await;
        assert!(!cleanup.result().session_deleted);

        let gate = Arc::new(crate::resources::ArtifactListTestGate::default());
        let server = Arc::new(Server::for_interface(
            runtime.clone(),
            handle,
            EventStore::new(16),
            crate::ArtifactResources::default().with_list_test_gate(Arc::clone(&gate)),
        ));
        let response_server = Arc::clone(&server);
        let response = tokio::spawn(async move {
            let failure = WorkflowStartFailure {
                reason: "workflowGenerationChanged",
                session,
                page: Some(page),
                workflow_id,
                navigation_outcome,
                cleanup: cleanup.result().clone(),
                detail: None,
            };
            cleanup
                .acknowledge_after(
                    response_server.workflow_start_failure_response(json!(11), failure),
                )
                .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), gate.wait_until_entered())
            .await
            .expect("post-ready failure response entered resource enumeration");
        response.abort();
        assert!(response.await.unwrap_err().is_cancelled());
        gate.release();
        drop(reservation);

        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if !events
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .is_empty()
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("cleanup-reply owner emitted a cancellation warning");
        supervisor.await.unwrap();
        let delete_context_count = runtime.delete_contexts.lock().await.len();
        let events = events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(events.len(), 1, "one dropped response emits one warning");
        let rendered = events[0]
            .fields
            .values()
            .cloned()
            .collect::<Vec<_>>()
            .join(" ");
        assert!(rendered.contains("internal"));
        assert!(rendered.contains("workflow_start detached cleanup failed"));
        assert!(!rendered.contains("secret-profile"));
        assert!(!rendered.contains("secret-url"));
        assert_eq!(delete_context_count, 1);
        assert_eq!(
            registry.resolve(&uncommitted_handle),
            Err(WorkflowHandleError::Unknown)
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cancellation_after_publication_generation_cleanup_reply_warns_once() {
        let events = StdArc::new(StdMutex::new(Vec::new()));
        let dispatch = tracing::Dispatch::new(WarningSubscriber {
            events: StdArc::clone(&events),
        });
        let _guard = tracing::dispatcher::set_default(&dispatch);

        let authority = AuthorityStore::with_capacity(1);
        let token = authority
            .issue(
                types::PrincipalId::from_uuid(uuid::Uuid::from_u128(708)),
                types::Capability::ALL.iter().copied(),
                types::WireTimestamp::now() + Duration::from_hours(1),
            )
            .await
            .unwrap();
        let handle = authority.verify(&token.expose_once()).await.unwrap();
        let now = types::WireTimestamp::now();
        let session = types::SessionState {
            id: types::SessionId(uuid::Uuid::from_u128(709)),
            profile: "publication-generation-reply".into(),
            proxy: None,
            page_ids: Vec::new(),
            created_at: now,
            last_used_at: now,
            execution_policy: types::ExecutionPolicy::default(),
            zigzagzig: false,
        };
        let page = types::PageState {
            id: types::PageId(uuid::Uuid::from_u128(710)),
            session_id: session.id.clone(),
            url: None,
            mode: types::PageMode::Document,
            ready_state: "created".into(),
            pending_requests: 0,
        };
        let runtime = Arc::new(ExpiredRequestRuntime {
            session,
            page: Some(page),
            delete_contexts: Mutex::new(Vec::new()),
            fail_delete: true,
        });
        let gate = Arc::new(crate::resources::ArtifactListTestGate::default());
        let server = Arc::new(Server::for_interface(
            runtime.clone(),
            handle,
            EventStore::new(16),
            crate::ArtifactResources::default().with_list_test_gate(Arc::clone(&gate)),
        ));
        server
            .handle_message(json!({
                "jsonrpc":"2.0","id":1,"method":"initialize",
                "params":{"protocolVersion":"2025-11-25","capabilities":{},
                          "clientInfo":{"name":"publication-ack-test","version":"1"}}
            }))
            .await;
        server
            .handle_message(json!({
                "jsonrpc":"2.0","method":"notifications/initialized","params":{}
            }))
            .await;

        let request_server = Arc::clone(&server);
        let request = tokio::spawn(async move {
            request_server
                .handle_message(json!({
                    "jsonrpc":"2.0","id":12,"method":"tools/call",
                    "params":{"name":"workflow_start","arguments":{"profile":"publish-race"}}
                }))
                .await
                .expect("workflow_start answered")
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), gate.wait_until_entered())
            .await
            .expect("success response entered resource enumeration");
        server
            .handle_message(json!({
                "jsonrpc":"2.0","id":2,"method":"initialize",
                "params":{"protocolVersion":"2025-11-25","capabilities":{},
                          "clientInfo":{"name":"publication-reset","version":"1"}}
            }))
            .await;
        server
            .handle_message(json!({
                "jsonrpc":"2.0","method":"notifications/initialized","params":{}
            }))
            .await;
        gate.release();

        tokio::time::timeout(std::time::Duration::from_secs(5), gate.wait_until_entered())
            .await
            .expect("supervisor-lost fallback entered resource enumeration");
        gate.release();
        tokio::time::timeout(std::time::Duration::from_secs(5), gate.wait_until_entered())
            .await
            .expect("publication generation failure entered resource enumeration");

        server
            .handle_message(json!({
                "jsonrpc":"2.0","method":"notifications/cancelled",
                "params":{"requestId":12}
            }))
            .await;
        let response = tokio::time::timeout(std::time::Duration::from_secs(5), request)
            .await
            .expect("cancelled publication-generation response completed")
            .unwrap();
        gate.release();
        assert!(
            response["error"]["message"]
                .as_str()
                .is_some_and(|message| message.starts_with("Request cancelled; repair: ")),
            "{response}"
        );
        assert!(
            response["result"].is_null(),
            "no handle response was delivered"
        );

        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if !events
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .is_empty()
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("publication cleanup owner emitted a cancellation warning");
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        let delete_context_count = runtime.delete_contexts.lock().await.len();
        let events = events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(events.len(), 1, "one dropped response emits one warning");
        let rendered = events[0]
            .fields
            .values()
            .cloned()
            .collect::<Vec<_>>()
            .join(" ");
        assert!(rendered.contains("internal"));
        assert!(rendered.contains("workflow_start detached cleanup failed"));
        assert!(!rendered.contains("secret-profile"));
        assert!(!rendered.contains("secret-url"));
        assert_eq!(delete_context_count, 1);
    }
}
