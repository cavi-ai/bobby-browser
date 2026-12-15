use super::*;
use crate::targeting::TypingTarget;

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
                Evidence::Configuration {
                    name: "dialogOpened".into(),
                    value: format!("{}: {}", dialog.0, dialog.1),
                },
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
        let resolved = match self
            .resolve_target(page_id, &page, &command.selector, command.target.as_ref())
            .await
        {
            Err(error) if error.code == ErrorCode::TargetAmbiguous => {
                match command.target.as_ref().and_then(crate::textbox_target) {
                    Some(textbox) => self
                        .resolve_target(page_id, &page, &command.selector, Some(&textbox))
                        .await
                        .map_err(|_| error)?,
                    None => return Err(error),
                }
            }
            resolved => resolved?,
        };
        let target_kind = resolved.typing_target(&page).await?;
        if matches!(target_kind, TypingTarget::Uneditable) {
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
