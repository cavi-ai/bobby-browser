//! Chromium wait observers and wait-condition probes.

use super::*;

impl crate::WaitProvider for ChromiumWorker {
    fn observer<'a>(&'a self, page_id: &'a PageId) -> Box<dyn crate::wait::WaitObserver + 'a> {
        Box::new(ChromiumWaitObserver {
            worker: self,
            page_id,
        })
    }
}

pub(super) struct ChromiumWaitObserver<'a> {
    worker: &'a ChromiumWorker,
    page_id: &'a PageId,
}

#[async_trait]
impl WaitObserver for ChromiumWaitObserver<'_> {
    async fn observe(&self, condition: &WaitCondition) -> Result<WaitObservation, CommandError> {
        let tracker = self
            .worker
            .network_trackers
            .lock()
            .await
            .get(self.page_id)
            .cloned();
        let page = self.worker.page_handle(self.page_id).await?;
        let dom = ChromiumWaitDom {
            browser: &self.worker.browser,
            page_id: self.page_id,
            page: &page,
            tracker: tracker.as_deref(),
        };
        match observe_condition(&dom, condition).await {
            Err(error) if wait_should_retry_replaced_context(&error) => {
                Ok(WaitObservation::Pending)
            }
            result => result,
        }
    }
}

pub(super) struct ChromiumWaitDom<'a> {
    browser: &'a Mutex<Option<Browser>>,
    page_id: &'a PageId,
    page: &'a Page,
    tracker: Option<&'a crate::network_quiet::NetworkQuietTracker>,
}

#[async_trait]
impl WaitDom for ChromiumWaitDom<'_> {
    async fn element(
        &self,
        target: &TargetSpec,
        state: types::ElementState,
    ) -> Result<ElementProbe, CommandError> {
        let page = self.page;
        let resolved = if let Some(selector) = css_only_selector(target) {
            resolve_target_with_visibility(self.page_id, page, selector, None, false, None).await
        } else {
            let handle = self.browser.lock().await.as_ref().map(Browser::handle);
            match handle {
                Some(handle) => {
                    resolve_target_with_visibility(
                        self.page_id,
                        page,
                        "",
                        Some(target),
                        false,
                        Some(&handle),
                    )
                    .await
                }
                None => Err(closed_error()),
            }
        };
        let resolved = match resolved {
            Ok(resolved) => resolved,
            Err(error) => {
                if element_wait_missing_observation(&state, &error).is_some() {
                    return Ok(ElementProbe::Missing);
                }
                return Err(error);
            }
        };
        let observation = match state {
            types::ElementState::Attached => true,
            types::ElementState::Detached => match resolved.visible(page).await {
                Ok(_) => false,
                Err(error) => match element_wait_missing_observation(&state, &error) {
                    Some(satisfied) => satisfied,
                    None => return Err(error),
                },
            },
            types::ElementState::Visible | types::ElementState::Hidden => {
                match resolved.visible(page).await {
                    Ok(visible) => matches!(state, types::ElementState::Visible) == visible,
                    Err(error) => match element_wait_missing_observation(&state, &error) {
                        Some(satisfied) => satisfied,
                        None => return Err(error),
                    },
                }
            }
            types::ElementState::Enabled | types::ElementState::Disabled => {
                match resolved.enabled(page).await {
                    Ok(enabled) => matches!(state, types::ElementState::Enabled) == enabled,
                    Err(error) => match element_wait_missing_observation(&state, &error) {
                        Some(satisfied) => satisfied,
                        None => return Err(error),
                    },
                }
            }
        };
        Ok(ElementProbe::Satisfied(observation))
    }

    async fn text(&self, target: &TargetSpec, is_value: bool) -> Result<TextProbe, CommandError> {
        let page = self.page;
        if is_value && is_extension_page(page).await {
            return Err(extension_page_refusal(page, "wait on field values in").await);
        }
        if !is_value && crate::wait::is_static_text_target(target) {
            let handle = self.browser.lock().await.as_ref().map(Browser::handle);
            return match crate::targeting::read_static_text(page, target, handle.as_ref()).await {
                Ok(values) => Ok(crate::wait::static_text_values(values, target)),
                Err(error) if error.code == ErrorCode::FrameNotFound => Ok(TextProbe::Missing),
                Err(error) => Err(error),
            };
        }
        if !is_value && is_page_scoped_text_target(target) {
            let value = read_page_scoped_text(self.browser, self.page_id, page, target).await?;
            return Ok(TextProbe::Values(vec![value]));
        }
        let handle = self.browser.lock().await.as_ref().map(Browser::handle);
        let resolved = match handle {
            Some(handle) => {
                resolve_browser_target(self.page_id, page, "", Some(target), Some(&handle)).await
            }
            None => Err(closed_error()),
        };
        let resolved = match resolved {
            Ok(resolved) => resolved,
            Err(error)
                if matches!(error.code, ErrorCode::TargetNotFound)
                    || is_detached_target_error(&error) =>
            {
                return Ok(TextProbe::Missing)
            }
            // The click already landed; a matcher-satisfying candidate
            // among several is still a match, not an ambiguity the
            // caller must narrow before the wait can even be evaluated.
            Err(error) if matches!(error.code, ErrorCode::TargetAmbiguous) => {
                let handle = self.browser.lock().await.as_ref().map(Browser::handle);
                let values =
                    resolve_ambiguous_wait_values(page, target, is_value, handle.as_ref()).await?;
                return Ok(TextProbe::Values(values));
            }
            Err(error) => return Err(error),
        };
        let value = if is_value {
            resolved.value(page).await
        } else {
            resolved.inner_text(page).await
        };
        match value {
            Ok(value) => Ok(TextProbe::Values(vec![value.unwrap_or_default()])),
            // The page replaced the node after it resolved; the next poll
            // resolves the replacement.
            Err(error) if is_detached_target_error(&error) => Ok(TextProbe::Missing),
            Err(error) => Err(error),
        }
    }

    async fn url(&self) -> Result<String, CommandError> {
        self.page
            .url()
            .await
            .map_err(command_failed)
            .map(|url| url.unwrap_or_default())
    }

    async fn document_ready(&self) -> Result<String, CommandError> {
        self.page
            .evaluate("document.readyState")
            .await
            .map_err(command_failed)?
            .into_value()
            .map_err(|error| driver_error(ErrorCode::BrowserCommandFailed, error))
    }

    async fn network(
        &self,
        filters: &crate::NetworkQuietFilters<'_>,
    ) -> Result<(usize, Vec<String>), CommandError> {
        let tracker = self.tracker.ok_or_else(|| {
            driver_error(
                ErrorCode::BrowserCommandFailed,
                "network quiet tracker is not attached to this page",
            )
        })?;
        Ok(tracker.snapshot(filters).await)
    }
}

