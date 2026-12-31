//! Purpose-driven intents.

use super::*;

impl Server {
    pub(super) async fn dispatch_intents(
        &self,
        id: Value,
        call: ToolCall,
        context: types::RequestContext,
        handle: Option<&str>,
        defaulted_handle: Option<&str>,
    ) -> Value {
        match call.name.as_str() {
            "intent_locate" | "intent_fill" => {
                self.dispatch_locate_or_fill(id, call, context, handle, defaulted_handle)
                    .await
            }
            "intent_complete_form" => {
                self.dispatch_complete_form_intent(id, call, context, handle, defaulted_handle)
                    .await
            }
            "intent_submit_and_verify" => {
                self.dispatch_submit_intent(id, call, context, handle, defaulted_handle)
                    .await
            }
            "intent_wait_for_state" | "intent_follow" | "intent_dismiss_obstruction" => {
                self.dispatch_page_transition_intents(id, call, context, handle, defaulted_handle)
                    .await
            }
            "intent_enter_code"
            | "intent_extract"
            | "intent_solve_challenge"
            | "intent_detect_challenge" => {
                self.dispatch_verification_and_extract_intents(
                    id,
                    call,
                    context,
                    handle,
                    defaulted_handle,
                )
                .await
            }
            _ => unreachable!("dispatch_intents received a tool it does not own"),
        }
    }

    async fn dispatch_locate_or_fill(
        &self,
        id: Value,
        call: ToolCall,
        mut context: types::RequestContext,
        handle: Option<&str>,
        defaulted_handle: Option<&str>,
    ) -> Value {
        let inline_images = call.arguments["fileOnly"] != true;
        let result = match call.name.as_str() {
            "intent_locate" => {
                let input: IntentLocateArgs = match bounded_parse(call.arguments) {
                    Ok(input) => input,
                    Err(()) => return invalid_params_reason(id, "malformedArguments"),
                };
                let intent = types::IntentCommand::Locate(types::LocateIntent {
                    purpose: input.purpose,
                    hints: input.hints.unwrap_or_default(),
                });
                match apply_idempotency_key(&mut context, input.idempotency_key) {
                    Ok(()) => {}
                    Err(()) => return invalid_params_reason(id, "invalidIdempotencyKey"),
                }
                let (context, mut envelope) = intent_envelope(
                    context,
                    input.session_id,
                    input.page_id,
                    input.workflow_id,
                    intent,
                );
                pin_envelope_ids(&mut envelope, input.command_id, input.attempt_id);
                self.submit_envelope(context, envelope, handle, call.name.as_str())
                    .await
            }
            "intent_fill" => {
                let input: IntentFillArgs = match bounded_parse(call.arguments) {
                    Ok(input) => input,
                    Err(()) => return invalid_params_reason(id, "malformedArguments"),
                };
                let mut hints = input.hints.unwrap_or_default();
                let control_id = hints
                    .accessible_name
                    .as_deref()
                    .filter(|name| looks_like_control_id(name))
                    .map(str::to_owned);
                if let Some(control_id) = control_id {
                    if hints_locator_empty_besides_name(&hints) {
                        let snapshot = match self
                            .runtime
                            .form_snapshot(
                                context.clone(),
                                input.session_id.clone(),
                                input.page_id.clone(),
                                None,
                            )
                            .await
                        {
                            Ok(snapshot) => snapshot,
                            Err(error) => {
                                return self
                                    .finish_control_lookup_error(
                                        id,
                                        error,
                                        handle,
                                        defaulted_handle,
                                        call.name.as_str(),
                                    )
                                    .await;
                            }
                        };
                        if let Some(target) = control_target_from_snapshot(&snapshot, &control_id) {
                            apply_control_target(&mut hints, target);
                        }
                    }
                }
                let intent = types::IntentCommand::Fill(types::FillIntent {
                    purpose: input.purpose,
                    hints,
                    value: input.value,
                });
                match apply_idempotency_key(&mut context, input.idempotency_key) {
                    Ok(()) => {}
                    Err(()) => return invalid_params_reason(id, "invalidIdempotencyKey"),
                }
                let (context, mut envelope) = intent_envelope(
                    context,
                    input.session_id,
                    input.page_id,
                    input.workflow_id,
                    intent,
                );
                pin_envelope_ids(&mut envelope, input.command_id, input.attempt_id);
                self.submit_envelope(context, envelope, handle, call.name.as_str())
                    .await
            }
            _ => unreachable!("locate and fill dispatcher received a different intent"),
        };
        self.finish_tool_with_images(
            id,
            result,
            defaulted_handle,
            call.name.as_str(),
            inline_images,
        )
        .await
    }

