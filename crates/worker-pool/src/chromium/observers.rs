//! Per-page Chromium event observers for HAR capture, page health, and dialogs.

use super::*;
use crate::page_health::PendingRequestUrls;
use chromiumoxide::cdp::browser_protocol::network::{EventLoadingFailed, RequestId};
use types::PageHealthKind;

impl ChromiumWorker {
    /// Lazily attaches the per-page HAR collector: three CDP network event
    /// streams merged into the page's bounded recorder, keyed by request id.
    pub(super) async fn ensure_har_collector(
        &self,
        page_id: &PageId,
    ) -> Result<Arc<crate::HarRecorder>, CommandError> {
        let page = self.page_handle(page_id).await?;
        self.install_har_collector(page_id, page, None).await
    }

    pub(super) async fn install_har_collector(
        &self,
        page_id: &PageId,
        page: Page,
        recovered_recorder: Option<Arc<crate::HarRecorder>>,
    ) -> Result<Arc<crate::HarRecorder>, CommandError> {
        // Coordinate page identity and collector installation under one lock
        // order. Unregistration takes these locks in the same order, so a
        // collector for a stale page cannot be inserted after replacement.
        let pages = self.pages.lock().await;
        let current = pages.get(page_id).ok_or_else(page_missing)?;
        if current.is_closed() || current.session_id() != page.session_id() {
            return Err(page_missing());
        }
        let mut recorders = self.har_recorders.lock().await;
        let mut tasks = self.har_tasks.lock().await;
        if recovered_recorder.is_none() {
            if let (Some(recorder), Some(task)) = (recorders.get(page_id), tasks.get(page_id)) {
                if !task.is_finished() {
                    return Ok(recorder.clone());
                }
            }
        }
        let recorder = recovered_recorder
            .or_else(|| recorders.remove(page_id))
            .unwrap_or_else(|| Arc::new(crate::HarRecorder::default()));
        if let Some(task) = tasks.remove(page_id) {
            task.abort();
        }
        use chromiumoxide::cdp::browser_protocol::network::{
            EventLoadingFailed, EventLoadingFinished, EventRequestWillBeSent, EventResponseReceived,
        };
        use chromiumoxide::MethodType;
        let mut events = page
            .ordered_event_listener(vec![
                EventRequestWillBeSent::method_id(),
                EventResponseReceived::method_id(),
                EventLoadingFinished::method_id(),
                EventLoadingFailed::method_id(),
            ])
            .await
            .map_err(command_failed)?;
        recorder.pending.write().await.clear();
        let task_recorder = recorder.clone();
        let task = tokio::spawn(async move {
            let mut pending_limit_reported = false;
            while let Some(event) = events.next().await {
                let mut pending = task_recorder.pending.write().await;
                if let Some(event) = event.as_any().downcast_ref::<EventRequestWillBeSent>() {
                    let id = event.request_id.inner().to_owned();
                    let started_monotonic_ms = *event.timestamp.inner() * 1000.0;
                    if let (Some(response), Some((mut redirected, redirect_started_ms))) =
                        (event.redirect_response.as_ref(), pending.remove(&id))
                    {
                        redirected.elapsed_ms = (redirect_started_ms.is_finite()
                            && started_monotonic_ms.is_finite())
                        .then(|| (started_monotonic_ms - redirect_started_ms).max(0.0));
                        redirected.status = u16::try_from(response.status).ok();
                        if task_recorder.exports_request(redirected.started_unix_ms) {
                            redirected.status_text = Some(response.status_text.clone());
                            redirected.redirect_url = Some(event.request.url.clone());
                            redirected.mime_type = Some(response.mime_type.clone());
                        }
                        redirected.transfer_bytes =
                            Some(response.encoded_data_length.max(0.0) as u64);
                        task_recorder.record(redirected).await;
                    }
                    if pending.len() >= 512 && !pending.contains_key(&id) {
                        if !pending_limit_reported {
                            tracing::warn!("HAR pending request limit reached; request omitted");
                            pending_limit_reported = true;
                        }
                        continue;
                    }
                    pending_limit_reported = false;
                    let started_unix_ms = *event.wall_time.inner() * 1000.0;
                    let url = if task_recorder.exports_request(started_unix_ms) {
                        event.request.url.clone()
                    } else {
                        crate::har::diagnostic_url(&event.request.url).unwrap_or_default()
                    };
                    pending.insert(
                        id,
                        (
                            crate::HarEntry {
                                url,
                                method: event.request.method.clone(),
                                status: None,
                                status_text: None,
                                redirect_url: None,
                                started_unix_ms,
                                elapsed_ms: None,
                                transfer_bytes: None,
                                mime_type: None,
                                error_text: None,
                            },
                            started_monotonic_ms,
                        ),
                    );
                } else if let Some(event) = event.as_any().downcast_ref::<EventResponseReceived>() {
                    let id = event.request_id.inner().to_owned();
                    if let Some((entry, _)) = pending.get_mut(&id) {
                        entry.status = Some(event.response.status as u16);
                        if task_recorder.exports_request(entry.started_unix_ms) {
                            entry.status_text = Some(event.response.status_text.clone());
                            entry.mime_type = Some(event.response.mime_type.clone());
                        }
                    }
                } else if let Some(event) = event.as_any().downcast_ref::<EventLoadingFinished>() {
                    let id = event.request_id.inner().to_owned();
                    if let Some((mut entry, started_monotonic_ms)) = pending.remove(&id) {
                        let finished_monotonic_ms = *event.timestamp.inner() * 1000.0;
                        entry.elapsed_ms = (started_monotonic_ms.is_finite()
                            && finished_monotonic_ms.is_finite())
                        .then(|| (finished_monotonic_ms - started_monotonic_ms).max(0.0));
                        entry.transfer_bytes = Some(event.encoded_data_length as u64);
                        task_recorder.record(entry).await;
                    }
                } else if let Some(event) = event.as_any().downcast_ref::<EventLoadingFailed>() {
                    let id = event.request_id.inner().to_owned();
                    if let Some((mut entry, started_monotonic_ms)) = pending.remove(&id) {
                        let failed_monotonic_ms = *event.timestamp.inner() * 1000.0;
                        entry.elapsed_ms = (started_monotonic_ms.is_finite()
                            && failed_monotonic_ms.is_finite())
                        .then(|| (failed_monotonic_ms - started_monotonic_ms).max(0.0));
                        if task_recorder.exports_request(entry.started_unix_ms) {
                            entry.error_text = Some(event.error_text.clone());
                        }
                        task_recorder.record(entry).await;
                    }
                }
            }
            task_recorder.pending.write().await.clear();
        });
        recorders.insert(page_id.clone(), recorder.clone());
        tasks.insert(page_id.clone(), task);
        Ok(recorder)
    }

