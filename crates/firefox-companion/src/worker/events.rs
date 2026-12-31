use super::*;

const DOWNLOAD_FILE_POLL: Duration = Duration::from_millis(100);

#[async_trait]
impl worker_pool::EventsEngine for FirefoxCompanionWorker {
    async fn page_health(
        &self,
        page_id: &PageId,
        command: &types::PageHealthCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        let context = self.context(page_id).await?;
        let (entries, dropped) = self.page_health.read(&context, command.clear);
        Ok(vec![Evidence::PageHealth { entries, dropped }])
    }

    async fn take_page_health(&self, page_id: &PageId) -> Vec<types::PageHealthEntry> {
        match self.context(page_id).await {
            Ok(context) => self.page_health.take_new(&context),
            Err(_) => Vec::new(),
        }
    }

    async fn click_and_wait_for_popup(
        &self,
        page_id: &PageId,
        command: &ClickAndWaitForPopupCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        let opener = self.context(page_id).await?;
        let mut events = self.transport.subscribe_events().ok_or_else(|| {
            driver_error(
                ErrorCode::BrowserCommandFailed,
                "Firefox BiDi transport cannot observe popup contexts",
                false,
            )
        })?;
        // Capture the discovery generation before the click creates the popup.
        // A ticket opened afterward treats that already-known target as stale.
        let popup_page_id = PageId::new();
        let binding = self
            .observer
            .begin_page_binding(&self.current_lease(), &popup_page_id)
            .await?;
        let click_command = ClickCommand {
            selector: command.selector.clone(),
            target: command.target.clone(),
            boundary: true,
            expected_url: None,
            modifiers: Vec::new(),
        };
        let deadline =
            tokio::time::Instant::now() + Duration::from_millis(command.timeout_ms.max(1));
        let click = worker_pool::InputEngine::click(self, page_id, &click_command);
        // Consume contextCreated while the popup is still blank. Waiting for
        // native click completion lets its navigation outrun the title proof.
        let bind_popup = async {
            let (popup_context, popup_url) = tokio::time::timeout_at(deadline, async {
                loop {
                    let event = events.recv().await.map_err(|_| {
                        driver_error(
                            ErrorCode::BrowserCommandFailed,
                            "Firefox popup event stream closed",
                            false,
                        )
                    })?;
                    if let Some(popup) = popup_context_from_event(&event, &opener) {
                        return Ok::<_, CommandError>(popup);
                    }
                }
            })
            .await
            .map_err(|_| {
                driver_error(
                    ErrorCode::WaitConditionTimedOut,
                    format!(
                        "Firefox popup did not open within {} ms",
                        command.timeout_ms
                    ),
                    false,
                )
            })??;
            tokio::task::yield_now().await;
            while let Ok(event) = events.try_recv() {
                if popup_context_from_event(&event, &opener).is_some() {
                    return Err(driver_error(
                        ErrorCode::TargetAmbiguous,
                        "Firefox click opened multiple popup contexts",
                        false,
                    ));
                }
            }
            let (popup_page_id, title) = self
                .bind_existing_popup(&popup_context, popup_page_id, binding)
                .await?;
            Ok::<_, CommandError>((popup_page_id, title, popup_url))
        };
        let (click_evidence, (popup_page_id, title, popup_url)) =
            tokio::try_join!(click, bind_popup)?;
        let budget = deadline
            .saturating_duration_since(tokio::time::Instant::now())
            .min(worker_pool::navigation_settle::NAVIGATION_SETTLE_CAP);
        let settled = if budget.is_zero() {
            None
        } else {
            // A BiDi read can outlast the settle loop's own budget.
            tokio::time::timeout_at(
                deadline,
                worker_pool::NavigationEngine::settle_page(
                    self,
                    &popup_page_id,
                    budget,
                    Some(&popup_url),
                ),
            )
            .await
            .ok()
            .flatten()
        };
        // Settlement can return a cached read after the context was destroyed.
        let fate = match self.context(&popup_page_id).await {
            Ok(_) => {
                let (url, title) =
                    settled.unwrap_or_else(|| (popup_url, page_title_evidence(title)));
                worker_pool::PopupFate::Open {
                    page_id: popup_page_id,
                    url,
                    title,
                }
            }
            Err(error) if error.code == ErrorCode::NotFound => worker_pool::PopupFate::Closed {
                page_id: popup_page_id,
            },
            Err(error) => return Err(error),
        };
        Ok(worker_pool::popup_evidence(
            page_id.clone(),
            fate,
            click_evidence,
        ))
    }

