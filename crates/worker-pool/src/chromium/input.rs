use super::*;
use crate::keys::{key_stroke, modifier_mask, modifier_stroke, ordered_modifiers, KeyStroke};
use crate::targeting::{page_focused_control, TypingTarget};

#[async_trait]
impl crate::InputEngine for ChromiumWorker {
    async fn click(
        &self,
        page_id: &PageId,
        command: &ClickCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        let page = self.page_handle(page_id).await?;
        // One closed-session-shaped retry for the whole click, composed
        // with (not replacing) the stale-target drift retry below: set the
        // first time `recover_transient_click_loss` allows a retry, and
        // never unset, so a second closed-session error anywhere in this
        // click -- predispatch or inside `dispatch_click` -- just fails.
        let mut closed_session_retried = false;
        // One re-resolve for a target the page re-rendered away between
        // resolution and dispatch: set the first time a pre-dispatch read
        // of the resolved element fails `target detached`, and never unset,
        // so a second detach just fails. Only the steps before
        // `click_future` below consult it; nothing inside that future is
        // retried on a detach, so a click that landed is never repeated.
        let mut detach_retried = false;
        // `attempt` bounds only the stale-target drift retry below (each
        // drift continue increments it); the closed-session continues do
        // not touch it, since that retry is bounded separately by
        // `closed_session_retried`. A `for attempt in 0..=N` here would be
        // unsound: a closed-session continue at `attempt == N` loops back
        // without ever incrementing past the drift bound, so the compiler
        // could not see the loop as bounded and an `unreachable!()` after
        // it would be reachable. `loop` has no such fallthrough to guard.
        let mut attempt: usize = 0;
        loop {
            // A target that is not on the page yet is the runtime's wait,
            // before this call; only a target lost after resolution below
            // re-resolves.
            let resolved = match self
                .resolve_target(page_id, &page, &command.selector, command.target.as_ref())
                .await
            {
                Ok(resolved) => resolved,
                Err(error) if should_retry_click_target_detach(detach_retried, &error) => {
                    detach_retried = true;
                    continue;
                }
                Err(error)
                    if self
                        .recover_transient_click_loss(
                            page_id,
                            ClickDispatchPhase::BeforePress,
                            &error,
                            &mut closed_session_retried,
                        )
                        .await =>
                {
                    continue;
                }
                Err(error) => return Err(error),
            };
            // A plain click on a download link otherwise vanishes: headless
            // Chromium drops the file and the outcome carries no evidence.
            // Route through the armed capture path so the file lands in the
            // session's downloads with Download evidence.
            let front = self.bring_page_to_front(&page).await;
            let (text, scrolled) = match resolved.prepare_click(&page).await {
                Ok((true, _, _)) => {
                    ensure_automatic_download_modifier_support(&command.modifiers)?;
                    drop(front);
                    return crate::EventsEngine::click_and_wait_for_download(
                        self,
                        page_id,
                        &ClickAndWaitForDownloadCommand {
                            selector: command.selector.clone(),
                            target: command.target.clone(),
                            timeout_ms: 30_000,
                        },
                    )
                    .await;
                }
                Ok((false, text, scrolled)) => (text, scrolled),
                Err(error)
                    if should_retry_plain_click_target_drift(command.boundary, attempt, &error) =>
                {
                    attempt += 1;
                    tokio::time::sleep(PLAIN_CLICK_TARGET_DRIFT_DELAY).await;
                    continue;
                }
                Err(error) if should_retry_click_target_detach(detach_retried, &error) => {
                    detach_retried = true;
                    continue;
                }
                Err(error) => return Err(error),
            };
            let humanized = crate::SessionSettings::humanization_enabled(self);
            // A coordinate-based dispatch, humanized or not, needs the target
            // on-screen and out of any scrolled container's clip; best-effort,
            // like `bring_page_to_front` above.
            if !scrolled {
                if let Err(error) = resolved.scroll_into_view(&page).await {
                    tracing::debug!(?error, "scroll-into-view before click dispatch failed");
                }
            }
            // The last read of the resolved element, on both the humanized
            // and the plain path; no input has been dispatched yet.
            let target = match resolved.clickable_point(&page).await {
                Ok(Some(point)) => point,
                Ok(None) => {
                    return Err(driver_error(
                        ErrorCode::BrowserCommandFailed,
                        "target has no clickable point",
                    ))
                }
                Err(error)
                    if should_retry_plain_click_target_drift(command.boundary, attempt, &error) =>
                {
                    attempt += 1;
                    tokio::time::sleep(PLAIN_CLICK_TARGET_DRIFT_DELAY).await;
                    continue;
                }
                Err(error) if should_retry_click_target_detach(detach_retried, &error) => {
                    detach_retried = true;
                    continue;
                }
                Err(error)
                    if self
                        .recover_transient_click_loss(
                            page_id,
                            ClickDispatchPhase::BeforePress,
                            &error,
                            &mut closed_session_retried,
                        )
                        .await =>
                {
                    continue;
                }
                Err(error) => return Err(error),
            };
            match resolved.receives_pointer(&page).await {
                Ok(hit) => {
                    if let Err(error) = pointer_check(hit) {
                        if should_retry_click_target_detach(detach_retried, &error) {
                            detach_retried = true;
                            continue;
                        }
                        return Err(error);
                    }
                }
                Err(error) if should_retry_click_target_detach(detach_retried, &error) => {
                    detach_retried = true;
                    continue;
                }
                Err(error) => return Err(error),
            }
            let mut click_future: std::pin::Pin<
                Box<dyn std::future::Future<Output = Result<(), CommandError>> + Send + '_>,
            > = if humanized {
                Box::pin(self.humanized_click(&page, target, &command.modifiers))
            } else {
                Box::pin(self.dispatch_click_recovering_transient_loss(
                    page_id,
                    &page,
                    target,
                    command,
                    &mut closed_session_retried,
                ))
            };
            // A click that opens alert()/confirm()/prompt() blocks the
            // renderer, so the click's own CDP round trip may never return
            // a response. Race it against a dialog having opened on this
            // page instead of waiting on it unconditionally.
            let dialog = tokio::select! {
                result = &mut click_future => {
                    drop(click_future);
                    match result {
                        Ok(()) => {
                            return Ok(vec![
                                Evidence::Element {
                                    selector: command.selector.clone(),
                                    text,
                                },
                                resolved.evidence,
                            ]);
                        }
                        Err(error)
                            if should_retry_plain_click_target_drift(
                                command.boundary,
                                attempt,
                                &error,
                            ) =>
                        {
                            attempt += 1;
                            tokio::time::sleep(PLAIN_CLICK_TARGET_DRIFT_DELAY).await;
                            continue;
                        }
                        Err(error) => return Err(error),
                    }
                }
                dialog = self.wait_for_pending_dialog(page_id) => dialog,
            };
            // A dialog opened while the click future was still resolving.
            // The renderer is blocked showing it, so that future's own CDP
            // round trip may never get a response — don't wait on it.
            // The dialog firing is proof the click landed; report it right
            // away so the caller can call `dialog` next.
            drop(click_future);
            return Ok(vec![
                Evidence::Element {
                    selector: command.selector.clone(),
                    text,
                },
                resolved.evidence,
                dialog_opened_evidence(&dialog),
            ]);
        }
    }

