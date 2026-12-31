use super::*;

pub(super) struct BidiEventLoopResources {
    pub(super) events: tokio::sync::broadcast::Receiver<BidiEvent>,
    pub(super) pending_prompts: Arc<RwLock<HashMap<String, PendingPrompt>>>,
    pub(super) har_recorder: Arc<worker_pool::HarRecorder>,
    pub(super) har_pending: Arc<RwLock<PendingHarRequests>>,
    pub(super) page_health: Arc<worker_pool::PageHealthLogs<String>>,
    pub(super) network_quiet: Arc<AsyncMutex<FirefoxNetworkQuiet>>,
    pub(super) pages: Arc<RwLock<HashMap<PageId, PageContext>>>,
    pub(super) page_cleanups: Arc<RwLock<HashMap<PageId, OpenPageCleanup>>>,
    pub(super) transport: Arc<dyn BidiTransport>,
    pub(super) cleanup_failure: Arc<TaskMutex<Option<CommandError>>>,
}

pub(super) fn spawn_bidi_event_loop(resources: BidiEventLoopResources) -> JoinHandle<()> {
    let BidiEventLoopResources {
        mut events,
        pending_prompts: cleanup_prompts,
        har_recorder: har_recorder_task,
        har_pending: har_pending_task,
        page_health: health_task,
        network_quiet: network_quiet_task,
        pages: cleanup_pages,
        page_cleanups: cleanup_registry,
        transport: cleanup_transport,
        cleanup_failure: task_failure,
    } = resources;
    tokio::spawn(async move {
        let mut har_limit_reported = false;
        let mut frame_tops: HashMap<String, String> = HashMap::new();
        loop {
            match events.recv().await {
                Ok(event) if event.method == "browsingContext.contextDestroyed" => {
                    if let Some(context) = event.params.get("context").and_then(Value::as_str) {
                        network_quiet_task.lock().await.drop_context(context);
                        health_task.remove(&context.to_owned());
                        frame_tops.remove(context);
                        let removals =
                            mark_destroyed_context(&cleanup_pages, &cleanup_registry, context)
                                .await;
                        har_recorder_task.remove_export_for(context);
                        // Releasing a page is a companion round trip; this loop keeps
                        // reading events meanwhile so none are dropped.
                        if !removals.is_empty() {
                            let failure = Arc::clone(&task_failure);
                            tokio::spawn(async move {
                                release_removed_pages(&failure, removals).await;
                            });
                        }
                        // A prompt pending on a destroyed context can
                        // never be handled; drop it or the map grows one
                        // orphan per killed tab with an open dialog.
                        cleanup_prompts.write().await.remove(context);
                        har_pending_task.write().await.retain(|_, request| {
                            request.context.as_deref() != Some(context)
                                && request.top_context.as_deref() != Some(context)
                        });
                    }
                }
                Ok(event) if event.method == "browsingContext.domContentLoaded" => {
                    network_quiet_task
                        .lock()
                        .await
                        .observe_event(&event.method, &event.params);
                }
                Ok(event) if event.method == "network.beforeRequestSent" => {
                    network_quiet_task
                        .lock()
                        .await
                        .observe_event(&event.method, &event.params);
                    let id = event
                        .params
                        .pointer("/request/request")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    if let Some(id) = id {
                        let url = event
                            .params
                            .pointer("/request/url")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        let method = event
                            .params
                            .pointer("/request/method")
                            .and_then(Value::as_str)
                            .unwrap_or("GET")
                            .to_owned();
                        let mut pending = har_pending_task.write().await;
                        if pending.len() >= 512 && !pending.contains_key(&id) {
                            if !har_limit_reported {
                                tracing::warn!(
                                    "HAR pending request limit reached; request omitted"
                                );
                                har_limit_reported = true;
                            }
                            continue;
                        }
                        har_limit_reported = false;
                        let context = event.params.get("context").and_then(Value::as_str);
                        let top_context = context.map(|context| top_context(&frame_tops, context));
                        let extension_initiated = event
                            .params
                            .pointer("/initiator/stackTrace/callFrames/0/url")
                            .and_then(Value::as_str)
                            .filter(|url| !url.is_empty())
                            .map(worker_pool::is_extension_url)
                            .or_else(|| pending.get(&id).map(|request| request.extension_initiated))
                            .unwrap_or_default();
                        let started_unix_ms = event_unix_ms(&event.params);
                        let url = har_recorder_task.request_url_for(
                            top_context.as_deref(),
                            &url,
                            started_unix_ms,
                        );
                        pending.insert(
                            id,
                            PendingHarRequest {
                                context: context.map(str::to_owned),
                                top_context,
                                extension_initiated,
                                entry: worker_pool::HarEntry {
                                    url,
                                    method,
                                    status: None,
                                    status_text: None,
                                    redirect_url: None,
                                    started_unix_ms,
                                    elapsed_ms: None,
                                    transfer_bytes: None,
                                    mime_type: None,
                                    error_text: None,
                                },
                            },
                        );
                    }
                }
                Ok(event) if event.method == "network.responseStarted" => {
                    if let Some(id) = event
                        .params
                        .pointer("/request/request")
                        .and_then(Value::as_str)
                    {
                        if let Some(request) = har_pending_task.write().await.get_mut(id) {
                            request.entry.status = event
                                .params
                                .pointer("/response/status")
                                .and_then(Value::as_u64)
                                .and_then(|status| u16::try_from(status).ok());
                        }
                    }
                }
                Ok(event) if event.method == "network.responseCompleted" => {
                    network_quiet_task
                        .lock()
                        .await
                        .observe_event(&event.method, &event.params);
                    let request = take_pending_request(&har_pending_task, &event.params).await;
                    let status = event
                        .params
                        .pointer("/response/status")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    if let (true, Some(context)) = (
                        status >= 400,
                        event.params.get("context").and_then(Value::as_str),
                    ) {
                        let status_text = event
                            .params
                            .pointer("/response/statusText")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        health_task.record_with_extension_initiator(
                            &top_context(&frame_tops, context),
                            types::PageHealthKind::HttpError,
                            &format!("HTTP {status} {status_text}"),
                            event.params.pointer("/request/url").and_then(Value::as_str),
                            request
                                .as_ref()
                                .is_some_and(|request| request.extension_initiated),
                        );
                    }
                    if let Some(PendingHarRequest {
                        top_context,
                        mut entry,
                        ..
                    }) = request
                    {
                        entry.status = event
                            .params
                            .pointer("/response/status")
                            .and_then(Value::as_u64)
                            .map(|status| status as u16);
                        if har_recorder_task
                            .exports_request_for(top_context.as_deref(), entry.started_unix_ms)
                        {
                            entry.status_text = event
                                .params
                                .pointer("/response/statusText")
                                .and_then(Value::as_str)
                                .map(str::to_owned);
                            entry.mime_type = event
                                .params
                                .pointer("/response/mimeType")
                                .and_then(Value::as_str)
                                .map(str::to_owned);
                        }
                        entry.transfer_bytes = event
                            .params
                            .pointer("/response/content/size")
                            .and_then(Value::as_u64);
                        entry.elapsed_ms =
                            elapsed_ms(entry.started_unix_ms, event_unix_ms(&event.params));
                        har_recorder_task.record_for(top_context, entry).await;
                    }
                }
                Ok(event) if event.method == "network.fetchError" => {
                    network_quiet_task
                        .lock()
                        .await
                        .observe_event(&event.method, &event.params);
                    let request = take_pending_request(&har_pending_task, &event.params).await;
                    let error_text = event
                        .params
                        .get("errorText")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if let (true, Some(context)) = (
                        error_text != "NS_BINDING_ABORTED",
                        event.params.get("context").and_then(Value::as_str),
                    ) {
                        health_task.record_with_extension_initiator(
                            &top_context(&frame_tops, context),
                            types::PageHealthKind::RequestFailed,
                            error_text,
                            event.params.pointer("/request/url").and_then(Value::as_str),
                            request
                                .as_ref()
                                .is_some_and(|request| request.extension_initiated),
                        );
                    }
                    if let Some(PendingHarRequest {
                        top_context,
                        mut entry,
                        ..
                    }) = request
                    {
                        if har_recorder_task
                            .exports_request_for(top_context.as_deref(), entry.started_unix_ms)
                        {
                            entry.error_text = event
                                .params
                                .get("errorText")
                                .and_then(Value::as_str)
                                .map(str::to_owned);
                        }
                        entry.elapsed_ms =
                            elapsed_ms(entry.started_unix_ms, event_unix_ms(&event.params));
                        har_recorder_task.record_for(top_context, entry).await;
                    }
                }
                Ok(event) if event.method == "browsingContext.userPromptOpened" => {
                    let context = event.params.get("context").and_then(Value::as_str);
                    let prompt_type = event.params.get("type").and_then(Value::as_str);
                    let message = event.params.get("message").and_then(Value::as_str);
                    if let (Some(context), Some(prompt_type), Some(message)) =
                        (context, prompt_type, message)
                    {
                        cleanup_prompts.write().await.insert(
                            context.to_owned(),
                            PendingPrompt {
                                prompt_type: prompt_type.to_owned(),
                                message: message.to_owned(),
                            },
                        );
                    }
                }
                Ok(event) if event.method == "browsingContext.contextCreated" => {
                    let context = event.params.get("context").and_then(Value::as_str);
                    let parent = event.params.get("parent").and_then(Value::as_str);
                    if let (Some(context), Some(parent)) = (context, parent) {
                        if frame_tops.len() >= 4096 {
                            frame_tops.clear();
                        }
                        let top = top_context(&frame_tops, parent);
                        frame_tops.insert(context.to_owned(), top);
                    }
                }
                Ok(event) if event.method == "log.entryAdded" => {
                    let params = &event.params;
                    let context = params.pointer("/source/context").and_then(Value::as_str);
                    if let (Some("error"), Some(context)) =
                        (params.get("level").and_then(Value::as_str), context)
                    {
                        let kind =
                            if params.get("type").and_then(Value::as_str) == Some("javascript") {
                                types::PageHealthKind::Exception
                            } else {
                                types::PageHealthKind::ConsoleError
                            };
                        let source = params
                            .pointer("/stackTrace/callFrames/0")
                            .and_then(|frame| {
                                let url = frame.get("url")?.as_str()?;
                                Some(format!("{url}:{}", frame.get("lineNumber")?.as_u64()? + 1))
                            });
                        health_task.record(
                            &top_context(&frame_tops, context),
                            kind,
                            params
                                .get("text")
                                .and_then(Value::as_str)
                                .unwrap_or_default(),
                            source.as_deref(),
                        );
                    }
                }
                Ok(_) => {}
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    network_quiet_task
                        .lock()
                        .await
                        .mark_tracking_lost(worker_pool::TrackingLoss::Lagged);
                    har_pending_task.write().await.clear();
                    tracing::warn!("Firefox event stream lost events; pending HAR discarded and network quiet marked uncertain");
                    let transport = Arc::clone(&cleanup_transport);
                    let pages = Arc::clone(&cleanup_pages);
                    let registry = Arc::clone(&cleanup_registry);
                    let failure = Arc::clone(&task_failure);
                    tokio::spawn(async move {
                        reconcile_contexts(&transport, &pages, &registry, &failure).await;
                    });
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                    let removals = mark_all_contexts(&cleanup_pages, &cleanup_registry).await;
                    release_removed_pages(&task_failure, removals).await;
                    break;
                }
            }
        }
    })
}

