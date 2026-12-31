mod launch;
mod observers;
#[cfg(test)]
mod tests;
pub(crate) use launch::is_extension_page;
pub use launch::ChromiumWorkerFactory;
#[cfg(all(test, unix))]
use launch::{
    attach_or_launch_shared_browser, is_running_chrome_process, link_native_messaging_hosts,
};
use launch::{
    extension_page_refusal, needs_bring_to_front, wait_for_page, watch_targets, SiteTab,
    EXTENSION_WINDOW_READ_INTERVAL, POPUP_DIAGNOSTIC_TIMEOUT,
};
#[cfg(test)]
use launch::{
    register_chrome_pid, remove_disposable_profile_dir, shared_chrome_launch_args,
    shared_memory_needs_disk, unregister_chrome_pid, verified_headless_command_line,
    SHARED_MEMORY_ON_DISK,
};
#[cfg(test)]
use observers::chromium_initiator_is_extension;
mod download;
mod input;
mod wait;
mod web_state;
use download::ensure_automatic_download_modifier_support;
#[cfg(test)]
use wait::{element_wait_missing_observation, is_missing_css_node};
use wait::{is_document_body_inspect, wait_should_retry_replaced_context};
use web_state::HttpBridgeState;

#[cfg(test)]
use crate::wait::{bound_observed, text_matches};
use crate::wait::{
    is_page_scoped_text_target, observe_condition, ElementProbe, TextProbe, WaitDom,
    WaitObservation, WaitObserver,
};
use crate::worker_failure::is_closed_page_message;
use crate::{count_a11y_nodes, truncate_a11y_preorder};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Once, Weak};
use std::time::{Duration, Instant};

use crate::navigation_settle::{
    interactive_settle_expression, navigation_settle_expression, parse_settled, run_settle,
    ProbeStep, SettleSession, NAVIGATION_SETTLE_CAP,
};
use crate::pointer_hit::PointerHit;
use crate::secret_material::{page_title_evidence, redact_secret_material};
use crate::targeting::iframe_hop_ordinal;
use artifact_store::ArtifactStore;
use async_trait::async_trait;
use behavioral_engine::{
    generate_session_seed, BehavioralConfig, BezierMouseSimulator, SessionRandom, TypingAction,
    TypingSimulator,
};
use chromiumoxide::browser::{Browser, BrowserConfig as ChromiumConfig, BrowserHandle};
use chromiumoxide::cdp::browser_protocol::browser::{
    DownloadProgressState, EventDownloadProgress, EventDownloadWillBegin,
    SetDownloadBehaviorBehavior, SetDownloadBehaviorParams,
};
use chromiumoxide::cdp::browser_protocol::emulation::{
    MediaFeature, SetEmulatedMediaParams, SetFocusEmulationEnabledParams,
};
use chromiumoxide::cdp::browser_protocol::input::{
    DispatchMouseEventParams, DispatchMouseEventType, MouseButton,
};
use chromiumoxide::cdp::browser_protocol::page::{
    CaptureScreenshotFormat, EventJavascriptDialogClosed, EventJavascriptDialogOpening, FrameId,
    NavigateParams, Viewport,
};
use chromiumoxide::cdp::browser_protocol::system_info::GetInfoParams;
use chromiumoxide::cdp::browser_protocol::target::{
    CreateTargetParams, EventTargetCreated, EventTargetDestroyed, GetTargetsParams, TargetId,
};
use chromiumoxide::cdp::js_protocol::runtime::EvaluateParams;
use chromiumoxide::handler::frame::LifecycleEvent;
use chromiumoxide::handler::Handler;
use chromiumoxide::layout::Point;
use chromiumoxide::page::ScreenshotParams;
use chromiumoxide::Page;
use config::BrowserConfig;
use fingerprinting::{FingerprintApplyPlan, FingerprintConfig, FingerprintHost};
use futures::StreamExt;
use sha2::{Digest, Sha256};
use std::sync::atomic::AtomicBool;
use tokio::sync::{Mutex, MutexGuard, OwnedMutexGuard};
use tokio::task::JoinHandle;
use types::{
    CaptureScreenshotCommand, ClickAndWaitForDownloadCommand, ClickAndWaitForPopupCommand,
    ClickCommand, ClosePageCommand, CommandError, ControlActionCommand, ErrorCode, ErrorLayer,
    EvaluateJavaScriptCommand, Evidence, FormControlTarget, InspectCommand, ListPagesCommand,
    NavigateCommand, OpenPageCommand, PageEvidence, PageId, ScreenshotMode, SessionId,
    SetEmulatedMediaCommand, SetFocusEmulationCommand, TargetSpec, TypeTextCommand,
    UploadFilesCommand, WaitCondition, WaitUntil, WorkerId,
};
use zeroize::Zeroizing;

use crate::{
    process_registry, session_download_dir,
    targeting::{
        css_only_selector, gather_candidates, inspect_page_scoped_target, page_frames,
        resolve_ambiguous_wait_values, resolve_target as resolve_browser_target,
        resolve_target_with_visibility,
    },
    BrowserWorker, WorkerFactory,
};

struct ChromiumWorker {
    id: WorkerId,
    profile_dir: PathBuf,
    profiles_root: PathBuf,
    disposable_profile: bool,
    retained_profiles: Arc<Mutex<HashMap<SessionId, bool>>>,
    created_profile: bool,
    /// Path of this worker's entry in the orphan-reaping PID registry
    /// (`None` if we couldn't determine the child PID at launch). Removed
    /// once `close`/`terminate` confirms the browser process is gone.
    pid_registry_path: Option<PathBuf>,
    /// The browser process's CDP websocket endpoint, captured at launch.
    /// Lets `reconnect_live_process` reattach to the SAME process after a
    /// transport-only failure, preserving all page state.
    debug_ws_url: Option<String>,
    upload_roots: Vec<PathBuf>,
    credentials: Vec<config::CredentialConfig>,
    download_dir: PathBuf,
    upload_cache: Mutex<crate::upload::UploadCache>,
    session_id: SessionId,
    artifacts: ArtifactStore,
    max_screenshot_dimension: u32,
    max_js_result_bytes: usize,
    max_js_timeout_ms: u64,
    browser: Mutex<Option<Browser>>,
    /// The browser serves every session on a durable profile: this worker
    /// owns only its pages and never closes the browser.
    shared_browser: bool,
    pages: Arc<Mutex<HashMap<PageId, Page>>>,
    /// Targets closed during this worker's lifetime. Retaining these prevents
    /// a stale concurrent browser listing from re-adopting a closed page.
    closed_targets: Arc<Mutex<HashSet<TargetId>>>,
    /// Serializes registration and closure of one target without blocking other tabs.
    target_gates: Arc<Mutex<HashMap<TargetId, Weak<Mutex<()>>>>>,
    /// Coordinates discovery with creation until the new target has an identity.
    creation_gate: Arc<Mutex<()>>,
    confirmed_closed: Arc<Mutex<HashSet<PageId>>>,
    shared_locales: Arc<Mutex<HashMap<TargetId, String>>>,
    destroyed_targets: Arc<Mutex<HashSet<TargetId>>>,
    destroyed_task: Mutex<Option<JoinHandle<()>>>,
    network_trackers: Arc<Mutex<HashMap<PageId, Arc<crate::network_quiet::NetworkQuietTracker>>>>,
    page_health: Arc<crate::PageHealthLogs<PageId>>,
    har_recorders: Arc<Mutex<HashMap<PageId, Arc<crate::HarRecorder>>>>,
    har_tasks: Arc<Mutex<HashMap<PageId, JoinHandle<()>>>>,
    /// Dialogs (`alert`/`confirm`/`prompt`) that opened on a page before a
    /// client called `dialog`, keyed by page. `install_dialog_listener`
    /// spawns a background task per registered page that records the latest
    /// dialog here — sequential MCP agents call `click` then `dialog`, and
    /// by the time `dialog` runs the JavaScript dialog is usually already
    /// open, so waiting for a *future* `EventJavascriptDialogOpening` (the
    /// old behavior) hangs forever.
    pending_dialogs: Arc<Mutex<HashMap<PageId, Arc<EventJavascriptDialogOpening>>>>,
    dialog_tasks: Arc<Mutex<HashMap<PageId, JoinHandle<()>>>>,
    http_state: Mutex<HttpBridgeState>,
    handler_task: Mutex<Option<JoinHandle<()>>>,
    fingerprint: Mutex<FingerprintConfig>,
    fingerprint_enabled: AtomicBool,
    /// Cached apply plan for the current fingerprint config (rebuilt on invalidate).
    fingerprint_plan: Mutex<Option<std::sync::Arc<FingerprintApplyPlan>>>,
    /// Whether input is synthesized through `behavioral-engine` rather than
    /// driven directly. The runtime writes `ExecutionPolicy.humanize` onto
    /// every lease, so a session that did not opt in must not be slowed down.
    humanization_enabled: AtomicBool,
    /// The shared browser's record of extension windows, present when the
    /// operator listed extensions for its profile.
    extension_windows: Option<Arc<crate::extension_windows::ExtensionWindows>>,
    /// Whether this session opted into driving those windows. The runtime
    /// writes `ExecutionPolicy.extension_windows` onto every lease.
    extension_windows_enabled: AtomicBool,
    page_errors_enabled: AtomicBool,
    typing_simulator: TypingSimulator,
    mouse_simulator: BezierMouseSimulator,
    session_jitter: Duration,
    session_random: Mutex<SessionRandom>,
    /// Whether the browser has a window, so hidden tabs share it.
    headless: bool,
    /// Held from bringing a tab forward through its input, so another tab
    /// cannot take the window in between.
    input_gate: Mutex<()>,
}

async fn target_gate_for(
    gates: &Mutex<HashMap<TargetId, Weak<Mutex<()>>>>,
    target: &TargetId,
) -> Arc<Mutex<()>> {
    let mut gates = gates.lock().await;
    if let Some(gate) = gates.get(target).and_then(Weak::upgrade) {
        return gate;
    }
    gates.retain(|_, gate| gate.strong_count() > 0);
    let gate = Arc::new(Mutex::new(()));
    gates.insert(target.clone(), Arc::downgrade(&gate));
    gate
}

/// Owns a newly created target until its successful result is exposed.
struct ChromiumOpenGuard {
    page: Option<Page>,
    page_id: PageId,
    creation_permit: Option<OwnedMutexGuard<()>>,
    pages: Arc<Mutex<HashMap<PageId, Page>>>,
    closed: Arc<Mutex<HashSet<TargetId>>>,
    confirmed_closed: Arc<Mutex<HashSet<PageId>>>,
    shared_locales: Arc<Mutex<HashMap<TargetId, String>>>,
    destroyed: Arc<Mutex<HashSet<TargetId>>>,
    gates: Arc<Mutex<HashMap<TargetId, Weak<Mutex<()>>>>>,
    trackers: Arc<Mutex<HashMap<PageId, Arc<crate::network_quiet::NetworkQuietTracker>>>>,
    health: Arc<crate::PageHealthLogs<PageId>>,
    dialogs: Arc<Mutex<HashMap<PageId, JoinHandle<()>>>>,
    recorders: Arc<Mutex<HashMap<PageId, Arc<crate::HarRecorder>>>>,
    har_tasks: Arc<Mutex<HashMap<PageId, JoinHandle<()>>>>,
    pending: Arc<Mutex<HashMap<PageId, Arc<EventJavascriptDialogOpening>>>>,
}

impl Drop for ChromiumOpenGuard {
    fn drop(&mut self) {
        let Some(page) = self.page.take() else { return };
        let id = self.page_id.clone();
        let creation_permit = self.creation_permit.take();
        let pages = self.pages.clone();
        let closed = self.closed.clone();
        let confirmed_closed = self.confirmed_closed.clone();
        let shared_locales = self.shared_locales.clone();
        let destroyed = self.destroyed.clone();
        let recorders = self.recorders.clone();
        let har_tasks = self.har_tasks.clone();
        let gates = self.gates.clone();
        let trackers = self.trackers.clone();
        let health = self.health.clone();
        let dialogs = self.dialogs.clone();
        let pending = self.pending.clone();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let _creation_permit = creation_permit;
                let target = page.target_id().clone();
                let gate = target_gate_for(&gates, &target).await;
                let _guard = gate.lock().await;
                let close = tokio::time::timeout(DEFAULT_CDP_CALL_TIMEOUT, page.close()).await;
                if !matches!(close, Ok(Ok(()))) && !destroyed.lock().await.contains(&target) {
                    tracing::warn!(target = ?target, "cancelled page cleanup did not confirm closure");
                    return;
                }
                closed.lock().await.insert(target.clone());
                shared_locales.lock().await.remove(&target);
                let ids: Vec<_> = {
                    let mut pages = pages.lock().await;
                    let ids = pages
                        .iter()
                        .filter(|(_, p)| p.target_id() == &target)
                        .map(|(id, _)| id.clone())
                        .collect::<Vec<_>>();
                    for id in &ids {
                        pages.remove(id);
                    }
                    ids
                };
                confirmed_closed.lock().await.extend(ids.iter().cloned());
                for page_id in ids.iter().chain(std::iter::once(&id)) {
                    trackers.lock().await.remove(page_id);
                    health.remove(page_id);
                    pending.lock().await.remove(page_id);
                    if let Some(task) = dialogs.lock().await.remove(page_id) { task.abort(); }
                    recorders.lock().await.remove(page_id);
                    if let Some(task) = har_tasks.lock().await.remove(page_id) { task.abort(); }
                }
            });
        }
    }
}

impl Drop for ChromiumWorker {
    fn drop(&mut self) {
        if let Ok(mut tasks) = self.har_tasks.try_lock() {
            for (_, task) in tasks.drain() {
                task.abort();
            }
        }
        if let Ok(mut tasks) = self.dialog_tasks.try_lock() {
            for (_, task) in tasks.drain() {
                task.abort();
            }
        }
        if let Some(task) = self.handler_task.get_mut().take() {
            task.abort();
        }
        if let Some(task) = self.destroyed_task.get_mut().take() {
            task.abort();
        }
    }
}

/// Which phase of a click a failure struck in, relative to the mousePressed
/// event being acknowledged. A failure before the press is acknowledged can
/// be retried safely -- worst case, nothing happened yet. A failure after
/// (the release call) cannot: the page may already be reacting to a
/// mousedown with no matching mouseup, so retrying risks a second, stuck
/// press. `BeforePress` covers everything from target resolution through
/// the press call itself (resolution, clickable point, bring-to-front,
/// move, the press dispatch); no opaque call goes unclassified.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClickDispatchPhase {
    BeforePress,
    AfterPress,
}

/// Maps a step in the `[MousePressed, MouseReleased]` sequence to the phase
/// a failure sending it falls in. Only the second (release) step's own
/// failure lands after the press -- a failure sending the first (press)
/// step means the press itself was never acknowledged.
fn click_dispatch_phase_for_step(step: usize) -> ClickDispatchPhase {
    if step == 0 {
        ClickDispatchPhase::BeforePress
    } else {
        ClickDispatchPhase::AfterPress
    }
}

/// A closed-session-shaped error is only safe to retry (re-resolve the
/// target, dispatch again) when it struck before the press was
/// acknowledged and this click has not already spent its one
/// closed-session retry. The same message shape after the press must stay
/// a failure: the page may already be reacting to a mousedown with no
/// matching mouseup.
fn should_retry_transient_click_loss(
    phase: ClickDispatchPhase,
    error: &CommandError,
    already_retried: bool,
) -> bool {
    !already_retried
        && phase == ClickDispatchPhase::BeforePress
        && is_closed_page_message(&error.message)
}

impl ChromiumWorker {
    /// Clone the Arc-backed page handle and drop the pages guard
    /// immediately. Every command path goes through this instead of holding
    /// the mutex across CDP I/O: one hung or slow page call used to
    /// serialize (or, with no timeout, permanently stall) every page of the
    /// session and block close/terminate.
    async fn page_handle(&self, page_id: &PageId) -> Result<Page, CommandError> {
        let page = self
            .pages
            .lock()
            .await
            .get(page_id)
            .cloned()
            .ok_or_else(page_missing)?;
        if !page.is_closed() {
            self.ensure_extension_window_access(&page).await?;
            self.ensure_shared_locale(&page).await?;
            return Ok(page);
        }
        let target = page.target_id().clone();
        let gate = self.target_gate(&target).await;
        let _target_guard = gate.lock().await;
        let current = self
            .pages
            .lock()
            .await
            .get(page_id)
            .cloned()
            .ok_or_else(page_missing)?;
        if !current.is_closed() {
            self.ensure_extension_window_access(&current).await?;
            self.ensure_shared_locale(&current).await?;
            return Ok(current);
        }
        if self.destroyed_targets.lock().await.contains(&target) {
            self.closed_targets.lock().await.insert(target);
            self.unregister_page(page_id).await;
            self.confirmed_closed.lock().await.insert(page_id.clone());
            return Err(page_missing());
        }
        let fresh = self
            .browser_handle()
            .await?
            .get_page(target)
            .await
            .map_err(command_failed)?;
        self.ensure_extension_window_access(&fresh).await?;
        self.replace_page_handle_locked(page_id, fresh.clone())
            .await?;
        self.ensure_shared_locale(&fresh).await?;
        Ok(fresh)
    }

