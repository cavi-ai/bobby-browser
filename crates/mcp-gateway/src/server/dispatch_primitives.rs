//! Raw primitives and the envelope escape hatch.
//!
//! Split out of the single 991-line `dispatch_named_tool` match. Arm
//! bodies are unchanged: each still returns the final response
//! directly on a malformed argument, so the early returns keep the
//! same meaning they had inside one function.

use super::*;

impl Server {
    pub(super) async fn dispatch_primitives(
        &self,
        id: Value,
        call: ToolCall,
        mut context: types::RequestContext,
        handle: Option<&str>,
        defaulted_handle: Option<&str>,
    ) -> Value {
        let mut inline_images = true;
        let result = match call.name.as_str() {
            "command_execute" => {
                let input: CommandExecuteArgs = match bounded_parse(call.arguments) {
                    Ok(input) => input,
                    Err(()) => return invalid_params_reason(id, "malformedArguments"),
                };
                let now = types::WireTimestamp::now();
                if input.envelope.deadline <= now
                    || input.envelope.deadline
                        > now + Duration::from_millis(MAX_COMMAND_DEADLINE_MS)
                {
                    return invalid_params_reason(id, "deadlineOutOfRange");
                }
                context.deadline = input.envelope.deadline;
                context.idempotency_key = match input.idempotency_key {
                    Some(key) => match types::IdempotencyKey::try_from(key) {
                        Ok(key) => Some(key),
                        Err(_) => return invalid_params_reason(id, "invalidIdempotencyKey"),
                    },
                    None => None,
                };
                self.submit_envelope(context, input.envelope, handle, call.name.as_str())
                    .await
            }
            "navigate" => {
                let input: NavigateArgs = match bounded_parse(call.arguments) {
                    Ok(input) => input,
                    Err(()) => return invalid_params_reason(id, "malformedArguments"),
                };
                let session_id = input.session_id.clone();
                let page_id = input.page_id.clone();
                let (context, envelope) = primitive_envelope(
                    context,
                    input.session_id,
                    Some(input.page_id),
                    input.workflow_id,
                    types::PrimitiveCommand::Navigate(types::NavigateCommand {
                        url: input.url,
                        wait_until: input.wait_until.unwrap_or(types::WaitUntil::Interactive),
                        timeout_ms: input.timeout_ms.unwrap_or(DEFAULT_COMMAND_TIMEOUT_MS),
                    }),
                );
                let observe_context = input
                    .include_post_state
                    .unwrap_or(false)
                    .then(|| context.clone());
                let result = self
                    .submit_envelope(context, envelope, handle, call.name.as_str())
                    .await;
                match observe_context {
                    Some(context) => {
                        self.attach_post_state(result, context, session_id, page_id, handle)
                            .await
                    }
                    None => result,
                }
            }
            "click" => {
                let input: ClickArgs = match bounded_parse(call.arguments) {
                    Ok(input) => input,
                    Err(()) => return invalid_params_reason(id, "malformedArguments"),
                };
                let boundary = input.boundary.unwrap_or(false);
                let session_id = input.session_id.clone();
                let page_id = input.page_id.clone();
                let (context, mut envelope) = primitive_envelope(
                    context,
                    input.session_id,
                    Some(input.page_id),
                    input.workflow_id,
                    types::PrimitiveCommand::Click(types::ClickCommand {
                        selector: input.selector.unwrap_or_default(),
                        target: input.target,
                        boundary,
                        expected_url: input.expected_url,
                        modifiers: input.modifiers,
                    }),
                );
                pin_envelope_ids(&mut envelope, input.command_id, input.attempt_id);
                // Observation is independent from execution class and checkpointing.
                // Preserve the Boundary default; ordinary clicks opt in.
                let observe_context = input
                    .include_post_state
                    .unwrap_or(boundary)
                    .then(|| context.clone());
                let result = if boundary && input.auto_checkpoint.unwrap_or(true) {
                    self.submit_envelope_with_auto_checkpoint(context, envelope, handle)
                        .await
                } else {
                    self.submit_envelope(context, envelope, handle, call.name.as_str())
                        .await
                };
                match observe_context {
                    Some(observe_context) => {
                        self.attach_post_state(result, observe_context, session_id, page_id, handle)
                            .await
                    }
                    None => result,
                }
            }
            "click_and_wait_for_popup" => {
                let input: ClickAndWaitForPopupArgs = match bounded_parse(call.arguments) {
                    Ok(input) => input,
                    Err(()) => return invalid_params_reason(id, "malformedArguments"),
                };
                let session_id = input.session_id.clone();
                let observe_context = context.clone();
                let (context, mut envelope) = primitive_envelope(
                    context,
                    input.session_id,
                    Some(input.page_id),
                    input.workflow_id,
                    types::PrimitiveCommand::ClickAndWaitForPopup(
                        types::ClickAndWaitForPopupCommand {
                            selector: input.selector.unwrap_or_default(),
                            target: input.target,
                            timeout_ms: input.timeout_ms.unwrap_or(DEFAULT_COMMAND_TIMEOUT_MS),
                        },
                    ),
                );
                pin_envelope_ids(&mut envelope, input.command_id, input.attempt_id);
                let result = if input.auto_checkpoint.unwrap_or(true) {
                    self.submit_envelope_with_auto_checkpoint(context, envelope, handle)
                        .await
                } else {
                    self.submit_envelope(context, envelope, handle, call.name.as_str())
                        .await
                };
                // A successful follow through a handle rebinds it onto the
                // popup: later handle-resolved calls land there, and the
                // closed-page rule can return to this opener once it closes.
                // Raw-id calls (`handle: None`) are never touched.
                let popup = result.as_ref().ok().and_then(completed_popup_evidence);
                if let Some((opener_page_id, popup_page_id)) = popup {
                    if let Some(handle) = handle {
                        self.workflow_handles.rebind_popup(
                            handle,
                            popup_page_id.clone(),
                            opener_page_id,
                        );
                    }
                    self.attach_post_state(
                        result,
                        observe_context,
                        session_id,
                        popup_page_id,
                        handle,
                    )
                    .await
                } else {
                    result
                }
            }
            "click_and_wait_for_download" => {
                let input: ClickAndWaitForDownloadArgs = match bounded_parse(call.arguments) {
                    Ok(input) => input,
                    Err(()) => return invalid_params_reason(id, "malformedArguments"),
                };
                let (context, mut envelope) = primitive_envelope(
                    context,
                    input.session_id,
                    Some(input.page_id),
                    input.workflow_id,
                    types::PrimitiveCommand::ClickAndWaitForDownload(
                        types::ClickAndWaitForDownloadCommand {
                            selector: input.selector.unwrap_or_default(),
                            target: input.target,
                            timeout_ms: input.timeout_ms.unwrap_or(DEFAULT_COMMAND_TIMEOUT_MS),
                        },
                    ),
                );
                pin_envelope_ids(&mut envelope, input.command_id, input.attempt_id);
                if input.auto_checkpoint.unwrap_or(true) {
                    self.submit_envelope_with_auto_checkpoint(context, envelope, handle)
                        .await
                } else {
                    self.submit_envelope(context, envelope, handle, call.name.as_str())
                        .await
                }
            }
            "type_text" => {
                let input: TypeTextArgs = match bounded_parse(call.arguments) {
                    Ok(input) => input,
                    Err(()) => return invalid_params_reason(id, "malformedArguments"),
                };
                // Text replaces what the field holds; a lone line break presses
                // Enter on it.
                let clear_first = input
                    .clear_first
                    .unwrap_or_else(|| !input.value.trim_matches(['\n', '\r']).is_empty());
                let (context, envelope) = primitive_envelope(
                    context,
                    input.session_id,
                    Some(input.page_id),
                    input.workflow_id,
                    types::PrimitiveCommand::TypeText(types::TypeTextCommand {
                        selector: input.selector.unwrap_or_default(),
                        target: input.target,
                        value: input.value,
                        clear_first,
                        expected_url: input.expected_url,
                    }),
                );
                self.submit_envelope(context, envelope, handle, call.name.as_str())
                    .await
            }
            "press_key" => {
                let input: PressKeyArgs = match bounded_parse(call.arguments) {
                    Ok(input) => input,
                    Err(()) => return invalid_params_reason(id, "malformedArguments"),
                };
                let (context, envelope) = primitive_envelope(
                    context,
                    input.session_id,
                    Some(input.page_id),
                    input.workflow_id,
                    types::PrimitiveCommand::PressKey(types::PressKeyCommand {
                        key: input.key,
                        modifiers: input.modifiers.unwrap_or_default(),
                        target: input.target,
                    }),
                );
                self.submit_envelope(context, envelope, handle, call.name.as_str())
                    .await
            }
            "inspect" => {
                let input: InspectArgs = match bounded_parse(call.arguments) {
                    Ok(input) => input,
                    Err(()) => return invalid_params_reason(id, "malformedArguments"),
                };
                let (context, envelope) = primitive_envelope(
                    context,
                    input.session_id,
                    Some(input.page_id),
                    input.workflow_id,
                    types::PrimitiveCommand::Inspect(types::InspectCommand {
                        selector: input.selector,
                        target: input.target,
                        include_html: input.include_html.unwrap_or(false),
                    }),
                );
                self.submit_envelope(context, envelope, handle, call.name.as_str())
                    .await
            }
            "screenshot" => {
                let input: ScreenshotArgs = match bounded_parse(call.arguments) {
                    Ok(input) => input,
                    Err(()) => return invalid_params_reason(id, "malformedArguments"),
                };
                let export_requested = input.save_as.is_some();
                inline_images = !input.file_only.unwrap_or(false);
                if export_requested {
                    if let Err(error) = self
                        .authorization
                        .require_capability(&context, types::Capability::FileDownload)
                    {
                        return interface_error_response(id, error);
                    }
                }
                let (context, envelope) = primitive_envelope(
                    context,
                    input.session_id,
                    Some(input.page_id),
                    input.workflow_id,
                    types::PrimitiveCommand::CaptureScreenshot(types::CaptureScreenshotCommand {
                        mode: input.mode.unwrap_or(types::ScreenshotMode::Viewport),
                        max_edge: input.max_edge,
                    }),
                );
                // The catalog describes the write-capable tool. A capture
                // without an export can safely retry on a closed popup's opener.
                let mut response = self
                    .submit_envelope_with_popup_retry(context, envelope, handle, !export_requested)
                    .await;
                if let (Ok(outcome), Some(save_as)) = (&mut response, input.save_as.as_deref()) {
                    self.save_screenshot_as(outcome, save_as).await;
                }
                response
            }
            "wait_for" => {
                let input: WaitForArgs = match bounded_parse(call.arguments) {
                    Ok(input) => input,
                    Err(()) => return invalid_params_reason(id, "malformedArguments"),
                };
                let (condition, timeout_ms) =
                    match (input.condition, input.timeout_ms, input.duration_ms) {
                        (Some(condition), Some(timeout_ms), None) => {
                            (condition, timeout_ms.min(MAX_MCP_WAIT_MS))
                        }
                        (None, None, Some(duration_ms))
                            if (1..=MAX_MCP_WAIT_MS).contains(&duration_ms) =>
                        {
                            (types::WaitCondition::Delay { duration_ms }, duration_ms)
                        }
                        _ => {
                            return invalid_params_reason(
                                id,
                                "expectedDurationOrConditionWithTimeout",
                            )
                        }
                    };
                let (context, envelope) = primitive_envelope(
                    context,
                    input.session_id,
                    Some(input.page_id),
                    input.workflow_id,
                    types::PrimitiveCommand::WaitFor(types::WaitForCommand {
                        condition,
                        timeout_ms,
                    }),
                );
                self.submit_envelope(context, envelope, handle, call.name.as_str())
                    .await
            }
            _ => unreachable!("dispatch_primitives received a tool it does not own"),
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

/// The `(openerPageId, pageId)` pair out of a completed
/// `click_and_wait_for_popup`'s `Evidence::Popup`. `None` for anything else
/// -- a failed call, or a completed one carrying no popup evidence (which
/// `submit_envelope`'s `verificationFailed` guard should have already ruled
/// out, but this stays defensive rather than assume that guard forever).
fn completed_popup_evidence(value: &Value) -> Option<(types::PageId, types::PageId)> {
    if value.get("status").and_then(Value::as_str) != Some("completed") {
        return None;
    }
    let popup = value
        .get("evidence")?
        .as_array()?
        .iter()
        .find(|item| item.get("kind").and_then(Value::as_str) == Some("popup"))?;
    let opener_page_id = serde_json::from_value(popup.get("openerPageId")?.clone()).ok()?;
    let popup_page_id = serde_json::from_value(popup.get("pageId")?.clone()).ok()?;
    Some((opener_page_id, popup_page_id))
}