    async fn click_and_wait_for_download(
        &self,
        page_id: &PageId,
        command: &ClickAndWaitForDownloadCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        let context = self.context(page_id).await?;
        let session = self.session_id.as_ref().ok_or_else(|| {
            driver_error(
                ErrorCode::InvalidRequest,
                "Firefox download requires a runtime session",
                false,
            )
        })?;
        let artifacts = self.artifacts.as_ref().ok_or_else(|| {
            driver_error(
                ErrorCode::InvalidRequest,
                "Firefox download artifact store is not configured",
                false,
            )
        })?;
        let root = self.downloads_dir.as_ref().ok_or_else(|| {
            driver_error(
                ErrorCode::InvalidRequest,
                "Firefox download directory is not configured",
                false,
            )
        })?;
        let directory = format!("download-{}", uuid::Uuid::new_v4());
        let destination = worker_pool::session_download_dir(root, session).join(&directory);
        std::fs::create_dir_all(&destination).map_err(|_| {
            driver_error(
                ErrorCode::PolicyDenied,
                "Firefox download directory is unavailable",
                false,
            )
        })?;
        let destination = std::fs::canonicalize(&destination).map_err(|_| {
            driver_error(
                ErrorCode::PolicyDenied,
                "Firefox download directory is invalid",
                false,
            )
        })?;
        self.transport
            .send(
                "browser.setDownloadBehavior",
                json!({
                    "downloadBehavior": {"type": "allowed", "destinationFolder": destination},
                }),
            )
            .await?;
        let mut events = self.transport.subscribe_events().ok_or_else(|| {
            driver_error(
                ErrorCode::BrowserCommandFailed,
                "Firefox BiDi transport cannot observe downloads",
                false,
            )
        })?;
        // A frame reports its downloads under its own browsing context.
        let contexts = tree_contexts(
            &self
                .transport
                .send("browsingContext.getTree", json!({"root": context}))
                .await?,
        );
        let ours = |event: &crate::bidi::BidiEvent| {
            event
                .params
                .get("context")
                .and_then(Value::as_str)
                .is_some_and(|context| contexts.contains(context))
        };
        let click_evidence = self
            .click_target(
                page_id,
                &ClickCommand {
                    selector: command.selector.clone(),
                    target: command.target.clone(),
                    boundary: true,
                    expected_url: None,
                    modifiers: Vec::new(),
                },
                false,
            )
            .await?;
        let timeout = Duration::from_millis(command.timeout_ms.max(1));
        let (navigation, filename) = tokio::time::timeout(timeout, async {
            loop {
                let event = events.recv().await.map_err(|_| {
                    driver_error(
                        ErrorCode::BrowserCommandFailed,
                        "Firefox download event stream closed",
                        false,
                    )
                })?;
                if event.method == "browsingContext.downloadWillBegin" && ours(&event) {
                    let navigation = event
                        .params
                        .get("navigation")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    let filename = event
                        .params
                        .get("suggestedFilename")
                        .and_then(Value::as_str)
                        .ok_or_else(|| {
                            driver_error(
                                ErrorCode::BrowserCommandFailed,
                                "Firefox download event has no filename",
                                false,
                            )
                        })?;
                    return Ok::<_, CommandError>((navigation, filename.to_owned()));
                }
            }
        })
        .await
        .map_err(|_| {
            driver_error(
                ErrorCode::WaitConditionTimedOut,
                "Firefox download did not begin before timeout",
                false,
            )
        })??;
        let safe_name = std::path::Path::new(&filename)
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| *name == filename && !name.is_empty())
            .ok_or_else(|| {
                driver_error(
                    ErrorCode::BrowserCommandFailed,
                    "Firefox suggested an unsafe download filename",
                    false,
                )
            })?;
        let path = destination.join(safe_name);
        let partial = destination.join(format!("{safe_name}.part"));
        let mut poll = tokio::time::interval_at(
            tokio::time::Instant::now() + DOWNLOAD_FILE_POLL,
            DOWNLOAD_FILE_POLL,
        );
        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        tokio::time::timeout(timeout, async {
            loop {
                // Firefox does not always send `downloadEnd`; a download is also
                // complete once its file exists and its `.part` file is gone.
                let event = tokio::select! {
                    event = events.recv() => event.map_err(|_| {
                        driver_error(
                            ErrorCode::BrowserCommandFailed,
                            "Firefox download event stream closed",
                            false,
                        )
                    })?,
                    _ = poll.tick() => {
                        if path.is_file() && !partial.exists() {
                            return Ok(());
                        }
                        continue;
                    }
                };
                if event.method == "browsingContext.downloadWillBegin" && ours(&event) {
                    return Err(driver_error(
                        ErrorCode::TargetAmbiguous,
                        "Firefox click began multiple downloads",
                        false,
                    ));
                }
                if event.method == "browsingContext.downloadEnd"
                    && ours(&event)
                    && event.params.get("navigation").and_then(Value::as_str)
                        == navigation.as_deref()
                {
                    return match event.params.get("status").and_then(Value::as_str) {
                        Some("complete") => Ok(()),
                        _ => Err(driver_error(
                            ErrorCode::BrowserCommandFailed,
                            "Firefox download was canceled or failed",
                            false,
                        )),
                    };
                }
            }
        })
        .await
        .map_err(|_| {
            driver_error(
                ErrorCode::WaitConditionTimedOut,
                "Firefox download did not complete before timeout",
                false,
            )
        })??;
        let canonical = std::fs::canonicalize(&path).map_err(|_| {
            driver_error(
                ErrorCode::BrowserCommandFailed,
                "Firefox completed download file is unavailable",
                false,
            )
        })?;
        if !canonical.starts_with(&destination) {
            return Err(driver_error(
                ErrorCode::PolicyDenied,
                "Firefox download escaped its owned directory",
                false,
            ));
        }
        let bytes = std::fs::read(&canonical).map_err(|_| {
            driver_error(
                ErrorCode::BrowserCommandFailed,
                "Firefox completed download cannot be read",
                false,
            )
        })?;
        let record = artifacts
            .put(
                session,
                page_id,
                "application/octet-stream",
                "bin",
                &bytes,
                MAX_UPLOAD_BYTES as usize,
            )
            .await
            .map_err(|error| {
                driver_error(
                    ErrorCode::BrowserCommandFailed,
                    format!("Firefox download artifact failed: {error}"),
                    false,
                )
            })?;
        let mut evidence = vec![Evidence::Download {
            filename: safe_name.to_owned(),
            path: format!("artifact://{}", record.artifact_id),
            bytes: record.bytes,
            sha256: record.sha256,
            saved_to: Some(format!("{directory}/{safe_name}")),
        }];
        evidence.extend(click_evidence);
        Ok(evidence)
    }

    async fn network_activity(&self, page_id: &PageId, since_unix_ms: f64) -> Option<Evidence> {
        let context = self.context(page_id).await.ok()?;
        let contexts = [context];
        let pending = self.har_pending.read().await;
        let pending = pending.values().filter_map(|request| {
            request
                .top_context
                .as_ref()
                .is_some_and(|owner| contexts.contains(owner))
                .then_some(&request.entry)
        });
        Some(
            self.har_recorder
                .activity(Some(&contexts), pending, since_unix_ms)
                .await,
        )
    }

    async fn network_log(
        &self,
        page_id: &PageId,
        command: &types::NetworkLogCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        let _export = self.har_export.lock().await;
        let context = self.context(page_id).await?;
        let artifacts = self.artifacts.as_ref().ok_or_else(|| {
            driver_error(
                ErrorCode::BrowserCommandFailed,
                "Firefox HAR artifact storage is not configured",
                false,
            )
        })?;
        let session_id = self.session_id.as_ref().ok_or_else(page_missing)?;
        let snapshot = self.har_recorder.snapshot_for(&context).await;
        let page_url = worker_pool::ObservationEngine::current_url(self, page_id)
            .await
            .unwrap_or_default();
        let document = worker_pool::har_document(snapshot.entries(), &page_url);
        let bytes = serde_json::to_vec(&document)
            .map_err(|error| driver_error(ErrorCode::Internal, error.to_string(), false))?;
        let record = artifacts
            .put(
                session_id,
                page_id,
                "application/json",
                "har",
                &bytes,
                MAX_SCREENSHOT_BYTES,
            )
            .await
            .map_err(|error| {
                driver_error(ErrorCode::BrowserCommandFailed, error.to_string(), false)
            })?;
        if command.clear {
            self.har_recorder.clear_snapshot(&snapshot).await;
        }
        let pages = self.pages.read().await;
        let recording_started = matches!(
            pages.get(page_id),
            Some(PageContext::Ready { context: current, .. }) if current == &context
        ) && self.har_recorder.start_export_for(&context).1;
        let mut evidence = vec![Evidence::HarArtifact {
            artifact_id: record.artifact_id,
            media_type: record.media_type,
            bytes: record.bytes,
            sha256: record.sha256,
            entries: snapshot.entries().len() as u32,
        }];
        if recording_started {
            evidence.push(Evidence::Configuration {
                name: "networkRecordingStarted".into(),
                value: "true".into(),
            });
        }
        Ok(evidence)
    }

    async fn handle_dialog(
        &self,
        page_id: &PageId,
        command: &types::HandleDialogCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        let timeout = std::time::Duration::from_millis(
            command.timeout_ms.unwrap_or(30_000).clamp(1, 300_000),
        );
        let context = self.context(page_id).await?;
        let deadline = std::time::Instant::now() + timeout;
        let prompt = loop {
            let pending = self.pending_prompts.write().await.remove(&context);
            if let Some(prompt) = pending {
                break prompt;
            }
            if std::time::Instant::now() >= deadline {
                return Err(driver_error(
                    ErrorCode::DeadlineExceeded,
                    format!("no user prompt opened within {}ms", timeout.as_millis()),
                    true,
                ));
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        };
        let accept = matches!(command.action, types::DialogAction::Accept);
        self.transport
            .send(
                "browsingContext.handleUserPrompt",
                json!({"context": context, "accept": accept}),
            )
            .await
            .map_err(|error| {
                driver_error(
                    ErrorCode::BrowserCommandFailed,
                    format!("Firefox user prompt handling failed: {}", error.message),
                    false,
                )
            })?;
        Ok(vec![Evidence::Dialog {
            dialog_type: prompt.prompt_type,
            message: prompt.message,
            action: if accept {
                "accept".into()
            } else {
                "dismiss".into()
            },
        }])
    }
}