    async fn ensure_shared_locale(&self, page: &Page) -> Result<(), CommandError> {
        if !self
            .fingerprint_enabled
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            return Ok(());
        }
        let locale = self
            .shared_locales
            .lock()
            .await
            .get(page.target_id())
            .cloned();
        if let Some(locale) = locale {
            crate::fingerprint_host::ensure_shared_locale(page, &locale)
                .await
                .map_err(command_failed)?;
        }
        Ok(())
    }

    /// The listed extensions' windows, when this session opted in to drive them.
    fn driven_extension_windows(&self) -> Option<&crate::extension_windows::ExtensionWindows> {
        self.extension_windows.as_deref().filter(|_| {
            self.extension_windows_enabled
                .load(std::sync::atomic::Ordering::Relaxed)
        })
    }

    async fn authorize_extension_window(&self, page: &Page, url: &str) -> Result<(), CommandError> {
        if !crate::extension_windows::is_extension_url(url) {
            return Ok(());
        }
        let Some(windows) = self
            .driven_extension_windows()
            .filter(|windows| windows.allows(url))
        else {
            return Err(driver_error(
                ErrorCode::PolicyDenied,
                "this extension is outside the session's approved extension window policy",
            ));
        };
        let Some(opener) = page.opener_id().as_ref() else {
            return match self.openerless_window_hidden(windows, page).await? {
                None => Ok(()),
                Some(hidden) => Err(hidden.error()),
            };
        };
        if self.owns_live_page(opener).await {
            return Ok(());
        }
        Err(driver_error(
            ErrorCode::PolicyDenied,
            "Chromium did not link this extension window to an opener owned by this session",
        ))
    }

    /// Why this session may not drive the listed, openerless window `page`, or
    /// `None` when it is bound to this session and still names its tab and site.
    async fn openerless_window_hidden(
        &self,
        windows: &crate::extension_windows::ExtensionWindows,
        page: &Page,
    ) -> Result<Option<crate::extension_windows::HiddenWindow>, CommandError> {
        use crate::extension_windows::{Hidden, HiddenWindow};
        let bound = match windows.bound_tab(page.target_id(), &self.session_id) {
            Ok(bound) => bound,
            // What a window open before the attach names helps a person find it.
            Err(hidden) if hidden.reason == Hidden::OpenedBeforeAttach => {
                let named = self
                    .site_tab_named_by(page)
                    .await
                    .map(|read| read.named())
                    .unwrap_or_default();
                return Ok(Some(HiddenWindow::new(Hidden::OpenedBeforeAttach, named)));
            }
            Err(hidden) if hidden.reason == Hidden::NamesNoSite => {
                let read = self.site_tab_named_by(page).await?;
                let reason = match &read {
                    SiteTab::Locked => Hidden::Locked,
                    SiteTab::None => Hidden::NamesNoSite,
                    SiteTab::Several(_) => Hidden::Ambiguous,
                    SiteTab::Named { tabs, .. } => match tabs.as_slice() {
                        [tab] if self.owns_live_page(tab).await => Hidden::Unconfirmed,
                        [_] => Hidden::NotThisSession,
                        _ => Hidden::Ambiguous,
                    },
                };
                return Ok(Some(HiddenWindow::new(reason, read.named())));
            }
            Err(hidden) => return Ok(Some(hidden)),
        };
        let read = self.site_tab_named_by(page).await?;
        Ok(match &read {
            SiteTab::Named { site, tabs }
                if site == &bound.site
                    && tabs.contains(&bound.target)
                    && self.owns_live_page(&bound.target).await =>
            {
                None
            }
            SiteTab::Named { .. } => Some(HiddenWindow::new(Hidden::ChangedSite, read.named())),
            SiteTab::Locked => Some(Hidden::Locked.into()),
            SiteTab::None => Some(Hidden::NamesNoSite.into()),
            SiteTab::Several(_) => Some(HiddenWindow::new(Hidden::Ambiguous, read.named())),
        })
    }

    /// Why each window of a listed extension that this session cannot see is
    /// hidden. `known` holds what binding just found for windows it tried.
    async fn hidden_extension_windows(
        &self,
        known: HashMap<TargetId, crate::extension_windows::HiddenWindow>,
    ) -> Vec<(TargetId, crate::extension_windows::HiddenWindow)> {
        use crate::extension_windows::Hidden;
        let Some(windows) = self.driven_extension_windows() else {
            return Vec::new();
        };
        let Ok(browser) = self.browser_handle().await else {
            return Vec::new();
        };
        let Ok(live) = browser.pages().await else {
            return Vec::new();
        };
        let mut hidden = Vec::new();
        for page in &live {
            let listed = page
                .url()
                .await
                .ok()
                .flatten()
                .is_some_and(|url| windows.allows(&url));
            if !listed {
                continue;
            }
            let target = page.target_id();
            let reason = if let Some(opener) = page.opener_id() {
                (!self.owns_live_page(opener).await).then(|| Hidden::OpenerElsewhere.into())
            } else if let Some(found) = known.get(target) {
                Some(found.clone())
            } else {
                self.openerless_window_hidden(windows, page)
                    .await
                    .ok()
                    .flatten()
            };
            hidden.extend(reason.map(|reason| (target.clone(), reason)));
        }
        hidden
    }

    async fn owns_live_page(&self, target: &TargetId) -> bool {
        self.pages
            .lock()
            .await
            .values()
            .any(|owned| owned.target_id() == target && !owned.is_closed())
    }

    /// Binds a listed extension window Chrome opened without an opener to this
    /// session when it names the site of exactly one open tab and this session
    /// owns that tab. Waits until `deadline` while it names no site yet.
    /// Returns why the window stays hidden, or `None` once it is bound here.
    async fn bind_extension_window(
        &self,
        window: &Page,
        deadline: Instant,
    ) -> Result<Option<crate::extension_windows::HiddenWindow>, CommandError> {
        use crate::extension_windows::{Hidden, HiddenWindow, Window};
        let Some(windows) = self.driven_extension_windows() else {
            return Err(driver_error(
                ErrorCode::PolicyDenied,
                "this extension is outside the session's approved extension window policy",
            ));
        };
        let target = window.target_id();
        let mut confirming = None;
        loop {
            if !matches!(windows.window(target), Some(Window::Opened { .. })) {
                return Ok(windows.bound_tab(target, &self.session_id).err());
            }
            let read = self.site_tab_named_by(window).await?;
            let named = read.named();
            let hidden: HiddenWindow = match read {
                SiteTab::Locked => return Ok(Some(Hidden::Locked.into())),
                SiteTab::Several(_) => {
                    windows.ambiguous(target, named.clone());
                    return Ok(Some(HiddenWindow::new(Hidden::Ambiguous, named)));
                }
                SiteTab::Named { site, tabs } => {
                    let [tab] = tabs.as_slice() else {
                        windows.ambiguous(target, named.clone());
                        return Ok(Some(HiddenWindow::new(Hidden::Ambiguous, named)));
                    };
                    if !self.owns_live_page(tab).await {
                        return Ok(Some(HiddenWindow::new(Hidden::NotThisSession, named)));
                    }
                    let tab = crate::extension_windows::NamedTab {
                        target: tab.clone(),
                        site,
                    };
                    // The text must read the same twice before the window is bound.
                    if confirming.as_ref() == Some(&tab) {
                        return Ok(windows.bind(target, &self.session_id, tab).err());
                    }
                    confirming = Some(tab);
                    tokio::time::sleep(EXTENSION_WINDOW_READ_INTERVAL).await;
                    continue;
                }
                SiteTab::None => Hidden::NamesNoSite.into(),
            };
            confirming = None;
            if Instant::now() + EXTENSION_WINDOW_READ_INTERVAL >= deadline {
                return Ok(Some(hidden));
            }
            tokio::time::sleep(EXTENSION_WINDOW_READ_INTERVAL).await;
        }
    }

    /// The open tabs on the single site `window`'s visible text names.
    async fn site_tab_named_by(&self, window: &Page) -> Result<SiteTab, CommandError> {
        #[derive(serde::Deserialize)]
        struct Read {
            locked: bool,
            text: String,
        }
        let read: Read = bounded_cdp(
            window.evaluate(
                "({locked: !!document.querySelector('input[type=password]'), \
                  text: document.body ? document.body.innerText : ''})",
            ),
            command_failed,
        )
        .await?
        .into_value()
        .map_err(|error| driver_error(ErrorCode::BrowserCommandFailed, error))?;
        if read.locked {
            return Ok(SiteTab::Locked);
        }
        let text = read.text.to_lowercase();
        let browser = self.browser_handle().await?;
        let tabs: Vec<(TargetId, String)> =
            bounded_cdp(browser.execute(GetTargetsParams::default()), command_failed)
                .await?
                .result
                .target_infos
                .into_iter()
                .filter(|target| target.r#type == "page" && &target.target_id != window.target_id())
                .filter_map(|target| {
                    crate::extension_windows::site_of(&target.url)
                        .map(|site| (target.target_id, site))
                })
                .collect();
        let named: HashSet<&str> = tabs
            .iter()
            .map(|(_, site)| site.as_str())
            .filter(|site| crate::extension_windows::names_site(&text, site))
            .collect();
        if named.len() != 1 {
            return Ok(if named.is_empty() {
                SiteTab::None
            } else {
                let mut sites: Vec<String> = named.into_iter().map(str::to_owned).collect();
                sites.sort();
                SiteTab::Several(sites)
            });
        }
        let site = named.into_iter().next().expect("one named site").to_owned();
        let tabs = tabs
            .into_iter()
            .filter_map(|(tab, tab_site)| (tab_site == site).then_some(tab))
            .collect();
        Ok(SiteTab::Named { site, tabs })
    }

    async fn ensure_extension_window_access(&self, page: &Page) -> Result<(), CommandError> {
        if let Some(url) = page.url().await.map_err(command_failed)? {
            self.authorize_extension_window(page, &url).await?;
        }
        Ok(())
    }

    /// Clone a handle to the live browser and release the mutex immediately.
    /// Every page op that needs the browser goes through this instead of
    /// holding the worker-wide mutex across a CDP await: one page's slow or
    /// hung browser call used to serialize (or, with no timeout, permanently
    /// stall) every other page of the session.
    async fn browser_handle(&self) -> Result<BrowserHandle, CommandError> {
        self.browser
            .lock()
            .await
            .as_ref()
            .map(Browser::handle)
            .ok_or_else(closed_error)
    }

    /// Page text followed by the page's filled form-field values. A failed
    /// form read leaves the text as it was.
    async fn with_form_values(&self, page: &Page, page_id: &PageId, text: String) -> String {
        let expression = crate::form_snapshot::inspection_form_expression(
            crate::form_values::FORM_VALUE_CONTROLS,
        );
        let encoded = page
            .evaluate(expression)
            .await
            .ok()
            .and_then(|result| result.into_value::<String>().ok());
        match encoded {
            Some(encoded) => {
                crate::form_values::with_inspection_form_values(text, page_id, &encoded)
            }
            None => text,
        }
    }

    /// Humanized click: curved approach to the target's clickable point, hover
    /// dwell, then the press, over CDP mouse events. `target` is resolved by
    /// the caller, so every read of the resolved element happens before any
    /// input is dispatched.
    async fn humanized_click(
        &self,
        page: &Page,
        target: Point,
        modifiers: &[types::ClickModifier],
    ) -> Result<(), CommandError> {
        let path = {
            let mut random = self.session_random.lock().await;
            self.mouse_simulator.generate_approach_path(&mut random)
        };
        let mut previous_ts = 0u64;
        for point in &path.points {
            let delta = point.timestamp_ms.saturating_sub(previous_ts);
            previous_ts = point.timestamp_ms;
            if delta > 0 {
                tokio::time::sleep(Duration::from_millis(delta)).await;
            }
            page.move_mouse(Point {
                x: target.x + point.x,
                y: target.y + point.y,
            })
            .await
            .map_err(|error| driver_error(ErrorCode::BrowserCommandFailed, error))?;
        }
        if path.hover_dwell_ms > 0 {
            tokio::time::sleep(Duration::from_millis(path.hover_dwell_ms)).await;
        }
        self.dispatch_click(page, target, modifiers)
            .await
            .map_err(|(_, error)| error)?;
        Ok(())
    }

    async fn dispatch_click(
        &self,
        page: &Page,
        target: Point,
        modifiers: &[types::ClickModifier],
    ) -> Result<(), (ClickDispatchPhase, CommandError)> {
        let modifier_bits = crate::keys::modifier_mask(modifiers);
        page.move_mouse(target).await.map_err(|error| {
            (
                ClickDispatchPhase::BeforePress,
                driver_error(ErrorCode::BrowserCommandFailed, error),
            )
        })?;
        for (index, (event_type, buttons)) in [
            (DispatchMouseEventType::MousePressed, 1),
            (DispatchMouseEventType::MouseReleased, 0),
        ]
        .into_iter()
        .enumerate()
        {
            let phase = click_dispatch_phase_for_step(index);
            let params = DispatchMouseEventParams::builder()
                .r#type(event_type)
                .x(target.x)
                .y(target.y)
                .modifiers(modifier_bits)
                .button(MouseButton::Left)
                .buttons(buttons)
                .click_count(1)
                .build()
                .map_err(|error| (phase, driver_error(ErrorCode::BrowserCommandFailed, error)))?;
            page.execute(params)
                .await
                .map_err(|error| (phase, driver_error(ErrorCode::BrowserCommandFailed, error)))?;
        }
        Ok(())
    }

    /// Applied to a `BeforePress`-class failure encountered anywhere from a
    /// click's target resolution through the press call itself (resolution,
    /// clickable point, bring-to-front, move, the press dispatch): true when
    /// the failure is closed-session-shaped, this click has not already
    /// spent its one closed-session retry, and the CURRENT connection's page
    /// listing (no reconnect, no revive) proves the browser and page are
    /// both intact. That combination is a transient target/session loss,
    /// not a browser death, and the caller should retry once from a fresh
    /// target resolution, in case layout shifted while the connection
    /// blipped. Sets `*closed_session_retried` as soon as this click's one
    /// retry is spent, whether or not the probe below ends up allowing it.
    async fn recover_transient_click_loss(
        &self,
        page_id: &PageId,
        phase: ClickDispatchPhase,
        error: &CommandError,
        closed_session_retried: &mut bool,
    ) -> bool {
        if !should_retry_transient_click_loss(phase, error, *closed_session_retried) {
            return false;
        }
        *closed_session_retried = true;
        if self.sync_untracked_pages().await.is_err() {
            // The probe itself failed: the transport may really be gone,
            // so surface the original error unchanged.
            return false;
        }
        // The page itself closed; there is nothing to retry.
        self.pages.lock().await.contains_key(page_id)
    }

    /// Retries `dispatch_click` once when it fails with a `BeforePress`
    /// closed-session-shaped error and `recover_transient_click_loss` (on
    /// the shared, click-wide `closed_session_retried` flag) allows it: the
    /// retry re-resolves the target fresh before dispatching again, in case
    /// layout shifted while the connection blipped.
    async fn dispatch_click_recovering_transient_loss(
        &self,
        page_id: &PageId,
        page: &Page,
        target: Point,
        command: &ClickCommand,
        closed_session_retried: &mut bool,
    ) -> Result<(), CommandError> {
        let (phase, error) = match self.dispatch_click(page, target, &command.modifiers).await {
            Ok(()) => return Ok(()),
            Err(failure) => failure,
        };
        if !self
            .recover_transient_click_loss(page_id, phase, &error, closed_session_retried)
            .await
        {
            return Err(error);
        }
        let resolved = self
            .resolve_target(page_id, page, &command.selector, command.target.as_ref())
            .await?;
        let target = resolved.clickable_point(page).await?.ok_or_else(|| {
            driver_error(
                ErrorCode::BrowserCommandFailed,
                "target has no clickable point",
            )
        })?;
        pointer_check(resolved.receives_pointer(page).await?)?;
        self.dispatch_click(page, target, &command.modifiers)
            .await
            .map_err(|(_, error)| error)
    }

    /// Best-effort `Page.bringToFront`, run immediately before dispatching a
    /// click, keyboard event or screenshot so the target page is not backgrounded — on a
    /// background target in headless Chrome, chromiumoxide's own click path
    /// (scroll-into-view + clickable-point + `Input.dispatchMouseEvent`)
    /// never resolves. A visible page is left alone: bringing it to front
    /// activates a headed browser window and takes the desktop's keyboard
    /// focus. Failure here never aborts the caller: it is logged and the
    /// dispatch proceeds anyway. In a headed browser the returned guard keeps
    /// the page's tab in front until the caller drops it.
    #[must_use]
    async fn bring_page_to_front(&self, page: &Page) -> Option<MutexGuard<'_, ()>> {
        let gate = if self.headless {
            None
        } else {
            Some(self.input_gate.lock().await)
        };
        let visibility = bounded_cdp(page.evaluate("document.visibilityState"), command_failed)
            .await
            .ok()
            .and_then(|result| result.into_value::<String>().ok());
        if needs_bring_to_front(visibility.as_deref()) {
            if let Err(error) = bounded_cdp(page.bring_to_front(), command_failed).await {
                tracing::debug!(?error, "bring-to-front before dispatch failed");
            }
        }
        gate
    }

    /// Humanized typing: focus the target, then replay `behavioral-engine`
    /// key actions over CDP with their synthesized delays. Returns
    /// `(action_count, synthesized_ms)` for `Humanization` evidence, which is
    /// emitted only when this path ran, and whether a page-swapped replacement
    /// control took the keys.
    async fn humanized_type_text(
        &self,
        page: &Page,
        resolved: &crate::targeting::ResolvedTarget,
        value: &str,
        clear_first: bool,
    ) -> Result<(u32, u64, bool), CommandError> {
        resolved.click(page).await?;
        let replaced = resolved.settle_focus(page).await?;
        let actions = {
            let mut random = self.session_random.lock().await;
            let mut actions = Vec::new();
            let config = BehavioralConfig {
                session_jitter: self.session_jitter,
                ..BehavioralConfig::default()
            };
            let pause_ms =
                behavioral_engine::session_pause(&mut random, &config).as_millis() as u64;
            if pause_ms > 0 {
                actions.push(TypingAction::Pause {
                    duration_ms: pause_ms,
                });
            }
            actions.extend(self.typing_simulator.generate_with_clear(
                &mut random,
                value,
                clear_first,
            ));
            actions
        };
        let synthesized_ms = behavioral_engine::synthesized_total_ms(&actions);
        let count = u32::try_from(actions.len()).unwrap_or(u32::MAX);
        for action in &actions {
            self.replay_typing_action(page, action).await?;
        }
        Ok((count, synthesized_ms, replaced))
    }

    async fn replay_typing_action(
        &self,
        page: &Page,
        action: &TypingAction,
    ) -> Result<(), CommandError> {
        use chromiumoxide::cdp::browser_protocol::input::{
            DispatchKeyEventParams, DispatchKeyEventType,
        };
        let delay = |ms: u64| async move {
            if ms > 0 {
                tokio::time::sleep(Duration::from_millis(ms)).await;
            }
        };
        let key_event = |key: &str, event_type: DispatchKeyEventType, modifiers: i64| {
            let is_key_down = matches!(event_type, DispatchKeyEventType::KeyDown);
            let definition = chromiumoxide::keys::get_key_definition(key);
            let mut params = DispatchKeyEventParams::builder().r#type(event_type);
            if let Some(definition) = definition {
                params = params
                    .key(definition.key)
                    .code(definition.code)
                    .windows_virtual_key_code(definition.key_code)
                    .native_virtual_key_code(definition.key_code);
            } else {
                params = params.key(key);
            }
            // Text insertion needs an explicit `text` on the keyDown, and the
            // key table leaves `text` empty for plain letters, so fall back to
            // the character itself for single printable characters. Without it
            // Chrome sees an unidentified held key: auto-repeat storms and no
            // inserted text.
            if is_key_down {
                let text = definition
                    .and_then(|definition| definition.text)
                    .or_else(|| {
                        let mut chars = key.chars();
                        match (chars.next(), chars.next()) {
                            (Some(character), None) if !character.is_control() => Some(key),
                            _ => None,
                        }
                    });
                if let Some(text) = text {
                    params = params.text(text).unmodified_text(text);
                }
                params = params.auto_repeat(false);
            }
            if modifiers != 0 {
                params = params.modifiers(modifiers);
            }
            params.build().expect("key event params are valid")
        };
        match action {
            TypingAction::KeyDown {
                character,
                delay_ms,
            } => {
                page.execute(key_event(character, DispatchKeyEventType::KeyDown, 0))
                    .await
                    .map_err(|error| driver_error(ErrorCode::BrowserCommandFailed, error))?;
                delay(*delay_ms).await;
            }
            TypingAction::KeyUp {
                character,
                delay_ms,
            } => {
                page.execute(key_event(character, DispatchKeyEventType::KeyUp, 0))
                    .await
                    .map_err(|error| driver_error(ErrorCode::BrowserCommandFailed, error))?;
                delay(*delay_ms).await;
            }
            TypingAction::SelectAll { delay_ms } => {
                for event in crate::targeting::select_all_events() {
                    page.execute(event)
                        .await
                        .map_err(|error| driver_error(ErrorCode::BrowserCommandFailed, error))?;
                }
                delay(*delay_ms).await;
            }
            TypingAction::Backspace { count, delay_ms } => {
                // N backspaces at CDP speed is a sub-millisecond burst, the
                // most synthetic cadence there is. Pace the repetitions.
                for index in 0..*count {
                    page.execute(key_event("Backspace", DispatchKeyEventType::RawKeyDown, 0))
                        .await
                        .map_err(|error| driver_error(ErrorCode::BrowserCommandFailed, error))?;
                    page.execute(key_event("Backspace", DispatchKeyEventType::KeyUp, 0))
                        .await
                        .map_err(|error| driver_error(ErrorCode::BrowserCommandFailed, error))?;
                    if index + 1 < *count {
                        let pause = {
                            let mut random = self.session_random.lock().await;
                            random.next_f64(30.0, 90.0) as u64
                        };
                        delay(pause).await;
                    }
                }
                delay(*delay_ms).await;
            }
            TypingAction::CopyPaste { text, delay_ms } => {
                // A paste produces no key events for the pasted content.
                // Insert as text, the way the clipboard path presents it.
                delay(*delay_ms).await;
                page.execute(
                    chromiumoxide::cdp::browser_protocol::input::InsertTextParams::new(text),
                )
                .await
                .map_err(|error| driver_error(ErrorCode::BrowserCommandFailed, error))?;
            }
            TypingAction::Pause { duration_ms } => {
                delay(*duration_ms).await;
            }
        }
        Ok(())
    }

    async fn resolve_target(
        &self,
        page_id: &PageId,
        page: &Page,
        selector: &str,
        target: Option<&types::TargetSpec>,
    ) -> Result<crate::targeting::ResolvedTarget, CommandError> {
        let browser = self.browser_handle().await?;
        resolve_browser_target(page_id, page, selector, target, Some(&browser)).await
    }

    async fn create_guarded_page(
        &self,
        page_id: PageId,
    ) -> Result<ChromiumOpenGuard, CommandError> {
        let browser = self.browser_handle().await?;
        let gate = self.creation_gate.clone();
        let headless = self.headless;
        let mut guard = ChromiumOpenGuard {
            page: None,
            page_id,
            creation_permit: None,
            pages: self.pages.clone(),
            closed: self.closed_targets.clone(),
            confirmed_closed: self.confirmed_closed.clone(),
            shared_locales: self.shared_locales.clone(),
            destroyed: self.destroyed_targets.clone(),
            gates: self.target_gates.clone(),
            trackers: self.network_trackers.clone(),
            health: self.page_health.clone(),
            dialogs: self.dialog_tasks.clone(),
            recorders: self.har_recorders.clone(),
            har_tasks: self.har_tasks.clone(),
            pending: self.pending_dialogs.clone(),
        };
        tokio::spawn(async move {
            guard.creation_permit = Some(gate.lock_owned().await);
            let page = browser
                .new_page(blank_page(headless))
                .await
                .map_err(command_failed)?;
            guard.page = Some(page);
            Ok(guard)
        })
        .await
        .map_err(|error| driver_error(ErrorCode::BrowserCommandFailed, error))?
    }

    async fn target_gate(&self, target: &TargetId) -> Arc<Mutex<()>> {
        target_gate_for(&self.target_gates, target).await
    }

    async fn register_page(&self, page_id: PageId, page: Page) -> Result<PageId, CommandError> {
        self.ensure_extension_window_access(&page).await?;
        let target = page.target_id().clone();
        let gate = self.target_gate(&target).await;
        let _target_guard = gate.lock().await;
        if self.closed_targets.lock().await.contains(&target) {
            return Err(page_missing());
        }
        if let Some(existing) = self
            .pages
            .lock()
            .await
            .iter()
            .find_map(|(id, known)| (known.target_id() == &target).then(|| id.clone()))
        {
            return Ok(existing);
        }
        self.install_page_handle(page_id.clone(), page).await?;
        Ok(page_id)
    }

    async fn replace_page_handle_locked(
        &self,
        page_id: &PageId,
        fresh: Page,
    ) -> Result<(), CommandError> {
        let recorder = self.har_recorders.lock().await.get(page_id).cloned();
        self.install_page_handle(page_id.clone(), fresh.clone())
            .await?;
        if let Some(recorder) = recorder {
            self.install_har_collector(page_id, fresh, Some(recorder))
                .await?;
        }
        Ok(())
    }

    async fn install_page_handle(&self, page_id: PageId, page: Page) -> Result<(), CommandError> {
        let shared_locale = self.apply_fingerprint_to_page(&page).await?;
        // Every page acts as the focused one: a page whose window does not
        // hold focus otherwise holds back its focus events.
        page.execute(SetFocusEmulationEnabledParams::new(true))
            .await
            .map_err(command_failed)?;
        let tracker = crate::network_quiet::NetworkQuietTracker::start(&page)
            .await
            .map_err(command_failed)?;
        self.network_trackers
            .lock()
            .await
            .insert(page_id.clone(), tracker);
        self.install_dialog_listener(&page_id, &page).await;
        self.watch_page_health(&page_id, &page).await;
        if self
            .page_errors_enabled
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            set_runtime_events(&page, true).await?;
        }
        let target = page.target_id().clone();
        {
            let mut shared = self.shared_locales.lock().await;
            if let Some(locale) = shared_locale {
                shared.insert(target, locale);
            } else {
                shared.remove(&target);
            }
        }
        self.pages.lock().await.insert(page_id, page);
        Ok(())
    }

    /// Poll `pending_dialogs` for a dialog recorded on this page. Races an
    /// in-flight click or key press; never resolves on its own if no dialog
    /// opens, so callers must bound it with a select against something else
    /// that can complete.
    async fn wait_for_pending_dialog(&self, page_id: &PageId) -> (String, String) {
        loop {
            if let Some(event) = self.pending_dialogs.lock().await.get(page_id) {
                return (
                    format!("{:?}", event.r#type).to_lowercase(),
                    event.message.clone(),
                );
            }
            tokio::time::sleep(DIALOG_POLL_INTERVAL).await;
        }
    }

    async fn apply_fingerprint_to_page(&self, page: &Page) -> Result<Option<String>, CommandError> {
        if !self
            .fingerprint_enabled
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            return Ok(None);
        }
        let plan = {
            let cached = self.fingerprint_plan.lock().await;
            if let Some(plan) = cached.as_ref() {
                plan.clone()
            } else {
                drop(cached);
                let config = {
                    let mut config = self.fingerprint.lock().await.clone();
                    config.enabled = true;
                    config
                };
                let plan = match FingerprintApplyPlan::from_config(&config) {
                    Ok(Some(plan)) => std::sync::Arc::new(plan),
                    Ok(None) => return Ok(None),
                    Err(error) => {
                        return Err(driver_error(
                            ErrorCode::BrowserCommandFailed,
                            error.to_string(),
                        ))
                    }
                };
                let mut cached = self.fingerprint_plan.lock().await;
                *cached = Some(plan.clone());
                plan
            }
        };
        let shared_locale = AtomicBool::new(false);
        crate::fingerprint_host::ChromiumPageHost {
            page,
            shared_locale: &shared_locale,
        }
        .apply_fingerprint(plan.as_ref())
        .await
        .map_err(|error| driver_error(ErrorCode::BrowserCommandFailed, error.to_string()))?;

        // The init script spoofs screen metrics at the JS layer, but the
        // browser's virtual screen (screen.width, device-width media
        // queries) is evaluated natively and stays at the headless default
        // 800x600. Override device metrics to the spoofed profile so every
        // channel agrees; without this CreepJS's screen query flags the
        // mismatch ("like headless"). The viewport is the spoofed window
        // size, smaller than the virtual screen — a pixel-exact full-screen
        // viewport is itself a tell (hasVvpScreenRes).
        let (screen_w, screen_h, pixel_ratio, window_w, window_h) = {
            let config = self.fingerprint.lock().await;
            let resolution =
                fingerprinting::ScreenMasker::new(config.screen.clone()).get_spoofed_resolution();
            (
                resolution.width,
                resolution.height,
                resolution.pixel_ratio,
                resolution.window_width.unwrap_or(resolution.width),
                resolution.window_height.unwrap_or(resolution.height),
            )
        };
        if screen_w > 0 && screen_h > 0 {
            let params = chromiumoxide::cdp::browser_protocol::emulation::SetDeviceMetricsOverrideParams::builder()
                .width(window_w as i64)
                .height(window_h as i64)
                .device_scale_factor(pixel_ratio)
                .mobile(false)
                .screen_width(screen_w as i64)
                .screen_height(screen_h as i64)
                .build()
                .map_err(|error| driver_error(ErrorCode::InvalidRequest, error))?;
            bounded_cdp(page.execute(params), command_failed).await?;
        }
        Ok(shared_locale
            .load(std::sync::atomic::Ordering::Relaxed)
            .then(|| plan.locale.clone()))
    }

    async fn unregister_page_state(
        &self,
        page_id: &PageId,
        preserve_har: bool,
    ) -> (Option<Page>, Option<Arc<crate::HarRecorder>>) {
        self.network_trackers.lock().await.remove(page_id);
        self.page_health.remove(page_id);
        self.pending_dialogs.lock().await.remove(page_id);
        if let Some(task) = self.dialog_tasks.lock().await.remove(page_id) {
            task.abort();
        }
        let mut pages = self.pages.lock().await;
        let mut recorders = self.har_recorders.lock().await;
        let mut tasks = self.har_tasks.lock().await;
        let page = pages.remove(page_id);
        if let Some(page) = &page {
            self.shared_locales.lock().await.remove(page.target_id());
        }
        let recorder = recorders.remove(page_id);
        if let Some(task) = tasks.remove(page_id) {
            task.abort();
        }
        (page, preserve_har.then_some(recorder).flatten())
    }

    async fn unregister_page(&self, page_id: &PageId) -> Option<Page> {
        self.unregister_page_state(page_id, false).await.0
    }

    async fn forget_closed_page(&self, page_id: &PageId, target: &TargetId) {
        let gate = self.target_gate(target).await;
        let _guard = gate.lock().await;
        self.closed_targets.lock().await.insert(target.clone());
        let ids: Vec<_> = self
            .pages
            .lock()
            .await
            .iter()
            .filter(|(_, page)| page.target_id() == target)
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids.iter().chain(std::iter::once(page_id)) {
            self.unregister_page(id).await;
        }
        self.confirmed_closed.lock().await.extend(ids);
    }

    /// Register page targets the runtime did not open — popups from
    /// `window.open` and any other tab the site spawned. A browser of its own
    /// serves one session, so an untracked page target belongs to it; on a
    /// shared browser only pages opened from this session's pages do.
    /// Lazy (on `list_pages`) rather than a background listener: the only
    /// consumer is the listing itself.
    /// Registers live pages this session owns. Returns why each listed window
    /// it tried to bind stayed hidden.
    async fn sync_untracked_pages(
        &self,
    ) -> Result<HashMap<TargetId, crate::extension_windows::HiddenWindow>, CommandError> {
        let mut unbound = HashMap::new();
        let Ok(browser) = self.browser_handle().await else {
            return Ok(unbound);
        };
        let mut live = browser.pages().await.map_err(command_failed)?;
        let _discovery = self.creation_gate.lock().await;
        if self.shared_browser {
            // A listed window opened without an opener, such as one that
            // follows an approval with no click, joins once it names a site.
            if let Some(windows) = self.driven_extension_windows() {
                for page in &live {
                    if page.opener_id().is_none()
                        && matches!(
                            windows.window(page.target_id()),
                            Some(crate::extension_windows::Window::Opened { .. })
                        )
                        && page
                            .url()
                            .await
                            .ok()
                            .flatten()
                            .is_some_and(|url| windows.allows(&url))
                    {
                        let deadline = windows.text_deadline(page.target_id());
                        if let Ok(Some(hidden)) = self.bind_extension_window(page, deadline).await {
                            unbound.insert(page.target_id().clone(), hidden);
                        }
                    }
                }
            }
            let mut hidden = HashSet::new();
            let mut extension_windows = HashSet::new();
            for page in &live {
                if self.ensure_extension_window_access(page).await.is_err() {
                    hidden.insert(page.target_id().clone());
                } else if is_extension_page(page).await {
                    extension_windows.insert(page.target_id().clone());
                }
            }
            live.retain(|page| !hidden.contains(page.target_id()));
            let mut owned: HashSet<TargetId> = self
                .pages
                .lock()
                .await
                .values()
                .filter(|page| !hidden.contains(page.target_id()))
                .map(|page| page.target_id().clone())
                .chain(extension_windows)
                .collect();
            // Follow opener chains: a popup of this session's popup is its too.
            loop {
                let before = owned.len();
                for page in &live {
                    if page
                        .opener_id()
                        .as_ref()
                        .is_some_and(|opener| owned.contains(opener))
                    {
                        owned.insert(page.target_id().clone());
                    }
                }
                if owned.len() == before {
                    break;
                }
            }
            live.retain(|page| owned.contains(page.target_id()));
        }
        // `Page.close` is acknowledged before the browser finishes destroying
        // the target, so a page this worker just closed can still sit in the
        // handler's target cache. Tombstones keep it from being resurrected
        // here as an "untracked" page, including from an older listing.
        let closed = self.closed_targets.lock().await.clone();
        for page in live {
            if closed.contains(page.target_id()) {
                continue;
            }
            // Browser chrome (new-tab page et al.) is a target but not a
            // session page.
            if page
                .url()
                .await
                .ok()
                .flatten()
                .is_some_and(|url| url.starts_with("chrome://"))
            {
                continue;
            }
            let known = self
                .pages
                .lock()
                .await
                .values()
                .any(|known| known.target_id() == page.target_id());
            if !known {
                // Registration talks to the target over CDP, so a target that
                // died between the listing and the attach (the site's own
                // `window.close`, or a close whose destruction the browser has
                // not finished) fails with a dead-session error. That target is
                // not a page of this session: skip it instead of failing the
                // whole listing.
                if let Err(error) = self.register_page(PageId::new(), page).await {
                    if matches!(error.code, ErrorCode::NotFound | ErrorCode::PolicyDenied)
                        || is_closed_page_message(&error.message)
                    {
                        continue;
                    }
                    return Err(error);
                }
            }
        }
        Ok(unbound)
    }
    /// Reattach to the same browser process after the CDP websocket died
    /// without the process dying: check the child PID, connect a fresh
    /// browser-level websocket, and re-register every still-live target
    /// under its existing page id. State on the pages (typed values, DOM)
    /// is untouched — only the transport is new.
    ///
    /// Returns Ok(evidence) when reattached; Err with the original shaped
    /// error when the process is really gone (the caller then proceeds with
    /// the relaunch path).
    async fn reconnect_live_process_impl(&self) -> Result<Vec<Evidence>, CommandError> {
        let Some(mut browser) = self.browser.lock().await.take() else {
            return Err(reattach_failed("browser handle missing"));
        };
        // Abort the old handler: its websocket is dead either way.
        if let Some(task) = self.handler_task.lock().await.take() {
            task.abort();
        }
        // Process-alive verdict: prefer the child handle's exit status (no
        // subprocess spawn); the PID registry is the fallback when the child
        // was never readable. Keep the exit status around (when we have one)
        // so a reattach failure can say which of these two checks fired.
        let (child_alive, exit_status) = match browser.get_mut_child() {
            Some(child) => match child.try_wait().ok().flatten() {
                Some(status) => (false, Some(status.to_string())),
                None => (true, None),
            },
            // A shared browser is no child of this runtime: the connect
            // below is the liveness check.
            None if self.shared_browser => (true, None),
            None => {
                let alive = self
                    .pid_registry_path
                    .as_deref()
                    .and_then(process_registry::read_registered_pid)
                    .and_then(process_registry::process_command_name)
                    .is_some_and(|name| name.contains("chrom"));
                (alive, None)
            }
        };
        if !child_alive {
            // Really dead: hand the browser back so the caller's relaunch
            // path can register/unregister against it as before.
            *self.browser.lock().await = Some(browser);
            return Err(reattach_failed(format!(
                "browser process exited ({})",
                exit_status.unwrap_or_else(|| "unknown".into())
            )));
        }
        let Some(url) = &self.debug_ws_url else {
            *self.browser.lock().await = Some(browser);
            return Err(reattach_failed("no debug websocket url"));
        };
        let (fresh, mut handler) = match Browser::connect(url.clone()).await {
            Ok(pair) => pair,
            Err(error) => {
                tracing::warn!(
                    session_id = %self.session_id.0,
                    worker_id = %self.id.0,
                    "CDP reattach to live browser failed: {error}"
                );
                *self.browser.lock().await = Some(browser);
                return Err(reattach_failed(format!("CDP connect: {error}")));
            }
        };
        let handler_task = tokio::spawn(async move { while handler.next().await.is_some() {} });
        *self.handler_task.lock().await = Some(handler_task);
        if let Some(task) = self.destroyed_task.lock().await.take() {
            task.abort();
        }
        if let Some(task) = watch_targets(
            &fresh,
            self.destroyed_targets.clone(),
            self.extension_windows.clone(),
        )
        .await
        {
            *self.destroyed_task.lock().await = Some(task);
        }
        // Swap the fresh connection in, then reconcile the page registry.
        // The old page handles reference the dead browser's channels: each
        // tracked page is re-resolved against the live browser by target id.
        // A confirmed target destruction removes its registration; a transport
        // error alone leaves the existing identity intact.
        let tracked: Vec<(
            PageId,
            chromiumoxide::cdp::browser_protocol::target::TargetId,
        )> = {
            let pages = self.pages.lock().await;
            pages
                .iter()
                .map(|(page_id, page)| (page_id.clone(), page.target_id().clone()))
                .collect()
        };
        *self.browser.lock().await = Some(fresh);
        {
            let handle = self.browser_handle().await?;
            for (page_id, target_id) in tracked {
                let gate = self.target_gate(&target_id).await;
                let _target_guard = gate.lock().await;
                if !self
                    .pages
                    .lock()
                    .await
                    .get(&page_id)
                    .is_some_and(|page| page.target_id() == &target_id)
                {
                    continue;
                }
                match handle.get_page(target_id.clone()).await {
                    Ok(live) => self.replace_page_handle_locked(&page_id, live).await?,
                    Err(_) if self.destroyed_targets.lock().await.contains(&target_id) => {
                        self.closed_targets.lock().await.insert(target_id);
                        self.unregister_page_state(&page_id, true).await;
                        self.confirmed_closed.lock().await.insert(page_id);
                    }
                    Err(error) => return Err(reattach_failed(format!("target reattach: {error}"))),
                }
            }
        }
        tracing::info!(
            session_id = %self.session_id.0,
            worker_id = %self.id.0,
            "reattached to live browser after CDP transport reset; page state preserved"
        );
        Ok(vec![Evidence::Configuration {
            name: "cdpReattach".into(),
            value: "websocket reset with the browser process still alive; reattached \
                    to the same process and page state is preserved"
                .into(),
        }])
    }
}