    async fn click_xy(
        &self,
        page_id: &PageId,
        x: f64,
        y: f64,
    ) -> Result<Vec<Evidence>, CommandError> {
        if !x.is_finite() || !y.is_finite() {
            return Err(driver_error(
                ErrorCode::InvalidRequest,
                "vision click coordinates must be finite",
            ));
        }
        let page = self.page_handle(page_id).await?;
        page.click(Point { x, y })
            .await
            .map_err(|error| driver_error(ErrorCode::BrowserCommandFailed, error))?;
        Ok(vec![Evidence::Configuration {
            name: "visionClick".into(),
            value: format!("{x},{y}"),
        }])
    }

    async fn type_text(
        &self,
        page_id: &PageId,
        command: &TypeTextCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        let page = self.page_handle(page_id).await?;
        if is_extension_page(&page).await {
            return Err(extension_page_refusal(&page, "type into").await);
        }
        if let Some(expected) = &command.expected_url {
            let current = page
                .url()
                .await
                .map_err(command_failed)?
                .unwrap_or_default();
            if &current != expected {
                return Err(driver_error(
                    ErrorCode::VerificationFailed,
                    format!("page URL is {current}, not the expected {expected}"),
                ));
            }
        }
        let (resolved, alternate_role) = match self
            .resolve_target(page_id, &page, &command.selector, command.target.as_ref())
            .await
        {
            Err(error) if error.code == ErrorCode::TargetAmbiguous => {
                match command.target.as_ref().and_then(crate::textbox_target) {
                    Some(textbox) => (
                        self.resolve_target(page_id, &page, &command.selector, Some(&textbox))
                            .await
                            .map_err(|_| error)?,
                        false,
                    ),
                    None => return Err(error),
                }
            }
            Err(error) if error.code == ErrorCode::TargetNotFound => {
                let Some(alternate) = command
                    .target
                    .as_ref()
                    .and_then(crate::alternate_text_input_role)
                else {
                    return Err(error);
                };
                (
                    self.resolve_target(page_id, &page, &command.selector, Some(&alternate))
                        .await?,
                    true,
                )
            }
            resolved => (resolved?, false),
        };
        let target_kind = resolved.typing_target(&page).await?;
        if matches!(target_kind, TypingTarget::Uneditable)
            || (alternate_role && !matches!(target_kind, TypingTarget::Text))
        {
            return Err(driver_error(
                ErrorCode::InvalidRequest,
                crate::typed_focus::NOT_EDITABLE_MESSAGE,
            ));
        }
        let _front = self.bring_page_to_front(&page).await;
        let mut humanization_evidence = None;
        let mut replaced = false;
        let (observed, control_kind) = if matches!(target_kind, TypingTarget::Checkable) {
            let checked = command.value.parse::<bool>().map_err(|_| {
                driver_error(
                    ErrorCode::InvalidRequest,
                    "checkable controls require a boolean value",
                )
            })?;
            (
                resolved.set_checked(&page, checked).await?.to_string(),
                "checkable",
            )
        } else if matches!(target_kind, TypingTarget::Select) {
            (
                resolved.select_option(&page, &command.value).await?,
                "select",
            )
        } else if crate::SessionSettings::humanization_enabled(self) {
            refuse_dialog_covered_field(&page, &resolved).await?;
            let synthesized = self
                .humanized_type_text(&page, &resolved, &command.value, command.clear_first)
                .await?;
            humanization_evidence = Some(Evidence::Humanization {
                engine: "behavioral-engine".to_owned(),
                actions: synthesized.0,
                synthesized_ms: synthesized.1,
            });
            replaced = synthesized.2;
            // Enter in the text submits the form; when the page navigates
            // the control is gone and cannot be read back.
            let submitted_with_enter = command.value.contains(['\n', '\r']);
            let read_back = if replaced {
                resolved.focused_text(&page).await.map(Some)
            } else {
                resolved.value(&page).await
            };
            let observed = match read_back {
                Ok(value) => value.unwrap_or_default(),
                Err(_) if submitted_with_enter => command.value.replace(['\n', '\r'], ""),
                Err(error) => return Err(error),
            };
            (observed, "text")
        } else {
            refuse_dialog_covered_field(&page, &resolved).await?;
            // The field is read before a trailing Enter, which may submit
            // and replace the page.
            let text = command.value.trim_end_matches(['\n', '\r']);
            replaced = resolved.type_text(&page, text, command.clear_first).await?;
            let observed = if replaced {
                resolved.focused_text(&page).await?
            } else {
                resolved.value(&page).await?.unwrap_or_default()
            };
            for _ in text.len()..command.value.len() {
                resolved.press_enter(&page).await?;
            }
            (observed, "text")
        };
        // A replaced field is gone or inert; the replacement has no validity
        // state of its own to report.
        let validity = match resolved.form_control_validity(&page).await {
            Ok(validity) => validity,
            Err(_) if replaced || command.value.contains(['\n', '\r']) => {
                crate::targeting::FormControlValidity {
                    valid: true,
                    validation_message: String::new(),
                }
            }
            Err(error) => return Err(error),
        };
        let mut evidence = vec![
            Evidence::Element {
                selector: command.selector.clone(),
                text: Some(observed),
            },
            Evidence::Configuration {
                name: "typedControlKind".into(),
                value: control_kind.into(),
            },
            Evidence::Configuration {
                name: "formControlValid".into(),
                value: validity.valid.to_string(),
            },
            Evidence::Configuration {
                name: "formControlValidationMessage".into(),
                value: validity.validation_message,
            },
            resolved.evidence,
        ];
        if alternate_role {
            evidence.push(crate::typed_focus::alternate_role_evidence());
        }
        if replaced {
            evidence.push(Evidence::Configuration {
                name: "typedControlReplaced".into(),
                value: "true".into(),
            });
        }
        if let Some(humanization) = humanization_evidence {
            evidence.push(humanization);
        }
        Ok(evidence)
    }

