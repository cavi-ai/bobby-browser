//! Firefox native text input and key presses.
use super::*;
use worker_pool::keys::{key_stroke, modifier_stroke, ordered_modifiers};

impl FirefoxCompanionWorker {
    pub(super) async fn type_text_command(
        &self,
        page_id: &PageId,
        command: &TypeTextCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        if command.value.chars().count() > MAX_TYPE_CODEPOINTS {
            return Err(driver_error(
                ErrorCode::InvalidRequest,
                format!("native keyboard input exceeds {MAX_TYPE_CODEPOINTS} codepoints"),
                false,
            ));
        }
        let context = self.context(page_id).await?;
        if let Some(expected) = &command.expected_url {
            let tree = self
                .transport
                .send(
                    "browsingContext.getTree",
                    json!({"root": context, "maxDepth": 0}),
                )
                .await?;
            let current = tree
                .pointer("/contexts/0/url")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if current != expected {
                return Err(driver_error(
                    ErrorCode::VerificationFailed,
                    format!("page URL is {current}, not the expected {expected}"),
                    false,
                ));
            }
        }
        let (context, selector, alternate_role) = match self
            .resolve_input_target(
                page_id,
                &context,
                &command.selector,
                command.target.as_ref(),
            )
            .await
        {
            Ok((context, selector)) => (context, selector, false),
            Err(error) if error.code == ErrorCode::TargetNotFound => {
                let Some(alternate) = command
                    .target
                    .as_ref()
                    .and_then(worker_pool::alternate_text_input_role)
                else {
                    return Err(error);
                };
                let (context, selector) = self
                    .resolve_input_target(page_id, &context, &command.selector, Some(&alternate))
                    .await?;
                (context, selector, true)
            }
            Err(error) => return Err(error),
        };
        let selector_json = serde_json::to_string(&selector)
            .map_err(|error| driver_error(ErrorCode::InvalidRequest, error.to_string(), false))?;
        let value_json = serde_json::to_string(&command.value)
            .map_err(|error| driver_error(ErrorCode::InvalidRequest, error.to_string(), false))?;
        let private_frame = command
            .target
            .as_ref()
            .is_some_and(|target| !target.frame_path.is_empty());
        let classify = worker_pool::typed_focus::TYPING_TARGET_SCRIPT;
        let selection_script = format!(
            r#"(() => {{
                {classify}
                const element = {COMPOSED_QUERY}({selector_json});
                if (!element) return 'missing-target';
                const kind = typingTargetKind(element);
                if (kind === 'uneditable') return kind;
                if (kind === 'text') return 'not-select';
                if ({alternate_role}) return 'uneditable';
                const wanted = {value_json};
                if (kind === 'checkable') {{
                    if (wanted !== 'true' && wanted !== 'false') return 'invalid-checked';
                    const checked = wanted === 'true';
                    if (element.type === 'radio' && !checked) return 'radio-uncheck';
                    if (element.checked !== checked) element.click();
                    return `checked:${{element.checked}}`;
                }}
                const norm = s => s.trim().toLowerCase();
                const byValue = [...element.options].filter(option => option.value === wanted);
                const options = byValue.length ? byValue : [...element.options].filter(option =>
                    norm(option.label) === norm(wanted) || norm(option.textContent) === norm(wanted));
                if (!options.length) return 'missing';
                if (options.length !== 1) return 'ambiguous';
                if (options[0].disabled) return 'disabled';
                element.value = options[0].value;
                element.dispatchEvent(new Event('input', {{bubbles: true}}));
                element.dispatchEvent(new Event('change', {{bubbles: true}}));
                if (element.value !== options[0].value) return 'missing';
                return {private_frame} ? 'selected:[redacted]' : `selected:${{element.value}}`;
            }})()"#
        );
        let selection = self
            .transport
            .send(
                "script.evaluate",
                json!({
                    "expression": selection_script,
                    "target": {"context": context, "sandbox": COMPANION_SANDBOX},
                    "awaitPromise": false,
                    "resultOwnership": "none",
                }),
            )
            .await?;
        match selection.pointer("/result/value").and_then(Value::as_str) {
            Some("missing-target") => {
                return Err(driver_error(
                    if command.target.is_some() {
                        ErrorCode::TargetNotFound
                    } else {
                        ErrorCode::NotFound
                    },
                    "native input target was not found",
                    false,
                ))
            }
            Some("uneditable") => {
                return Err(driver_error(
                    ErrorCode::InvalidRequest,
                    worker_pool::typed_focus::NOT_EDITABLE_MESSAGE,
                    false,
                ))
            }
            Some(value) if value.starts_with("selected:") => {
                let selected_value = value.trim_start_matches("selected:");
                let mut evidence = vec![
                    Evidence::Element {
                        selector: command.selector.clone(),
                        text: Some(
                            if private_frame {
                                "[redacted]"
                            } else {
                                selected_value
                            }
                            .into(),
                        ),
                    },
                    Evidence::Configuration {
                        name: "typedControlKind".into(),
                        value: "select".into(),
                    },
                    self.evidence(InteractionPath::ExtensionApi),
                ];
                evidence.extend(
                    form_control_validity_evidence(&self.transport, &context, &selector_json)
                        .await?,
                );
                return Ok(self.with_redaction_diagnostics(evidence));
            }
            Some("missing") | Some("disabled") => {
                return Err(driver_error(
                    ErrorCode::TargetNotFound,
                    "select option value is missing or disabled",
                    false,
                ))
            }
            Some("ambiguous") => {
                return Err(driver_error(
                    ErrorCode::TargetAmbiguous,
                    "select option value is ambiguous",
                    false,
                ))
            }
            Some("not-select") => {}
            Some(value @ ("checked:true" | "checked:false")) => {
                let mut evidence = vec![
                    Evidence::Element {
                        selector: command.selector.clone(),
                        text: Some(value.trim_start_matches("checked:").into()),
                    },
                    Evidence::Configuration {
                        name: "typedControlKind".into(),
                        value: "checkable".into(),
                    },
                    self.evidence(InteractionPath::ExtensionApi),
                ];
                evidence.extend(
                    form_control_validity_evidence(&self.transport, &context, &selector_json)
                        .await?,
                );
                return Ok(self.with_redaction_diagnostics(evidence));
            }
            Some("invalid-checked") | Some("radio-uncheck") => {
                return Err(driver_error(
                    ErrorCode::InvalidRequest,
                    "checkable control requires a valid supported checked state",
                    false,
                ))
            }
            _ => {
                return Err(driver_error(
                    ErrorCode::BrowserCommandFailed,
                    "Firefox select probe returned an invalid result",
                    false,
                ))
            }
        }
        let shared_id = self
            .resolve_element(&context, &selector, command.target.is_some())
            .await?;
        self.behavioral_scroll_into_view_if_needed(&context, &shared_id)
            .await?;
        let path =
            self.with_session_random(|random| self.mouse_simulator.generate_approach_path(random));
        self.perform_pointer_click(&context, &shared_id, Some(&path), &[])
            .await?;
        // A page may swap the field for an editor as it takes focus; keys sent
        // before focus settles land in the field being removed.
        let replaced = settle_typing_focus(&self.transport, &context, &selector_json).await?;

        let humanize = self.humanization_enabled.load(Ordering::Relaxed);
        // A simulated mistake can trigger a page action before the correction
        // arrives, such as advancing focus to the next code box.
        let literal_typing = (!humanize).then(|| {
            TypingSimulator::new(
                behavioral_engine::TextConfig::default()
                    .with_correction_probability(0.0)
                    .with_copy_paste_probability(0.0),
            )
        });
        let simulator = literal_typing.as_ref().unwrap_or(&self.typing_simulator);
        let typing_actions = self.with_session_random(|random| {
            let mut actions = Vec::new();
            if humanize {
                let config = BehavioralConfig {
                    session_jitter: self.session_jitter,
                    ..BehavioralConfig::default()
                };
                let pause_ms = session_pause(random, &config).as_millis() as u64;
                if pause_ms > 0 {
                    actions.push(behavioral_engine::TypingAction::Pause {
                        duration_ms: pause_ms,
                    });
                }
            }
            actions.extend(simulator.generate_with_clear(
                random,
                &command.value,
                command.clear_first,
            ));
            actions
        });

        let bidi_actions = Self::behavioral_typing_to_bidi(&context, &typing_actions);

        self.transport
            .send("input.performActions", bidi_actions)
            .await?;
        let typed = if command
            .target
            .as_ref()
            .is_some_and(|target| !target.frame_path.is_empty())
        {
            "[redacted]".to_owned()
        } else if replaced {
            read_focused_text(&self.transport, &context).await?
        } else {
            // Enter in the text submits the form; once the page navigates
            // the control is gone and cannot be read back.
            match read_typed_control_value(&self.transport, &context, &selector_json).await {
                Ok(value) => value,
                Err(_) if command.value.contains(['\n', '\r']) => {
                    command.value.replace(['\n', '\r'], "")
                }
                Err(error) => return Err(error),
            }
        };
        let mut evidence = vec![
            Evidence::Element {
                selector: command.selector.clone(),
                text: Some(typed),
            },
            Evidence::Configuration {
                name: "typedControlKind".into(),
                value: "text".into(),
            },
            self.evidence(InteractionPath::EngineNative),
        ];
        if alternate_role {
            evidence.push(worker_pool::typed_focus::alternate_role_evidence());
        }
        if replaced {
            evidence.push(Evidence::Configuration {
                name: "typedControlReplaced".into(),
                value: "true".into(),
            });
        }
        // Only record humanization evidence when timing was actually
        // synthesized; a session that did not opt in drives input directly.
        if humanize {
            evidence.push(Evidence::Humanization {
                engine: "behavioral-engine".to_owned(),
                actions: u32::try_from(typing_actions.len()).unwrap_or(u32::MAX),
                synthesized_ms: behavioral_engine::synthesized_total_ms(&typing_actions),
            });
        }
        // A replaced field is gone or inert; the replacement has no validity
        // state of its own to report.
        match form_control_validity_evidence(&self.transport, &context, &selector_json).await {
            Ok(validity) => evidence.extend(validity),
            Err(_) if replaced || command.value.contains(['\n', '\r']) => {}
            Err(error) => return Err(error),
        }
        Ok(self.with_redaction_diagnostics(evidence))
    }

    pub(super) async fn press_key_command(
        &self,
        page_id: &PageId,
        command: &types::PressKeyCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        let top_context = self.context(page_id).await?;
        let context = if let Some(target) = &command.target {
            let (context, selector) = self
                .resolve_input_target(page_id, &top_context, "", Some(target))
                .await?;
            // Only the exact-selector shortcut leaves the ordinal unresolved.
            // Shadow and semantic selectors already identify one ranked node.
            let ordinal = target.ordinal.filter(|_| {
                target.shadow_path.is_empty() && dom_engine::exact_target_selector(target).is_some()
            });
            self.prepare_key_focus(&context, Some(&selector), ordinal)
                .await?;
            context
        } else {
            self.prepare_key_focus(&top_context, None, None).await?;
            top_context.clone()
        };
        self.transport
            .send("input.performActions", key_press_actions(&context, command))
            .await?;
        // The key is already pressed: a page it navigated away has no focused
        // control to report, and that is not a failed press.
        let focused = self
            .focused_control(&top_context)
            .await
            .unwrap_or_else(|error| {
                tracing::debug!(?error, "focused control unreadable after a key press");
                None
            });
        Ok(self.with_redaction_diagnostics(vec![
            Evidence::KeyPress {
                key: command.key.clone(),
                modifiers: command.modifiers.clone(),
                focused,
            },
            self.evidence(InteractionPath::EngineNative),
        ]))
    }

    /// BiDi can acknowledge keys in a background tab without delivering them.
    /// Page activation is explicit, so require keyboard focus before dispatch.
    async fn prepare_key_focus(
        &self,
        context: &str,
        selector: Option<&str>,
        ordinal: Option<usize>,
    ) -> Result<(), CommandError> {
        let expression = match selector {
            Some(selector) => format!(
                r#"(() => {{
                const matches = {COMPOSED_QUERY_ALL}({selector}), ordinal = {ordinal};
                if (ordinal === null && matches.length > 1) return 'ambiguous';
                const el = matches[ordinal ?? 0];
                if (!el) return null;
                if (document.hidden) return 'inactive';
                el.focus();
                if (el.getRootNode().activeElement !== el) return false;
                return document.hasFocus() || 'inactive';
            }})()"#,
                selector = json!(selector),
                ordinal = json!(ordinal)
            ),
            None => "document.hasFocus() || 'inactive'".to_owned(),
        };
        let response = self
            .transport
            .send(
                "script.evaluate",
                json!({
                    "expression": expression,
                    "target": {"context": context, "sandbox": COMPANION_SANDBOX},
                    "awaitPromise": false,
                    "resultOwnership": "none",
                }),
            )
            .await?;
        if response.pointer("/result/type").and_then(Value::as_str) == Some("null") {
            return Err(driver_error(
                ErrorCode::TargetNotFound,
                "native input target was not found",
                false,
            ));
        }
        match response.pointer("/result/value") {
            Some(Value::String(result)) if result == "inactive" => Err(driver_error(
                ErrorCode::InvalidRequest,
                "activate the Firefox page before pressing a key",
                false,
            )),
            Some(Value::String(result)) if result == "ambiguous" => Err(driver_error(
                ErrorCode::TargetAmbiguous,
                "Firefox key target matches multiple elements",
                false,
            )),
            Some(Value::Bool(true)) => Ok(()),
            Some(Value::Bool(false)) => Err(driver_error(
                ErrorCode::InvalidRequest,
                "target cannot take focus",
                false,
            )),
            _ => Err(driver_error(
                ErrorCode::BrowserCommandFailed,
                "Firefox focus probe returned an invalid result",
                false,
            )),
        }
    }

    /// Follow the active frame's BiDi window reference from the top document.
    async fn focused_control(
        &self,
        context: &str,
    ) -> Result<Option<types::FocusedControl>, CommandError> {
        let script = dom_engine::focused_control_function();
        let mut context = context.to_owned();
        for _ in 0..=MAX_FRAME_PATH_DEPTH {
            let response = self
                .transport
                .send(
                    "script.evaluate",
                    json!({
                        "expression": format!("({script})(document, frame => frame.contentWindow)"),
                        "target": {"context": context, "sandbox": COMPANION_SANDBOX},
                        "awaitPromise": false,
                        "resultOwnership": "none",
                    }),
                )
                .await?;
            if let Some(child) = response
                .pointer("/result/value/context")
                .and_then(Value::as_str)
            {
                context = child.to_owned();
                continue;
            }
            return response
                .pointer("/result/value")
                .and_then(Value::as_str)
                .map(serde_json::from_str)
                .transpose()
                .map_err(|error| {
                    driver_error(ErrorCode::BrowserCommandFailed, error.to_string(), false)
                });
        }
        Ok(None)
    }
}

/// One key source: the modifiers go down, the key is pressed, and the
/// modifiers come up in reverse.
fn key_press_actions(context: &str, command: &types::PressKeyCommand) -> Value {
    let held = ordered_modifiers(&command.modifiers);
    let key = key_stroke(&command.key, &held).webdriver;
    let down = |value: String| json!({"type": "keyDown", "value": value});
    let up = |value: String| json!({"type": "keyUp", "value": value});
    let mut actions = held
        .iter()
        .map(|modifier| down(modifier_stroke(*modifier).webdriver))
        .collect::<Vec<_>>();
    actions.push(down(key.clone()));
    actions.push(up(key));
    actions.extend(
        held.iter()
            .rev()
            .map(|modifier| up(modifier_stroke(*modifier).webdriver)),
    );
    json!({
        "context": context,
        "actions": [{
            "type": "key",
            "id": "automation-runtime-press-key",
            "actions": actions,
        }]
    })
}