const PLAIN_CLICK_TARGET_DRIFT_RETRIES: usize = 3;
const PLAIN_CLICK_TARGET_DRIFT_DELAY: Duration = Duration::from_millis(25);
/// How often `click` polls for a dialog having opened while its own click
/// future is still pending.
const DIALOG_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// A read of an already resolved element that reports it gone (the page
/// re-rendered it after resolution) re-resolves a plain click, before any
/// input. A target that never resolved is not retried here.
fn should_retry_plain_click_target_drift(
    boundary: bool,
    attempt: usize,
    error: &CommandError,
) -> bool {
    !boundary
        && attempt < PLAIN_CLICK_TARGET_DRIFT_RETRIES
        && error.code == ErrorCode::TargetNotFound
}

/// A resolved element's JS locator throws `target detached` when the page
/// re-rendered the node away after resolution; the CDP evaluate surfaces
/// that throw as `BrowserCommandFailed` carrying the message.
fn is_detached_target_error(error: &CommandError) -> bool {
    matches!(
        error.code,
        ErrorCode::TargetDetached | ErrorCode::BrowserCommandFailed
    ) && error
        .message
        .to_ascii_lowercase()
        .contains("target detached")
}

/// A trusted press on `resolved`, refused as `click` refuses one when the
/// control does not receive the pointer.
async fn press(
    page: &Page,
    resolved: &crate::targeting::ResolvedTarget,
) -> Result<(), CommandError> {
    if let Err(error) = resolved.scroll_into_view(page).await {
        tracing::debug!(?error, "scroll-into-view before press failed");
    }
    pointer_check(resolved.receives_pointer(page).await?)?;
    resolved.click(page).await
}

pub(crate) fn pointer_check(
    (hit, cover): (PointerHit, Option<crate::CoveringElement>),
) -> Result<(), CommandError> {
    match hit {
        PointerHit::Reachable => Ok(()),
        PointerHit::Obscured => Err(obscured_click_target(cover.as_ref())),
        PointerHit::OutOfBounds => Err(CommandError {
            code: ErrorCode::TargetOutOfBounds,
            message: crate::CLICK_OUTSIDE_VIEWPORT.into(),
            layer: ErrorLayer::Driver,
            retryable: false,
        }),
        PointerHit::Detached => Err(CommandError {
            code: ErrorCode::TargetDetached,
            message: "target detached before click".into(),
            layer: ErrorLayer::Driver,
            retryable: false,
        }),
    }
}

/// A click whose resolved node detached before any input was dispatched
/// re-resolves the target once. Nothing has been pressed yet, so the retry
/// cannot repeat a click that landed; `click` consults this only on its
/// pre-dispatch steps, never on the dispatch itself.
fn should_retry_click_target_detach(already_retried: bool, error: &CommandError) -> bool {
    !already_retried && is_detached_target_error(error)
}

#[async_trait]
impl BrowserWorker for ChromiumWorker {
    async fn feature_observation(&self) -> crate::WorkerFeatureObservation {
        let connected = self
            .handler_task
            .lock()
            .await
            .as_ref()
            .is_some_and(|task| !task.is_finished());
        crate::WorkerFeatureObservation {
            support: Some(crate::EngineFeatureSupport::for_engine(
                companion_protocol::BrowserEngine::Chromium,
            )),
            connection: if connected {
                types::SessionConnectionState::Connected
            } else {
                types::SessionConnectionState::Disconnected
            },
        }
    }