    async fn dispatch_complete_form_intent(
        &self,
        id: Value,
        call: ToolCall,
        mut context: types::RequestContext,
        handle: Option<&str>,
        defaulted_handle: Option<&str>,
    ) -> Value {
        let inline_images = call.arguments["fileOnly"] != true;
        let result = {
            let input: IntentCompleteFormArgs = match bounded_parse(call.arguments.clone()) {
                Ok(input) => input,
                Err(()) => return invalid_params_reason(id, "malformedArguments"),
            };
            let mut fields: Vec<types::CompleteFormField> =
                input.fields.into_iter().map(Into::into).collect();
            // `intent_fill`'s top-level `hints` shape is only unambiguous
            // here when there is exactly one field to apply it to, and
            // that field carries no hints of its own to be overwritten.
            // Anything else (no single target, or a conflicting field
            // hint already set) is rejected rather than guessed at.
            if let Some(hints) = input.hints {
                match fields.as_mut_slice() {
                    [field] if hints_are_empty(&field.hints) => field.hints = hints,
                    _ => return invalid_params_reason(id, "hintsPerField"),
                }
            }
            let evidence_detail = input.evidence_detail.unwrap_or(EvidenceDetail::Compact);
            let field_names = fields
                .iter()
                .map(|field| field.name.clone())
                .collect::<Vec<_>>();
            // A field addressed by a form-snapshot controlId (as its bare
            // `name` with no hints, or as its only hint `accessibleName`)
            // needs the control's real target -- nothing on the page is
            // accessibly named "control-1". One snapshot serves every
            // qualifying field in the call; zero when none qualify.
            let control_id = |field: &types::CompleteFormField| -> Option<String> {
                if hints_are_empty(&field.hints) && looks_like_control_id(&field.name) {
                    return Some(field.name.clone());
                }
                field
                    .hints
                    .accessible_name
                    .as_deref()
                    .filter(|name| {
                        looks_like_control_id(name)
                            && hints_locator_empty_besides_name(&field.hints)
                    })
                    .map(str::to_owned)
            };
            if fields.iter().any(|field| control_id(field).is_some()) {
                let snapshot = match self
                    .runtime
                    .form_snapshot(
                        context.clone(),
                        input.session_id.clone(),
                        input.page_id.clone(),
                        None,
                    )
                    .await
                {
                    Ok(snapshot) => snapshot,
                    Err(error) => {
                        return self
                            .finish_control_lookup_error(
                                id,
                                error,
                                handle,
                                defaulted_handle,
                                call.name.as_str(),
                            )
                            .await;
                    }
                };
                for field in &mut fields {
                    if let Some(target) = control_id(field)
                        .and_then(|control| control_target_from_snapshot(&snapshot, &control))
                    {
                        apply_control_target(&mut field.hints, target);
                    }
                }
            }
            let intent = types::IntentCommand::CompleteForm(types::CompleteFormIntent {
                purpose: input.purpose,
                fields,
            });
            match apply_idempotency_key(&mut context, input.idempotency_key) {
                Ok(()) => {}
                Err(()) => return invalid_params_reason(id, "invalidIdempotencyKey"),
            }
            let session_id = input.session_id.clone();
            let page_id = input.page_id.clone();
            let (context, mut envelope) = intent_envelope(
                context,
                input.session_id,
                input.page_id,
                input.workflow_id,
                intent,
            );
            pin_envelope_ids(&mut envelope, input.command_id, input.attempt_id);
            let observe_context = context.clone();
            let result = self
                .submit_envelope(context, envelope, handle, call.name.as_str())
                .await
                .map(|outcome| {
                    self.workflow_recorder
                        .record(&call.name, &call.arguments, &outcome);
                    project_complete_form_outcome(outcome, evidence_detail, &field_names)
                });
            let result = self
                .attach_success_screenshot(
                    result,
                    observe_context.clone(),
                    session_id.clone(),
                    page_id.clone(),
                    handle,
                    input.screenshot,
                )
                .await;
            self.attach_post_state_with_detail(
                result,
                observe_context,
                session_id,
                page_id,
                handle,
                evidence_detail,
            )
            .await
        };
        self.finish_tool_with_images(
            id,
            result,
            defaulted_handle,
            call.name.as_str(),
            inline_images,
        )
        .await
    }