/// CDP reports a node removed from the page, or left in a replaced document, as gone.
pub(super) fn is_missing_css_node(error: &CommandError) -> bool {
    error.code == ErrorCode::BrowserCommandFailed
        && (error.message.contains("Could not find node with given id")
            || error
                .message
                .contains("Node with given id does not belong to the document"))
}

pub(super) fn element_wait_missing_observation(
    state: &types::ElementState,
    error: &CommandError,
) -> Option<bool> {
    let target_missing = matches!(
        error.code,
        ErrorCode::TargetNotFound | ErrorCode::FrameNotFound | ErrorCode::ShadowRootUnavailable
    ) || is_missing_css_node(error)
        || is_detached_target_error(error);
    target_missing.then_some(crate::wait::unresolved_element_satisfies(*state))
}

pub(super) fn wait_should_retry_replaced_context(error: &CommandError) -> bool {
    if error.code != ErrorCode::BrowserCommandFailed {
        return false;
    }
    let message = error.message.to_ascii_lowercase();
    message.contains("cannot find context with specified id")
        || message.contains("execution context was destroyed")
}

pub(super) fn is_page_scoped_css(css: &str) -> bool {
    matches!(css.to_ascii_lowercase().as_str(), "body" | "html" | ":root")
}

pub(super) fn is_document_body_inspect(command: &InspectCommand) -> bool {
    if command.target.is_some() {
        return false;
    }
    match command
        .selector
        .as_deref()
        .map(str::trim)
        .filter(|css| !css.is_empty())
    {
        None => true,
        Some(css) => is_page_scoped_css(css),
    }
}