    fn worker_id(&self) -> WorkerId {
        self.id.clone()
    }

    fn profile_dir(&self) -> &Path {
        &self.profile_dir
    }

    async fn close(&self) -> Result<(), CommandError> {
        self.shutdown(true).await
    }

    async fn terminate(&self) -> Result<(), CommandError> {
        self.shutdown(false).await
    }

    async fn cancel_launch(&self) -> Result<(), CommandError> {
        self.shutdown(self.created_profile).await
    }

    async fn reconnect_live_process(&self) -> Result<Vec<Evidence>, CommandError> {
        self.reconnect_live_process_impl().await
    }

    fn session_settings(&self) -> Option<&dyn crate::SessionSettings> {
        Some(self)
    }

    fn tabs(&self) -> Option<&dyn crate::TabsEngine> {
        Some(self)
    }

    fn navigation(&self) -> Option<&dyn crate::NavigationEngine> {
        Some(self)
    }

    fn observation(&self) -> Option<&dyn crate::ObservationEngine> {
        Some(self)
    }

    fn input(&self) -> Option<&dyn crate::InputEngine> {
        Some(self)
    }

    fn events(&self) -> Option<&dyn crate::EventsEngine> {
        Some(self)
    }

    fn capture(&self) -> Option<&dyn crate::CaptureEngine> {
        Some(self)
    }

    fn page_configuration(&self) -> Option<&dyn crate::PageConfigurationEngine> {
        Some(self)
    }

    fn javascript(&self) -> Option<&dyn crate::JavaScriptEngine> {
        Some(self)
    }

    fn web_state(&self) -> Option<&dyn crate::WebStateEngine> {
        Some(self)
    }

    fn wait_provider(&self) -> Option<&dyn crate::WaitProvider> {
        Some(self)
    }
}

#[async_trait]
impl crate::SessionSettings for ChromiumWorker {
    async fn set_fingerprint_enabled(&self, enabled: bool) -> Result<(), CommandError> {
        self.fingerprint_enabled
            .store(enabled, std::sync::atomic::Ordering::Relaxed);
        // Drop cached plan so the next apply rebuilds with current config/enabled state.
        *self.fingerprint_plan.lock().await = None;
        Ok(())
    }