    async fn dispatch_submit_intent(
        &self,
        id: Value,
        call: ToolCall,
        mut context: types::RequestContext,
        handle: Option<&str>,
        defaulted_handle: Option<&str>,
    ) -> Value {
        let inline_images = call.arguments["fileOnly"] != true;
        let result = {
            let input: IntentSubmitAndVerifyArgs = match bounded_parse(call.arguments) {
                Ok(input) => input,
                Err(()) => return invalid_params_reason(id, "malformedArguments"),
            };
            let evidence_detail = input.evidence_detail.unwrap_or(EvidenceDetail::Compact);
            // Key submits by explicit workflow, named control, and page URL.
            // A submit without a stable key has no duplicate-submit guard.
            let boundary_key = match input
                .workflow_id
                .clone()
                .zip(control_identity(&input.hints.clone().unwrap_or_default()))
            {
                Some((workflow_id, control)) => {
                    let page_url = self
                        .boundary_page_url(&context, &input.session_id, &input.page_id)
                        .await;
                    Some((workflow_id, Some(control), page_url))
                }
                None => None,
            };
            if let Some(key) = &boundary_key {
                if !input.re_submit.unwrap_or(false) {
                    if let Some(prior) = self.prior_boundary_execution(key).await {
                        return self
                            .boundary_already_executed_response(id, &key.0, &prior)
                            .await;
                    }
                }
            }
            let intent = types::IntentCommand::SubmitAndVerify(types::SubmitAndVerifyIntent {
                purpose: input.purpose,
                hints: input.hints.unwrap_or_default(),
                expected_state: input.expected_state,
            });
            match apply_idempotency_key(&mut context, input.idempotency_key) {
                Ok(()) => {}
                Err(()) => return invalid_params_reason(id, "invalidIdempotencyKey"),
            }
            let session_id = input.session_id.clone();
            let page_id = input.page_id.clone();
            let (context, mut envelope) = intent_envelope(
                context,
                input.session_id,
                input.page_id,
                input.workflow_id,
                intent,
            );
            pin_envelope_ids(&mut envelope, input.command_id, input.attempt_id);
            let observe_context = context.clone();
            let boundary_command_id = envelope.command_id.clone();
            let result = if input.auto_checkpoint.unwrap_or(true) {
                self.submit_envelope_with_auto_checkpoint(context, envelope, handle)
                    .await
            } else {
                self.submit_envelope(context, envelope, handle, call.name.as_str())
                    .await
            };
            // Record completed and possibly landed submits. A form validation
            // rejection leaves the corrected submit available.
            if let Some(boundary_key) = &boundary_key {
                let landed = match &result {
                    Ok(value) => {
                        let status = value.get("status").and_then(Value::as_str);
                        let code = value
                            .get("error")
                            .and_then(|error| error.get("code"))
                            .and_then(Value::as_str);
                        let rejected = value.get("evidence").and_then(Value::as_array).is_some_and(
                            |evidence| {
                                evidence.iter().any(|item| {
                                    item["kind"] == "submitSettlement"
                                        && item["outcome"] == "validationRejected"
                                })
                            },
                        );
                        !rejected
                            && (matches!(status, Some("completed") | Some("needsReconciliation"))
                                || (matches!(status, Some("failed"))
                                    && matches!(
                                        code,
                                        Some(
                                            "verificationFailed"
                                                | "verificationCodeRequired"
                                                | "verificationLinkRequired"
                                                | "confirmedOutsideExpectedState"
                                        )
                                    )))
                    }
                    Err(_) => false,
                };
                if landed {
                    self.record_boundary_execution(boundary_key, &boundary_command_id)
                        .await;
                }
            }
            let result =
                result.map(|outcome| project_verified_action_outcome(outcome, evidence_detail));
            let result = self
                .attach_success_screenshot(
                    result,
                    observe_context.clone(),
                    session_id.clone(),
                    page_id.clone(),
                    handle,
                    input.screenshot,
                )
                .await;
            self.attach_post_state_with_detail(
                result,
                observe_context,
                session_id,
                page_id,
                handle,
                evidence_detail,
            )
            .await
        };
        self.finish_tool_with_images(
            id,
            result,
            defaulted_handle,
            call.name.as_str(),
            inline_images,
        )
        .await
    }

