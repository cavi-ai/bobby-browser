//! Retire a dead worker once, restoring session flags and the last page URL.
use super::*;

impl ExecutionContext<'_> {
    pub(super) async fn revive(
        &self,
        failure: AdaptiveFailure,
        lease: worker_pool::WorkerLease,
        page: types::PageState,
        probe_error: Option<String>,
        reattach_error: String,
    ) -> ExecutionResult {
        let failed_worker_id = lease.worker_id();
        drop(lease);
        let _ = self
            .workers
            .invalidate_session_if_worker(&self.envelope.session_id, &failed_worker_id)
            .await;
        let revived = match self.workers.lease(self.envelope.session_id.clone()).await {
            Ok(revived) => revived,
            Err(_) => return Err(self.finish(failure).await),
        };
        let state_loss = |failure: AdaptiveFailure, state: &str, detail: Option<Evidence>| {
            let mut evidence = failure.evidence;
            evidence.push(browser_revived_evidence(
                probe_error.as_deref(),
                &reattach_error,
                &failure.error.message,
            ));
            evidence.extend(detail);
            AdaptiveFailure {
                error: CommandError {
                    code: ErrorCode::TargetDetached,
                    message: format!(
                        "the browser transport was lost and could not be reattached; a fresh browser was launched {state}"
                    ),
                    layer: ErrorLayer::Driver,
                    retryable: false,
                },
                evidence,
            }
        };
        let settings =
            worker_pool::session_settings_or_default(revived.worker().session_settings());
        let policy = async {
            settings
                .set_fingerprint_enabled(self.gate.fingerprint)
                .await
                .map_err(|error| ("set_fingerprint_enabled", error))?;
            settings
                .set_humanization_enabled(self.gate.humanize)
                .await
                .map_err(|error| ("set_humanization_enabled", error))?;
            settings
                .set_extension_windows_enabled(self.gate.extension_windows)
                .await
                .map_err(|error| ("set_extension_windows_enabled", error))?;
            settings
                .set_page_errors_enabled(self.gate.page_errors)
                .await
                .map_err(|error| ("set_page_errors_enabled", error))
        }
        .await;
        // No page opens on a worker that does not carry the session's policy.
        if let Err((write, error)) = policy {
            let reason = format!("{write}: {}", error.message);
            let state = format!(
                "but its session policy could not be applied ({reason}), so no page was opened -- open a new page and use it for the next command"
            );
            let detail = Evidence::Configuration {
                name: "browserRevivalFailed".into(),
                value: reason,
            };
            return Err(self.finish(state_loss(failure, &state, Some(detail))).await);
        }
        if worker_pool::tabs_or_default(revived.worker().tabs())
            .open_page(page.id.clone())
            .await
            .is_err()
        {
            return Err(self.finish(failure).await);
        }
        let mut reload_error = None;
        if let Some(url) = &page.url {
            reload_error = worker_pool::navigation_or_default(revived.worker().navigation())
                .navigate(
                    &page.id,
                    &types::NavigateCommand {
                        url: url.clone(),
                        wait_until: types::WaitUntil::Interactive,
                        timeout_ms: 15_000,
                    },
                )
                .await
                .err();
        }
        // Only a navigation is independent of the page the reload failed to restore.
        let replay_safe = reload_error.is_none()
            || matches!(
                self.envelope.command,
                RuntimeCommand::Primitive(PrimitiveCommand::Navigate(_))
            );
        if replay_safe && self.envelope.command.class() == types::CommandClass::Replayable {
            return self.retry(revived, page, Vec::new()).await;
        }
        let state = if reload_error.is_some() {
            "but the page could not be reloaded to its last URL -- navigate again before re-issuing the command"
        } else if page.url.is_none() {
            "with a blank page -- navigate before re-issuing the command"
        } else {
            "and the page reloaded to its last URL -- inspect current state and re-issue the command"
        };
        let detail = reload_error.map(|error| Evidence::Configuration {
            name: "pageReloadFailed".into(),
            value: format!("{:?}", error.code),
        });
        Err(self.finish(state_loss(failure, state, detail)).await)
    }
}