    fn fingerprint_enabled(&self) -> bool {
        self.fingerprint_enabled
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    async fn set_humanization_enabled(&self, enabled: bool) -> Result<(), CommandError> {
        self.humanization_enabled
            .store(enabled, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }

    fn humanization_enabled(&self) -> bool {
        self.humanization_enabled
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    async fn set_extension_windows_enabled(&self, enabled: bool) -> Result<(), CommandError> {
        self.extension_windows_enabled
            .store(enabled, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }

    async fn set_page_errors_enabled(&self, enabled: bool) -> Result<(), CommandError> {
        let was = self
            .page_errors_enabled
            .swap(enabled, std::sync::atomic::Ordering::Relaxed);
        if was != enabled {
            let pages: Vec<Page> = self.pages.lock().await.values().cloned().collect();
            for page in pages {
                if let Err(error) = set_runtime_events(&page, enabled).await {
                    tracing::warn!(error = %error.message, "page error recording did not toggle");
                }
            }
        }
        Ok(())
    }
}

#[async_trait]
impl crate::TabsEngine for ChromiumWorker {
    async fn open_page(&self, page_id: PageId) -> Result<(), CommandError> {
        let mut guard = self.create_guarded_page(page_id.clone()).await?;
        let page = guard.page.as_ref().expect("created page").clone();
        let registered = self.register_page(page_id.clone(), page).await?;
        if registered != page_id {
            return Err(driver_error(
                ErrorCode::BrowserCommandFailed,
                "page identity changed during creation",
            ));
        }
        guard.creation_permit.take();
        guard.page = None;
        Ok(())
    }

    async fn open_page_command(
        &self,
        command: &OpenPageCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        let mut guard = self.create_guarded_page(PageId::new()).await?;
        let page = guard.page.as_ref().expect("created page").clone();
        let page_id = self
            .register_page(guard.page_id.clone(), page.clone())
            .await?;
        guard.page_id = page_id.clone();
        guard.creation_permit.take();
        if let Some(url) = command.url.as_deref() {
            let nav_result = tokio::time::timeout(DEFAULT_CDP_CALL_TIMEOUT, page.goto(url))
                .await
                .map_err(|_| {
                    timeout_error(
                        u64::try_from(DEFAULT_CDP_CALL_TIMEOUT.as_millis()).unwrap_or(u64::MAX),
                    )
                })
                .and_then(|res| res.map_err(|error| navigation_failed(url, error)));
            nav_result?;
            let tracker = self.network_trackers.lock().await.get(&page_id).cloned();
            if let Some((settled_url, title)) =
                settle_document(&page, NAVIGATION_SETTLE_CAP, url, tracker.as_deref()).await
            {
                guard.page = None;
                return Ok(vec![Evidence::Page {
                    page_id,
                    url: settled_url,
                    title: page_title_evidence(title),
                }]);
            }
        }
        match page_evidence(page_id.clone(), &page).await {
            Ok(evidence) => {
                guard.page = None;
                Ok(vec![Evidence::Page {
                    page_id: evidence.page_id,
                    url: evidence.url,
                    title: evidence.title,
                }])
            }
            Err(error) => Err(error),
        }
    }

    async fn list_pages(&self, _command: &ListPagesCommand) -> Result<Vec<Evidence>, CommandError> {
        let unbound = self.sync_untracked_pages().await?;
        let handles: Vec<(PageId, Page)> = self
            .pages
            .lock()
            .await
            .iter()
            .map(|(page_id, page)| (page_id.clone(), page.clone()))
            .collect();
        let mut listed = Vec::with_capacity(handles.len());
        for (page_id, page) in handles {
            if self
                .destroyed_targets
                .lock()
                .await
                .contains(page.target_id())
            {
                self.forget_closed_page(&page_id, page.target_id()).await;
                continue;
            }
            match page_evidence(page_id.clone(), &page).await {
                Ok(evidence) => {
                    if self
                        .authorize_extension_window(&page, &evidence.url)
                        .await
                        .is_ok()
                    {
                        listed.push(evidence);
                    }
                }
                Err(_error)
                    if self
                        .destroyed_targets
                        .lock()
                        .await
                        .contains(page.target_id()) =>
                {
                    self.forget_closed_page(&page_id, page.target_id()).await;
                }
                Err(error) => return Err(error),
            }
        }
        listed.sort_by_key(|page| page.page_id.0);
        let mut evidence = vec![Evidence::Pages { pages: listed }];
        if self.shared_browser {
            evidence.extend(
                self.hidden_extension_windows(unbound)
                    .await
                    .into_iter()
                    .map(|(_, hidden)| Evidence::Configuration {
                        name: "hiddenExtensionWindow".into(),
                        value: hidden.message(),
                    }),
            );
        }
        Ok(evidence)
    }

    async fn confirmed_closed_pages(&self) -> Vec<PageId> {
        self.confirmed_closed.lock().await.iter().cloned().collect()
    }

    async fn close_page_command(
        &self,
        command: &ClosePageCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        let id = command.page_id.clone();
        let target = self
            .pages
            .lock()
            .await
            .get(&id)
            .map(|page| page.target_id().clone())
            .ok_or_else(page_missing)?;
        let gate = self.target_gate(&target).await;
        // A target can own a locale override shared by another target, including
        // one registering concurrently. Page.close acknowledgement precedes
        // target destruction and does not guarantee that override is released.
        let browser = if self
            .fingerprint_enabled
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            Some(self.browser_handle().await?)
        } else {
            None
        };
        let pages = self.pages.clone();
        let closed = self.closed_targets.clone();
        let confirmed = self.confirmed_closed.clone();
        let destroyed = self.destroyed_targets.clone();
        let shared_locales = self.shared_locales.clone();
        let trackers = self.network_trackers.clone();
        let health = self.page_health.clone();
        let dialogs = self.dialog_tasks.clone();
        let pending = self.pending_dialogs.clone();
        let recorders = self.har_recorders.clone();
        let tasks = self.har_tasks.clone();
        tokio::spawn(async move {
            let _target_guard = gate.lock().await;
            let page = pages
                .lock()
                .await
                .get(&id)
                .cloned()
                .ok_or_else(page_missing)?;
            // Subscribe before closing so an early destruction event cannot be missed.
            let mut destruction = match browser {
                Some(browser) => Some(
                    tokio::time::timeout(
                        DEFAULT_CDP_CALL_TIMEOUT,
                        browser.event_listener::<EventTargetDestroyed>(),
                    )
                    .await
                    .map_err(|_| timeout_error(DEFAULT_CDP_CALL_TIMEOUT.as_millis() as u64))?
                    .map_err(command_failed)?,
                ),
                None => None,
            };
            let evidence = page_evidence(id.clone(), &page).await.ok();
            let close = tokio::time::timeout(DEFAULT_CDP_CALL_TIMEOUT, page.close()).await;
            let acknowledged = matches!(close, Ok(Ok(())));
            let already_destroyed = destroyed.lock().await.contains(&target);
            if !acknowledged && !already_destroyed {
                return match close {
                    Ok(Err(error)) => Err(command_failed(error)),
                    Err(_) => Err(timeout_error(DEFAULT_CDP_CALL_TIMEOUT.as_millis() as u64)),
                    Ok(Ok(())) => unreachable!(),
                };
            }
            let destruction_result = if already_destroyed {
                Ok(())
            } else if let Some(events) = destruction.as_mut() {
                match tokio::time::timeout(DEFAULT_CDP_CALL_TIMEOUT, async {
                    while let Some(event) = events.next().await {
                        if event.target_id == target {
                            return Ok(());
                        }
                    }
                    Err(driver_error(
                        ErrorCode::BrowserCommandFailed,
                        "target destruction event stream closed",
                    ))
                })
                .await
                {
                    Ok(result) => result,
                    Err(_) => Err(timeout_error(DEFAULT_CDP_CALL_TIMEOUT.as_millis() as u64)),
                }
            } else {
                Ok(())
            };
            closed.lock().await.insert(target.clone());
            shared_locales.lock().await.remove(&target);
            pages.lock().await.remove(&id);
            confirmed.lock().await.insert(id.clone());
            trackers.lock().await.remove(&id);
            health.remove(&id);
            pending.lock().await.remove(&id);
            if let Some(task) = dialogs.lock().await.remove(&id) {
                task.abort();
            }
            recorders.lock().await.remove(&id);
            if let Some(task) = tasks.lock().await.remove(&id) {
                task.abort();
            }
            destruction_result?;
            let (url, title) = evidence
                .map(|evidence| (evidence.url, evidence.title))
                .unwrap_or_default();
            Ok(vec![Evidence::Page {
                page_id: id,
                url,
                title,
            }])
        })
        .await
        .map_err(|error| driver_error(ErrorCode::BrowserCommandFailed, error))?
    }

    async fn activate_page(
        &self,
        command: &types::ActivatePageCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        let page = self.page_handle(&command.page_id).await?;
        page.activate().await.map_err(command_failed)?;
        let evidence = page_evidence(command.page_id.clone(), &page).await?;
        Ok(vec![Evidence::Page {
            page_id: evidence.page_id,
            url: evidence.url,
            title: evidence.title,
        }])
    }
}

#[async_trait]
impl crate::NavigationEngine for ChromiumWorker {
    async fn navigate(
        &self,
        page_id: &PageId,
        command: &NavigateCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        let timeout = Duration::from_millis(command.timeout_ms);
        let deadline = Instant::now() + timeout;
        let mut stage = "page lookup";
        let result = tokio::time::timeout(timeout, async {
            let page = self.page_handle(page_id).await?;
            stage = match command.wait_until {
                WaitUntil::Commit => "commit",
                WaitUntil::DomContentLoaded => "DOMContentLoaded",
                WaitUntil::Interactive => "interactive readiness",
                WaitUntil::NetworkIdle => "network idle",
            };
            let lifecycle = match command.wait_until {
                WaitUntil::Commit => None,
                WaitUntil::DomContentLoaded | WaitUntil::Interactive => {
                    Some(LifecycleEvent::DomcontentLoaded)
                }
                WaitUntil::NetworkIdle => Some(LifecycleEvent::NetworkIdle),
            };
            let response = page
                .command_future(NavigateParams::new(command.url.as_str()))
                .map_err(command_failed)?
                .with_navigation_options(
                    lifecycle,
                    deadline.saturating_duration_since(Instant::now()),
                )
                .await
                .map_err(|error| match error {
                    chromiumoxide::error::CdpError::Timeout => {
                        navigation_timeout(command.timeout_ms, stage)
                    }
                    other => navigation_failed(command.url.as_str(), other),
                })?;
            if let Some(error) = response.result.error_text {
                return Err(navigation_failed(
                    command.url.as_str(),
                    chromiumoxide::error::CdpError::ChromeMessage(error),
                ));
            }
            if command.wait_until == WaitUntil::Commit {
                stage = "committed page metadata";
                // A committed frame has a URL, but its JavaScript context and
                // document title need not exist yet.
                return Ok(vec![Evidence::Navigation {
                    url: page
                        .url()
                        .await
                        .map_err(command_failed)?
                        .unwrap_or_default(),
                    title: String::new(),
                }]);
            }
            // Interactive and network-idle navigations also let the app finish
            // rendering, using only the caller's remaining time.
            if matches!(
                command.wait_until,
                WaitUntil::Interactive | WaitUntil::NetworkIdle
            ) {
                stage = "document settling";
                let tracker = self.network_trackers.lock().await.get(page_id).cloned();
                let budget = deadline
                    .saturating_duration_since(Instant::now())
                    .min(NAVIGATION_SETTLE_CAP);
                if let Some((url, title)) = run_settle(
                    "chromium",
                    budget,
                    command.url.as_str(),
                    &mut ChromiumSettle {
                        page: &page,
                        tracker: tracker.as_deref(),
                        interactive: command.wait_until == WaitUntil::Interactive,
                    },
                )
                .await
                {
                    return Ok(vec![Evidence::Navigation {
                        url,
                        title: page_title_evidence(title),
                    }]);
                }
            }
            stage = "page metadata";
            let url = page
                .url()
                .await
                .map_err(command_failed)?
                .unwrap_or_default();
            let title = page
                .get_title()
                .await
                .map_err(command_failed)?
                .unwrap_or_default();
            Ok(vec![Evidence::Navigation {
                url,
                title: page_title_evidence(title),
            }])
        })
        .await;
        result.map_err(|_| navigation_timeout(command.timeout_ms, stage))?
    }

    async fn settle_page(
        &self,
        page_id: &PageId,
        budget: Duration,
        requested_url: Option<&str>,
    ) -> Option<(String, String)> {
        let page = self.page_handle(page_id).await.ok()?;
        let tracker = self.network_trackers.lock().await.get(page_id).cloned();
        let (url, title) = settle_document(
            &page,
            budget,
            requested_url.unwrap_or_default(),
            tracker.as_deref(),
        )
        .await?;
        Some((url, page_title_evidence(title)))
    }
}

#[async_trait]
impl crate::ObservationEngine for ChromiumWorker {
    async fn current_url(&self, page_id: &PageId) -> Option<String> {
        let page = self.pages.lock().await.get(page_id).cloned()?;
        if page.is_closed() {
            return None;
        }
        tokio::time::timeout(Duration::from_millis(500), page.url())
            .await
            .ok()?
            .ok()
            .flatten()
            .filter(|url| !url.is_empty())
    }

    async fn inspect(
        &self,
        page_id: &PageId,
        command: &InspectCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        let page = self.page_handle(page_id).await?;
        let settled = settle_busy_content(&page).await;
        let url = page
            .url()
            .await
            .map_err(command_failed)?
            .unwrap_or_default();
        let title = page
            .get_title()
            .await
            .map_err(command_failed)?
            .unwrap_or_default();
        // An extension window's field values and markup stay in the browser.
        let extension_page = crate::extension_windows::is_extension_url(&url);
        let (text, html, resolution, truncated) = if command
            .target
            .as_ref()
            .is_some_and(is_page_scoped_text_target)
        {
            let target = command.target.as_ref().expect("checked target");
            let browser = self.browser_handle().await?;
            let (text, html, resolution) = inspect_page_scoped_target(
                page_id,
                &page,
                target,
                command.include_html,
                Some(&browser),
            )
            .await?;
            let (text, truncated) = crate::inspect::finish_text(text, false);
            let text = if target.frame_path.is_empty() && !extension_page {
                redact_secret_material(self.with_form_values(&page, page_id, text).await)
            } else {
                text
            };
            (text, html, Some(resolution), truncated)
        } else if is_document_body_inspect(command) {
            // `find_element("body")` builds a chromiumoxide Element via
            // DescribeNode depth=100. Deserializing that tree overflows the
            // Linux debug stack on the Northstar cookie/consent page.
            let (text, truncated) = read_bounded_page_body_text(&page).await?;
            let text = if extension_page {
                text
            } else {
                self.with_form_values(&page, page_id, text).await
            };
            let html = if command.include_html {
                Some(page.content().await.map_err(command_failed)?)
            } else {
                None
            };
            (redact_secret_material(text), html, None, truncated)
        } else {
            let resolved = self
                .resolve_target(
                    page_id,
                    &page,
                    command.selector.as_deref().unwrap_or(""),
                    command.target.as_ref(),
                )
                .await?;
            let value = if extension_page {
                None
            } else {
                resolved.value(&page).await.ok().flatten()
            };
            let text = match value {
                Some(value) if !value.is_empty() => value,
                _ => resolved.listed_text(&page).await?,
            };
            let html = if command.include_html {
                Some(resolved.outer_html(&page).await?.unwrap_or_default())
            } else {
                None
            };
            let (text, truncated) = crate::inspect::finish_text(text, false);
            (text, html, Some(resolved.evidence), truncated)
        };
        let html = html.filter(|_| !extension_page);
        let mut evidence = vec![Evidence::Inspection {
            selector: command.selector.clone(),
            url,
            title: page_title_evidence(title),
            text,
            html: html.map(redact_secret_material),
            truncated,
        }];
        if let Some(resolution) = resolution {
            evidence.push(resolution);
        }
        if !settled {
            evidence.push(page_busy_evidence());
        }
        Ok(evidence)
    }

    async fn a11y_snapshot(
        &self,
        page_id: &PageId,
        command: &types::AccessibilitySnapshotCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        let page = self.page_handle(page_id).await?;
        let extension_page = is_extension_page(&page).await;
        let max_nodes = command
            .max_nodes
            .unwrap_or(DEFAULT_A11Y_MAX_NODES)
            .clamp(1, MAX_A11Y_NODES) as usize;
        let browser = self.browser_handle().await?;
        if let Some(target) = &command.target {
            // Scoped: resolve the target, fetch the AX tree of the frame it
            // lives in, and compact only its subtree.
            let resolved =
                crate::targeting::resolve_target(page_id, &page, "", Some(target), Some(&browser))
                    .await?;
            // A target inside a frame from another site lives in that frame's
            // own session.
            let tree_page = resolved.execution_page(&page).clone();
            let backend_id = resolved.backend_node_id(&page).await?;
            // Scoping to the iframe element itself must return the frame's
            // content — the main-frame AX subtree of an iframe node is empty,
            // and the agent asked for what is inside.
            let owner_frame = tree_page
                .execute(
                    chromiumoxide::cdp::browser_protocol::dom::DescribeNodeParams::builder()
                        .backend_node_id(backend_id)
                        .build(),
                )
                .await
                .map_err(command_failed)?
                .result
                .node
                .frame_id;
            if let Some(content_frame) = owner_frame {
                // Include the selected iframe after its resolved ancestors.
                let mut frame_path = resolved.frame_path.clone();
                if let Some(segment) = &resolved.iframe_hop {
                    frame_path.push(segment.clone());
                }
                if frame_path.len() > crate::targeting::MAX_TARGET_PATH_DEPTH {
                    return Ok(vec![Evidence::AccessibilitySnapshot {
                        page_id: page_id.clone(),
                        nodes: Vec::new(),
                        truncated: true,
                    }]);
                }
                let frame_page = crate::targeting::frame_session(
                    &tree_page,
                    Some(&browser),
                    content_frame.clone(),
                )
                .await?
                .map_or_else(|| tree_page.clone(), |(_, session)| session);
                let mut result = frame_page
                    .execute(
                        chromiumoxide::cdp::browser_protocol::accessibility::GetFullAxTreeParams::builder()
                            .frame_id(content_frame.clone())
                            .build(),
                    )
                    .await
                    .map_err(command_failed)?
                    .result;
                name_fields_by_placeholder(&frame_page, &mut result.nodes).await;
                let (mut nodes, mut truncated) = compact_ax_tree(&result.nodes, max_nodes);
                let owners = snapshot_iframe_owners(&result.nodes, None);
                truncated |= descend_a11y_iframes(
                    &frame_page,
                    &browser,
                    Some(&content_frame),
                    frame_path.len(),
                    &mut nodes,
                    max_nodes,
                    Some(&owners),
                )
                .await;
                prepend_a11y_frame_path(&mut nodes, &frame_path);
                if extension_page {
                    withhold_a11y_values(&mut nodes);
                }
                return Ok(vec![Evidence::AccessibilitySnapshot {
                    page_id: page_id.clone(),
                    nodes,
                    truncated,
                }]);
            }
            let params = match resolved.frame_id() {
                Some(frame_id) => {
                    chromiumoxide::cdp::browser_protocol::accessibility::GetFullAxTreeParams::builder()
                        .frame_id(frame_id.clone())
                        .build()
                }
                None => {
                    chromiumoxide::cdp::browser_protocol::accessibility::GetFullAxTreeParams::default()
                }
            };
            let mut result = tree_page
                .execute(params)
                .await
                .map_err(command_failed)?
                .result;
            name_fields_by_placeholder(&tree_page, &mut result.nodes).await;
            let root_id = result
                .nodes
                .iter()
                .find(|node| node.backend_dom_node_id.as_ref() == Some(&backend_id))
                .map(|node| node.node_id.clone())
                .ok_or_else(|| hidden_from_accessibility(&result.nodes))?;
            let (mut nodes, mut truncated) =
                compact_ax_tree_from(&result.nodes, max_nodes, Some(root_id.as_ref()));
            let owners = snapshot_iframe_owners(&result.nodes, Some(root_id.as_ref()));
            truncated |= descend_a11y_iframes(
                &tree_page,
                &browser,
                resolved.frame_id(),
                resolved.frame_path.len(),
                &mut nodes,
                max_nodes,
                Some(&owners),
            )
            .await;
            prepend_a11y_frame_path(&mut nodes, &resolved.frame_path);
            if extension_page {
                withhold_a11y_values(&mut nodes);
            }
            return Ok(vec![Evidence::AccessibilitySnapshot {
                page_id: page_id.clone(),
                nodes,
                truncated,
            }]);
        }
        let mut result = page
            .execute(
                chromiumoxide::cdp::browser_protocol::accessibility::GetFullAxTreeParams::default(),
            )
            .await
            .map_err(command_failed)?
            .result;
        name_fields_by_placeholder(&page, &mut result.nodes).await;
        let (mut nodes, mut truncated) = compact_ax_tree(&result.nodes, max_nodes);
        // The main-frame AX tree stops at `Iframe` nodes; descend one level so
        // in-frame controls are visible and their targets carry the frame hop
        // control_action can re-resolve.
        truncated |=
            descend_a11y_iframes(&page, &browser, None, 0, &mut nodes, max_nodes, None).await;
        // Only a whole tree can show that a control is missing from it.
        let controls_omitted = if truncated || a11y_contains_form_control(&nodes) {
            false
        } else {
            match page
                .evaluate(crate::form_snapshot_expression(page_id))
                .await
            {
                Ok(remote) => {
                    let value: Result<serde_json::Value, _> = remote.into_value();
                    value
                        .ok()
                        .and_then(|value| value.as_str().map(str::to_owned))
                        .and_then(|encoded| {
                            crate::decode_form_snapshot(page_id.clone(), &encoded, 512).ok()
                        })
                        .is_some_and(|snapshot| {
                            !snapshot.unowned_controls.is_empty()
                                || snapshot.forms.iter().any(|form| !form.controls.is_empty())
                        })
                }
                Err(_) => false,
            }
        };
        if extension_page {
            withhold_a11y_values(&mut nodes);
        }
        let mut evidence = vec![Evidence::AccessibilitySnapshot {
            page_id: page_id.clone(),
            nodes,
            truncated,
        }];
        if controls_omitted {
            evidence.push(Evidence::Configuration {
                name: "accessibilityControlsOmitted".into(),
                value: "true: form controls exist but were absent from the accessibility tree; use form_snapshot".into(),
            });
        }
        Ok(evidence)
    }

    async fn form_snapshot(
        &self,
        page_id: &PageId,
        max_controls: Option<u32>,
    ) -> Result<Vec<Evidence>, CommandError> {
        let max_controls = max_controls.unwrap_or(512) as usize;
        let page = self.page_handle(page_id).await?;
        let settled = settle_busy_content(&page).await;
        let value: serde_json::Value = page
            .evaluate(crate::form_snapshot_expression_with_limit(
                page_id,
                max_controls,
            ))
            .await
            .map_err(command_failed)?
            .into_value()
            .map_err(|error| driver_error(ErrorCode::BrowserCommandFailed, error))?;
        let encoded = value.as_str().ok_or_else(|| {
            driver_error(
                ErrorCode::BrowserCommandFailed,
                "form snapshot returned non-text JSON",
            )
        })?;
        let mut raw = crate::form_snapshot::decode_raw_form_snapshot(encoded)?;
        let browser = self.browser_handle().await?;
        add_unreachable_frame_forms(&page, &browser, max_controls, &mut raw).await;
        let mut snapshot =
            crate::form_snapshot::normalize_form_snapshot(page_id.clone(), raw, max_controls)?;
        snapshot.page_busy = !settled;
        if is_extension_page(&page).await {
            // An extension window's field text stays in the browser.
            let controls = snapshot
                .forms
                .iter_mut()
                .flat_map(|form| form.controls.iter_mut())
                .chain(snapshot.unowned_controls.iter_mut());
            for control in controls {
                if let types::FormControlState::Text { value } = &control.state {
                    control.state = types::FormControlState::Redacted {
                        present: !value.is_empty(),
                    };
                }
            }
        }
        Ok(vec![Evidence::FormSnapshot { snapshot }])
    }

    async fn collect_candidates(
        &self,
        page_id: &PageId,
        target: &types::TargetSpec,
    ) -> Result<Vec<dom_engine::Candidate>, CommandError> {
        let page = self.page_handle(page_id).await?;
        let browser = self.browser_handle().await?;
        gather_candidates(&page, target, Some(&browser)).await
    }

    async fn enclosing_dialog(
        &self,
        page_id: &PageId,
        target: &TargetSpec,
    ) -> Result<Option<TargetSpec>, CommandError> {
        let page = self.page_handle(page_id).await?;
        let browser = self.browser_handle().await?;
        let resolved =
            resolve_browser_target(page_id, &page, "", Some(target), Some(&browser)).await?;
        Ok(resolved
            .enclosing_dialog(&page)
            .await?
            .map(|css| TargetSpec {
                css: Some(css),
                frame_path: target.frame_path.clone(),
                ..TargetSpec::default()
            }))
    }

    async fn read_attribute(
        &self,
        page_id: &PageId,
        target: &types::TargetSpec,
        attribute: &str,
    ) -> Result<Option<String>, CommandError> {
        let page = self.page_handle(page_id).await?;
        // A field's `value` attribute can mirror what was typed into it.
        if is_extension_page(&page).await {
            return Err(extension_page_refusal(&page, "read element attributes in").await);
        }
        let browser = self.browser_handle().await?;
        resolve_browser_target(page_id, &page, "", Some(target), Some(&browser))
            .await?
            .attribute(&page, attribute)
            .await
    }

    async fn password_manager_prompt(&self, page_id: &PageId) -> Option<(f64, f64)> {
        let page = self.page_handle(page_id).await.ok()?;
        let browser = self.browser_handle().await.ok()?;
        crate::targeting::password_manager_prompt_point(&page, &browser)
            .await
            .map(|point| (point.x, point.y))
    }

    async fn close_frame_overlay(&self, page_id: &PageId) -> Result<bool, CommandError> {
        let page = self.page_handle(page_id).await?;
        crate::targeting::close_frame_overlay(&page).await
    }

    async fn element_at_point(
        &self,
        page_id: &PageId,
        x: f64,
        y: f64,
    ) -> Result<Option<(String, String)>, CommandError> {
        let page = self.page_handle(page_id).await?;
        let expression = crate::element_at_point_expression(x, y);
        let mut params = EvaluateParams::new(expression);
        params.return_by_value = Some(true);
        let value: serde_json::Value =
            tokio::time::timeout(Duration::from_millis(2_000), page.evaluate(params))
                .await
                .map_err(|_| timeout_error(2_000))?
                .map_err(command_failed)?
                .into_value()
                .map_err(|error| driver_error(ErrorCode::BrowserCommandFailed, error))?;
        if value.is_null() {
            return Ok(None);
        }
        let (role, mut name): (String, String) = serde_json::from_value(value)
            .map_err(|error| driver_error(ErrorCode::BrowserCommandFailed, error))?;
        // An unlabeled field is named by its value; an extension window's never is.
        if matches!(role.as_str(), "textbox" | "searchbox" | "combobox")
            && is_extension_page(&page).await
        {
            name.clear();
        }
        Ok(Some((role, name)))
    }

    async fn viewport_size(&self, page_id: &PageId) -> Result<(f64, f64), CommandError> {
        let page = self.page_handle(page_id).await?;
        let mut params = EvaluateParams::new("[window.innerWidth, window.innerHeight]");
        params.return_by_value = Some(true);
        tokio::time::timeout(Duration::from_millis(2_000), page.evaluate(params))
            .await
            .map_err(|_| timeout_error(2_000))?
            .map_err(command_failed)?
            .into_value()
            .map_err(|error| driver_error(ErrorCode::BrowserCommandFailed, error))
    }
}

pub(crate) struct ChromiumPreparedControl {
    page: Page,
    resolved: crate::targeting::ResolvedTarget,
}

#[async_trait]
impl crate::control_action_fill::ControlActionAdapter for ChromiumWorker {
    type Prepared = ChromiumPreparedControl;

    async fn read_control_structure(
        &self,
        page_id: &PageId,
    ) -> Result<Vec<types::RevealedControl>, CommandError> {
        let page = self.page_handle(page_id).await?;
        let encoded: String = page
            .evaluate(crate::form_structure_expression())
            .await
            .map_err(command_failed)?
            .into_value()
            .map_err(|error| driver_error(ErrorCode::BrowserCommandFailed, error))?;
        crate::decode_form_structure(&encoded)
    }

    async fn resolve(
        &self,
        page_id: &PageId,
        target: &FormControlTarget,
        require_visible: bool,
    ) -> Result<ChromiumPreparedControl, CommandError> {
        let page = self.page_handle(page_id).await?;
        let browser = self.browser_handle().await?;
        let spec = dom_engine::control_target_spec(target);
        let resolved = resolve_target_with_visibility(
            page_id,
            &page,
            "",
            Some(&spec),
            require_visible,
            Some(&browser),
        )
        .await?;
        Ok(ChromiumPreparedControl { page, resolved })
    }

    async fn describe(
        &self,
        prepared: &ChromiumPreparedControl,
        target: &FormControlTarget,
    ) -> Result<Option<types::FormControl>, CommandError> {
        match prepared.resolved.form_control(&prepared.page).await? {
            Some(encoded) => crate::decode_form_control(&encoded, target.clone()).map(Some),
            None => Ok(None),
        }
    }

    async fn recover(
        &self,
        page_id: &PageId,
        target: &FormControlTarget,
        require_visible: bool,
        activated: bool,
    ) -> Result<Option<(ChromiumPreparedControl, types::FormControl)>, CommandError> {
        let prepared = match self.resolve(page_id, target, require_visible).await {
            Ok(prepared) => prepared,
            Err(_) => return Ok(None),
        };
        match self.describe(&prepared, target).await {
            Ok(control) => Ok(control.map(|control| (prepared, control))),
            Err(_) if activated => Ok(None),
            Err(error) => Err(error),
        }
    }

    async fn before_primitive(
        &self,
        prepared: &ChromiumPreparedControl,
    ) -> Result<(), CommandError> {
        let _front = self.bring_page_to_front(&prepared.page).await;
        Ok(())
    }

    async fn leave(&self, prepared: &ChromiumPreparedControl) -> Result<bool, CommandError> {
        prepared.resolved.leave(&prepared.page).await
    }

    async fn type_text(
        &self,
        _page_id: &PageId,
        prepared: &ChromiumPreparedControl,
        _target: &FormControlTarget,
        value: &str,
        clear_first: bool,
    ) -> Result<(), CommandError> {
        if value.contains(['\r', '\n']) {
            let multiline = prepared
                .resolved
                .eval(
                    &prepared.page,
                    crate::control_action_fill::MULTILINE_CONTROL_SCRIPT,
                )
                .await?;
            crate::control_action_fill::reject_single_line_newline(value, multiline)?;
        }
        clear_way_to_field(prepared).await?;
        if crate::SessionSettings::humanization_enabled(self) {
            self.humanized_type_text(&prepared.page, &prepared.resolved, value, clear_first)
                .await?;
        } else {
            prepared
                .resolved
                .type_text(&prepared.page, value, clear_first)
                .await?;
        }
        Ok(())
    }

    async fn set_checked(
        &self,
        _page_id: &PageId,
        prepared: &ChromiumPreparedControl,
        _target: &FormControlTarget,
        checked: bool,
    ) -> Result<(), CommandError> {
        prepared
            .resolved
            .set_checked(&prepared.page, checked)
            .await?;
        Ok(())
    }

    async fn native_options(
        &self,
        _page_id: &PageId,
        prepared: &ChromiumPreparedControl,
        _target: &FormControlTarget,
    ) -> Result<Vec<types::FormOption>, CommandError> {
        prepared
            .resolved
            .eval(
                &prepared.page,
                crate::control_action_fill::NATIVE_SELECT_OPTIONS,
            )
            .await
    }

    async fn select_one(
        &self,
        _page_id: &PageId,
        prepared: &ChromiumPreparedControl,
        _target: &FormControlTarget,
        value: &str,
        kind: types::FormControlKind,
    ) -> Result<String, CommandError> {
        if crate::presses_options(kind) {
            clear_way_to_field(prepared).await?;
            prepared
                .resolved
                .select_combobox_option(&prepared.page, value)
                .await
        } else {
            prepared.resolved.select_option(&prepared.page, value).await
        }
    }

    async fn select_many(
        &self,
        _page_id: &PageId,
        prepared: &ChromiumPreparedControl,
        _target: &FormControlTarget,
        values: &[String],
        kind: types::FormControlKind,
    ) -> Result<Option<Vec<String>>, CommandError> {
        let committed = if kind == types::FormControlKind::Combobox {
            prepared
                .resolved
                .select_combobox_options(&prepared.page, values)
                .await?
        } else {
            prepared
                .resolved
                .select_options(&prepared.page, values)
                .await?
        };
        Ok(Some(committed))
    }

    async fn set_files(
        &self,
        _page_id: &PageId,
        prepared: &ChromiumPreparedControl,
        _target: &FormControlTarget,
        before: &types::FormControl,
        paths: &[String],
    ) -> Result<Evidence, CommandError> {
        let resolved_uploads = crate::upload::resolve_upload_sources(
            paths,
            &self.upload_roots,
            Some(&self.artifacts),
            Some(&self.session_id),
            Some(&self.download_dir),
        )
        .await?;
        let mut upload_cache = self.upload_cache.lock().await;
        let resolved_uploads = upload_cache.prepare(resolved_uploads)?;
        let path_strings = resolved_uploads
            .paths
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        refuse_shown_files(&before.state, &path_strings)?;
        let digests = crate::upload::content_digests(&resolved_uploads.paths)?;
        upload_cache.commit(resolved_uploads);
        prepared
            .resolved
            .set_files(&prepared.page, path_strings)
            .await?;
        Ok(Evidence::Upload {
            selector: String::new(),
            paths: crate::upload::opaque_upload_paths(paths),
            sha256: digests,
        })
    }

    async fn clear(
        &self,
        _page_id: &PageId,
        prepared: &ChromiumPreparedControl,
        _target: &FormControlTarget,
        kind: types::FormControlKind,
    ) -> Result<(), CommandError> {
        match kind {
            types::FormControlKind::File => prepared.resolved.clear_files(&prepared.page).await?,
            types::FormControlKind::ContentEditable => {
                prepared.resolved.clear_editable(&prepared.page).await?
            }
            _ => prepared.resolved.clear_control(&prepared.page).await?,
        }
        Ok(())
    }

    async fn activate(
        &self,
        _page_id: &PageId,
        prepared: &ChromiumPreparedControl,
        _target: &FormControlTarget,
    ) -> Result<(), CommandError> {
        prepared.resolved.click(&prepared.page).await
    }

    async fn fill_credential(
        &self,
        _page_id: &PageId,
        prepared: &ChromiumPreparedControl,
        _target: &FormControlTarget,
        name: &str,
    ) -> Result<(), CommandError> {
        let origin = prepared.resolved.document_origin(&prepared.page).await?;
        let credential = crate::credentials::select(&self.credentials, name, &origin)?;
        let secret = crate::credentials::resolve(credential).await?;
        if prepared.resolved.document_origin(&prepared.page).await? != origin {
            return Err(driver_error(
                ErrorCode::PolicyDenied,
                "the field's page changed origin while its credential was read",
            ));
        }
        if !prepared
            .resolved
            .fill_secret(&prepared.page, &secret.fill_script())
            .await?
        {
            return Err(driver_error(
                ErrorCode::IntentActionMismatch,
                "a credential fills only a password field",
            ));
        }
        Ok(())
    }

    async fn take_peer_new_password(
        &self,
        prepared: &ChromiumPreparedControl,
    ) -> Result<bool, CommandError> {
        prepared
            .resolved
            .fill_secret(
                &prepared.page,
                crate::control_action_fill::PEER_NEW_PASSWORD_SCRIPT,
            )
            .await
    }
}

#[async_trait]
impl crate::EventsEngine for ChromiumWorker {
    async fn page_health(
        &self,
        page_id: &PageId,
        command: &types::PageHealthCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        if !self.pages.lock().await.contains_key(page_id) {
            return Err(page_missing());
        }
        let (entries, dropped) = self.page_health.read(page_id, command.clear);
        Ok(vec![Evidence::PageHealth { entries, dropped }])
    }

    async fn take_page_health(&self, page_id: &PageId) -> Vec<types::PageHealthEntry> {
        self.page_health.take_new(page_id)
    }

    async fn watch_network_activity(&self, page_id: &PageId) {
        let _ = self.ensure_har_collector(page_id).await;
    }

    async fn network_activity(&self, page_id: &PageId, since_unix_ms: f64) -> Option<Evidence> {
        let recorder = self.har_recorders.lock().await.get(page_id).cloned()?;
        let pending = recorder.pending.read().await;
        Some(
            recorder
                .activity(
                    None,
                    pending.values().map(|(entry, _)| entry),
                    since_unix_ms,
                )
                .await,
        )
    }

    async fn network_log(
        &self,
        page_id: &PageId,
        command: &types::NetworkLogCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        let page = self.page_handle(page_id).await?;
        let recorder = self.ensure_har_collector(page_id).await?;
        let (since, recording_started) = recorder.start_export();
        let entries = recorder.take_since(command.clear, since).await;
        let page_url = page.url().await.ok().flatten().unwrap_or_default();
        let document = crate::har::har_document(&entries, &page_url);
        let bytes = serde_json::to_vec(&document)
            .map_err(|error| driver_error(ErrorCode::Internal, error.to_string()))?;
        let record = self
            .artifacts
            .put(
                &self.session_id,
                page_id,
                "application/json",
                "har",
                &bytes,
                MAX_VISION_SCREENSHOT_BYTES,
            )
            .await
            .map_err(|error| driver_error(ErrorCode::Internal, error))?;
        let mut evidence = vec![Evidence::HarArtifact {
            artifact_id: record.artifact_id,
            media_type: record.media_type,
            bytes: record.bytes,
            sha256: record.sha256,
            entries: entries.len() as u32,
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
        let page = self.page_handle(page_id).await?;
        let accept = matches!(command.action, types::DialogAction::Accept);
        // The dialog may already be open — a click that triggered it always
        // runs before the client asks about it — so check the recorded
        // pending dialog first and only fall back to waiting on a future
        // event if none was captured.
        let event = if let Some(event) = self.pending_dialogs.lock().await.remove(page_id) {
            event
        } else {
            let mut events = page
                .event_listener::<EventJavascriptDialogOpening>()
                .await
                .map_err(command_failed)?;
            tokio::time::timeout(timeout, events.next())
                .await
                .map_err(|_| {
                    driver_error(
                        ErrorCode::DeadlineExceeded,
                        format!(
                            "no JavaScript dialog opened within {}ms",
                            timeout.as_millis()
                        ),
                    )
                })?
                .ok_or_else(|| driver_error(ErrorCode::NotFound, "dialog event stream closed"))?
        };
        page.execute(
            chromiumoxide::cdp::browser_protocol::page::HandleJavaScriptDialogParams::new(accept),
        )
        .await
        .map_err(command_failed)?;
        Ok(vec![Evidence::Dialog {
            dialog_type: format!("{:?}", event.r#type).to_lowercase(),
            message: event.message.clone(),
            action: if accept {
                "accept".into()
            } else {
                "dismiss".into()
            },
        }])
    }

    async fn click_and_wait_for_popup(
        &self,
        page_id: &PageId,
        command: &ClickAndWaitForPopupCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        let opener = self.page_handle(page_id).await?;
        let browser = self.browser_handle().await?;
        let mut events = browser
            .event_listener::<EventTargetCreated>()
            .await
            .map_err(command_failed)?;
        let mut destroyed = browser
            .event_listener::<EventTargetDestroyed>()
            .await
            .map_err(command_failed)?;
        let opener_target = opener.target_id().clone();
        let resolved = resolve_browser_target(
            page_id,
            &opener,
            &command.selector,
            command.target.as_ref(),
            Some(&browser),
        )
        .await?;
        // Same H3 class as `click`: a native element click on a backgrounded
        // tab hangs to the CDP request timeout, so surface the opener first.
        let _front = self.bring_page_to_front(&opener).await;
        let deadline = Instant::now() + Duration::from_millis(command.timeout_ms);
        tokio::time::timeout_at(deadline.into(), press(&opener, &resolved))
            .await
            .map_err(|_| timeout_error(command.timeout_ms))??;
        let driven = self.driven_extension_windows();
        // Why a listed window without an opener stayed hidden while waiting.
        let mut hidden = None;
        let mut opened = None;
        let waited =
            tokio::time::timeout(deadline.saturating_duration_since(Instant::now()), async {
                loop {
                    let event = events.next().await.ok_or_else(|| {
                        driver_error(ErrorCode::BrowserCommandFailed, "popup event stream closed")
                    })?;
                    let created = &event.target_info;
                    if created.r#type != "page" {
                        continue;
                    }
                    if created.opener_id.as_ref() == Some(&opener_target) {
                        return Ok::<_, CommandError>((event, None));
                    }
                    let Some(windows) = driven else { continue };
                    if created.opener_id.is_some() || !windows.allows(&created.url) {
                        continue;
                    }
                    windows.opened(&created.target_id);
                    opened = Some(created.target_id.clone());
                    let Some(window) =
                        wait_for_page(&browser, &mut destroyed, &created.target_id).await?
                    else {
                        continue;
                    };
                    match self.bind_extension_window(&window, deadline).await {
                        Ok(None) => return Ok((event, Some(window))),
                        Ok(Some(reason)) => hidden = Some(reason.error()),
                        Err(error) => hidden = Some(error),
                    }
                }
            })
            .await;
        let (event, bound) = match waited {
            Ok(result) => result?,
            Err(_) => {
                if let Some(error) = hidden {
                    return Err(error);
                }
                if driven.is_none() || !self.shared_browser {
                    return Err(timeout_error(command.timeout_ms));
                }
                let open = tokio::time::timeout(
                    POPUP_DIAGNOSTIC_TIMEOUT,
                    self.hidden_extension_windows(HashMap::new()),
                )
                .await
                .unwrap_or_default();
                // The window the click opened, cut off while it was being read.
                if let Some((_, reason)) = open
                    .iter()
                    .find(|(target, _)| Some(target) == opened.as_ref())
                {
                    return Err(reason.error());
                }
                // An extension can show the request in a window it already had open.
                let open: Vec<_> = open.into_iter().map(|(_, reason)| reason).collect();
                return Err(if open.is_empty() {
                    timeout_error(command.timeout_ms)
                } else {
                    crate::extension_windows::no_new_window_error(command.timeout_ms, &open)
                });
            }
        };
        let mut popup_id = PageId::new();
        let popup = match bound {
            Some(window) => Some(window),
            None => tokio::time::timeout(
                deadline.saturating_duration_since(Instant::now()),
                wait_for_page(&browser, &mut destroyed, &event.target_info.target_id),
            )
            .await
            .map_err(|_| timeout_error(command.timeout_ms))??,
        };
        let Some(popup) = popup else {
            self.forget_closed_page(&popup_id, &event.target_info.target_id)
                .await;
            return Ok(crate::popup_evidence(
                page_id.clone(),
                crate::PopupFate::Closed { page_id: popup_id },
                std::iter::once(resolved.evidence),
            ));
        };
        let registered = tokio::time::timeout_at(
            deadline.into(),
            self.register_page(popup_id.clone(), popup.clone()),
        )
        .await;
        let registered = match registered {
            Ok(result) => result,
            Err(_) => {
                self.unregister_page(&popup_id).await;
                return Err(timeout_error(command.timeout_ms));
            }
        };
        if let Err(error) = &registered {
            if error.code == ErrorCode::NotFound || is_closed_page_message(&error.message) {
                self.forget_closed_page(&popup_id, &event.target_info.target_id)
                    .await;
                return Ok(crate::popup_evidence(
                    page_id.clone(),
                    crate::PopupFate::Closed { page_id: popup_id },
                    std::iter::once(resolved.evidence),
                ));
            }
            return Err(error.clone());
        }
        popup_id = registered.expect("registration checked above");
        let tracker = self.network_trackers.lock().await.get(&popup_id).cloned();
        let remaining = deadline.saturating_duration_since(Instant::now());
        let settled = tokio::time::timeout_at(
            deadline.into(),
            settle_document(
                &popup,
                remaining.min(NAVIGATION_SETTLE_CAP),
                &event.target_info.url,
                tracker.as_deref(),
            ),
        )
        .await;
        let (url, title) = match settled {
            Ok(Some((url, title))) => (url, page_title_evidence(title)),
            Ok(None) => match tokio::time::timeout_at(
                deadline.into(),
                page_evidence(popup_id.clone(), &popup),
            )
            .await
            {
                Ok(Ok(page)) => (page.url, page.title),
                Ok(Err(error)) if popup.is_closed() || is_closed_page_message(&error.message) => {
                    self.forget_closed_page(&popup_id, &event.target_info.target_id)
                        .await;
                    return Ok(crate::popup_evidence(
                        page_id.clone(),
                        crate::PopupFate::Closed { page_id: popup_id },
                        std::iter::once(resolved.evidence),
                    ));
                }
                Ok(Err(error)) => {
                    self.unregister_page(&popup_id).await;
                    return Err(error);
                }
                Err(_) => (event.target_info.url.clone(), String::new()),
            },
            Err(_) => (event.target_info.url.clone(), String::new()),
        };
        if let Err(error) = self.authorize_extension_window(&popup, &url).await {
            self.unregister_page(&popup_id).await;
            return Err(error);
        }
        if popup.is_closed() {
            self.forget_closed_page(&popup_id, &event.target_info.target_id)
                .await;
            return Ok(crate::popup_evidence(
                page_id.clone(),
                crate::PopupFate::Closed { page_id: popup_id },
                std::iter::once(resolved.evidence),
            ));
        }
        Ok(crate::popup_evidence(
            page_id.clone(),
            crate::PopupFate::Open {
                page_id: popup_id,
                url,
                title,
            },
            std::iter::once(resolved.evidence),
        ))
    }

    async fn click_and_wait_for_download(
        &self,
        page_id: &PageId,
        command: &ClickAndWaitForDownloadCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        self.capture_download(page_id, command).await
    }
}

#[async_trait]
impl crate::CaptureEngine for ChromiumWorker {
    async fn print_to_pdf(
        &self,
        page_id: &PageId,
        command: &types::PrintToPdfCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        let page = self.page_handle(page_id).await?;
        if is_extension_page(&page).await {
            return Err(extension_page_refusal(&page, "print").await);
        }
        if let Some(scale) = command.scale {
            if !(0.1..=2.0).contains(&scale) {
                return Err(driver_error(
                    ErrorCode::InvalidRequest,
                    "PDF scale must be within 0.1..=2.0",
                ));
            }
        }
        let params = chromiumoxide::cdp::browser_protocol::page::PrintToPdfParams {
            landscape: Some(command.landscape),
            print_background: Some(command.print_background),
            scale: command.scale,
            page_ranges: command.page_ranges.clone(),
            ..Default::default()
        };
        let bytes = page.pdf(params).await.map_err(screenshot_error)?;
        let record = self
            .artifacts
            .put(
                &self.session_id,
                page_id,
                "application/pdf",
                "pdf",
                &bytes,
                MAX_VISION_SCREENSHOT_BYTES,
            )
            .await
            .map_err(|error| driver_error(ErrorCode::ScreenshotCaptureFailed, error))?;
        Ok(vec![Evidence::PdfArtifact {
            artifact_id: record.artifact_id,
            media_type: record.media_type,
            bytes: record.bytes,
            sha256: record.sha256,
        }])
    }

    async fn screenshot_bytes(&self, page_id: &PageId) -> Result<Vec<u8>, CommandError> {
        let page = self.page_handle(page_id).await?;
        let _front = self.bring_page_to_front(&page).await;
        let mask = mask_extension_fields(&page).await?;
        let bytes = page
            .screenshot(
                ScreenshotParams::builder()
                    .format(CaptureScreenshotFormat::Png)
                    .build(),
            )
            .await
            .map_err(screenshot_error);
        unmask_extension_fields(&page, mask).await;
        let bytes = bytes?;
        if bytes.len() > MAX_VISION_SCREENSHOT_BYTES {
            return Err(driver_error(
                ErrorCode::ScreenshotCaptureFailed,
                "screenshot exceeded the vision byte bound",
            ));
        }
        Ok(bytes)
    }

    async fn capture_screenshot(
        &self,
        page_id: &PageId,
        command: &CaptureScreenshotCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        let page = self.page_handle(page_id).await?;
        let _front = self.bring_page_to_front(&page).await;
        let captured_at = types::WireTimestamp::now();
        let mask = mask_extension_fields(&page).await?;
        let captured = self.capture_png(page_id, &page, &command.mode).await;
        unmask_extension_fields(&page, mask).await;
        let (bytes, resolution) = captured?;
        let bytes = command
            .max_edge
            .and_then(|edge| artifact_store::image::shrink_png(&bytes, edge))
            .unwrap_or(bytes);
        let record = self
            .artifacts
            .put_png(&self.session_id, page_id, &bytes)
            .await
            .map_err(|error| driver_error(ErrorCode::ScreenshotCaptureFailed, error))?;
        let mut evidence = vec![Evidence::Screenshot {
            artifact_id: record.artifact_id,
            media_type: record.media_type,
            width: record.width,
            height: record.height,
            bytes: record.bytes,
            sha256: record.sha256,
            origin: types::ScreenshotOrigin {
                session_id: Some(self.session_id.clone()),
                workflow_id: None,
                page_id: Some(page_id.clone()),
                url: page.url().await.ok().flatten(),
                captured_at: Some(captured_at),
            },
        }];
        if let Some(resolution) = resolution {
            evidence.push(resolution);
        }
        Ok(evidence)
    }
}

impl ChromiumWorker {
    async fn capture_png(
        &self,
        page_id: &PageId,
        page: &Page,
        mode: &ScreenshotMode,
    ) -> Result<(Vec<u8>, Option<Evidence>), CommandError> {
        let captured = match mode {
            ScreenshotMode::Viewport => (
                bounded_cdp(
                    page.screenshot(
                        ScreenshotParams::builder()
                            .format(CaptureScreenshotFormat::Png)
                            .build(),
                    ),
                    screenshot_error,
                )
                .await?,
                None,
            ),
            ScreenshotMode::FullPage => (
                bounded_cdp(
                    page.screenshot(
                        ScreenshotParams::builder()
                            .format(CaptureScreenshotFormat::Png)
                            .full_page(true)
                            .build(),
                    ),
                    screenshot_error,
                )
                .await?,
                None,
            ),
            ScreenshotMode::Element { target } => {
                let resolved = self.resolve_target(page_id, page, "", Some(target)).await?;
                let bytes = bounded_cmd(resolved.screenshot(page)).await?;
                (bytes, Some(resolved.evidence))
            }
            ScreenshotMode::Clip {
                x,
                y,
                width,
                height,
            } => {
                validate_clip(*x, *y, *width, *height, self.max_screenshot_dimension)?;
                (
                    bounded_cdp(
                        page.screenshot(
                            ScreenshotParams::builder()
                                .format(CaptureScreenshotFormat::Png)
                                .clip(Viewport {
                                    x: *x,
                                    y: *y,
                                    width: *width,
                                    height: *height,
                                    scale: 1.0,
                                })
                                .build(),
                        ),
                        screenshot_error,
                    )
                    .await?,
                    None,
                )
            }
        };
        Ok(captured)
    }
}

/// Covers an extension window's fields before it is captured. Returns the
/// script that removes the covers; `None` for any other page. A window whose
/// fields cannot be covered is not captured.
async fn mask_extension_fields(page: &Page) -> Result<Option<String>, CommandError> {
    if !is_extension_page(page).await {
        return Ok(None);
    }
    let (install, cleanup) = crate::corpus_mask_scripts(&uuid::Uuid::new_v4().to_string());
    let covered = bounded_cdp(page.evaluate(install), command_failed)
        .await
        .ok()
        .and_then(|result| result.into_value::<bool>().ok());
    if covered != Some(true) {
        unmask_extension_fields(page, Some(cleanup)).await;
        return Err(driver_error(
            ErrorCode::ScreenshotCaptureFailed,
            "the extension window's fields could not be covered, so it was not captured",
        ));
    }
    Ok(Some(cleanup))
}

async fn unmask_extension_fields(page: &Page, cleanup: Option<String>) {
    if let Some(cleanup) = cleanup {
        let _ = bounded_cdp(page.evaluate(cleanup), command_failed).await;
    }
}

#[async_trait]
impl crate::PageConfigurationEngine for ChromiumWorker {
    async fn emulate(
        &self,
        page_id: &PageId,
        command: &types::EmulateCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        let page = self.page_handle(page_id).await?;
        if let Some(viewport) = command.viewport {
            if viewport.width == 0
                || viewport.height == 0
                || viewport.width > 16384
                || viewport.height > 16384
            {
                return Err(driver_error(
                    ErrorCode::InvalidRequest,
                    "viewport dimensions must be within 1..=16384",
                ));
            }
            let params = chromiumoxide::cdp::browser_protocol::emulation::SetDeviceMetricsOverrideParams::builder()
                .width(viewport.width as i64)
                .height(viewport.height as i64)
                .device_scale_factor(1.0)
                .mobile(command.mobile.unwrap_or(false))
                .build()
                .map_err(|error| driver_error(ErrorCode::InvalidRequest, error))?;
            bounded_cdp(page.execute(params), command_failed).await?;
        }
        if let Some(coordinates) = command.geolocation {
            if !coordinates.latitude.is_finite()
                || !coordinates.longitude.is_finite()
                || !(-90.0..=90.0).contains(&coordinates.latitude)
                || !(-180.0..=180.0).contains(&coordinates.longitude)
            {
                return Err(driver_error(
                    ErrorCode::InvalidRequest,
                    "geolocation coordinates are out of range",
                ));
            }
            let params = chromiumoxide::cdp::browser_protocol::emulation::SetGeolocationOverrideParams::builder()
                .latitude(coordinates.latitude)
                .longitude(coordinates.longitude)
                .accuracy(coordinates.accuracy.unwrap_or(1.0))
                .build();
            bounded_cdp(page.execute(params), command_failed).await?;
        }
        Ok(vec![Evidence::Emulation {
            viewport: command.viewport,
            geolocation: command.geolocation,
        }])
    }

    async fn set_focus_emulation(
        &self,
        page_id: &PageId,
        command: &SetFocusEmulationCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        let page = self.page_handle(page_id).await?;
        page.execute(SetFocusEmulationEnabledParams::new(command.enabled))
            .await
            .map_err(command_failed)?;
        Ok(vec![Evidence::Configuration {
            name: "focusEmulation".into(),
            value: command.enabled.to_string(),
        }])
    }

    async fn set_emulated_media(
        &self,
        page_id: &PageId,
        command: &SetEmulatedMediaCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        let page = self.page_handle(page_id).await?;
        let features = command
            .features
            .iter()
            .map(|(name, value)| MediaFeature::new(name, value));
        page.execute(
            SetEmulatedMediaParams::builder()
                .media(&command.media)
                .features(features)
                .build(),
        )
        .await
        .map_err(command_failed)?;
        Ok(vec![Evidence::Configuration {
            name: "emulatedMedia".into(),
            value: serde_json::to_string(&command)
                .map_err(|error| driver_error(ErrorCode::BrowserCommandFailed, error))?,
        }])
    }
}

#[async_trait]
impl crate::JavaScriptEngine for ChromiumWorker {
    async fn evaluate_javascript(
        &self,
        page_id: &PageId,
        command: &EvaluateJavaScriptCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        // DoS clamp: a caller-supplied `timeout_ms` is otherwise unbounded and could
        // pin a worker lease open arbitrarily long. Clamp to the configured ceiling
        // rather than rejecting, so the command still runs under the common bound.
        let timeout_ms = clamp_js_timeout_ms(command.timeout_ms, self.max_js_timeout_ms);

        tokio::time::timeout(Duration::from_millis(timeout_ms), async {
            // Page lookup can reattach through CDP; it belongs to the same budget.
            let page = self.page_handle(page_id).await?;
            if is_extension_page(&page).await {
                return Err(extension_page_refusal(&page, "run scripts in").await);
            }
            let mut params = EvaluateParams::new(command.expression.clone());
            params.await_promise = Some(command.await_promise);
            params.return_by_value = Some(true);
            // As from a click: a caller's window.open passes the popup blocker.
            params.user_gesture = Some(true);
            let value: serde_json::Value = page
                .evaluate(params)
                .await
                .map_err(command_failed)?
                .into_value()
                .map_err(|error| driver_error(ErrorCode::BrowserCommandFailed, error))?;
            let (value, truncated) = js_engine::bound_result(value, self.max_js_result_bytes);
            Ok(vec![Evidence::JavaScriptResult { value, truncated }])
        })
        .await
        .map_err(|_| timeout_error(timeout_ms))?
    }
}

/// a11y `RootWebArea` / `document` / bare landmarks, and `css: body|html|:root`,
/// mean "page text" — not a single resolvable node. Empty optional fields are
/// treated as absent so agents that send `""` still hit the body-text path.
/// Page text that discloses a credential never reaches the agent: the whole
/// string is replaced, as the Firefox content script does for node names.
struct ChromiumSettle<'a> {
    page: &'a Page,
    tracker: Option<&'a crate::network_quiet::NetworkQuietTracker>,
    interactive: bool,
}

#[async_trait]
impl SettleSession for ChromiumSettle<'_> {
    async fn probe(&mut self, remaining: Duration, requested_url: &str) -> ProbeStep {
        if self.page.is_closed() {
            return ProbeStep::Closed;
        }
        let cap_ms = remaining.as_millis().max(1);
        let expression = if self.interactive {
            interactive_settle_expression(cap_ms, requested_url)
        } else {
            navigation_settle_expression(cap_ms, requested_url, false)
        };
        let mut params = EvaluateParams::new(expression);
        params.await_promise = Some(true);
        params.return_by_value = Some(true);
        let closed = async {
            loop {
                if self.page.is_closed() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        };
        let attempt = tokio::select! {
            _ = closed => return ProbeStep::Closed,
            attempt = tokio::time::timeout(
                remaining + Duration::from_secs(1),
                self.page.evaluate(params),
            ) => attempt,
        };
        match attempt {
            Ok(Ok(result)) => ProbeStep::Finished(
                result
                    .into_value::<String>()
                    .ok()
                    .and_then(|encoded| parse_settled(&encoded)),
            ),
            Ok(Err(error)) => {
                let command_error = command_failed(error);
                if self.page.is_closed() || is_closed_page_message(&command_error.message) {
                    ProbeStep::Closed
                } else if wait_should_retry_replaced_context(&command_error) {
                    ProbeStep::Replaced
                } else {
                    ProbeStep::Finished(None)
                }
            }
            Err(_) => {
                if self.page.is_closed() {
                    ProbeStep::Closed
                } else {
                    ProbeStep::Finished(None)
                }
            }
        }
    }

    async fn current_page(&mut self) -> Option<(String, String)> {
        current_page(self.page).await
    }

    async fn landed_loads(&mut self) -> u64 {
        match self.tracker {
            Some(tracker) => tracker.landed_page_loads().await,
            None => 0,
        }
    }

    async fn pending_loads(&mut self) -> Option<usize> {
        match self.tracker {
            Some(tracker) => {
                let pending = tracker.pending_page_loads().await?;
                let document = usize::from(tracker.has_pending_document_load().await);
                Some(pending + document)
            }
            None => Some(0),
        }
    }
}

/// Waits until the document has loaded, `tracker` reports no script or
/// fetch/XHR load in flight, and the document has had no content change for
/// the quiet window, and returns the URL and title read at that point. A redirect
/// that replaces the document while the probe runs restarts it. When `budget`
/// runs out first, returns the URL and title the page shows then; `None` only
/// when the page cannot be read. Unknown loads cost one more probe.
async fn settle_document(
    page: &Page,
    budget: Duration,
    requested_url: &str,
    tracker: Option<&crate::network_quiet::NetworkQuietTracker>,
) -> Option<(String, String)> {
    run_settle(
        "chromium",
        budget,
        requested_url,
        &mut ChromiumSettle {
            page,
            tracker,
            interactive: false,
        },
    )
    .await
}

/// The URL and title `page` shows now, `None` when it cannot be read.
async fn current_page(page: &Page) -> Option<(String, String)> {
    let url = page.url().await.ok()??;
    let title = page.get_title().await.ok()?.unwrap_or_default();
    Some((url, title))
}

/// Longest a page read waits for content the page marks as loading.
const READ_BUSY_CAP: Duration = Duration::from_secs(2);

/// Waits until no rendered element carries `aria-busy="true"`, up to
/// [`READ_BUSY_CAP`]. `false` when the page was still busy at the cap.
async fn settle_busy_content(page: &Page) -> bool {
    let expression = format!(
        "new Promise(resolve=>{{const end=Date.now()+{};\
const busy=()=>[...document.querySelectorAll('[aria-busy=\"true\"]')]\
.some(el=>el.checkVisibility?el.checkVisibility():true);\
const tick=()=>{{if(!busy())return resolve(true);\
if(Date.now()>=end)return resolve(false);setTimeout(tick,50)}};tick()}})",
        READ_BUSY_CAP.as_millis()
    );
    match tokio::time::timeout(
        READ_BUSY_CAP + Duration::from_secs(1),
        page.evaluate(expression),
    )
    .await
    {
        Ok(Ok(result)) => result.into_value::<bool>().unwrap_or(true),
        _ => true,
    }
}

/// Evidence that a read returned content the page still marked as loading.
fn page_busy_evidence() -> Evidence {
    Evidence::Configuration {
        name: "pageBusy".into(),
        value: "true: the page still marked content as loading (aria-busy) when it was read; read again".into(),
    }
}

/// Whole-page text, cut in the page at [`crate::MAX_INSPECT_TEXT_CHARS`] so a
/// large page never ships its full text; the flag says the page had more.
async fn read_bounded_page_body_text(page: &Page) -> Result<(String, bool), CommandError> {
    let expression = format!(
        "(() => {{const text=document.body?(document.body.innerText||''):'';\
const max={};if(text.length<=max)return [text,false];\
let cut=text.slice(0,max);if(/[\\uD800-\\uDBFF]$/.test(cut))cut=cut.slice(0,-1);\
return [cut,true]}})()",
        crate::MAX_INSPECT_TEXT_CHARS
    );
    page.evaluate(expression)
        .await
        .map_err(command_failed)?
        .into_value::<(String, bool)>()
        .map_err(|error| driver_error(ErrorCode::BrowserCommandFailed, error))
}

async fn read_page_body_text(page: &Page) -> Result<String, CommandError> {
    let result = page
        .evaluate("document.body ? (document.body.innerText || '') : ''")
        .await
        .map_err(command_failed)?;
    result
        .into_value::<String>()
        .map_err(|error| driver_error(ErrorCode::BrowserCommandFailed, error))
}

async fn read_page_scoped_text(
    browser: &Mutex<Option<Browser>>,
    page_id: &PageId,
    page: &Page,
    target: &TargetSpec,
) -> Result<String, CommandError> {
    if target.frame_path.is_empty() {
        return read_page_body_text(page).await;
    }
    let handle = browser
        .lock()
        .await
        .as_ref()
        .map(Browser::handle)
        .ok_or_else(closed_error)?;
    inspect_page_scoped_target(page_id, page, target, false, Some(&handle))
        .await
        .map(|(text, _, _)| text)
}

/// A blank page in its own window, shown without taking focus. A page that
/// shares a window goes hidden behind the active tab, and a hidden page renders
/// no frames, so pointer moves and wheel scrolls never complete on it.
/// A headed session's pages are background tabs of its window; a headless
/// page keeps a window of its own, so every page goes on rendering.
/// Turn the page's Runtime domain on or off. On, Chrome reports console calls
/// and uncaught exceptions, and replays the ones already stored.
async fn set_runtime_events(page: &Page, enabled: bool) -> Result<(), CommandError> {
    use chromiumoxide::cdp::js_protocol::runtime::{DisableParams, EnableParams};
    let sent = if enabled {
        page.execute(EnableParams::default()).await.map(drop)
    } else {
        page.execute(DisableParams::default()).await.map(drop)
    };
    sent.map_err(command_failed)
}

fn blank_page(headless: bool) -> CreateTargetParams {
    let mut params = CreateTargetParams::new("about:blank");
    params.new_window = headless.then_some(true);
    params.background = Some(true);
    params
}

async fn page_evidence(page_id: PageId, page: &Page) -> Result<PageEvidence, CommandError> {
    let url = page
        .url()
        .await
        .map_err(command_failed)?
        .unwrap_or_default();
    // A page whose navigation has not committed has no document to read a
    // title from; it reports none instead of holding the call.
    let title = match tokio::time::timeout(PAGE_TITLE_TIMEOUT, page.get_title()).await {
        Ok(title) => title.map_err(command_failed)?.unwrap_or_default(),
        Err(_) => String::new(),
    };
    Ok(PageEvidence {
        page_id,
        url,
        title: page_title_evidence(title),
    })
}

/// How long a page title read may take before the page reports no title.
const PAGE_TITLE_TIMEOUT: Duration = Duration::from_secs(2);

/// Upper bound on a single CDP call that carries no command timeout of its
/// own: a hung browser must fail the command at 30s, not park it for the
/// whole envelope deadline. The envelope deadline (executor) still bounds
/// the command as a whole; this bounds each browser round trip inside it.
const DEFAULT_CDP_CALL_TIMEOUT: Duration = Duration::from_secs(30);

fn cdp_deadline_error() -> CommandError {
    CommandError {
        code: ErrorCode::DeadlineExceeded,
        message: format!(
            "browser did not answer within {}ms",
            DEFAULT_CDP_CALL_TIMEOUT.as_millis()
        ),
        layer: ErrorLayer::Driver,
        retryable: true,
    }
}

async fn bounded_cdp<T, E, F>(
    future: impl std::future::Future<Output = Result<T, E>>,
    map: F,
) -> Result<T, CommandError>
where
    E: std::fmt::Display,
    F: FnOnce(E) -> CommandError,
{
    match tokio::time::timeout(DEFAULT_CDP_CALL_TIMEOUT, future).await {
        Ok(result) => result.map_err(map),
        Err(_) => Err(cdp_deadline_error()),
    }
}

/// Same bound for calls that already return CommandError.
async fn bounded_cmd<T>(
    future: impl std::future::Future<Output = Result<T, CommandError>>,
) -> Result<T, CommandError> {
    match tokio::time::timeout(DEFAULT_CDP_CALL_TIMEOUT, future).await {
        Ok(result) => result,
        Err(_) => Err(cdp_deadline_error()),
    }
}

fn command_failed(error: chromiumoxide::error::CdpError) -> CommandError {
    driver_error(ErrorCode::BrowserCommandFailed, error)
}

/// Maps a `page.goto` failure to a `CommandError`. A message naming
/// `net::ERR_ABORTED` is a navigation the browser aborted before it loaded,
/// such as a download response (Content-Disposition attachment or a
/// non-renderable type like application/octet-stream) or an explicitly
/// cancelled navigation; that case is not retryable and points the caller at
/// the download tools instead of surfacing the bare browser text. Every
/// other goto error keeps the existing mapping.
fn navigation_failed(url: &str, error: chromiumoxide::error::CdpError) -> CommandError {
    if error.to_string().contains("net::ERR_ABORTED") {
        return CommandError {
            code: ErrorCode::BrowserCommandFailed,
            message: format!(
                "navigation to {url} was aborted by the browser: the response is a download (Content-Disposition attachment / non-renderable type) or the navigation was cancelled; use download_url for files, or click_and_wait_for_download for in-page links"
            ),
            layer: ErrorLayer::Driver,
            retryable: false,
        };
    }
    driver_error(ErrorCode::BrowserCommandFailed, error)
}

/// Text entry refuses a field an open dialog covers, as a click on it would be.
async fn refuse_dialog_covered_field(
    page: &Page,
    resolved: &crate::targeting::ResolvedTarget,
) -> Result<(), CommandError> {
    if !resolved.covered_by_dialog(page).await? {
        return Ok(());
    }
    Err(CommandError {
        code: ErrorCode::TargetObscured,
        message: "text field is covered by an open dialog; dismiss it first".into(),
        layer: ErrorLayer::Driver,
        retryable: false,
    })
}

/// Before keys or a press reach the field: refuses a field a dialog covers
/// and closes a menu another control left open over it.
async fn clear_way_to_field(prepared: &ChromiumPreparedControl) -> Result<(), CommandError> {
    refuse_dialog_covered_field(&prepared.page, &prepared.resolved).await?;
    if prepared
        .resolved
        .close_foreign_popup(&prepared.page)
        .await?
    {
        refuse_dialog_covered_field(&prepared.page, &prepared.resolved).await?;
    }
    Ok(())
}

fn screenshot_error(error: chromiumoxide::error::CdpError) -> CommandError {
    driver_error(ErrorCode::ScreenshotCaptureFailed, error)
}

/// Bounds a screenshot clip before it reaches CDP. An unbounded clip (e.g.
/// 50000x50000) sent to Chrome can kill the browser process outright, so
/// this must run before the CDP call rather than relying on the
/// `max_screenshot_dimension` cap `ArtifactStore` applies after capture.
fn validate_clip(x: f64, y: f64, width: f64, height: f64, max: u32) -> Result<(), CommandError> {
    if !x.is_finite()
        || !y.is_finite()
        || !width.is_finite()
        || !height.is_finite()
        || width <= 0.0
        || height <= 0.0
    {
        return Err(CommandError {
            code: ErrorCode::InvalidRequest,
            message: "screenshot clip must have finite positive dimensions".into(),
            layer: ErrorLayer::Driver,
            retryable: false,
        });
    }
    if x < 0.0 || y < 0.0 || width > max as f64 || height > max as f64 {
        return Err(CommandError {
            code: ErrorCode::InvalidRequest,
            message: format!(
                "screenshot clip exceeds the configured maximum dimension of {max}px or lies outside the viewport origin"
            ),
            layer: ErrorLayer::Driver,
            retryable: false,
        });
    }
    Ok(())
}

fn driver_error(code: ErrorCode, error: impl std::fmt::Display) -> CommandError {
    CommandError {
        code,
        message: error.to_string(),
        layer: ErrorLayer::Driver,
        retryable: driver_error_is_retryable(code),
    }
}

/// Checks a control read outside a control action, before setting its files.
pub(crate) fn refuse_shown_files_on_control(
    encoded: &str,
    paths: &[String],
) -> Result<(), CommandError> {
    let target = types::FormControlTarget {
        attributes: Default::default(),
        role: String::new(),
        accessible_name: String::new(),
        ordinal: None,
        frame_path: Vec::new(),
        shadow_path: Vec::new(),
        snapshot_ref: None,
    };
    let control = crate::decode_form_control(encoded, target)?;
    refuse_shown_files(&control.state, paths)
}

/// An upload into a file control that already holds or shows other files
/// would replace them: it is refused until the control is cleared.
fn refuse_shown_files(
    state: &types::FormControlState,
    paths: &[String],
) -> Result<(), CommandError> {
    match crate::other_files_shown(state, paths) {
        Some(names) => Err(driver_error(
            ErrorCode::IntentActionMismatch,
            format!(
                "the file control already holds {names:?}; clear it before uploading another file"
            ),
        )),
        None => Ok(()),
    }
}

/// A driver failure is retryable unless the code names a condition a retry
/// cannot fix: a malformed request, a target that is not there, or a policy
/// refusal. Every other code (transport hiccups, launch failures, internal
/// errors, timeouts) may succeed on a fresh attempt.
fn driver_error_is_retryable(code: ErrorCode) -> bool {
    !matches!(
        code,
        ErrorCode::InvalidRequest
            | ErrorCode::VerificationFailed
            | ErrorCode::TargetNotFound
            | ErrorCode::TargetAmbiguous
            | ErrorCode::NotFound
            | ErrorCode::PolicyDenied
            | ErrorCode::FrameNotFound
    )
}

fn obscured_click_target(cover: Option<&crate::CoveringElement>) -> CommandError {
    CommandError {
        code: ErrorCode::TargetObscured,
        message: crate::covered_click(cover),
        layer: ErrorLayer::Driver,
        retryable: false,
    }
}

fn page_missing() -> CommandError {
    CommandError {
        code: ErrorCode::NotFound,
        message: "browser page is not open".into(),
        layer: ErrorLayer::Driver,
        retryable: false,
    }
}

fn closed_error() -> CommandError {
    CommandError {
        code: ErrorCode::BrowserCommandFailed,
        message: "browser worker is closed".into(),
        layer: ErrorLayer::Driver,
        retryable: false,
    }
}

/// A distinct, static reason for each way `reconnect_live_process_impl` can
/// fail to reattach. Four different causes (handle already taken, process
/// exited, no debug websocket url, CDP connect failed) used to collapse into
/// the same generic `closed_error()`, so nothing recorded which one actually
/// happened; this names it, so the revive path's evidence carries a real
/// diagnostic instead of a repeated "browser worker is closed".
fn reattach_failed(reason: impl std::fmt::Display) -> CommandError {
    CommandError {
        code: ErrorCode::BrowserCommandFailed,
        message: format!("reattach failed: {reason}"),
        layer: ErrorLayer::Driver,
        retryable: false,
    }
}

/// DoS clamp for `EvaluateJavaScript::timeout_ms`: bounds a caller-requested
/// timeout to the configured `max_js_timeout_ms` ceiling so no caller can pin a
/// worker lease open indefinitely.
fn clamp_js_timeout_ms(requested_ms: u64, max_ms: u64) -> u64 {
    requested_ms.min(max_ms)
}

fn timeout_error(timeout_ms: u64) -> CommandError {
    CommandError {
        code: ErrorCode::DeadlineExceeded,
        message: format!("browser command exceeded {timeout_ms}ms"),
        layer: ErrorLayer::Driver,
        retryable: true,
    }
}

fn navigation_timeout(timeout_ms: u64, stage: &str) -> CommandError {
    CommandError {
        message: format!("navigation exceeded {timeout_ms}ms during {stage}"),
        ..timeout_error(timeout_ms)
    }
}

const MAX_VISION_SCREENSHOT_BYTES: usize = 16 * 1024 * 1024;

const DEFAULT_A11Y_MAX_NODES: u32 = 256;
const MAX_A11Y_NODES: u32 = 2048;

fn a11y_contains_form_control(nodes: &[types::AccessibilityNode]) -> bool {
    nodes.iter().any(|node| {
        node.role.as_deref().is_some_and(|role| {
            matches!(
                role.to_ascii_lowercase().as_str(),
                "button"
                    | "checkbox"
                    | "combobox"
                    | "listbox"
                    | "radio"
                    | "searchbox"
                    | "slider"
                    | "spinbutton"
                    | "switch"
                    | "textbox"
            )
        }) || a11y_contains_form_control(&node.children)
    })
}

fn prepend_a11y_frame_path(
    nodes: &mut [types::AccessibilityNode],
    frame_path: &[types::SemanticTargetSegment],
) {
    if frame_path.is_empty() {
        return;
    }
    for node in nodes {
        if let Some(target) = &mut node.target {
            target.frame_path.splice(0..0, frame_path.iter().cloned());
        }
        prepend_a11y_frame_path(&mut node.children, frame_path);
    }
}

/// The `occurrence`-th `Iframe` owner with `name` in the parent document,
/// without counting owners in already-spliced child documents.
fn find_iframe_node<'a>(
    nodes: &'a mut [types::AccessibilityNode],
    name: Option<&str>,
    occurrence: usize,
) -> Option<&'a mut types::AccessibilityNode> {
    fn go<'a>(
        nodes: &'a mut [types::AccessibilityNode],
        name: Option<&str>,
        seen: &mut usize,
        occurrence: usize,
    ) -> Option<&'a mut types::AccessibilityNode> {
        for node in nodes {
            if node.role.as_deref() == Some("Iframe") {
                if node.name.as_deref() == name {
                    if *seen == occurrence {
                        return Some(node);
                    }
                    *seen += 1;
                }
                continue;
            }
            if let Some(found) = go(&mut node.children, name, seen, occurrence) {
                return Some(found);
            }
        }
        None
    }
    go(nodes, name, &mut 0, occurrence)
}