    async fn dispatch_page_transition_intents(
        &self,
        id: Value,
        call: ToolCall,
        mut context: types::RequestContext,
        handle: Option<&str>,
        defaulted_handle: Option<&str>,
    ) -> Value {
        let inline_images = call.arguments["fileOnly"] != true;
        let result = match call.name.as_str() {
            "intent_wait_for_state" => {
                let input: IntentWaitForStateArgs = match bounded_parse(call.arguments) {
                    Ok(input) => input,
                    Err(()) => return invalid_params_reason(id, "malformedArguments"),
                };
                let intent = types::IntentCommand::WaitForState(types::WaitForStateIntent {
                    condition: input.condition,
                    timeout_ms: input.timeout_ms.min(MAX_MCP_WAIT_MS),
                });
                match apply_idempotency_key(&mut context, input.idempotency_key) {
                    Ok(()) => {}
                    Err(()) => return invalid_params_reason(id, "invalidIdempotencyKey"),
                }
                let (context, mut envelope) = intent_envelope(
                    context,
                    input.session_id,
                    input.page_id,
                    input.workflow_id,
                    intent,
                );
                pin_envelope_ids(&mut envelope, input.command_id, input.attempt_id);
                self.submit_envelope(context, envelope, handle, call.name.as_str())
                    .await
            }
            "intent_follow" => {
                let input: IntentFollowArgs = match bounded_parse(call.arguments) {
                    Ok(input) => input,
                    Err(()) => return invalid_params_reason(id, "malformedArguments"),
                };
                // A follow with neither spelling is an unverified click. Both
                // spellings together are the same rejection. The module owns
                // that rule; do not default a wait here.
                let expected_destination = match crate::argument_contracts::exactly_one_follow_wait(
                    input.expected_destination,
                    input.expected_state,
                ) {
                    Ok(wait) => wait,
                    Err(message) => {
                        let mut response = invalid_params_reason(id, "malformedArguments");
                        response["error"]["message"] = json!(message);
                        return response;
                    }
                };
                let evidence_detail = input.evidence_detail.unwrap_or(EvidenceDetail::Compact);
                let follow = types::FollowIntent {
                    purpose: input.purpose,
                    hints: input.hints.unwrap_or_default(),
                    expected_destination,
                    target_wait_ms: input.target_wait_ms,
                    boundary: input.boundary.unwrap_or(false),
                };
                if let Err(message) = follow.validate_target_wait() {
                    let mut response = invalid_params_reason(id, "malformedArguments");
                    response["error"]["message"] = json!(message);
                    return response;
                }
                let intent = types::IntentCommand::Follow(follow);
                match apply_idempotency_key(&mut context, input.idempotency_key) {
                    Ok(()) => {}
                    Err(()) => return invalid_params_reason(id, "invalidIdempotencyKey"),
                }
                let session_id = input.session_id.clone();
                let page_id = input.page_id.clone();
                let (context, mut envelope) = intent_envelope(
                    context,
                    input.session_id,
                    input.page_id,
                    input.workflow_id,
                    intent,
                );
                pin_envelope_ids(&mut envelope, input.command_id, input.attempt_id);
                let observe_context = context.clone();
                let result = if input.auto_checkpoint.unwrap_or(true) {
                    self.submit_envelope_with_auto_checkpoint(context, envelope, handle)
                        .await
                } else {
                    self.submit_envelope(context, envelope, handle, call.name.as_str())
                        .await
                };
                let result =
                    result.map(|outcome| project_verified_action_outcome(outcome, evidence_detail));
                self.attach_post_state_with_detail(
                    result,
                    observe_context,
                    session_id,
                    page_id,
                    handle,
                    evidence_detail,
                )
                .await
            }
            "intent_dismiss_obstruction" => {
                let input: IntentDismissObstructionArgs = match bounded_parse(call.arguments) {
                    Ok(input) => input,
                    Err(()) => return invalid_params_reason(id, "malformedArguments"),
                };
                let intent =
                    types::IntentCommand::DismissObstruction(types::DismissObstructionIntent {
                        purpose: input.purpose,
                        hints: input.hints.unwrap_or_default(),
                        timeout_ms: input
                            .timeout_ms
                            .unwrap_or(types::DEFAULT_DISMISS_OBSTRUCTION_TIMEOUT_MS),
                    });
                match apply_idempotency_key(&mut context, input.idempotency_key) {
                    Ok(()) => {}
                    Err(()) => return invalid_params_reason(id, "invalidIdempotencyKey"),
                }
                let (context, mut envelope) = intent_envelope(
                    context,
                    input.session_id,
                    input.page_id,
                    input.workflow_id,
                    intent,
                );
                pin_envelope_ids(&mut envelope, input.command_id, input.attempt_id);
                self.submit_envelope(context, envelope, handle, call.name.as_str())
                    .await
            }
            _ => unreachable!("page transition dispatcher received a different intent"),
        };
        self.finish_tool_with_images(
            id,
            result,
            defaulted_handle,
            call.name.as_str(),
            inline_images,
        )
        .await
    }