    async fn press_key(
        &self,
        page_id: &PageId,
        command: &types::PressKeyCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        let page = self.page_handle(page_id).await?;
        if is_extension_page(&page).await {
            return Err(extension_page_refusal(&page, "press keys in").await);
        }
        let held = ordered_modifiers(&command.modifiers);
        let prepare = async {
            let resolved = match &command.target {
                Some(target) => {
                    let resolved = self
                        .resolve_target(page_id, &page, "", Some(target))
                        .await?;
                    if !resolved.focus(&page).await? {
                        return Err(driver_error(
                            ErrorCode::InvalidRequest,
                            "target cannot take focus",
                        ));
                    }
                    Some(resolved)
                }
                None => None,
            };
            let front = self.bring_page_to_front(&page).await;
            let session = resolved
                .as_ref()
                .map_or(&page, |target| target.execution_page(&page));
            for (index, modifier) in held.iter().enumerate() {
                use chromiumoxide::cdp::browser_protocol::input::DispatchKeyEventType;
                let mask = modifier_mask(&held[..=index]);
                let stroke = modifier_stroke(*modifier);
                dispatch_stroke(session, DispatchKeyEventType::RawKeyDown, &stroke, mask).await?;
            }
            Ok((resolved, front))
        };
        // A dialog already open, or raised by focus or a modifier, prevents
        // the requested key from being dispatched. Leave it for handleDialog.
        let (resolved, _front) = tokio::select! {
            biased;
            _ = self.wait_for_pending_dialog(page_id) => return Err(key_blocked_by_dialog()),
            ready = prepare => ready?,
        };
        if self.pending_dialogs.lock().await.contains_key(page_id) {
            return Err(key_blocked_by_dialog());
        }
        let session = resolved
            .as_ref()
            .map_or(&page, |resolved| resolved.execution_page(&page));
        let press = async {
            dispatch_key(session, &command.key, &held).await?;
            // The key is already pressed: a page it navigated away has no
            // focused control to report, and that is not a failed press.
            let focused = match self.browser_handle().await {
                Ok(browser) => page_focused_control(&page, &browser).await,
                Err(error) => Err(error),
            };
            Ok::<_, CommandError>(focused.unwrap_or_else(|error| {
                tracing::debug!(?error, "focused control unreadable after a key press");
                None
            }))
        };
        // An open dialog blocks the renderer, so neither the key dispatch nor
        // the focus read would answer.
        let (focused, dialog) = tokio::select! {
            focused = press => (focused?, None),
            dialog = self.wait_for_pending_dialog(page_id) => (None, Some(dialog)),
        };
        let mut evidence = vec![Evidence::KeyPress {
            key: command.key.clone(),
            modifiers: command.modifiers.clone(),
            focused,
        }];
        evidence.extend(resolved.map(|resolved| resolved.evidence));
        evidence.extend(dialog.as_ref().map(dialog_opened_evidence));
        Ok(evidence)
    }