/// Adds the forms of frames the page's script cannot read, from another site
/// or sandboxed, to `raw`.
async fn add_unreachable_frame_forms(
    page: &Page,
    browser: &BrowserHandle,
    max_controls: usize,
    raw: &mut crate::form_snapshot::RawFormSnapshot,
) {
    let mut frames = 0;
    let mut pending = vec![(page.clone(), None, Vec::new())];
    while let Some((session, frame, path)) = pending.pop() {
        if path.len() >= crate::targeting::MAX_TARGET_PATH_DEPTH {
            continue;
        }
        let context_id = match frame {
            Some(frame) => match session.frame_execution_context(frame).await {
                Ok(context_id) => context_id,
                Err(_) => continue,
            },
            None => None,
        };
        let Ok(iframes) = crate::targeting::iframe_candidates(&session, context_id).await else {
            continue;
        };
        let scope = crate::targeting::LocatorScope::Context(context_id);
        let visible: Vec<&dom_engine::Candidate> =
            iframes.iter().filter(|other| other.state.visible).collect();
        for candidate in visible.iter().copied() {
            let Ok(Some(child)) =
                crate::targeting::owned_frame(&session, Some(browser), &scope, &[], candidate)
                    .await
            else {
                continue;
            };
            let Ok(child_context) = child
                .session
                .frame_execution_context(child.frame.clone())
                .await
            else {
                continue;
            };
            let mut child_path = path.clone();
            child_path.push(types::SemanticTargetSegment {
                role: "iframe".into(),
                accessible_name: candidate.name.clone().unwrap_or_default(),
                ordinal: iframe_hop_ordinal(&visible, candidate),
            });
            // A frame its parent's script can read is in the parent's snapshot.
            let readable = evaluate_by_value::<bool>(
                &child.session,
                child_context,
                "(()=>{try{return Boolean(window.parent.document)}catch{return false}})()".into(),
            )
            .await
            .unwrap_or(true);
            if !readable {
                let remaining = max_controls
                    .saturating_sub(raw.controls.len())
                    .min(types::MAX_FORM_SNAPSHOT_CONTROLS);
                if remaining == 0 {
                    raw.truncated = true;
                    break;
                }
                let Ok(first_stamp) = reserve_frame_control_stamps(page, remaining).await else {
                    raw.truncated = true;
                    continue;
                };
                let framed = evaluate_by_value::<String>(
                    &child.session,
                    child_context,
                    crate::form_snapshot::frame_form_snapshot_expression(remaining, first_stamp),
                )
                .await
                .and_then(|encoded| crate::form_snapshot::decode_raw_form_snapshot(&encoded));
                if let Ok(framed) = framed {
                    frames += 1;
                    crate::form_snapshot::append_frame_form_snapshot(
                        raw,
                        framed,
                        &child_path,
                        frames,
                    );
                }
            }
            pending.push((child.session, Some(child.frame), child_path));
        }
    }
}

