use super::*;

#[async_trait]
impl BrowserWorker for FirefoxCompanionWorker {
    async fn feature_observation(&self) -> worker_pool::WorkerFeatureObservation {
        let connection = if self.closed.load(Ordering::Acquire) {
            types::SessionConnectionState::Disconnected
        } else if self.ensure_active().is_err() {
            types::SessionConnectionState::Unknown
        } else {
            match (
                self.transport.observed_connection(),
                self.observer
                    .attachment_connected(&self.current_lease())
                    .await,
            ) {
                (Some(false), _) | (_, Some(false)) => types::SessionConnectionState::Disconnected,
                (Some(true), Some(true)) => types::SessionConnectionState::Connected,
                _ => types::SessionConnectionState::Unknown,
            }
        };
        worker_pool::WorkerFeatureObservation {
            support: Some(worker_pool::EngineFeatureSupport::for_engine(
                BrowserEngine::Firefox,
            )),
            connection,
        }
    }

    fn worker_id(&self) -> WorkerId {
        self.id.clone()
    }

    fn profile_dir(&self) -> &Path {
        &self.profile_dir
    }

    async fn reconnect_live_process(&self) -> Result<Vec<Evidence>, CommandError> {
        self.transport.reconnect_live().await?;
        let subscription = self
            .transport
            .send("session.subscribe", session_subscribe_params())
            .await?;
        if !subscription.is_object() {
            return Err(driver_error(
                ErrorCode::BrowserCommandFailed,
                "Firefox BiDi session.subscribe result was not an object",
                false,
            ));
        }
        tracing::info!(
            worker_id = %self.id.0,
            "reattached to live Firefox after BiDi transport reset; page state preserved"
        );
        Ok(vec![Evidence::Configuration {
            name: "cdpReattach".into(),
            value: "websocket reset with the browser process still alive; reattached \
                    to the same process and page state is preserved"
                .into(),
        }])
    }

    async fn close(&self) -> Result<(), CommandError> {
        {
            let _lifecycle = self.lifecycle.lock().await;
            self.start_shutdown();
        }
        self.wait_for_shutdown().await
    }

    fn session_settings(&self) -> Option<&dyn worker_pool::SessionSettings> {
        Some(self)
    }

    fn tabs(&self) -> Option<&dyn worker_pool::TabsEngine> {
        Some(self)
    }

    fn navigation(&self) -> Option<&dyn worker_pool::NavigationEngine> {
        Some(self)
    }

    fn observation(&self) -> Option<&dyn worker_pool::ObservationEngine> {
        Some(self)
    }

    fn input(&self) -> Option<&dyn worker_pool::InputEngine> {
        Some(self)
    }

    fn events(&self) -> Option<&dyn worker_pool::EventsEngine> {
        Some(self)
    }

    fn capture(&self) -> Option<&dyn worker_pool::CaptureEngine> {
        Some(self)
    }

    fn page_configuration(&self) -> Option<&dyn worker_pool::PageConfigurationEngine> {
        Some(self)
    }

    fn javascript(&self) -> Option<&dyn worker_pool::JavaScriptEngine> {
        Some(self)
    }

    fn web_state(&self) -> Option<&dyn worker_pool::WebStateEngine> {
        Some(self)
    }

    fn wait_provider(&self) -> Option<&dyn worker_pool::WaitProvider> {
        Some(self)
    }
}

#[async_trait]
impl worker_pool::SessionSettings for FirefoxCompanionWorker {
    async fn set_humanization_enabled(&self, enabled: bool) -> Result<(), CommandError> {
        self.humanization_enabled.store(enabled, Ordering::Relaxed);
        Ok(())
    }

    fn humanization_enabled(&self) -> bool {
        self.humanization_enabled.load(Ordering::Relaxed)
    }

    async fn set_fingerprint_enabled(&self, enabled: bool) -> Result<(), CommandError> {
        self.fingerprint_enabled.store(enabled, Ordering::Relaxed);
        // Force resync: clear cached preload id so sync re-adds or removes now.
        if !enabled {
            let existing = self
                .fingerprint_preload_script
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take();
            if let Some(script_id) = existing {
                let host = crate::fingerprint_host::FirefoxBidiHost {
                    transport: self.transport.as_ref(),
                    context: None,
                };
                let _ = host.remove_preload_script(&script_id).await;
            }
            return Ok(());
        }
        *self
            .fingerprint_preload_script
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        self.sync_fingerprint_preload().await
    }