    async fn upload_files(
        &self,
        page_id: &PageId,
        command: &UploadFilesCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        let page = self.page_handle(page_id).await?;
        if is_extension_page(&page).await {
            return Err(extension_page_refusal(&page, "upload files to").await);
        }
        let resolved_uploads = crate::upload::resolve_upload_sources(
            &command.paths,
            &self.upload_roots,
            Some(&self.artifacts),
            Some(&self.session_id),
            Some(&self.download_dir),
        )
        .await?;
        let browser = self.browser_handle().await?;
        let resolved = resolve_target_with_visibility(
            page_id,
            &page,
            &command.selector,
            command.target.as_ref(),
            false,
            Some(&browser),
        )
        .await?;
        let mut upload_cache = self.upload_cache.lock().await;
        let resolved_uploads = upload_cache.prepare(resolved_uploads)?;
        let paths = &resolved_uploads.paths;
        let path_strings = paths
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        if let Some(encoded) = resolved.form_control(&page).await? {
            refuse_shown_files_on_control(&encoded, &path_strings)?;
        }
        let digests = crate::upload::content_digests(paths)?;
        upload_cache.commit(resolved_uploads);
        resolved.set_files(&page, path_strings).await?;
        Ok(vec![
            Evidence::Upload {
                selector: command.selector.clone(),
                paths: crate::upload::opaque_upload_paths(&command.paths),
                sha256: digests,
            },
            resolved.evidence,
        ])
    }