/// Advances the main document's cursor in a single evaluation before another
/// document can stamp controls. The range stays reserved even if that frame
/// disappears or a concurrent snapshot reaches it out of order.
async fn reserve_frame_control_stamps(page: &Page, count: usize) -> Result<u32, CommandError> {
    let cursor = format!("{}-next", dom_engine::CONTROL_STAMP_ATTRIBUTE);
    evaluate_by_value(
        page,
        None,
        format!(
            "(()=>{{
                const root=document.documentElement;
                const first=Number(root.getAttribute('{cursor}'))||1;
                const end=first+{count};
                if(!Number.isInteger(first)||first<1||end>999999999)throw Error('invalid control stamp range');
                root.setAttribute('{cursor}',String(end));
                return first;
            }})()"
        ),
    )
    .await
}

async fn evaluate_by_value<T: serde::de::DeserializeOwned>(
    page: &Page,
    context_id: Option<chromiumoxide::cdp::js_protocol::runtime::ExecutionContextId>,
    expression: String,
) -> Result<T, CommandError> {
    let mut params = chromiumoxide::cdp::js_protocol::runtime::EvaluateParams::new(expression);
    params.context_id = context_id;
    params.return_by_value = Some(true);
    page.evaluate(params)
        .await
        .map_err(command_failed)?
        .into_value()
        .map_err(|error| driver_error(ErrorCode::BrowserCommandFailed, error))
}