    fn fingerprint_enabled(&self) -> bool {
        self.fingerprint_enabled.load(Ordering::Relaxed)
    }
}

#[async_trait]
impl worker_pool::TabsEngine for FirefoxCompanionWorker {
    async fn open_page(&self, page_id: PageId) -> Result<(), CommandError> {
        self.sync_fingerprint_preload().await?;
        let guard = self.open_page_owned(page_id.clone()).await?;
        guard.disarm().await?;
        // Viewport/DPR need a browsing context id (session preload has none).
        if let Ok(context) = self.context(&page_id).await {
            self.apply_fingerprint_emulation_for_context(&context)
                .await?;
        }
        Ok(())
    }

    async fn open_page_command(
        &self,
        command: &OpenPageCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        let page_id = PageId::new();
        let guard = self.open_page_owned(page_id.clone()).await?;
        let (url, title) = if let Some(url) = &command.url {
            let navigation = match worker_pool::NavigationEngine::navigate(
                self,
                &page_id,
                &NavigateCommand {
                    url: url.clone(),
                    wait_until: WaitUntil::NetworkIdle,
                    timeout_ms: DEFAULT_NAVIGATION_TIMEOUT.as_millis() as u64,
                },
            )
            .await
            {
                Ok(navigation) => navigation,
                Err(error) => return Err(guard.fail(error).await),
            };
            navigation
                .into_iter()
                .find_map(|evidence| match evidence {
                    Evidence::Navigation { url, title } => Some((url, title)),
                    _ => None,
                })
                .unwrap_or_else(|| (url.clone(), String::new()))
        } else {
            let title = match self.page_title(&page_id).await {
                Ok(title) => title,
                Err(error) => return Err(guard.fail(error).await),
            };
            ("about:blank".into(), title)
        };
        let evidence = vec![
            Evidence::Page {
                page_id,
                url,
                title,
            },
            self.evidence(InteractionPath::EngineNative),
        ];
        guard.disarm().await?;
        Ok(evidence)
    }