async fn take_pending_request(
    pending: &RwLock<PendingHarRequests>,
    params: &Value,
) -> Option<PendingHarRequest> {
    let id = params.pointer("/request/request")?.as_str()?;
    pending.write().await.remove(id)
}

pub(super) fn session_subscribe_params() -> Value {
    json!({"events": [
        "browsingContext.contextCreated",
        "browsingContext.contextDestroyed",
        "browsingContext.downloadWillBegin",
        "browsingContext.downloadEnd",
        "browsingContext.userPromptOpened",
        "browsingContext.domContentLoaded",
        "network.beforeRequestSent",
        "network.responseStarted",
        "network.responseCompleted",
        "network.fetchError",
        "log.entryAdded"
    ]})
}

/// The top-level context a frame's events belong to.
fn top_context(frame_tops: &HashMap<String, String>, context: &str) -> String {
    frame_tops
        .get(context)
        .map_or(context, String::as_str)
        .to_owned()
}

fn event_unix_ms(params: &Value) -> f64 {
    params
        .get("timestamp")
        .and_then(Value::as_f64)
        .filter(|timestamp| timestamp.is_finite() && *timestamp >= 0.0)
        .unwrap_or_else(|| now_unix_seconds() * 1000.0)
}

fn elapsed_ms(started_unix_ms: f64, finished_unix_ms: f64) -> Option<f64> {
    (started_unix_ms.is_finite() && finished_unix_ms.is_finite())
        .then(|| (finished_unix_ms - started_unix_ms).max(0.0))
}