    async fn dispatch_verification_and_extract_intents(
        &self,
        id: Value,
        call: ToolCall,
        mut context: types::RequestContext,
        handle: Option<&str>,
        defaulted_handle: Option<&str>,
    ) -> Value {
        let inline_images = call.arguments["fileOnly"] != true;
        let result = match call.name.as_str() {
            "intent_enter_code" => {
                let input: IntentEnterCodeArgs = match bounded_parse(call.arguments) {
                    Ok(input) => input,
                    Err(()) => return invalid_params_reason(id, "malformedArguments"),
                };
                let intent = types::IntentCommand::EnterCode(types::EnterCodeIntent {
                    code: types::OneTimeCode::new(input.code),
                    hints: input.hints.unwrap_or_default(),
                    submit: input.submit.unwrap_or(true),
                    expected_state: input.expected_state,
                });
                match apply_idempotency_key(&mut context, input.idempotency_key) {
                    Ok(()) => {}
                    Err(()) => return invalid_params_reason(id, "invalidIdempotencyKey"),
                }
                let session_id = input.session_id.clone();
                let page_id = input.page_id.clone();
                let (context, mut envelope) = intent_envelope(
                    context,
                    input.session_id,
                    input.page_id,
                    input.workflow_id,
                    intent,
                );
                pin_envelope_ids(&mut envelope, input.command_id, input.attempt_id);
                let observe_context = context.clone();
                let result = if input.auto_checkpoint.unwrap_or(true) {
                    self.submit_envelope_with_auto_checkpoint(context, envelope, handle)
                        .await
                } else {
                    self.submit_envelope(context, envelope, handle, call.name.as_str())
                        .await
                };
                let result = result.map(|outcome| {
                    project_verified_action_outcome(outcome, EvidenceDetail::Compact)
                });
                self.attach_post_state(result, observe_context, session_id, page_id, handle)
                    .await
            }
            "intent_extract" => {
                let input: IntentExtractArgs = match bounded_parse(call.arguments) {
                    Ok(input) => input,
                    Err(()) => return invalid_params_reason(id, "malformedArguments"),
                };
                let intent = types::IntentCommand::Extract(types::ExtractIntent {
                    purpose: input.purpose,
                    fields: input.fields.into_iter().map(Into::into).collect(),
                });
                match apply_idempotency_key(&mut context, input.idempotency_key) {
                    Ok(()) => {}
                    Err(()) => return invalid_params_reason(id, "invalidIdempotencyKey"),
                }
                let (context, mut envelope) = intent_envelope(
                    context,
                    input.session_id,
                    input.page_id,
                    input.workflow_id,
                    intent,
                );
                pin_envelope_ids(&mut envelope, input.command_id, input.attempt_id);
                self.submit_envelope(context, envelope, handle, call.name.as_str())
                    .await
            }
            "intent_solve_challenge" => {
                let input: IntentSolveChallengeArgs = match bounded_parse(call.arguments) {
                    Ok(input) => input,
                    Err(()) => return invalid_params_reason(id, "malformedArguments"),
                };
                let intent = types::IntentCommand::SolveChallenge(types::SolveChallengeIntent {
                    purpose: input.purpose,
                    hints: input.hints.unwrap_or_default(),
                });
                match apply_idempotency_key(&mut context, input.idempotency_key) {
                    Ok(()) => {}
                    Err(()) => return invalid_params_reason(id, "invalidIdempotencyKey"),
                }
                let (context, mut envelope) = intent_envelope(
                    context,
                    input.session_id,
                    input.page_id,
                    input.workflow_id,
                    intent,
                );
                pin_envelope_ids(&mut envelope, input.command_id, input.attempt_id);
                self.submit_envelope(context, envelope, handle, call.name.as_str())
                    .await
            }
            "intent_detect_challenge" => {
                let input: IntentDetectChallengeArgs = match bounded_parse(call.arguments) {
                    Ok(input) => input,
                    Err(()) => return invalid_params_reason(id, "malformedArguments"),
                };
                let intent = types::IntentCommand::DetectChallenge(types::DetectChallengeIntent {
                    purpose: input.purpose,
                    hints: input.hints.unwrap_or_default(),
                });
                match apply_idempotency_key(&mut context, input.idempotency_key) {
                    Ok(()) => {}
                    Err(()) => return invalid_params_reason(id, "invalidIdempotencyKey"),
                }
                let (context, mut envelope) = intent_envelope(
                    context,
                    input.session_id,
                    input.page_id,
                    input.workflow_id,
                    intent,
                );
                pin_envelope_ids(&mut envelope, input.command_id, input.attempt_id);
                self.submit_envelope(context, envelope, handle, call.name.as_str())
                    .await
            }
            _ => unreachable!("dispatch_intents received a tool it does not own"),
        };
        self.finish_tool_with_images(
            id,
            result,
            defaulted_handle,
            call.name.as_str(),
            inline_images,
        )
        .await
    }
}