    async fn list_pages(&self, _command: &ListPagesCommand) -> Result<Vec<Evidence>, CommandError> {
        self.ensure_active()?;
        let tree = self
            .transport
            .send("browsingContext.getTree", json!({}))
            .await?;
        let live = live_contexts(&tree).ok_or_else(|| {
            driver_error(
                ErrorCode::BrowserCommandFailed,
                "Firefox page listing returned an invalid context tree",
                false,
            )
        })?;
        let stale = self
            .pages
            .read()
            .await
            .values()
            .filter_map(|page| match page {
                PageContext::Ready { context, .. } if !live.contains(context) => {
                    Some(context.clone())
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        for context in stale {
            let removals = mark_destroyed_context(&self.pages, &self.page_cleanups, &context).await;
            release_removed_pages(&self.cleanup_failure, removals).await;
        }
        self.ensure_active()?;
        let contexts = tree["contexts"].as_array().ok_or_else(|| {
            driver_error(
                ErrorCode::BrowserCommandFailed,
                "Firefox page listing omitted root contexts",
                false,
            )
        })?;
        let urls = contexts
            .iter()
            .filter_map(|context| {
                Some((
                    context.get("context")?.as_str()?.to_owned(),
                    context.get("url")?.as_str()?.to_owned(),
                ))
            })
            .collect::<HashMap<_, _>>();
        let tracked = self
            .pages
            .read()
            .await
            .iter()
            .filter_map(|(page_id, page)| match page {
                PageContext::Ready { context, .. } if live.contains(context) => {
                    Some((page_id.clone(), context.clone()))
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        let mut listed = Vec::with_capacity(tracked.len());
        for (page_id, context) in tracked {
            let url = urls.get(&context).cloned().unwrap_or_default();
            if url.len() > MAX_URL_BYTES * 4 {
                return Err(driver_error(
                    ErrorCode::BrowserCommandFailed,
                    "Firefox page URL exceeded its bound",
                    false,
                ));
            }
            let title = capture_context_title(&self.transport, &context).await?;
            if title.len() > MAX_TITLE_BYTES * 4 {
                return Err(driver_error(
                    ErrorCode::BrowserCommandFailed,
                    "Firefox page title exceeded its bound",
                    false,
                ));
            }
            listed.push(PageEvidence {
                page_id,
                url,
                title: page_title_evidence(title),
            });
        }
        listed.sort_by_key(|page| page.page_id.0);
        Ok(vec![Evidence::Pages { pages: listed }])
    }

    async fn close_page_command(
        &self,
        command: &ClosePageCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        let context = self.context(&command.page_id).await?;
        // The executor requires Page evidence for close commands: capture the
        // page's identity BEFORE teardown, or a successful close records as a
        // verification failure and agents retry a destructive op.
        let response = self
            .transport
            .send(
                "script.evaluate",
                json!({
                    "expression": "globalThis.location.href",
                    "target": {"context": context, "sandbox": COMPANION_SANDBOX},
                    "awaitPromise": false,
                    "resultOwnership": "none",
                }),
            )
            .await?;
        let url = response
            .pointer("/result/value")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let title = self.page_title(&command.page_id).await.unwrap_or_default();
        let cleanup = self
            .page_cleanups
            .read()
            .await
            .get(&command.page_id)
            .cloned()
            .ok_or_else(page_missing)?;
        let failures = cleanup.run().await;
        if !failures.is_empty() {
            return Err(cleanup_failures_error(&failures));
        }
        Ok(vec![
            Evidence::Page {
                page_id: command.page_id.clone(),
                url,
                title,
            },
            self.evidence(InteractionPath::EngineNative),
        ])
    }

    async fn activate_page(
        &self,
        command: &types::ActivatePageCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        let context = self.context(&command.page_id).await?;
        self.transport
            .send("browsingContext.activate", json!({"context": context}))
            .await
            .map_err(|error| {
                driver_error(
                    ErrorCode::BrowserCommandFailed,
                    format!("Firefox page activation failed: {}", error.message),
                    true,
                )
            })?;
        Ok(vec![self.evidence(InteractionPath::EngineNative)])
    }
}

#[async_trait]
impl worker_pool::NavigationEngine for FirefoxCompanionWorker {
    async fn navigate(
        &self,
        page_id: &PageId,
        command: &NavigateCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        if !self.current_lease().capabilities.navigate {
            return Err(capability_error("navigation"));
        }
        let deadline = tokio::time::Instant::now() + Duration::from_millis(command.timeout_ms);
        tokio::time::timeout_at(deadline, async {
            let context = self.context(page_id).await?;
            let wait = match command.wait_until {
                WaitUntil::NetworkIdle => "complete",
                WaitUntil::Commit | WaitUntil::DomContentLoaded | WaitUntil::Interactive => {
                    "interactive"
                }
            };
            let response = self
                .transport
                .send(
                    "browsingContext.navigate",
                    json!({"context": context, "url": command.url, "wait": wait}),
                )
                .await?;
            let response_url = response
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or(&command.url)
                .to_owned();
            // A single-page app reports its load state long before it has built
            // the page, and a redirect chain can still be running. Report the
            // URL and title read after the document has stopped changing.
            let settle_budget = deadline
                .saturating_duration_since(tokio::time::Instant::now())
                .min(NAVIGATION_SETTLE_CAP);
            let settled = settle_document(
                &self.transport,
                &context,
                settle_budget,
                &command.url,
                navigation_url_changed(&command.url, &response_url),
                &self.network_quiet,
            )
            .await;
            let (url, title) = match settled {
                Some(settled) => settled,
                None => (
                    context_url(&self.transport, &context)
                        .await
                        .unwrap_or(response_url),
                    capture_context_title(&self.transport, &context).await?,
                ),
            };
            Ok(vec![
                Evidence::Navigation {
                    url,
                    title: page_title_evidence(title),
                },
                self.evidence(InteractionPath::EngineNative),
            ])
        })
        .await
        .map_err(|_| {
            driver_error(
                ErrorCode::DeadlineExceeded,
                format!("Firefox navigation exceeded {} ms", command.timeout_ms),
                true,
            )
        })?
    }

    async fn settle_page(
        &self,
        page_id: &PageId,
        budget: Duration,
        requested_url: Option<&str>,
    ) -> Option<(String, String)> {
        if !self.current_lease().capabilities.observe {
            return None;
        }
        let context = self.context(page_id).await.ok()?;
        let (url, title) = settle_document(
            &self.transport,
            &context,
            budget,
            requested_url.unwrap_or_default(),
            false,
            &self.network_quiet,
        )
        .await?;
        Some((url, page_title_evidence(title)))
    }
}