    /// Feed this page's health record from its console, exception and network events.
    /// Console and exception events flow only while the session records page
    /// errors (see `set_runtime_events`); network problems always do.
    pub(super) async fn watch_page_health(&self, page_id: &PageId, page: &Page) {
        use chromiumoxide::cdp::browser_protocol::network::{
            EventLoadingFinished, EventRequestWillBeSent, EventResponseReceived,
        };
        use chromiumoxide::cdp::js_protocol::runtime::{
            ConsoleApiCalledType, EventConsoleApiCalled, EventExceptionThrown,
        };
        use chromiumoxide::MethodType;

        let Ok(mut events) = page
            .ordered_event_listener(vec![
                EventRequestWillBeSent::method_id(),
                EventResponseReceived::method_id(),
                EventLoadingFinished::method_id(),
                EventLoadingFailed::method_id(),
                EventConsoleApiCalled::method_id(),
                EventExceptionThrown::method_id(),
            ])
            .await
        else {
            return;
        };
        let logs = Arc::downgrade(&self.page_health);
        let key = page_id.clone();
        let task = tokio::spawn(async move {
            let mut urls = PendingRequestUrls::default();
            while let Some(event) = events.next().await {
                let event = event.as_any();
                let (kind, message, source, extension_initiated) =
                    if let Some(event) = event.downcast_ref::<EventRequestWillBeSent>() {
                        urls.insert(
                            event.request_id.clone(),
                            event.request.url.clone(),
                            chromium_initiator_is_extension(&event.initiator),
                        );
                        continue;
                    } else if let Some(event) = event.downcast_ref::<EventLoadingFinished>() {
                        urls.remove(&event.request_id);
                        continue;
                    } else if let Some(event) = event.downcast_ref::<EventLoadingFailed>() {
                        let Some(failure) = request_failure(&mut urls, event) else {
                            continue;
                        };
                        failure
                    } else if let Some(event) = event.downcast_ref::<EventResponseReceived>() {
                        // A response can still fail while its body is loading.
                        if event.response.status < 400 {
                            continue;
                        }
                        let extension_initiated = urls
                            .get(&event.request_id)
                            .is_some_and(|pending| pending.extension_initiated);
                        let message = format!(
                            "HTTP {} {}",
                            event.response.status, event.response.status_text
                        );
                        (
                            PageHealthKind::HttpError,
                            message,
                            Some(event.response.url.clone()),
                            extension_initiated,
                        )
                    } else if let Some(event) = event.downcast_ref::<EventConsoleApiCalled>() {
                        if !matches!(
                            event.r#type,
                            ConsoleApiCalledType::Error | ConsoleApiCalledType::Assert
                        ) {
                            continue;
                        }
                        let message = event
                            .args
                            .iter()
                            .map(|arg| match &arg.value {
                                Some(serde_json::Value::String(text)) => text.clone(),
                                Some(value) => value.to_string(),
                                None => arg
                                    .description
                                    .as_deref()
                                    .and_then(|text| text.lines().next())
                                    .unwrap_or_default()
                                    .to_owned(),
                            })
                            .collect::<Vec<_>>()
                            .join(" ");
                        let source = event
                            .stack_trace
                            .as_ref()
                            .and_then(|trace| trace.call_frames.first())
                            .map(|frame| format!("{}:{}", frame.url, frame.line_number + 1));
                        (PageHealthKind::ConsoleError, message, source, false)
                    } else if let Some(event) = event.downcast_ref::<EventExceptionThrown>() {
                        let details = &event.exception_details;
                        let message = details
                            .exception
                            .as_ref()
                            .and_then(|exception| exception.description.as_deref())
                            .and_then(|text| text.lines().next())
                            .map_or_else(|| details.text.clone(), str::to_owned);
                        let source = details
                            .url
                            .as_ref()
                            .map(|url| format!("{url}:{}", details.line_number + 1));
                        (PageHealthKind::Exception, message, source, false)
                    } else {
                        continue;
                    };
                let Some(logs) = logs.upgrade() else { break };
                logs.record_with_extension_initiator(
                    &key,
                    kind,
                    &message,
                    source.as_deref(),
                    extension_initiated,
                );
            }
        });
        self.page_health.watch(page_id.clone(), task.abort_handle());
    }