/// Splices each iframe's accessibility tree beneath its owner. A frame's
/// targets carry the hop that re-resolves its owner at action time.
async fn descend_a11y_iframes(
    page: &Page,
    browser: &BrowserHandle,
    parent_frame: Option<&chromiumoxide::cdp::browser_protocol::page::FrameId>,
    frame_depth: usize,
    nodes: &mut Vec<types::AccessibilityNode>,
    max_nodes: usize,
    allowed_owners: Option<&HashSet<chromiumoxide::cdp::browser_protocol::dom::BackendNodeId>>,
) -> bool {
    if allowed_owners.is_some_and(HashSet::is_empty) {
        return false;
    }
    if frame_depth >= crate::targeting::MAX_TARGET_PATH_DEPTH {
        // Child controls would need a hop beyond the target contract.
        return true;
    }
    // No context of its own: `page` serves `parent_frame` as its main frame.
    let context_id = match parent_frame {
        Some(frame) => {
            let Ok(context_id) = page.frame_execution_context(frame.clone()).await else {
                return false;
            };
            context_id
        }
        None => None,
    };
    let Ok(iframes) = crate::targeting::iframe_candidates(page, context_id).await else {
        return false;
    };
    if iframes.is_empty() {
        return false;
    }
    let scope = crate::targeting::LocatorScope::Context(context_id);
    // Owner identity, computed once: a scoped snapshot keeps only the frames
    // whose owners sit inside its subtree.
    let mut candidate_backend_ids: Vec<(
        chromiumoxide::cdp::browser_protocol::dom::BackendNodeId,
        &dom_engine::Candidate,
    )> = Vec::new();
    for candidate in &iframes {
        if let Ok(backend_node_id) =
            crate::targeting::candidate_backend_node_id(page, &scope, &[], candidate).await
        {
            candidate_backend_ids.push((backend_node_id, candidate));
        }
    }
    let scoped_iframes: Vec<_> = iframes
        .iter()
        .filter(|candidate| {
            candidate.role.as_deref() == Some("iframe")
                && allowed_owners.is_none_or(|allowed| {
                    candidate_backend_ids
                        .iter()
                        .any(|(id, other)| other.id == candidate.id && allowed.contains(id))
                })
        })
        .collect();
    let mut truncated = false;
    for candidate in scoped_iframes.iter().copied() {
        // Two distinct counting domains: `splice_occurrence` finds the right
        // parent-tree `Iframe` AX node (grouped by that node's own name, always
        // same-name); `hop_ordinal` is the resolver's own ranked index for
        // this hop (an unnamed hop matches every visible iframe candidate,
        // not just the unnamed ones, since `choose` drops the name filter
        // entirely once accessibleName normalizes to `None`).
        let same_name: Vec<_> = scoped_iframes
            .iter()
            .filter(|other| other.name == candidate.name)
            .collect();
        let splice_occurrence = same_name
            .iter()
            .position(|other| other.id == candidate.id)
            .unwrap_or(0);
        // An owner missing from a full tree is past the cut; a scoped frame
        // whose owner was omitted must not land outside it.
        if find_iframe_node(nodes, candidate.name.as_deref(), splice_occurrence).is_none()
            && (allowed_owners.is_some() || count_a11y_nodes(nodes) >= max_nodes)
        {
            truncated = true;
            continue;
        }
        let Ok(Some(child)) =
            crate::targeting::owned_frame(page, Some(browser), &scope, &[], candidate).await
        else {
            continue;
        };
        let Ok(mut tree) = child
            .session
            .execute(
                chromiumoxide::cdp::browser_protocol::accessibility::GetFullAxTreeParams::builder()
                    .frame_id(child.frame)
                    .build(),
            )
            .await
        else {
            continue;
        };
        name_fields_by_placeholder(&child.session, &mut tree.result.nodes).await;
        let (mut frame_roots, frame_truncated) = compact_ax_tree(&tree.result.nodes, max_nodes);
        truncated |= frame_truncated;
        let visible_iframes: Vec<&dom_engine::Candidate> =
            iframes.iter().filter(|other| other.state.visible).collect();
        let hop_ordinal = iframe_hop_ordinal(&visible_iframes, candidate);
        let segment = types::SemanticTargetSegment {
            role: "iframe".into(),
            accessible_name: candidate.name.clone().unwrap_or_default(),
            ordinal: hop_ordinal,
        };
        prepend_a11y_frame_path(&mut frame_roots, std::slice::from_ref(&segment));
        match find_iframe_node(nodes, candidate.name.as_deref(), splice_occurrence) {
            Some(owner) => owner.children = frame_roots,
            None => nodes.push(types::AccessibilityNode {
                role: Some("Iframe".into()),
                name: candidate.name.clone(),
                children: frame_roots,
                ..types::AccessibilityNode::default()
            }),
        }
        truncated |= truncate_a11y_preorder(nodes, max_nodes);
    }
    truncated
}

/// Visible iframe owners in the full AX tree or a selected subtree. Ignored
/// wrappers still carry descendant relationships; subtree siblings remain
/// outside the scope even when they have identical names or URLs.
fn snapshot_iframe_owners(
    raw: &[chromiumoxide::cdp::browser_protocol::accessibility::AxNode],
    root: Option<&str>,
) -> HashSet<chromiumoxide::cdp::browser_protocol::dom::BackendNodeId> {
    let by_id: HashMap<_, _> = raw
        .iter()
        .map(|node| (node.node_id.as_ref(), node))
        .collect();
    let mut pending = root.map_or_else(
        || raw.iter().map(|node| node.node_id.as_ref()).collect(),
        |root| vec![root],
    );
    let mut visited = HashSet::new();
    let mut owners = HashSet::new();
    while let Some(id) = pending.pop() {
        if !visited.insert(id) {
            continue;
        }
        let Some(node) = by_id.get(id) else {
            continue;
        };
        let role = node
            .role
            .as_ref()
            .and_then(|role| role.value.as_ref())
            .and_then(serde_json::Value::as_str);
        if !node.ignored && role == Some("Iframe") {
            if let Some(owner) = &node.backend_dom_node_id {
                owners.insert(*owner);
            }
        }
        if let Some(children) = &node.child_ids {
            pending.extend(children.iter().map(|child| child.as_ref()));
        }
    }
    owners
}

/// An extension window's field contents stay in the browser: each present
/// value reads `[redacted]` and the text a text field renders is dropped.
fn withhold_a11y_values(nodes: &mut [types::AccessibilityNode]) {
    for node in nodes {
        if node.value.is_some() {
            node.value = Some("[redacted]".to_owned());
        }
        if matches!(node.role.as_deref(), Some("textbox" | "searchbox")) {
            node.children.clear();
        }
        withhold_a11y_values(&mut node.children);
    }
}

/// Collapses Chrome's flat AXNode list into the engine-shared compact tree.
/// Nodes Chrome marks ignored are skipped (their children are re-parented
/// upward); generic containers without names are kept only as structure.
fn compact_ax_tree(
    raw: &[chromiumoxide::cdp::browser_protocol::accessibility::AxNode],
    max_nodes: usize,
) -> (Vec<types::AccessibilityNode>, bool) {
    compact_ax_tree_from(raw, max_nodes, None)
}

/// Names each unnamed text field after its placeholder, as target resolution
/// does, so the snapshot gives it a target that resolves.
async fn name_fields_by_placeholder(
    page: &Page,
    nodes: &mut [chromiumoxide::cdp::browser_protocol::accessibility::AxNode],
) {
    use chromiumoxide::cdp::browser_protocol::accessibility::{AxValue, AxValueType};
    let text = |value: &Option<AxValue>| {
        value
            .as_ref()
            .and_then(|value| value.value.as_ref())
            .and_then(|value| value.as_str())
            .map(str::to_owned)
    };
    let targets: Vec<(
        usize,
        chromiumoxide::cdp::browser_protocol::dom::BackendNodeId,
    )> = nodes
        .iter()
        .enumerate()
        .filter_map(|(index, node)| {
            let unnamed_field = !node.ignored
                && text(&node.role).is_some_and(|role| {
                    matches!(role.as_str(), "textbox" | "searchbox" | "combobox")
                })
                && text(&node.name).is_none_or(|name| name.trim().is_empty());
            node.backend_dom_node_id
                .filter(|_| unnamed_field)
                .map(|backend_node_id| (index, backend_node_id))
        })
        .collect();
    if targets.is_empty() {
        return;
    }
    const BATCH_SIZE: usize = 16;
    for chunk in targets.chunks(BATCH_SIZE) {
        let described =
            futures::future::join_all(chunk.iter().map(|&(index, backend_node_id)| async move {
                let result = page
                    .execute(
                        chromiumoxide::cdp::browser_protocol::dom::DescribeNodeParams::builder()
                            .backend_node_id(backend_node_id)
                            .depth(0)
                            .build(),
                    )
                    .await;
                (index, result)
            }))
            .await;
        for (index, result) in described {
            let Ok(described) = result else {
                continue;
            };
            let element = described.result.node;
            if !matches!(element.local_name.as_str(), "input" | "textarea") {
                continue;
            }
            let placeholder = element
                .attributes
                .as_deref()
                .and_then(|attributes| {
                    attributes
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .find(|[name, _]| name == "placeholder")
                        .map(|[_, value]| value.trim().to_owned())
                })
                .filter(|placeholder| !placeholder.is_empty());
            if let Some(placeholder) = placeholder {
                let mut name = AxValue::new(AxValueType::ComputedString);
                name.value = Some(serde_json::Value::String(placeholder));
                nodes[index].name = Some(name);
            }
        }
    }
}

/// The error for a resolved element the accessibility tree leaves out: an open
/// modal dialog hides everything behind it.
fn hidden_from_accessibility(
    nodes: &[chromiumoxide::cdp::browser_protocol::accessibility::AxNode],
) -> CommandError {
    let modal_open = nodes.iter().filter(|node| !node.ignored).any(|node| {
        node.properties.as_ref().is_some_and(|properties| {
            properties.iter().any(|property| {
                property.name.as_ref() == "modal"
                    && property.value.value == Some(serde_json::Value::Bool(true))
            })
        })
    });
    let (code, message) = crate::accessibility_miss(modal_open);
    CommandError {
        code,
        message: message.into(),
        layer: ErrorLayer::Driver,
        retryable: false,
    }
}

/// `forced_root` scopes the output to the subtree rooted at that AX node id
/// (a scoped `a11y_snapshot`); `None` compacts the whole tree.
fn compact_ax_tree_from(
    raw: &[chromiumoxide::cdp::browser_protocol::accessibility::AxNode],
    max_nodes: usize,
    forced_root: Option<&str>,
) -> (Vec<types::AccessibilityNode>, bool) {
    use chromiumoxide::cdp::browser_protocol::accessibility::AxNode;
    use std::collections::HashMap;

    fn text(
        value: &Option<chromiumoxide::cdp::browser_protocol::accessibility::AxValue>,
    ) -> Option<String> {
        value
            .as_ref()
            .and_then(|value| value.value.as_ref())
            .and_then(|value| value.as_str())
            .map(str::to_owned)
            .filter(|value| !value.is_empty())
    }

    fn name_text(
        value: &Option<chromiumoxide::cdp::browser_protocol::accessibility::AxValue>,
    ) -> Option<String> {
        text(value)
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .map(redact_secret_material)
    }

    fn property_text(node: &AxNode, name: &str) -> Option<String> {
        node.properties
            .as_ref()?
            .iter()
            .find(|property| property.name.as_ref() == name)?
            .value
            .value
            .as_ref()
            .and_then(|value| match value {
                serde_json::Value::String(value) => Some(value.clone()),
                serde_json::Value::Bool(value) => Some(value.to_string()),
                serde_json::Value::Number(value) => Some(value.to_string()),
                _ => None,
            })
    }

    fn property_bool(node: &AxNode, name: &str) -> Option<bool> {
        property_text(node, name).and_then(|value| match value.as_str() {
            "true" => Some(true),
            "false" => Some(false),
            _ => None,
        })
    }

    // The role and name a node's action target carries, when it gets one.
    let target_key = |node: &AxNode| -> Option<(String, String)> {
        let (role, name) = (text(&node.role)?, name_text(&node.name)?);
        (!node.ignored
            && super::accessibility_role_is_actionable(&role)
            && !name.is_empty()
            && name != "[redacted]")
            .then_some((role, name))
    };
    let mut target_totals = std::collections::BTreeMap::new();
    for key in raw.iter().filter_map(target_key) {
        *target_totals.entry(key).or_default() += 1;
    }

    let by_id: HashMap<&str, &AxNode> = raw
        .iter()
        .map(|node| (node.node_id.as_ref(), node))
        .collect();
    let mut budget = max_nodes;
    fn build(
        id: &str,
        by_id: &HashMap<&str, &AxNode>,
        budget: &mut usize,
        depth: usize,
    ) -> Option<types::AccessibilityNode> {
        let node = by_id.get(id)?;
        let role = text(&node.role);
        let name = name_text(&node.name);
        // InlineTextBox leaves carry the same text as their StaticText
        // parent — pure payload duplication. Skip them regardless of name.
        // Unlabeled generic wrappers are skipped too; keep their children by
        // re-parenting.
        let emits = !node.ignored
            && role.as_deref() != Some("InlineTextBox")
            && !(matches!(role.as_deref(), None | Some("generic" | "none")) && name.is_none());
        // Budget is reserved before descending so deep leaves can't starve
        // ancestors: without this, a node's own slot could be consumed by
        // its children first and the node itself would never emit.
        if emits {
            if *budget == 0 {
                return None;
            }
            *budget -= 1;
        }
        let mut children = Vec::new();
        if depth < 64 {
            if let Some(child_ids) = &node.child_ids {
                for child_id in child_ids {
                    if let Some(mut child) = build(child_id.as_ref(), by_id, budget, depth + 1) {
                        if child.role.is_none() && child.name.is_none() {
                            children.append(&mut child.children);
                        } else {
                            children.push(child);
                        }
                    }
                }
            }
        }
        if !emits {
            return (!children.is_empty()).then_some(types::AccessibilityNode {
                children,
                ..types::AccessibilityNode::default()
            });
        }
        let autocomplete = property_text(node, "autocomplete");
        let raw_value = text(&node.value);
        let masked_value = raw_value.as_deref().is_some_and(|value| {
            !value.is_empty()
                && value
                    .chars()
                    .all(|character| matches!(character, '•' | '●' | '*' | '◦'))
        });
        let password_control = autocomplete
            .as_deref()
            .is_some_and(|value| value.to_ascii_lowercase().contains("password"));
        let value = if masked_value || password_control {
            raw_value.map(|_| "[redacted]".to_owned())
        } else {
            raw_value.map(redact_secret_material)
        };
        // Only links: the AX `url` property also lands on the root web
        // area, where it is the document URL — which for a data: page
        // embeds the whole document, secrets included.
        let url = (role.as_deref() == Some("link"))
            .then(|| property_text(node, "url"))
            .flatten();
        Some(types::AccessibilityNode {
            role,
            input_type: None,
            name,
            target: None,
            value,
            description: text(&node.description).map(redact_secret_material),
            required: property_bool(node, "required"),
            disabled: property_bool(node, "disabled"),
            read_only: property_bool(node, "readonly"),
            invalid: property_text(node, "invalid").map(|value| value != "false"),
            checked: property_bool(node, "checked"),
            autocomplete,
            url,
            value_min: property_text(node, "valuemin"),
            value_max: property_text(node, "valuemax"),
            children,
            snapshot_ref: None,
        })
    }

    fn lift(node: types::AccessibilityNode, lifted: &mut Vec<types::AccessibilityNode>) {
        lifted.push(node);
    }

    let tree_roots: Vec<&str> = raw
        .iter()
        .filter(|node| {
            node.parent_id
                .as_ref()
                .is_none_or(|parent| !by_id.contains_key(parent.as_ref()))
        })
        .map(|node| node.node_id.as_ref())
        .collect();
    // A scoped tree numbers its targets as the full tree does: the targets
    // before the scope root in tree order are counted first.
    let mut preceding = std::collections::BTreeMap::new();
    if let Some(root) = forced_root {
        let mut stack: Vec<&str> = tree_roots.iter().rev().copied().collect();
        while let Some(id) = stack.pop() {
            if id == root {
                break;
            }
            let Some(node) = by_id.get(id) else {
                continue;
            };
            if let Some(key) = target_key(node) {
                *preceding.entry(key).or_default() += 1;
            }
            if let Some(children) = &node.child_ids {
                stack.extend(children.iter().rev().map(|child| child.as_ref()));
            }
        }
    }
    let roots: Vec<&str> = match forced_root {
        Some(root) => vec![root],
        None => tree_roots,
    };
    let mut roots_built: Vec<types::AccessibilityNode> = Vec::new();
    for root in &roots {
        if let Some(mut node) = build(root, &by_id, &mut budget, 0) {
            // Re-parent children of skipped nodes upward.
            if node.role.is_none() && node.name.is_none() {
                roots_built.append(&mut node.children);
            } else {
                lift(node, &mut roots_built);
            }
        }
    }
    let truncated = budget == 0 && (forced_root.is_some() || raw.len() > max_nodes);
    super::annotate_accessibility_targets(&mut roots_built, &target_totals, preceding);
    (roots_built, truncated)
}