fn project_verified_action_outcome(mut outcome: Value, detail: EvidenceDetail) -> Value {
    if detail == EvidenceDetail::Full || outcome["status"] != "completed" {
        return outcome;
    }

    let evidence = outcome["evidence"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|item| {
            matches!(
                item["kind"].as_str(),
                Some(
                    "pageGeneration"
                        | "wait"
                        | "screenshot"
                        | "pdfArtifact"
                        | "harArtifact"
                        | "pageHealth"
                        | "download"
                        | "submitSettlement"
                        | "formValidation"
                        | "outcomeReading"
                )
            )
        })
        .cloned()
        .collect();
    outcome["evidence"] = Value::Array(evidence);
    outcome
}

fn project_complete_form_outcome(
    mut outcome: Value,
    detail: EvidenceDetail,
    field_names: &[String],
) -> Value {
    if detail == EvidenceDetail::Full || outcome["status"] != "completed" {
        return outcome;
    }

    const MAX_SUMMARY_NAMES: usize = 8;
    let shown = field_names
        .iter()
        .take(MAX_SUMMARY_NAMES)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    let remainder = field_names.len().saturating_sub(MAX_SUMMARY_NAMES);
    let suffix = if remainder == 0 {
        String::new()
    } else {
        format!(", +{remainder} more")
    };
    let value = format!("filled {} fields: {shown}{suffix}", field_names.len());
    let retained = outcome["evidence"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|item| {
            matches!(
                item["kind"].as_str(),
                Some(
                    "pageGeneration"
                        | "screenshot"
                        | "pdfArtifact"
                        | "harArtifact"
                        | "download"
                        | "pageHealth"
                )
            ) || (item["kind"] == "controlAction"
                && item["action"]["revealedControls"]
                    .as_array()
                    .is_some_and(|controls| !controls.is_empty()))
        })
        .cloned()
        .collect::<Vec<_>>();
    let mut evidence = vec![json!({
        "kind": "configuration",
        "name": "completeForm",
        "value": value,
    })];
    evidence.extend(retained);
    outcome["evidence"] = Value::Array(evidence);
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_complete_form_outcome_keeps_result_identity_and_summarizes_evidence() {
        let raw = json!({
            "status": "completed",
            "commandId": "018f0000-0000-7000-8000-000000000001",
            "evidence": [
                {"kind":"configuration","name":"completeFormField","value":"email"},
                {"kind":"resolution","target":{},"fingerprint":{},"candidates":[],"bestMatchAuthorized":false},
                {"kind":"controlAction","action":{}},
                {"kind":"intentExecution","record":{}}
            ]
        });

        let compact = project_complete_form_outcome(
            raw,
            EvidenceDetail::Compact,
            &["email".into(), "country".into()],
        );

        assert_eq!(compact["status"], "completed");
        assert_eq!(compact["commandId"], "018f0000-0000-7000-8000-000000000001");
        assert_eq!(
            compact["evidence"],
            json!([{
                "kind":"configuration",
                "name":"completeForm",
                "value":"filled 2 fields: email, country"
            }])
        );
    }

    #[test]
    fn compact_complete_form_outcome_preserves_revealed_conditional_controls() {
        let raw = json!({
            "status": "completed",
            "commandId": "018f0000-0000-7000-8000-000000000004",
            "evidence": [
                {
                    "kind":"controlAction",
                    "action":{
                        "operation":"selectOne",
                        "target":{"role":"combobox","accessibleName":"Plan","ordinal":null,"framePath":[],"shadowPath":[]},
                        "state":{"kind":"selection","values":["business"]},
                        "validity":{"willValidate":true,"valid":true,"flags":[],"message":null,"describedBy":[]},
                        "nodeReplaced":false,
                        "revealedControls":[{
                            "controlKind":"text",
                            "accessibleName":"Company name",
                            "target":{"role":"textbox","accessibleName":"Company name","ordinal":null,"framePath":[],"shadowPath":[]}
                        }]
                    }
                }
            ]
        });

        let compact = project_complete_form_outcome(raw, EvidenceDetail::Compact, &["plan".into()]);

        assert_eq!(compact["evidence"].as_array().expect("evidence").len(), 2);
        assert_eq!(compact["evidence"][0]["name"], "completeForm");
        assert_eq!(compact["evidence"][1]["kind"], "controlAction");
        assert_eq!(
            compact["evidence"][1]["action"]["revealedControls"][0]["accessibleName"],
            "Company name"
        );
    }

    #[test]
    fn compact_complete_form_outcome_preserves_failure_evidence_for_repair() {
        let raw = json!({
            "status": "failed",
            "commandId": "018f0000-0000-7000-8000-000000000002",
            "error": {"code":"targetNotFound"},
            "evidence": [{"kind":"configuration","name":"completeFormField","value":"email"}]
        });

        assert_eq!(
            project_complete_form_outcome(raw.clone(), EvidenceDetail::Compact, &["email".into()]),
            raw
        );
    }

    #[test]
    fn full_complete_form_outcome_preserves_all_success_evidence() {
        let raw = json!({
            "status": "completed",
            "commandId": "018f0000-0000-7000-8000-000000000003",
            "evidence": [{"kind":"intentExecution","record":{}}]
        });

        assert_eq!(
            project_complete_form_outcome(raw.clone(), EvidenceDetail::Full, &["email".into()]),
            raw
        );
    }

    #[test]
    fn compact_verified_action_outcome_keeps_verification_evidence() {
        let raw = json!({
            "status": "completed",
            "commandId": "018f0000-0000-7000-8000-000000000005",
            "evidence": [
                {"kind":"resolution","target":{},"fingerprint":{},"candidates":[],"bestMatchAuthorized":false},
                {"kind":"controlAction","action":{}},
                {"kind":"pageGeneration","pageId":"018f0000-0000-7000-8000-000000000010","generation":4},
                {"kind":"wait","condition":{"kind":"text","text":"Saved"},"elapsedMs":10,"observations":2,"observed":"Saved"},
                {"kind":"screenshot","artifactId":"shot-1","mediaType":"image/png","width":1,"height":1,"bytes":1,"sha256":"abc"},
                {"kind":"submitSettlement","outcome":"settled"},
                {"kind":"outcomeReading","outcome":"confirmed","message":"Saved","confidence":0.9},
                {"kind":"intentExecution","record":{}}
            ]
        });

        let compact = project_verified_action_outcome(raw, EvidenceDetail::Compact);

        assert_eq!(compact["status"], "completed");
        assert_eq!(compact["commandId"], "018f0000-0000-7000-8000-000000000005");
        assert_eq!(
            compact["evidence"],
            json!([
                {"kind":"pageGeneration","pageId":"018f0000-0000-7000-8000-000000000010","generation":4},
                {"kind":"wait","condition":{"kind":"text","text":"Saved"},"elapsedMs":10,"observations":2,"observed":"Saved"},
                {"kind":"screenshot","artifactId":"shot-1","mediaType":"image/png","width":1,"height":1,"bytes":1,"sha256":"abc"},
                {"kind":"submitSettlement","outcome":"settled"},
                {"kind":"outcomeReading","outcome":"confirmed","message":"Saved","confidence":0.9}
            ])
        );
    }

    #[test]
    fn compact_verified_action_outcome_keeps_failures_unchanged() {
        let raw = json!({
            "status": "failed",
            "commandId": "018f0000-0000-7000-8000-000000000006",
            "error": {"code":"targetNotFound"},
            "evidence": [{"kind":"resolution","target":{}}]
        });

        assert_eq!(
            project_verified_action_outcome(raw.clone(), EvidenceDetail::Compact),
            raw
        );
    }

    #[test]
    fn full_verified_action_outcome_is_unchanged() {
        let raw = json!({
            "status": "completed",
            "commandId": "018f0000-0000-7000-8000-000000000007",
            "evidence": [{"kind":"intentExecution","record":{}}]
        });

        assert_eq!(
            project_verified_action_outcome(raw.clone(), EvidenceDetail::Full),
            raw
        );
    }

    /// One schema-valid dummy per top-level intent property name. Shared across
    /// tools because the same name (`hints`, `purpose`, ...) means the same shape
    /// everywhere it appears at the top level of an intent call.
    fn intent_property_dummy(property: &str) -> Value {
        match property {
            "sessionId" => json!("10000000-0000-4000-8000-000000000001"),
            "pageId" => json!("10000000-0000-4000-8000-000000000002"),
            "workflowId" => json!("10000000-0000-4000-8000-000000000003"),
            "commandId" => json!("10000000-0000-4000-8000-000000000004"),
            "attemptId" => json!("10000000-0000-4000-8000-000000000005"),
            "idempotencyKey" => json!("parity-guard-idempotency-key"),
            "purpose" => json!("parity guard dummy purpose"),
            // Valid against `IntentHints` (every field optional) and against the
            // challenge intents' `{region?, timeoutMs?}` hints -- both accept `{}`.
            "hints" => json!({}),
            // `FillValue`/`ControlAction`'s simplest variant.
            "value" => json!({"kind": "clear"}),
            // One valid `ExtractField`; `intent_complete_form` overrides this
            // below with a `CompleteFormField`, which additionally requires
            // each item's `value`.
            "fields" => json!([{"name": "field", "purpose": "parity guard field"}]),
            "code" => json!("123456"),
            "submit" => json!(true),
            "evidenceDetail" => json!("compact"),
            "expectedState" | "expectedDestination" => json!({
                "condition": {"kind": "document", "ready": "commit"},
                "timeoutMs": 1000
            }),
            "autoCheckpoint" | "boundary" | "reSubmit" | "screenshot" | "fileOnly" => json!(true),
            "condition" => json!({"kind": "document", "ready": "commit"}),
            "timeoutMs" | "targetWaitMs" => json!(1000),
            other => panic!(
                "intent_property_dummy: no dummy registered for property {other:?}; \
                 add one so the parity guard can cover it"
            ),
        }
    }

    /// Per-tool override for [`intent_property_dummy`]: the same property name
    /// can mean a different shape depending on which tool carries it.
    /// `intent_complete_form`'s `fields` is `CompleteFormField`
    /// (`{name, purpose, value}`, `value` a `ControlAction`), not the
    /// `ExtractField` (`{name, purpose}`) the shared `"fields"` dummy above
    /// builds for `intent_extract`.
    fn intent_property_dummy_override(tool: &str, property: &str) -> Option<Value> {
        match (tool, property) {
            ("intent_complete_form", "fields") => Some(json!([{
                "name": "field",
                "purpose": "parity guard field",
                "value": {"kind": "setText", "value": "parity guard value"}
            }])),
            _ => None,
        }
    }

    /// Every intent tool's input schema must advertise only what its own parser
    /// (the `intent_args!` struct behind `bounded_parse`, `deny_unknown_fields`)
    /// accepts. A property present in the schema but absent from the struct
    /// validates fine and then fails to parse with `malformedArguments` --
    /// `intent_extract` did exactly that (schema advertised `hints`,
    /// `IntentExtractArgs` had no such field; `ExtractIntent` has no top-level
    /// hints to receive it either).
    #[test]
    fn intent_schema_properties_all_parse_into_the_tool_args_struct() {
        for descriptor in crate::catalog::DESCRIPTORS
            .iter()
            .filter(|descriptor| descriptor.group == crate::catalog::DispatchGroup::Intents)
        {
            let name = descriptor.name;
            let schema = crate::schema::tool_schema(name);
            let properties = schema["properties"]
                .as_object()
                .unwrap_or_else(|| panic!("{name}: schema properties is not an object"));
            let mut arguments = serde_json::Map::new();
            for key in properties.keys() {
                let dummy = intent_property_dummy_override(name, key)
                    .unwrap_or_else(|| intent_property_dummy(key));
                arguments.insert(key.clone(), dummy);
            }
            if name == "intent_follow" {
                let both = serde_json::from_value::<crate::tool_args::IntentFollowArgs>(
                    Value::Object(arguments.clone()),
                )
                .expect("both follow spellings parse");
                assert!(
                    crate::argument_contracts::exactly_one_follow_wait(
                        both.expected_destination,
                        both.expected_state,
                    )
                    .is_err(),
                    "both spellings are not exactly one"
                );
                arguments.remove(crate::argument_contracts::EXPECTED_STATE);
                arguments.insert("boundary".into(), json!(false));
            }
            let arguments = Value::Object(arguments);

            validate_tool_arguments(name, &arguments).unwrap_or_else(|violation| {
                panic!("{name}: {arguments} failed schema validation: {violation:?}")
            });

            let parsed: Result<(), ()> = (crate::catalog::descriptor(name)
                .expect("registered intent")
                .parse)(arguments.clone());
            parsed.unwrap_or_else(|()| {
                let advertised: Vec<_> = properties.keys().collect();
                panic!(
                    "{name}: schema advertises {advertised:?} but bounded_parse into its \
                     args struct rejected a call setting every one of them"
                )
            });
        }
    }
}