    /// Spawn a background task that records this page's JavaScript dialogs
    /// as they open, so a dialog already open by the time `dialog` is
    /// called is not missed (see `pending_dialogs`). Best-effort: if the
    /// page cannot hand out a dialog listener, no task is spawned and
    /// `handle_dialog` falls back to its own future-event wait.
    pub(super) async fn install_dialog_listener(&self, page_id: &PageId, page: &Page) {
        let Ok(mut opened) = page.event_listener::<EventJavascriptDialogOpening>().await else {
            return;
        };
        // A dialog closed by anything other than `handle_dialog` (a
        // navigation, the page itself) must drop its pending record, or the
        // next click on this page would report it as freshly opened.
        let Ok(mut closed) = page.event_listener::<EventJavascriptDialogClosed>().await else {
            return;
        };
        let pending_dialogs = self.pending_dialogs.clone();
        let task_page_id = page_id.clone();
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    event = opened.next() => {
                        let Some(event) = event else { break };
                        pending_dialogs
                            .lock()
                            .await
                            .insert(task_page_id.clone(), event);
                    }
                    event = closed.next() => {
                        if event.is_none() {
                            break;
                        }
                        pending_dialogs.lock().await.remove(&task_page_id);
                    }
                }
            }
        });
        if let Some(previous) = self.dialog_tasks.lock().await.insert(page_id.clone(), task) {
            previous.abort();
        }
    }
}

pub(super) fn request_failure(
    urls: &mut PendingRequestUrls<RequestId>,
    event: &EventLoadingFailed,
) -> Option<(PageHealthKind, String, Option<String>, bool)> {
    // Without the request URL, the log cannot filter extension probes.
    let pending = urls.remove(&event.request_id)?;
    if event.canceled == Some(true) {
        return None;
    }
    Some((
        PageHealthKind::RequestFailed,
        event.error_text.clone(),
        Some(pending.url),
        pending.extension_initiated,
    ))
}

pub(super) fn chromium_initiator_is_extension(
    initiator: &chromiumoxide::cdp::browser_protocol::network::Initiator,
) -> Option<bool> {
    initiator
        .url
        .as_deref()
        .map(str::trim_start)
        .filter(|url| !url.is_empty())
        .map(crate::page_health::is_extension_url)
}