    async fn control_action(
        &self,
        page_id: &PageId,
        command: &ControlActionCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        let enters_text = !matches!(
            command.action,
            types::ControlAction::SetChecked { .. }
                | types::ControlAction::SelectOne { .. }
                | types::ControlAction::SelectMany { .. }
                | types::ControlAction::Activate
        );
        if enters_text {
            let page = self.page_handle(page_id).await?;
            if is_extension_page(&page).await {
                return Err(extension_page_refusal(&page, "type into").await);
            }
        }
        crate::control_action_fill::run(self, page_id, command).await
    }
}

/// The type and message of a dialog that opened during an input dispatch.
fn dialog_opened_evidence((kind, message): &(String, String)) -> Evidence {
    Evidence::Configuration {
        name: "dialogOpened".into(),
        value: format!("{kind}: {message}"),
    }
}

fn key_blocked_by_dialog() -> CommandError {
    driver_error(
        ErrorCode::VerificationFailed,
        "a dialog blocked the key before dispatch; handle the dialog first",
    )
}

/// Presses the main key, then releases it and the held modifiers in reverse.
async fn dispatch_key(
    page: &Page,
    key: &types::Key,
    held: &[types::ClickModifier],
) -> Result<(), CommandError> {
    use chromiumoxide::cdp::browser_protocol::input::DispatchKeyEventType;

    let mask = modifier_mask(held);
    let stroke = key_stroke(key, held);
    let press = if stroke.text.is_some() {
        DispatchKeyEventType::KeyDown
    } else {
        DispatchKeyEventType::RawKeyDown
    };
    dispatch_stroke(page, press, &stroke, mask).await?;
    dispatch_stroke(page, DispatchKeyEventType::KeyUp, &stroke, mask).await?;
    for (index, modifier) in held.iter().enumerate().rev() {
        let mask = modifier_mask(&held[..index]);
        let stroke = modifier_stroke(*modifier);
        dispatch_stroke(page, DispatchKeyEventType::KeyUp, &stroke, mask).await?;
    }
    Ok(())
}

async fn dispatch_stroke(
    page: &Page,
    event_type: chromiumoxide::cdp::browser_protocol::input::DispatchKeyEventType,
    stroke: &KeyStroke,
    mask: i64,
) -> Result<(), CommandError> {
    use chromiumoxide::cdp::browser_protocol::input::{
        DispatchKeyEventParams, DispatchKeyEventType,
    };
    let types_text = matches!(event_type, DispatchKeyEventType::KeyDown);
    let mut params = DispatchKeyEventParams::builder()
        .r#type(event_type)
        .key(&stroke.key)
        .code(&stroke.code)
        .windows_virtual_key_code(stroke.key_code)
        .modifiers(mask);
    if let Some(text) = stroke.text.as_ref().filter(|_| types_text) {
        params = params.text(text).unmodified_text(text);
    }
    let params = params
        .build()
        .map_err(|error| driver_error(ErrorCode::BrowserCommandFailed, error))?;
    page.execute(params).await.map_err(command_failed)?;
    Ok(())
}
