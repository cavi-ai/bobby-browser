mod input;
mod web_state;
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

const CHROME_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);
/// Below this size `/dev/shm` cannot hold Chrome's shared memory, as in a
/// container's 64 MiB default.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const MIN_DEV_SHM_BYTES: u64 = 1 << 30;

/// Chrome keeps shared memory in `/dev/shm`; only a missing or small one
/// needs it moved to disk, which is slow when a page holds many responses.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn shared_memory_needs_disk(dev_shm_bytes: Option<u64>) -> bool {
    dev_shm_bytes.is_none_or(|bytes| bytes < MIN_DEV_SHM_BYTES)
}

/// The launch switch that moves shared memory to disk. The launcher adds the
/// leading dashes.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const SHARED_MEMORY_ON_DISK: &str = "disable-dev-shm-usage";

/// Only a hidden page, or one whose visibility cannot be read, is brought to
/// front before input.
fn needs_bring_to_front(visibility: Option<&str>) -> bool {
    visibility != Some("visible")
}

#[cfg(target_os = "linux")]
// The `statvfs` field types differ between targets.
#[allow(clippy::useless_conversion)]
fn dev_shm_bytes() -> Option<u64> {
    let path = std::ffi::CString::new("/dev/shm").ok()?;
    let mut stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    if unsafe { libc::statvfs(path.as_ptr(), stats.as_mut_ptr()) } != 0 {
        return None;
    }
    let stats = unsafe { stats.assume_init() };
    Some(u64::from(stats.f_blocks).saturating_mul(u64::from(stats.f_frsize)))
}
/// How long a Chrome start may take to open its DevTools endpoint.
const CHROME_LAUNCH_TIMEOUT: Duration = Duration::from_secs(20);
/// How long a connection to a running Chrome's DevTools endpoint may take.
const CHROME_ATTACH_TIMEOUT: Duration = Duration::from_secs(2);

/// Closes a session's pages on a browser other sessions share. A page that is
/// already gone needs no close.
async fn close_session_pages(pages: Vec<Page>) {
    let closing = pages.into_iter().map(|page| async move {
        if let Err(error) = tokio::time::timeout(CHROME_SHUTDOWN_TIMEOUT, page.close()).await {
            tracing::warn!(%error, "closing a session page on a shared browser timed out");
        }
    });
    futures::future::join_all(closing).await;
}

/// Makes the user's Google Chrome native-messaging host manifests resolvable
/// from a durable profile, which Chrome reads under its own user-data dir.
/// Best-effort: existing entries are kept and failures are ignored.
fn link_native_messaging_hosts(source_dir: &Path, profile_dir: &Path) {
    #[cfg(unix)]
    {
        let Ok(entries) = std::fs::read_dir(source_dir) else {
            return;
        };
        let target_dir = profile_dir.join("NativeMessagingHosts");
        if std::fs::create_dir_all(&target_dir).is_err() {
            return;
        }
        for entry in entries.flatten() {
            let link = target_dir.join(entry.file_name());
            if link.symlink_metadata().is_err() {
                let _ = std::os::unix::fs::symlink(entry.path(), link);
            }
        }
    }
    #[cfg(not(unix))]
    let _ = (source_dir, profile_dir);
}

/// The user's Google Chrome native-messaging host directory, when the
/// platform has one.
fn chrome_native_messaging_hosts_dir() -> Option<PathBuf> {
    let home = PathBuf::from(std::env::var_os("HOME")?);
    if cfg!(target_os = "macos") {
        Some(home.join("Library/Application Support/Google/Chrome/NativeMessagingHosts"))
    } else if cfg!(target_os = "linux") {
        Some(home.join(".config/google-chrome/NativeMessagingHosts"))
    } else {
        None
    }
}

/// Connects to the Chrome serving `profile_dir`, starting one when none
/// answers. The Chrome it starts is detached, so it outlives every session
/// and this runtime; any later runtime attaches to it the same way.
async fn attach_or_launch_shared_browser(
    config: &ChromiumConfig,
    profile_dir: &Path,
    require_headless: bool,
) -> Result<(Browser, Handler), CommandError> {
    if let Some(attached) = connect_profile_browser(config, profile_dir).await {
        return Ok(attached);
    }
    if require_headless {
        verify_profile_can_launch(profile_dir)?;
    }
    spawn_detached_chrome(config)?;
    let deadline = tokio::time::Instant::now() + CHROME_LAUNCH_TIMEOUT;
    loop {
        if let Some(attached) = connect_profile_browser(config, profile_dir).await {
            return Ok(attached);
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(driver_error(
                ErrorCode::BrowserLaunchFailed,
                format!(
                    "Chrome opened no DevTools endpoint for {} within {} s; a browser \
                     without remote debugging may hold the profile",
                    profile_dir.display(),
                    CHROME_LAUNCH_TIMEOUT.as_secs()
                ),
            ));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// A second Chrome launch can notify or terminate a profile's singleton
/// owner before CDP connects. Never delegate an unknown conflict to Chrome.
fn verify_profile_can_launch(profile_dir: &Path) -> Result<(), CommandError> {
    let mut occupied = false;
    for marker in [
        "SingletonLock",
        "SingletonSocket",
        "SingletonCookie",
        "lockfile",
    ] {
        match std::fs::symlink_metadata(profile_dir.join(marker)) {
            Ok(_) => occupied = true,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err(unverified_profile_owner()),
        }
    }
    if occupied && !profile_owner_is_proven_dead(profile_dir) {
        return Err(unverified_profile_owner());
    }
    Ok(())
}

fn unverified_profile_owner() -> CommandError {
    driver_error(
        ErrorCode::BrowserLaunchFailed,
        "headless profile launch refused: the profile owner cannot be verified; \
         release the existing browser before starting this profile",
    )
}

#[cfg(unix)]
fn profile_owner_is_proven_dead(profile_dir: &Path) -> bool {
    let Ok(owner) = std::fs::read_link(profile_dir.join("SingletonLock")) else {
        return false;
    };
    let Some((host, pid)) = owner.to_str().and_then(|value| value.rsplit_once('-')) else {
        return false;
    };
    let Ok(pid) = pid.parse::<u32>() else {
        return false;
    };
    if pid == 0 || i32::try_from(pid).is_err() {
        return false;
    }
    let mut local_host = [0_u8; 256];
    // SAFETY: gethostname writes at most the supplied buffer length.
    if unsafe { libc::gethostname(local_host.as_mut_ptr().cast(), local_host.len()) } != 0 {
        return false;
    }
    let Ok(local_host) = std::ffi::CStr::from_bytes_until_nul(&local_host) else {
        return false;
    };
    local_host.to_bytes() == host.as_bytes() && !process_registry::owner_is_alive(pid)
}

#[cfg(not(unix))]
fn profile_owner_is_proven_dead(_profile_dir: &Path) -> bool {
    false
}

/// The Chrome named by the profile's `DevToolsActivePort`, when it answers.
/// The file's browser path carries that process's id, so a stale file never
/// attaches to another browser on a reused port.
async fn connect_profile_browser(
    config: &ChromiumConfig,
    profile_dir: &Path,
) -> Option<(Browser, Handler)> {
    let active = tokio::fs::read_to_string(profile_dir.join("DevToolsActivePort"))
        .await
        .ok()?;
    let mut lines = active.lines();
    let port: u16 = lines.next()?.trim().parse().ok()?;
    let path = lines.next()?.trim();
    let url = format!("ws://127.0.0.1:{port}{path}");
    tokio::time::timeout(
        CHROME_ATTACH_TIMEOUT,
        Browser::connect_with_config(url, config.handler_config()),
    )
    .await
    .ok()?
    .ok()
}

/// Whether an extension serves `page`. Its field values never leave the
/// worker, and nothing is typed, uploaded or run in it.
pub(crate) async fn is_extension_page(page: &Page) -> bool {
    page.url()
        .await
        .ok()
        .flatten()
        .is_some_and(|url| crate::extension_windows::is_extension_url(&url))
}

/// Why `action` is refused in an extension window; a window that asks for a
/// password is reported as locked, for a person to unlock.
pub(crate) async fn extension_page_refusal(page: &Page, action: &str) -> CommandError {
    let locked = bounded_cdp(
        page.evaluate("!!document.querySelector('input[type=password]')"),
        command_failed,
    )
    .await
    .ok()
    .and_then(|result| result.into_value::<bool>().ok())
    .unwrap_or(false);
    let message = if locked {
        format!(
            "this extension window is locked: it asks for a password, which a person must enter; bobby does not {action} extension windows"
        )
    } else {
        format!(
            "bobby does not {action} extension windows; it reads them and presses their buttons"
        )
    };
    driver_error(ErrorCode::PolicyDenied, message)
}

/// The page for a target that was just created, or `None` once it is destroyed.
async fn wait_for_page(
    browser: &BrowserHandle,
    destroyed: &mut chromiumoxide::listeners::EventStream<EventTargetDestroyed>,
    target: &TargetId,
) -> Result<Option<Page>, CommandError> {
    loop {
        tokio::select! {
            event = destroyed.next() => {
                let event = event.ok_or_else(|| {
                    driver_error(ErrorCode::BrowserCommandFailed, "popup destruction event stream closed")
                })?;
                if &event.target_id == target {
                    return Ok(None);
                }
            }
            pages = browser.pages() => {
                if let Some(page) = pages
                    .map_err(command_failed)?
                    .into_iter()
                    .find(|page| page.target_id() == target)
                {
                    return Ok(Some(page));
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
    }
}

/// How often an openerless extension window's text is read before it is bound.
const EXTENSION_WINDOW_READ_INTERVAL: Duration = Duration::from_millis(100);
const POPUP_DIAGNOSTIC_TIMEOUT: Duration = Duration::from_secs(2);

/// The open tab an extension window names by its site.
enum SiteTab {
    /// The window asks for a password.
    Locked,
    None,
    Named {
        site: String,
        tabs: Vec<TargetId>,
    },
    /// Several open sites, sorted.
    Several(Vec<String>),
}

impl SiteTab {
    fn named(&self) -> crate::extension_windows::Named {
        use crate::extension_windows::Named;
        match self {
            Self::Named { site, tabs } => Named::Site {
                site: site.clone(),
                tabs: tabs.len(),
            },
            Self::Several(sites) => Named::Sites(sites.clone()),
            Self::Locked | Self::None => Named::Nothing,
        }
    }
}

/// Records destroyed targets so stale handles cannot resurrect closed pages.
/// With listed extensions on a shared browser it also records which
/// openerless windows opened while watched; the rest belong to nobody.
async fn watch_targets(
    browser: &Browser,
    destroyed: Arc<Mutex<HashSet<TargetId>>>,
    extension_windows: Option<Arc<crate::extension_windows::ExtensionWindows>>,
) -> Option<JoinHandle<()>> {
    let mut destroyed_events = browser
        .event_listener::<EventTargetDestroyed>()
        .await
        .ok()?;
    let watched = match extension_windows {
        Some(windows) => match browser.event_listener::<EventTargetCreated>().await {
            Ok(created) => Some((windows, created)),
            Err(_) => None,
        },
        None => None,
    };
    // A new connection replays a creation event for every open target. Those
    // are not openings: they were open before this connection watched.
    let open = match &watched {
        Some(_) => bounded_cdp(browser.execute(GetTargetsParams::default()), command_failed)
            .await
            .ok()
            .map(|response| {
                response
                    .result
                    .target_infos
                    .into_iter()
                    .filter(|target| target.r#type == "page" && target.opener_id.is_none())
                    .map(|target| target.target_id)
                    .collect::<HashSet<_>>()
            }),
        None => None,
    };
    let (Some((windows, mut created_events)), Some(open)) = (watched, open) else {
        return Some(tokio::spawn(async move {
            while let Some(event) = destroyed_events.next().await {
                destroyed.lock().await.insert(event.target_id.clone());
            }
        }));
    };
    windows.already_open(open.iter().cloned());
    Some(tokio::spawn(async move {
        loop {
            tokio::select! {
                event = destroyed_events.next() => {
                    let Some(event) = event else { break };
                    windows.closed(&event.target_id);
                    destroyed.lock().await.insert(event.target_id.clone());
                }
                event = created_events.next() => {
                    let Some(event) = event else { break };
                    let target = &event.target_info;
                    if target.r#type == "page"
                        && target.opener_id.is_none()
                        && !open.contains(&target.target_id)
                    {
                        windows.opened(&target.target_id);
                    }
                }
            }
        }
    }))
}

/// Starts Chrome in its own session with no pipes to this process, so it is
/// neither stopped with the runtime nor stalled by a closed stderr.
fn spawn_detached_chrome(config: &ChromiumConfig) -> Result<(), CommandError> {
    let mut command = std::process::Command::new(config.executable());
    command
        .args(shared_chrome_launch_args(config))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    if let Some(envs) = &config.process_envs {
        command.envs(envs);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
    let mut child = command
        .spawn()
        .map_err(|error| driver_error(ErrorCode::BrowserLaunchFailed, error))?;
    // Reap it whenever it exits so it never lingers as a zombie.
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

fn shared_chrome_launch_args(config: &ChromiumConfig) -> Vec<String> {
    let mut args = config.launch_args();
    if let Some(index) = args
        .iter()
        .position(|arg| matches!(arg.as_str(), "--headless" | "--headless=new"))
    {
        let headless = args.remove(index);
        args.insert(0, headless);
    }
    args
}

/// SystemInfo serializes POSIX argument values without quoting. Only the
/// leading switch is unambiguous; a later match may belong to an opaque value.
fn verified_headless_command_line(command_line: &str) -> bool {
    if command_line.contains(['\0', '\n', '\r']) {
        return false;
    }
    let command_line = command_line.trim();
    let (program, args) = if let Some(quoted) = command_line.strip_prefix('"') {
        let Some(end) = quoted.find('"') else {
            return false;
        };
        let suffix = &quoted[end + 1..];
        if !suffix.starts_with(char::is_whitespace) {
            return false;
        }
        (&quoted[..end], suffix.trim_start())
    } else {
        let mut programs = command_line
            .char_indices()
            .filter_map(|(index, ch)| ch.is_ascii_whitespace().then_some(index))
            .chain(std::iter::once(command_line.len()))
            .filter(|end| {
                let program = Path::new(&command_line[..*end]);
                program.is_absolute() && program.is_file()
            });
        let Some(end) = programs.next() else {
            return false;
        };
        if programs.next().is_some() {
            return false;
        }
        (&command_line[..end], command_line[end..].trim_start())
    };
    let program = Path::new(program);
    program.is_absolute()
        && program.is_file()
        && matches!(
            args.split_ascii_whitespace().next(),
            Some("--headless" | "--headless=new")
        )
}

fn unverified_headless_browser() -> CommandError {
    driver_error(
        ErrorCode::BrowserLaunchFailed,
        "headless profile reuse requires a verified leading --headless switch; \
         release the existing profile browser before starting it through Bobby",
    )
}

/// Finish graceful shutdown or kill/reap the child this handle exclusively owns.
/// A dropped CDP future does not cancel work inside Chrome, so the shutdown
/// channel itself must have a deadline independent of the command handler.
async fn shutdown_browser(browser: &mut Browser) -> Result<(), CommandError> {
    let graceful = tokio::time::timeout(CHROME_SHUTDOWN_TIMEOUT, browser.close()).await;
    let closed = matches!(&graceful, Ok(Ok(_)))
        || matches!(&graceful, Ok(Err(error)) if is_closed_page_message(&error.to_string()));
    if browser.get_mut_child().is_none() {
        // A connection-only handle owns no OS child: never kill by a guessed PID.
        return match graceful {
            _ if closed => Ok(()),
            Ok(Err(error)) => Err(command_failed(error)),
            _ => Err(timeout_error(CHROME_SHUTDOWN_TIMEOUT.as_millis() as u64)),
        };
    }
    if closed
        && matches!(
            tokio::time::timeout(CHROME_SHUTDOWN_TIMEOUT, browser.wait()).await,
            Ok(Ok(_))
        )
    {
        return Ok(());
    }
    tracing::warn!("Chrome graceful shutdown failed or stalled; killing the owned child");
    match tokio::time::timeout(CHROME_SHUTDOWN_TIMEOUT, browser.kill()).await {
        Ok(Some(Ok(()))) => Ok(()),
        Ok(Some(Err(error))) => Err(driver_error(ErrorCode::BrowserCommandFailed, error)),
        Ok(None) => Err(driver_error(
            ErrorCode::BrowserCommandFailed,
            "Chrome shutdown lost its owned child handle",
        )),
        Err(_) => Err(timeout_error(CHROME_SHUTDOWN_TIMEOUT.as_millis() as u64)),
    }
}

#[derive(Clone)]
pub struct ChromiumWorkerFactory {
    config: BrowserConfig,
    pid_registry_dir: PathBuf,
    fingerprint: FingerprintConfig,
    /// Opt-in durable user-data-dir. `None` (the default) keeps every
    /// session's user-data-dir disposable, keyed by `SessionId` and removed
    /// with the session. `Some(dir)` persists it across sessions instead, the
    /// Chromium counterpart to a Firefox companion's enrolled profile.
    durable_profile_dir: Option<PathBuf>,
    /// A durable profile's Chrome uses the system keychain and password store
    /// instead of the mock keychain; disposable profiles always use the mock.
    system_keychain: bool,
    /// Held while a session attaches to the durable profile's Chrome, so
    /// concurrent sessions start at most one.
    shared_browser_attach: Arc<Mutex<()>>,
    /// Disposable sessions retained across worker replacement; true means the owned process exited.
    retained_profiles: Arc<Mutex<HashMap<SessionId, bool>>>,
    /// Credentials its workers fill by name, each on its own origin only.
    credentials: Vec<config::CredentialConfig>,
    /// Extensions whose own windows sessions on the shared browser may drive.
    /// `None` (the default) shows no extension window to any session.
    extension_windows: Option<Arc<crate::extension_windows::ExtensionWindows>>,
    /// Sessions that launch windowless on a headed runtime.
    headless_sessions: Arc<std::sync::Mutex<HashSet<SessionId>>>,
}

impl ChromiumWorkerFactory {
    /// Constructs a factory and reaps Chrome processes orphaned by a previous
    /// instance of this runtime. The reap runs once per process: the registry
    /// directory is shared with every other same-process worker, so sweeping
    /// it again could mistake a live sibling's registered PID for an orphan.
    pub fn new(config: BrowserConfig) -> Self {
        let pid_registry_dir = default_pid_registry_dir();
        reap_orphaned_chrome_processes_once(&pid_registry_dir);
        Self {
            config,
            pid_registry_dir,
            fingerprint: FingerprintConfig::default(),
            durable_profile_dir: None,
            system_keychain: false,
            shared_browser_attach: Arc::default(),
            retained_profiles: Arc::default(),
            credentials: Vec::new(),
            extension_windows: None,
            headless_sessions: Arc::default(),
        }
    }

    /// Same as `new`, but with an explicit PID registry directory, reaped on
    /// every call rather than behind the process-wide once guard. The
    /// directory must be exclusive to this factory, since nothing else may
    /// register a live sibling PID into it.
    pub fn with_pid_registry_dir(config: BrowserConfig, pid_registry_dir: PathBuf) -> Self {
        reap_orphaned_chrome_processes(&pid_registry_dir);
        Self {
            config,
            pid_registry_dir,
            fingerprint: FingerprintConfig::default(),
            durable_profile_dir: None,
            system_keychain: false,
            shared_browser_attach: Arc::default(),
            retained_profiles: Arc::default(),
            credentials: Vec::new(),
            extension_windows: None,
            headless_sessions: Arc::default(),
        }
    }

    pub fn with_fingerprint(mut self, fingerprint: FingerprintConfig) -> Self {
        self.fingerprint = fingerprint;
        self
    }

    /// Credentials the workers may fill, by name, on their configured origins.
    pub fn with_credentials(mut self, credentials: Vec<config::CredentialConfig>) -> Self {
        self.credentials = credentials;
        self
    }

    /// Extension ids whose own windows (connect, sign, approve) sessions on a
    /// durable profile's shared Chrome may drive once they opt in through
    /// `ExecutionPolicy::extension_windows`. Empty shows none.
    pub fn with_extension_windows(mut self, extension_ids: Vec<String>) -> Self {
        self.extension_windows = (!extension_ids.is_empty()).then(|| {
            Arc::new(crate::extension_windows::ExtensionWindows::new(
                extension_ids,
            ))
        });
        self
    }

    /// Opts every session this factory launches into the same persistent
    /// user-data-dir at `<profiles_dir>/chromium/<profile_id>`, instead of a
    /// disposable one keyed by `SessionId`. Only a named Chromium selection
    /// opts in; managed Chromium stays disposable here while its runtime
    /// still attaches context-graph promotion under
    /// `EnginePreferenceConfig::durable_profile_id` (`managed-chromium`).
    ///
    /// Every session on the profile shares one Chrome, which keeps running
    /// when its sessions close and when this runtime exits.
    pub fn with_durable_profile(mut self, profile_id: String) -> Self {
        self.durable_profile_dir = Some(self.config.profiles_dir.join("chromium").join(profile_id));
        self
    }

    /// The durable profile in `profile_dir` instead of the default location,
    /// such as a signed-in Chrome profile. A Chrome already running there with
    /// remote debugging serves the sessions.
    pub fn with_durable_profile_dir(mut self, profile_dir: PathBuf) -> Self {
        self.durable_profile_dir = Some(profile_dir);
        self
    }

    /// Whether a durable profile's Chrome launches with the system keychain
    /// and password store. Disposable profiles keep the mock keychain.
    pub fn with_system_keychain(mut self, system_keychain: bool) -> Self {
        self.system_keychain = system_keychain;
        self
    }

    fn chromium_config(
        &self,
        profile_dir: &Path,
        headless: bool,
    ) -> Result<ChromiumConfig, CommandError> {
        let mut builder = ChromiumConfig::builder()
            .user_data_dir(profile_dir)
            .launch_timeout(CHROME_LAUNCH_TIMEOUT)
            // Strip --enable-automation + disable AutomationControlled so
            // navigator.webdriver is natively false (CreepJS webDriverIsOn).
            .hide();
        if let Some(executable) = &self.config.executable {
            builder = builder.chrome_executable(executable);
        }
        if headless {
            // Sessions open their own pages; Chrome's startup tab would only
            // hold renderers nothing uses.
            builder = builder.arg("no-startup-window");
        } else {
            builder = builder.with_head();
        }
        // A durable profile runs the extensions installed in it, such as a
        // password manager; disposable profiles have none to run.
        if self.durable_profile_dir.is_some() {
            builder = builder.installed_extensions();
            if self.system_keychain {
                builder = builder.system_keychain();
            }
        }
        // The fingerprint screen is spoofed at the JS layer, but CSS media
        // queries are evaluated natively against the real window: a default
        // 800x600 headless window contradicts a 1920x1080 spoofed screen and
        // CreepJS's screen query flags it ("like headless"). Size the real
        // window to the spoofed screen so both channels agree.
        if self.fingerprint.enabled {
            builder = builder.window_size(
                self.fingerprint.screen.width,
                self.fingerprint.screen.height,
            );
        }
        // Chrome's sandbox requires root or unprivileged user namespaces;
        // hosted CI has neither. Honor an explicit opt-out rather than
        // guessing from uid (runners are unprivileged but still blocked).
        #[cfg(unix)]
        {
            let blocked = unsafe { libc::geteuid() } == 0
                || std::env::var_os("BOBBY_CHROME_NO_SANDBOX").is_some();
            if blocked {
                builder = builder.no_sandbox();
            }
        }
        #[cfg(target_os = "linux")]
        if shared_memory_needs_disk(dev_shm_bytes()) {
            builder = builder.arg(SHARED_MEMORY_ON_DISK);
        }
        builder
            .build()
            .map_err(|error| driver_error(ErrorCode::BrowserLaunchFailed, error))
    }
}

#[async_trait]
impl WorkerFactory for ChromiumWorkerFactory {
    fn enforces_headless_chromium(&self) -> bool {
        self.config.headless
    }

    async fn require_headless(&self, session_id: &SessionId) -> Result<(), CommandError> {
        if self.durable_profile_dir.is_some() && !self.config.headless {
            return Err(driver_error(
                ErrorCode::PolicyDenied,
                "a headless session needs a disposable Chromium profile; this runtime serves a \
                 durable profile in a visible browser",
            ));
        }
        self.headless_sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(session_id.clone());
        Ok(())
    }

    fn engine_feature_support(&self) -> Vec<crate::EngineFeatureSupport> {
        vec![crate::EngineFeatureSupport::for_engine(
            companion_protocol::BrowserEngine::Chromium,
        )]
    }

    async fn finalize_session(&self, session_id: &SessionId) -> Result<(), CommandError> {
        self.headless_sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(session_id);
        let mut retained = self.retained_profiles.lock().await;
        match retained.get(session_id).copied() {
            Some(true) => {
                let profile = self.config.profiles_dir.join(session_id.0.to_string());
                remove_disposable_profile_dir(&self.config.profiles_dir, session_id, &profile)
                    .await;
                retained.remove(session_id);
                Ok(())
            }
            Some(false) => Err(driver_error(
                ErrorCode::BrowserCommandFailed,
                "cannot dispose Chromium profile before process exit is confirmed",
            )),
            None => Ok(()),
        }
    }

    async fn launch(&self, session_id: &SessionId) -> Result<Arc<dyn BrowserWorker>, CommandError> {
        let profile_dir = self
            .durable_profile_dir
            .clone()
            .unwrap_or_else(|| self.config.profiles_dir.join(session_id.0.to_string()));
        let download_dir = session_download_dir(&self.config.downloads_dir, session_id);
        let shared_browser = self.durable_profile_dir.is_some();
        let disposable_profile = !shared_browser;
        let headless = self.config.headless
            || self
                .headless_sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains(session_id);
        let created_profile = if disposable_profile {
            tokio::fs::create_dir_all(&self.config.profiles_dir)
                .await
                .map_err(|error| driver_error(ErrorCode::BrowserLaunchFailed, error))?;
            match tokio::fs::create_dir(&profile_dir).await {
                Ok(()) => true,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    tokio::fs::create_dir_all(&profile_dir)
                        .await
                        .map_err(|error| driver_error(ErrorCode::BrowserLaunchFailed, error))?;
                    false
                }
                Err(error) => return Err(driver_error(ErrorCode::BrowserLaunchFailed, error)),
            }
        } else {
            tokio::fs::create_dir_all(&profile_dir)
                .await
                .map_err(|error| driver_error(ErrorCode::BrowserLaunchFailed, error))?;
            false
        };
        let setup = async {
            tokio::fs::create_dir_all(&download_dir)
                .await
                .map_err(|error| driver_error(ErrorCode::BrowserLaunchFailed, error))?;
            self.chromium_config(&profile_dir, headless)
        }
        .await;
        let config = match setup {
            Ok(config) => config,
            Err(error) => {
                if created_profile {
                    remove_disposable_profile_dir(
                        &self.config.profiles_dir,
                        session_id,
                        &profile_dir,
                    )
                    .await;
                }
                return Err(error);
            }
        };
        if shared_browser {
            if let Some(source) = chrome_native_messaging_hosts_dir() {
                link_native_messaging_hosts(&source, &profile_dir);
            }
        }
        let (mut browser, mut handler) = if shared_browser {
            let _attaching = self.shared_browser_attach.lock().await;
            attach_or_launch_shared_browser(&config, &profile_dir, self.config.headless).await?
        } else {
            match Browser::launch(config).await {
                Ok(launched) => launched,
                Err(error) => {
                    if created_profile {
                        remove_disposable_profile_dir(
                            &self.config.profiles_dir,
                            session_id,
                            &profile_dir,
                        )
                        .await;
                    }
                    return Err(driver_error(ErrorCode::BrowserLaunchFailed, error));
                }
            }
        };
        let worker_id = WorkerId::new();
        // Best-effort: launch proceeds even if the child PID cannot be read or
        // the registry file cannot be written. This backstops future runs, it
        // is not a launch precondition. A shared browser is a connection with
        // no child, so it is never registered for reaping.
        let pid_registry_path = browser
            .get_mut_child()
            .and_then(|child| child.as_mut_inner().id())
            .and_then(|pid| register_chrome_pid(&self.pid_registry_dir, &worker_id, pid));
        // Watch the CDP event stream: its end is the first observable moment
        // of a browser death (OOM kill, self-exit, external reaper). Log it
        // with the session/worker ids so "receiver is gone" stops being the
        // first symptom anyone sees.
        let handler_session = session_id.clone();
        let handler_worker = worker_id.clone();
        let handler_task = tokio::spawn(async move {
            let mut end_detail = "stream exhausted".to_owned();
            while let Some(event) = handler.next().await {
                if let Err(error) = event {
                    end_detail = format!("stream error: {error}");
                    break;
                }
            }
            tracing::info!(
                session_id = %handler_session.0,
                worker_id = %handler_worker.0,
                detail = %end_detail,
                "browser CDP event stream ended"
            );
        });

        if shared_browser && self.config.headless {
            let verified = bounded_cdp(browser.execute(GetInfoParams::default()), |_| {
                unverified_headless_browser()
            })
            .await
            .map(|response| {
                let command_line = Zeroizing::new(response.result.command_line);
                verified_headless_command_line(&command_line)
            });
            if !matches!(verified, Ok(true)) {
                // This is a connection-only handle. Leave the profile's Chrome
                // and every other session alone; never close or replace it.
                handler_task.abort();
                return Err(unverified_headless_browser());
            }
        }

        let destroyed_targets = Arc::new(Mutex::new(HashSet::new()));
        let extension_windows = self.extension_windows.clone().filter(|_| shared_browser);
        let destroyed_task = watch_targets(
            &browser,
            destroyed_targets.clone(),
            extension_windows.clone(),
        )
        .await;
        let behavioral_config = BehavioralConfig::default().sanitize();
        if disposable_profile {
            self.retained_profiles
                .lock()
                .await
                .insert(session_id.clone(), false);
        }
        Ok(Arc::new(ChromiumWorker {
            id: worker_id,
            profile_dir,
            profiles_root: self.config.profiles_dir.clone(),
            disposable_profile,
            retained_profiles: self.retained_profiles.clone(),
            created_profile,
            pid_registry_path,
            debug_ws_url: Some(browser.websocket_address().clone()),
            upload_roots: self.config.upload_roots.clone(),
            credentials: self.credentials.clone(),
            download_dir,
            upload_cache: Mutex::new(crate::upload::UploadCache::default()),
            session_id: session_id.clone(),
            artifacts: ArtifactStore::new(
                self.config.artifacts_dir.clone(),
                self.config.max_artifact_bytes,
                self.config.max_screenshot_dimension,
            ),
            max_screenshot_dimension: self.config.max_screenshot_dimension,
            max_js_result_bytes: self.config.max_js_result_bytes,
            max_js_timeout_ms: self.config.max_js_timeout_ms,
            browser: Mutex::new(Some(browser)),
            shared_browser,
            pages: Arc::new(Mutex::new(HashMap::new())),
            closed_targets: Arc::new(Mutex::new(HashSet::new())),
            target_gates: Arc::new(Mutex::new(HashMap::new())),
            creation_gate: Arc::new(Mutex::new(())),
            confirmed_closed: Arc::new(Mutex::new(HashSet::new())),
            shared_locales: Arc::new(Mutex::new(HashMap::new())),
            destroyed_targets,
            destroyed_task: Mutex::new(destroyed_task),
            network_trackers: Arc::new(Mutex::new(HashMap::new())),
            page_health: Arc::default(),
            har_recorders: Arc::new(Mutex::new(HashMap::new())),
            har_tasks: Arc::new(Mutex::new(HashMap::new())),
            pending_dialogs: Arc::new(Mutex::new(HashMap::new())),
            dialog_tasks: Arc::new(Mutex::new(HashMap::new())),
            http_state: Mutex::new(HttpBridgeState::default()),
            handler_task: Mutex::new(Some(handler_task)),
            fingerprint: Mutex::new(self.fingerprint.clone()),
            fingerprint_enabled: AtomicBool::new(self.fingerprint.enabled),
            fingerprint_plan: Mutex::new(None),
            humanization_enabled: AtomicBool::new(false),
            extension_windows,
            extension_windows_enabled: AtomicBool::new(false),
            page_errors_enabled: AtomicBool::new(false),
            typing_simulator: TypingSimulator::new(behavioral_config.typing),
            mouse_simulator: BezierMouseSimulator::new(behavioral_config.mouse),
            session_jitter: behavioral_config.session_jitter,
            session_random: Mutex::new(SessionRandom::new(generate_session_seed())),
            headless,
            input_gate: Mutex::new(()),
        }))
    }
}

/// Shared, machine-wide directory Chromium PID registrations live in when a
/// caller does not provide an explicit one (`ChromiumWorkerFactory::new`).
fn default_pid_registry_dir() -> PathBuf {
    std::env::temp_dir().join("bobby-browser-chromium-workers")
}

/// Records `pid` as the Chrome process backing `worker_id`, so a later process
/// can recognize and reap it if this one never calls `close`/`terminate`.
/// Returns `None` on any I/O failure: recording never blocks a launch.
fn register_chrome_pid(registry_dir: &Path, worker_id: &WorkerId, pid: u32) -> Option<PathBuf> {
    process_registry::register_pid(registry_dir, &worker_id.0.to_string(), pid)
}

fn unregister_chrome_pid(path: &Path) {
    process_registry::unregister_pid(path);
}

static ORPHAN_REAP_ONCE: Once = Once::new();

/// Runs `reap_orphaned_chrome_processes` at most once per process. The registry
/// directory is shared by every worker this process launches, so sweeping it
/// again risks mistaking a live sibling worker for an orphan.
fn reap_orphaned_chrome_processes_once(registry_dir: &Path) {
    let registry_dir = registry_dir.to_path_buf();
    ORPHAN_REAP_ONCE.call_once(|| reap_orphaned_chrome_processes(&registry_dir));
}

/// Chrome-specific entry point into `process_registry::reap_orphaned_processes`.
/// Every registry entry is verified to be a Chrome/Chromium process before it is
/// killed, so a PID reused by an unrelated process is never touched.
fn reap_orphaned_chrome_processes(registry_dir: &Path) {
    process_registry::reap_orphaned_processes(
        registry_dir,
        is_running_chrome_process,
        process_registry::kill_process,
    );
}

/// Matches on a "chrom" substring rather than an exact name since the
/// Chrome/Chromium binary name varies by platform and channel
/// (`google-chrome-stable`, `Google Chrome`, `chromium`, ...).
fn is_running_chrome_process(pid: u32) -> bool {
    process_registry::process_command_name(pid).is_some_and(|name| name.contains("chrom"))
}

async fn remove_disposable_profile_dir(
    profiles_root: &Path,
    session_id: &SessionId,
    profile_dir: &Path,
) {
    let expected = profiles_root.join(session_id.0.to_string());
    if profile_dir != expected {
        tracing::warn!(
            session_id = %session_id.0,
            "refusing to remove profile directory outside disposable session path"
        );
        return;
    }
    let Ok(meta) = tokio::fs::symlink_metadata(profile_dir).await else {
        return;
    };
    if !meta.file_type().is_dir() {
        return;
    }
    if let Err(first_err) = tokio::fs::remove_dir_all(profile_dir).await {
        tokio::time::sleep(Duration::from_millis(50)).await;
        if let Err(second_err) = tokio::fs::remove_dir_all(profile_dir).await {
            tracing::warn!(
                session_id = %session_id.0,
                first_error = %first_err,
                error = %second_err,
                "failed to remove disposable Chromium profile directory"
            );
        }
    }
}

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
    async fn shutdown(&self, remove_profile: bool) -> Result<(), CommandError> {
        let pages: Vec<Page> = self
            .pages
            .lock()
            .await
            .drain()
            .map(|(_, page)| page)
            .collect();
        self.network_trackers.lock().await.clear();
        self.page_health.clear();
        self.shared_locales.lock().await.clear();
        for (_, task) in self.har_tasks.lock().await.drain() {
            task.abort();
        }
        for (_, task) in self.dialog_tasks.lock().await.drain() {
            task.abort();
        }
        self.har_recorders.lock().await.clear();
        self.pending_dialogs.lock().await.clear();
        let result = {
            // Serialize close/terminate and retain ownership if reaping fails.
            let mut owned = self.browser.lock().await;
            let result = match owned.as_mut() {
                // Other sessions keep using the browser: close only this
                // session's pages, then drop the connection.
                Some(_) if self.shared_browser => {
                    close_session_pages(pages).await;
                    Ok(())
                }
                Some(browser) => shutdown_browser(browser).await,
                None => Ok(()),
            };
            if result.is_ok() {
                owned.take();
            }
            result
        };
        // Cleanup must also run when graceful close or child reaping failed.
        if let Some(task) = self.handler_task.lock().await.take() {
            task.abort();
        }
        if let Some(task) = self.destroyed_task.lock().await.take() {
            task.abort();
        }
        if result.is_ok() {
            self.upload_cache.lock().await.clear();
            if let Some(path) = &self.pid_registry_path {
                unregister_chrome_pid(path);
            }
            if self.disposable_profile && !self.shared_browser {
                self.retained_profiles
                    .lock()
                    .await
                    .insert(self.session_id.clone(), true);
            }
            if remove_profile && self.disposable_profile && !self.shared_browser {
                remove_disposable_profile_dir(
                    &self.profiles_root,
                    &self.session_id,
                    &self.profile_dir,
                )
                .await;
                if tokio::fs::try_exists(&self.profile_dir)
                    .await
                    .unwrap_or(true)
                {
                    return Err(driver_error(
                        ErrorCode::BrowserCommandFailed,
                        "failed to remove disposable Chromium profile",
                    ));
                }
                self.retained_profiles.lock().await.remove(&self.session_id);
            }
        }
        result
    }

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

    /// Lazily attaches the per-page HAR collector: three CDP network event
    /// streams merged into the page's bounded recorder, keyed by request id.
    async fn ensure_har_collector(
        &self,
        page_id: &PageId,
    ) -> Result<(Arc<crate::HarRecorder>, bool), CommandError> {
        let page = self.page_handle(page_id).await?;
        self.install_har_collector(page_id, page, None).await
    }

    /// Returns whether this call attached the collector fresh (spawned a new
    /// listener task) as opposed to reusing one already live for the page.
    async fn install_har_collector(
        &self,
        page_id: &PageId,
        page: Page,
        recovered_recorder: Option<Arc<crate::HarRecorder>>,
    ) -> Result<(Arc<crate::HarRecorder>, bool), CommandError> {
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
                    return Ok((recorder.clone(), false));
                }
            }
        }
        let recorder = recovered_recorder
            .or_else(|| recorders.remove(page_id))
            .unwrap_or_else(|| Arc::new(crate::HarRecorder::default()));
        if let Some(task) = tasks.remove(page_id) {
            task.abort();
        }
        let task_recorder = recorder.clone();
        let task = tokio::spawn(async move {
            use chromiumoxide::cdp::browser_protocol::network::{
                EventLoadingFailed, EventLoadingFinished, EventRequestWillBeSent,
                EventResponseReceived,
            };
            let Ok(mut will_send) = page.event_listener::<EventRequestWillBeSent>().await else {
                return;
            };
            let Ok(mut responses) = page.event_listener::<EventResponseReceived>().await else {
                return;
            };
            let Ok(mut finished) = page.event_listener::<EventLoadingFinished>().await else {
                return;
            };
            let Ok(mut failed) = page.event_listener::<EventLoadingFailed>().await else {
                return;
            };
            let mut pending: HashMap<String, (crate::HarEntry, f64)> = HashMap::new();
            let mut pending_limit_reported = false;
            loop {
                tokio::select! {
                    event = will_send.next() => {
                        let Some(event) = event else { break };
                        let id = event.request_id.inner().to_owned();
                        let started_monotonic_ms = *event.timestamp.inner() * 1000.0;
                        if let (Some(response), Some((mut redirected, redirect_started_ms))) =
                            (event.redirect_response.as_ref(), pending.remove(&id))
                        {
                            redirected.elapsed_ms = (redirect_started_ms.is_finite()
                                && started_monotonic_ms.is_finite())
                            .then(|| (started_monotonic_ms - redirect_started_ms).max(0.0));
                            redirected.status = u16::try_from(response.status).ok();
                            redirected.status_text = Some(response.status_text.clone());
                            redirected.redirect_url = Some(event.request.url.clone());
                            redirected.transfer_bytes =
                                Some(response.encoded_data_length.max(0.0) as u64);
                            redirected.mime_type = Some(response.mime_type.clone());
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
                        pending.insert(
                            id,
                            (
                                crate::HarEntry {
                                    url: event.request.url.clone(),
                                    method: event.request.method.clone(),
                                    status: None,
                                    status_text: None,
                                    redirect_url: None,
                                    started_unix_ms: *event.wall_time.inner() * 1000.0,
                                    elapsed_ms: None,
                                    transfer_bytes: None,
                                    mime_type: None,
                                    error_text: None,
                                },
                                started_monotonic_ms,
                            ),
                        );
                    }
                    event = responses.next() => {
                        let Some(event) = event else { break };
                        let id = event.request_id.inner().to_owned();
                        if let Some((entry, _)) = pending.get_mut(&id) {
                            entry.status = Some(event.response.status as u16);
                            entry.status_text = Some(event.response.status_text.clone());
                            entry.mime_type = Some(event.response.mime_type.clone());
                        }
                    }
                    event = finished.next() => {
                        let Some(event) = event else { break };
                        let id = event.request_id.inner().to_owned();
                        if let Some((mut entry, started_monotonic_ms)) = pending.remove(&id) {
                            let finished_monotonic_ms = *event.timestamp.inner() * 1000.0;
                            entry.elapsed_ms = (started_monotonic_ms.is_finite()
                                && finished_monotonic_ms.is_finite())
                            .then(|| (finished_monotonic_ms - started_monotonic_ms).max(0.0));
                            entry.transfer_bytes = Some(event.encoded_data_length as u64);
                            task_recorder.record(entry).await;
                        }
                    }
                    event = failed.next() => {
                        let Some(event) = event else { break };
                        let id = event.request_id.inner().to_owned();
                        if let Some((mut entry, started_monotonic_ms)) = pending.remove(&id) {
                            let failed_monotonic_ms = *event.timestamp.inner() * 1000.0;
                            entry.elapsed_ms = (started_monotonic_ms.is_finite()
                                && failed_monotonic_ms.is_finite())
                            .then(|| (failed_monotonic_ms - started_monotonic_ms).max(0.0));
                            entry.error_text = Some(event.error_text.clone());
                            task_recorder.record(entry).await;
                        }
                    }
                }
            }
        });
        recorders.insert(page_id.clone(), recorder.clone());
        tasks.insert(page_id.clone(), task);
        Ok((recorder, true))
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

    /// Feed this page's health record from its console, exception and network events.
    /// Console and exception events flow only while the session records page
    /// errors (see `set_runtime_events`); network problems always do.
    async fn watch_page_health(&self, page_id: &PageId, page: &Page) {
        use chromiumoxide::cdp::browser_protocol::network::{
            EventLoadingFailed, EventRequestWillBeSent, EventResponseReceived,
        };
        use chromiumoxide::cdp::js_protocol::runtime::{
            ConsoleApiCalledType, EventConsoleApiCalled, EventExceptionThrown,
        };
        use types::PageHealthKind;
        let (
            Ok(mut console),
            Ok(mut exceptions),
            Ok(mut requests),
            Ok(mut responses),
            Ok(mut failures),
        ) = (
            page.event_listener::<EventConsoleApiCalled>().await,
            page.event_listener::<EventExceptionThrown>().await,
            page.event_listener::<EventRequestWillBeSent>().await,
            page.event_listener::<EventResponseReceived>().await,
            page.event_listener::<EventLoadingFailed>().await,
        )
        else {
            return;
        };
        let logs = Arc::downgrade(&self.page_health);
        let key = page_id.clone();
        let task = tokio::spawn(async move {
            let mut urls: HashMap<String, String> = HashMap::new();
            loop {
                let (kind, message, source) = tokio::select! {
                    Some(event) = console.next() => {
                        if !matches!(event.r#type, ConsoleApiCalledType::Error | ConsoleApiCalledType::Assert) {
                            continue;
                        }
                        let message = event.args.iter().map(|arg| match &arg.value {
                            Some(serde_json::Value::String(text)) => text.clone(),
                            Some(value) => value.to_string(),
                            None => arg.description.as_deref().and_then(|text| text.lines().next()).unwrap_or_default().to_owned(),
                        }).collect::<Vec<_>>().join(" ");
                        let source = event.stack_trace.as_ref()
                            .and_then(|trace| trace.call_frames.first())
                            .map(|frame| format!("{}:{}", frame.url, frame.line_number + 1));
                        (PageHealthKind::ConsoleError, message, source)
                    }
                    Some(event) = exceptions.next() => {
                        let details = &event.exception_details;
                        let message = details.exception.as_ref()
                            .and_then(|exception| exception.description.as_deref())
                            .and_then(|text| text.lines().next())
                            .map_or_else(|| details.text.clone(), str::to_owned);
                        let source = details.url.as_ref().map(|url| format!("{url}:{}", details.line_number + 1));
                        (PageHealthKind::Exception, message, source)
                    }
                    Some(event) = requests.next() => {
                        if urls.len() >= 1024 {
                            urls.clear();
                        }
                        urls.insert(event.request_id.inner().to_owned(), event.request.url.clone());
                        continue;
                    }
                    Some(event) = responses.next() => {
                        urls.remove(event.request_id.inner());
                        if event.response.status < 400 {
                            continue;
                        }
                        let message = format!("HTTP {} {}", event.response.status, event.response.status_text);
                        (PageHealthKind::HttpError, message, Some(event.response.url.clone()))
                    }
                    Some(event) = failures.next() => {
                        let url = urls.remove(event.request_id.inner());
                        if event.canceled == Some(true) {
                            continue;
                        }
                        (PageHealthKind::RequestFailed, event.error_text.clone(), url)
                    }
                    else => break,
                };
                let Some(logs) = logs.upgrade() else { break };
                logs.record(&key, kind, &message, source.as_deref());
            }
        });
        self.page_health.watch(page_id.clone(), task.abort_handle());
    }

    /// Spawn a background task that records this page's JavaScript dialogs
    /// as they open, so a dialog already open by the time `dialog` is
    /// called is not missed (see `pending_dialogs`). Best-effort: if the
    /// page cannot hand out a dialog listener, no task is spawned and
    /// `handle_dialog` falls back to its own future-event wait.
    async fn install_dialog_listener(&self, page_id: &PageId, page: &Page) {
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

fn ensure_automatic_download_modifier_support(
    modifiers: &[types::ClickModifier],
) -> Result<(), CommandError> {
    if modifiers.is_empty() {
        return Ok(());
    }
    Err(CommandError {
        code: ErrorCode::InvalidRequest,
        message: "click modifiers are not supported by automatic download capture".into(),
        layer: ErrorLayer::Driver,
        retryable: false,
    })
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
    ) -> Result<(), CommandError> {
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
        let _digests = crate::upload::content_digests(&resolved_uploads.paths)?;
        upload_cache.commit(resolved_uploads);
        prepared
            .resolved
            .set_files(&prepared.page, path_strings)
            .await?;
        Ok(())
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

    async fn network_log(
        &self,
        page_id: &PageId,
        command: &types::NetworkLogCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        let page = self.page_handle(page_id).await?;
        let (recorder, attached_fresh) = self.ensure_har_collector(page_id).await?;
        let entries = recorder.take(command.clear).await;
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
        if attached_fresh {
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
        let page = self.page_handle(page_id).await?;
        if is_extension_page(&page).await {
            return Err(extension_page_refusal(&page, "download files from").await);
        }
        let browser = self.browser_handle().await?;
        let _front = self.bring_page_to_front(&page).await;
        let resolved = self
            .resolve_target(page_id, &page, &command.selector, command.target.as_ref())
            .await?;
        let mut frames = bounded_cmd(page_frames(&page, &browser)).await?;
        let behavior = SetDownloadBehaviorParams::builder()
            .behavior(SetDownloadBehaviorBehavior::AllowAndName)
            .download_path(self.download_dir.to_string_lossy())
            .events_enabled(true)
            .build()
            .map_err(|error| driver_error(ErrorCode::BrowserCommandFailed, error))?;
        bounded_cdp(browser.execute(behavior), command_failed).await?;
        // Browser-level events include downloads that start in a newly opened tab
        // before a CDP session attaches to it.
        let mut popups = bounded_cdp(
            browser.event_listener::<EventTargetCreated>(),
            command_failed,
        )
        .await?;
        let mut begins = bounded_cdp(
            browser.event_listener::<EventDownloadWillBegin>(),
            command_failed,
        )
        .await?;
        let mut progress = bounded_cdp(
            browser.event_listener::<EventDownloadProgress>(),
            command_failed,
        )
        .await?;
        let (begin, completed) =
            tokio::time::timeout(Duration::from_millis(command.timeout_ms), async {
                press(&page, &resolved).await?;
                let begin = loop {
                    tokio::select! {
                        biased;
                        created = popups.next() => {
                            let popup = &created.ok_or_else(|| {
                                driver_error(ErrorCode::BrowserCommandFailed, "target event stream closed")
                            })?.target_info;
                            if popup.r#type == "page"
                                && (popup.opener_id.as_ref() == Some(page.target_id())
                                    || popup.opener_frame_id.as_ref().is_some_and(|id| frames.contains(id)))
                            {
                                frames.insert(FrameId::new(popup.target_id.inner().clone()));
                            }
                        }
                        begin = begins.next() => {
                            let begin = begin.ok_or_else(|| {
                                driver_error(ErrorCode::BrowserCommandFailed, "download event stream closed")
                            })?;
                            if frames.contains(&begin.frame_id) {
                                break begin;
                            }
                        }
                    }
                };
                loop {
                    let event = progress.next().await.ok_or_else(|| {
                        driver_error(ErrorCode::BrowserCommandFailed, "download progress stream closed")
                    })?;
                    if event.guid != begin.guid {
                        continue;
                    }
                    match event.state {
                        DownloadProgressState::Completed => return Ok((begin, event)),
                        DownloadProgressState::Canceled => {
                            return Err(driver_error(
                                ErrorCode::BrowserCommandFailed,
                                "download was canceled",
                            ));
                        }
                        DownloadProgressState::InProgress => {}
                    }
                }
            })
            .await
            .map_err(|_| timeout_error(command.timeout_ms))??;

        uuid::Uuid::parse_str(&begin.guid)
            .map_err(|_| driver_error(ErrorCode::BrowserCommandFailed, "invalid download GUID"))?;
        let filename = begin.suggested_filename.clone();
        let name = Path::new(&filename)
            .file_name()
            .filter(|name| *name == filename.as_str())
            .ok_or_else(|| {
                driver_error(ErrorCode::BrowserCommandFailed, "invalid download filename")
            })?;
        // With AllowAndName, even Chrome versions that omit filePath can identify
        // the exact file by GUID. On shared Chrome, filePath may name another
        // session's directory if it configured the browser between commands.
        let source = completed
            .file_path
            .as_ref()
            .map(PathBuf::from)
            .unwrap_or_else(|| self.download_dir.join(&begin.guid));
        if source
            .file_name()
            .is_none_or(|name| name != begin.guid.as_str())
        {
            return Err(driver_error(
                ErrorCode::BrowserCommandFailed,
                "completed download path does not match its GUID",
            ));
        }
        let directory = self.download_dir.join(format!("download-{}", begin.guid));
        tokio::fs::create_dir(&directory)
            .await
            .map_err(|error| driver_error(ErrorCode::BrowserCommandFailed, error))?;
        let path = directory.join(name);
        tokio::fs::rename(source, &path)
            .await
            .map_err(|error| driver_error(ErrorCode::BrowserCommandFailed, error))?;
        let bytes = tokio::fs::read(&path)
            .await
            .map_err(|error| driver_error(ErrorCode::BrowserCommandFailed, error))?;
        Ok(vec![
            Evidence::Download {
                filename,
                path: path.to_string_lossy().into_owned(),
                bytes: bytes.len() as u64,
                sha256: hex::encode(Sha256::digest(&bytes)),
                saved_to: path
                    .strip_prefix(&self.download_dir)
                    .ok()
                    .map(|relative| relative.to_string_lossy().into_owned()),
            },
            resolved.evidence,
        ])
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

impl crate::WaitProvider for ChromiumWorker {
    fn observer<'a>(&'a self, page_id: &'a PageId) -> Box<dyn crate::wait::WaitObserver + 'a> {
        Box::new(ChromiumWaitObserver {
            worker: self,
            page_id,
        })
    }
}

struct ChromiumWaitObserver<'a> {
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

struct ChromiumWaitDom<'a> {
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
fn is_missing_css_node(error: &CommandError) -> bool {
    error.code == ErrorCode::BrowserCommandFailed
        && (error.message.contains("Could not find node with given id")
            || error
                .message
                .contains("Node with given id does not belong to the document"))
}

fn element_wait_missing_observation(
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

fn wait_should_retry_replaced_context(error: &CommandError) -> bool {
    if error.code != ErrorCode::BrowserCommandFailed {
        return false;
    }
    let message = error.message.to_ascii_lowercase();
    message.contains("cannot find context with specified id")
        || message.contains("execution context was destroyed")
}

fn is_page_scoped_css(css: &str) -> bool {
    matches!(css.to_ascii_lowercase().as_str(), "body" | "html" | ":root")
}

fn is_document_body_inspect(command: &InspectCommand) -> bool {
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

#[cfg(test)]
mod tests {
    use super::bound_observed;

    #[cfg(unix)]
    #[tokio::test]
    async fn headless_profile_conflicts_refuse_before_launch_or_notification() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let root = tempfile::tempdir().unwrap();
        let launcher = root.path().join("chrome-launcher");
        std::fs::write(&launcher, "#!/bin/sh\n: > \"$0.invoked\"\n").unwrap();
        std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o755)).unwrap();
        let config = super::ChromiumConfig::builder()
            .chrome_executable(&launcher)
            .build()
            .unwrap();
        let mut host = [0_u8; 256];
        assert_eq!(
            unsafe { libc::gethostname(host.as_mut_ptr().cast(), host.len()) },
            0
        );
        let host = std::ffi::CStr::from_bytes_until_nul(&host)
            .unwrap()
            .to_str()
            .unwrap();
        let live = format!("{host}-{}", std::process::id());
        let remote = format!("remote-{host}-{}", std::process::id());
        for (index, (marker, owner)) in [
            ("SingletonLock", live.as_str()),
            ("SingletonLock", remote.as_str()),
            ("SingletonLock", "malformed-owner"),
            ("SingletonSocket", "missing-socket"),
            ("SingletonCookie", "missing-cookie"),
            ("lockfile", "unknown-owner"),
        ]
        .into_iter()
        .enumerate()
        {
            let profile = root.path().join(format!("profile-{index}"));
            std::fs::create_dir(&profile).unwrap();
            let marker_path = profile.join(marker);
            symlink(owner, &marker_path).unwrap();
            let socket_path = root.path().join(format!("owner-{index}.sock"));
            let socket = tokio::net::UnixListener::bind(&socket_path).unwrap();
            if marker == "SingletonLock" {
                symlink(&socket_path, profile.join("SingletonSocket")).unwrap();
            }
            let result = tokio::time::timeout(
                std::time::Duration::from_millis(250),
                super::attach_or_launch_shared_browser(&config, &profile, true),
            )
            .await
            .expect("profile conflict must fail before Chrome launch");
            let error = match result {
                Ok(_) => panic!("unverified profile owner was accepted"),
                Err(error) => error,
            };
            assert_eq!(error.code, types::ErrorCode::BrowserLaunchFailed);
            assert!(error.message.contains("profile owner"));
            assert!(!launcher.with_extension("invoked").exists());
            assert_eq!(
                std::fs::read_link(marker_path).unwrap(),
                std::path::Path::new(owner)
            );
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(25), socket.accept())
                    .await
                    .is_err(),
                "profile owner received a notification"
            );
        }
    }

    #[derive(Clone, Default)]
    struct TraceCapture(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for TraceCapture {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    async fn assert_headless_profile_reuse_refused(arguments: Option<&str>, malformed: bool) {
        use crate::WorkerFactory;
        use futures::{SinkExt, StreamExt};
        use serde_json::{json, Value};
        use std::sync::{Arc, Mutex};
        use tokio_tungstenite::tungstenite::Message;
        use tracing::instrument::WithSubscriber;

        let root = tempfile::tempdir().unwrap();
        let program = root.path().join("Chrome With Spaces");
        std::fs::write(&program, "test executable identity; never launched").unwrap();
        let command_line = arguments
            .map(|arguments| format!("{} {arguments}", program.display()))
            .unwrap_or_default();
        let logs = TraceCapture::default();
        let writer = logs.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        let _trace = tracing::subscriber::set_default(subscriber);
        let profile = root.path().join("profile");
        std::fs::create_dir_all(&profile).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        std::fs::write(
            profile.join("DevToolsActivePort"),
            format!("{port}\n/devtools/browser/test-headed\n"),
        )
        .unwrap();
        let methods = Arc::new(Mutex::new(Vec::new()));
        let observed = methods.clone();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            while let Some(Ok(Message::Text(text))) = socket.next().await {
                let request: Value = serde_json::from_str(&text).unwrap();
                let method = request["method"].as_str().unwrap().to_string();
                observed.lock().unwrap().push(method.clone());
                if method == "SystemInfo.getInfo" && malformed {
                    socket
                        .send(Message::Text(
                            format!(
                                "{{\"id\":{},\"result\":{{\"commandLine\":\"private-canary\"",
                                request["id"]
                            )
                            .into(),
                        ))
                        .await
                        .unwrap();
                    continue;
                }
                let result = match method.as_str() {
                    "SystemInfo.getInfo" => json!({
                        "gpu": {"devices": [], "driverBugWorkarounds": [], "videoDecoding": [], "videoEncoding": []},
                        "modelName": "", "modelVersion": "",
                        "commandLine": command_line
                    }),
                    "Target.getBrowserContexts" => json!({"browserContextIds": []}),
                    "Target.getTargets" => json!({"targetInfos": []}),
                    _ => json!({}),
                };
                socket
                    .send(Message::Text(
                        json!({"id": request["id"], "result": result})
                            .to_string()
                            .into(),
                    ))
                    .await
                    .unwrap();
            }
        }.with_subscriber(tracing::subscriber::NoSubscriber::default()));
        let config = config::BrowserConfig {
            executable: Some(program),
            profiles_dir: root.path().join("profiles"),
            artifacts_dir: root.path().join("artifacts"),
            downloads_dir: root.path().join("downloads"),
            headless: true,
            ..Default::default()
        };
        let factory =
            super::ChromiumWorkerFactory::with_pid_registry_dir(config, root.path().join("pids"))
                .with_durable_profile_dir(profile.clone());
        let result = factory.launch(&types::SessionId::new()).await;
        server.abort();
        let error = match result {
            Ok(_) => panic!("headless profile reuse accepted a headed browser"),
            Err(error) => error,
        };
        assert_eq!(error.code, types::ErrorCode::BrowserLaunchFailed);
        assert!(error.message.contains("headless"));
        assert!(!error.message.contains("private-canary"));
        let methods = methods.lock().unwrap();
        assert!(methods.iter().any(|method| method == "SystemInfo.getInfo"));
        assert!(!methods
            .iter()
            .any(|method| method == "Target.createTarget" || method == "Browser.close"));
        assert!(profile.join("DevToolsActivePort").exists());
        let captured = logs.0.lock().unwrap();
        let trace = String::from_utf8_lossy(&captured);
        let expected_marker = if malformed {
            "Failed to parse browser process metadata response"
        } else {
            "Received browser process metadata response"
        };
        assert!(
            trace.contains(expected_marker),
            "metadata trace was not captured"
        );
        assert!(!trace.contains("private-canary"));
        if std::env::var_os("BOBBY_TEST_METADATA_LOG_BRIDGE").is_some() {
            assert!(
                trace.contains("tungstenite::"),
                "transport log bridge was not captured"
            );
        }
    }

    #[test]
    fn headless_profile_metadata_privacy_covers_the_log_bridge() {
        if std::env::var_os("BOBBY_TEST_METADATA_LOG_BRIDGE").is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "chromium::tests::headless_profile_metadata_privacy_covers_the_log_bridge",
                    "--nocapture",
                ])
                .env("BOBBY_TEST_METADATA_LOG_BRIDGE", "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_writer(std::io::sink)
            .try_init()
            .unwrap();
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                assert_headless_profile_reuse_refused(
                    Some("--profile-label=private-canary"),
                    false,
                )
                .await;
                assert_headless_profile_reuse_refused(None, true).await;
            });
    }

    #[tokio::test]
    async fn headless_profile_reuse_rejects_a_headed_browser_before_opening_a_page() {
        assert_headless_profile_reuse_refused(
            Some("--user-agent=\"HeadlessChrome --headless\" --profile-label=private-canary"),
            false,
        )
        .await;
    }

    #[tokio::test]
    async fn headless_profile_reuse_rejects_unsupported_browser_metadata() {
        assert_headless_profile_reuse_refused(None, false).await;
    }

    #[tokio::test]
    async fn headless_profile_reuse_redacts_malformed_browser_metadata() {
        assert_headless_profile_reuse_refused(None, true).await;
    }

    #[test]
    fn headless_verification_requires_an_unambiguous_leading_switch() {
        let root = tempfile::tempdir().unwrap();
        let program = root.path().join("Chrome With Spaces");
        std::fs::write(&program, "fixture").unwrap();
        for suffix in [
            "--headless",
            "--headless=new --user-data-dir=profile with spaces",
        ] {
            assert!(super::verified_headless_command_line(&format!(
                "{} {suffix}",
                program.display()
            )));
            assert!(super::verified_headless_command_line(&format!(
                "\"{}\" {suffix}",
                program.display()
            )));
        }
        for suffix in [
            "--user-agent=\"fake --headless\"",
            "--other=value --headless",
            "--headless=false",
            "--headless-extra",
            "--headless=old",
            "--headless\n--other",
        ] {
            assert!(!super::verified_headless_command_line(&format!(
                "{} {suffix}",
                program.display()
            )));
        }
        assert!(!super::verified_headless_command_line(""));
        assert!(!super::verified_headless_command_line(
            "\"unterminated --headless"
        ));
        let ambiguous = root.path().join("Chrome --headless executable");
        std::fs::write(root.path().join("Chrome"), "shorter executable prefix").unwrap();
        std::fs::write(&ambiguous, "fixture").unwrap();
        assert!(!super::verified_headless_command_line(&format!(
            "{} --other",
            ambiguous.display()
        )));
        assert!(!super::verified_headless_command_line(
            &ambiguous.display().to_string()
        ));
        assert!(!super::verified_headless_command_line(&format!(
            "{} about:blank",
            ambiguous.display()
        )));
    }

    #[test]
    fn managed_headless_launch_puts_its_existing_switch_first() {
        let config = super::ChromiumConfig::builder()
            .chrome_executable("chrome")
            .build()
            .unwrap();
        let mut expected = config.launch_args();
        let args = super::shared_chrome_launch_args(&config);
        assert_eq!(args.first().map(String::as_str), Some("--headless"));
        let mut actual = args;
        expected.sort();
        actual.sort();
        assert_eq!(actual, expected);
        let headed = super::ChromiumConfig::builder()
            .chrome_executable("chrome")
            .with_head()
            .build()
            .unwrap();
        let mut actual = super::shared_chrome_launch_args(&headed);
        let mut expected = headed.launch_args();
        actual.sort();
        expected.sort();
        assert_eq!(actual, expected);
    }

    #[cfg(unix)]
    #[test]
    fn durable_profile_resolves_chrome_native_messaging_manifests() {
        let source = tempfile::tempdir().unwrap();
        let profile = tempfile::tempdir().unwrap();
        std::fs::write(
            source.path().join("com.1password.1password.json"),
            r#"{"name":"com.1password.1password"}"#,
        )
        .unwrap();
        std::fs::write(
            source.path().join("com.other.host.json"),
            "{\"name\":\"other\"}",
        )
        .unwrap();
        let hosts = profile.path().join("NativeMessagingHosts");
        std::fs::create_dir_all(&hosts).unwrap();
        std::fs::write(hosts.join("com.other.host.json"), "{\"name\":\"kept\"}").unwrap();

        super::link_native_messaging_hosts(source.path(), profile.path());
        super::link_native_messaging_hosts(source.path(), profile.path());

        assert_eq!(
            std::fs::read_to_string(hosts.join("com.1password.1password.json")).unwrap(),
            r#"{"name":"com.1password.1password"}"#
        );
        assert_eq!(
            std::fs::read_to_string(hosts.join("com.other.host.json")).unwrap(),
            "{\"name\":\"kept\"}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn missing_native_messaging_source_leaves_profile_untouched() {
        let profile = tempfile::tempdir().unwrap();
        super::link_native_messaging_hosts(&profile.path().join("absent"), profile.path());
        assert!(!profile.path().join("NativeMessagingHosts").exists());
    }

    #[test]
    fn iframe_lookup_counts_only_owners_in_the_parent_document() {
        for name in [Some("Widget"), None] {
            for parent_name in [name, Some("Other")] {
                let mut nodes: Vec<types::AccessibilityNode> =
                    serde_json::from_value(serde_json::json!([
                        {"role":"Iframe","name":parent_name,"children":[
                            {"role":"Iframe","name":name,"children":[
                                {"role":"button","name":"Nested"}
                            ]}
                        ]},
                        {"role":"Iframe","name":name,"children":[
                            {"role":"button","name":"Sibling"}
                        ]}
                    ]))
                    .unwrap();
                let occurrence = usize::from(parent_name == name);
                let owner = super::find_iframe_node(&mut nodes, name, occurrence).unwrap();
                assert_eq!(
                    owner.children[0].name.as_deref(),
                    Some("Sibling"),
                    "a child document changed its parent's frame ordinals"
                );
            }
        }
    }

    #[test]
    fn only_a_durable_profile_runs_its_installed_extensions() {
        use super::ChromiumWorkerFactory;
        let config = config::BrowserConfig {
            executable: Some("/usr/bin/true".into()),
            ..config::BrowserConfig::default()
        };
        let dir = std::path::Path::new("/profiles/p");
        let args = |factory: ChromiumWorkerFactory| {
            factory.chromium_config(dir, true).unwrap().launch_args()
        };
        let registry = tempfile::tempdir().unwrap();
        let disposable =
            ChromiumWorkerFactory::with_pid_registry_dir(config.clone(), registry.path().into());
        assert!(args(disposable.clone()).contains(&"--disable-extensions".to_string()));
        let durable = disposable.with_durable_profile("p".into());
        assert!(!args(durable).contains(&"--disable-extensions".to_string()));
    }

    #[test]
    fn only_an_opted_out_durable_profile_launches_without_keychain_mocking() {
        use super::ChromiumWorkerFactory;
        let config = config::BrowserConfig {
            executable: Some("/usr/bin/true".into()),
            ..config::BrowserConfig::default()
        };
        let dir = std::path::Path::new("/profiles/p");
        // The arguments the shared-profile launcher passes to Chrome.
        let args = |factory: &ChromiumWorkerFactory| {
            super::shared_chrome_launch_args(&factory.chromium_config(dir, true).unwrap())
        };
        let mocked = |args: &[String]| {
            args.contains(&"--use-mock-keychain".to_string())
                && args.contains(&"--password-store=basic".to_string())
        };
        let registry = tempfile::tempdir().unwrap();
        let disposable =
            ChromiumWorkerFactory::with_pid_registry_dir(config, registry.path().into());
        let durable = disposable.clone().with_durable_profile_dir(dir.into());
        assert!(mocked(&args(&durable)), "{:?}", args(&durable));
        let system = durable.with_system_keychain(true);
        let system_args = args(&system);
        assert!(
            !system_args
                .iter()
                .any(|arg| arg == "--use-mock-keychain" || arg.starts_with("--password-store")),
            "{system_args:?}"
        );
        let disposable = disposable.with_system_keychain(true);
        assert!(mocked(&args(&disposable)), "{:?}", args(&disposable));
    }

    #[test]
    fn only_a_headless_launch_skips_the_startup_window() {
        use super::ChromiumWorkerFactory;
        let args = |headless: bool| {
            let config = config::BrowserConfig {
                executable: Some("/usr/bin/true".into()),
                headless,
                ..config::BrowserConfig::default()
            };
            let registry = tempfile::tempdir().unwrap();
            ChromiumWorkerFactory::with_pid_registry_dir(config, registry.path().into())
                .chromium_config(std::path::Path::new("/profiles/p"), headless)
                .unwrap()
                .launch_args()
        };
        let flag = "--no-startup-window".to_string();
        assert!(args(true).contains(&flag), "{:?}", args(true));
        assert!(!args(false).contains(&flag), "{:?}", args(false));
    }

    #[test]
    fn the_automation_flag_launches_without_its_warning_bar() {
        use super::ChromiumWorkerFactory;
        let config = config::BrowserConfig {
            executable: Some("/usr/bin/true".into()),
            ..config::BrowserConfig::default()
        };
        let registry = tempfile::tempdir().unwrap();
        let args = ChromiumWorkerFactory::with_pid_registry_dir(config, registry.path().into())
            .chromium_config(std::path::Path::new("/profiles/p"), true)
            .unwrap()
            .launch_args();
        assert!(args.contains(&"--disable-blink-features=AutomationControlled".to_string()));
        assert!(!args.contains(&"--enable-automation".to_string()));
        assert!(args.contains(&"--test-type".to_string()), "{args:?}");
    }

    #[test]
    fn shared_memory_moves_to_disk_only_when_dev_shm_is_small() {
        use super::shared_memory_needs_disk;
        assert!(shared_memory_needs_disk(None));
        assert!(shared_memory_needs_disk(Some(64 << 20)));
        assert!(!shared_memory_needs_disk(Some(8 << 30)));
    }

    #[test]
    fn the_shared_memory_switch_reaches_chrome_with_two_dashes() {
        let args = super::ChromiumConfig::builder()
            .chrome_executable("chrome")
            .arg(super::SHARED_MEMORY_ON_DISK)
            .build()
            .unwrap()
            .launch_args();
        assert!(
            args.contains(&"--disable-dev-shm-usage".to_string()),
            "{args:?}"
        );
    }

    #[test]
    fn only_a_page_not_known_visible_is_brought_to_front() {
        use super::needs_bring_to_front;
        assert!(!needs_bring_to_front(Some("visible")));
        assert!(needs_bring_to_front(Some("hidden")));
        assert!(needs_bring_to_front(None));
    }

    /// A wait observation is truncated on a character boundary.
    ///
    /// Byte-index truncation panics inside a multi-byte codepoint, which is
    /// how extraction used to die on any non-ASCII page.
    #[test]
    fn a_wait_observation_is_bounded_on_a_character_boundary() {
        let ascii = "a".repeat(types::MAX_WAIT_OBSERVED_CHARS + 50);
        assert_eq!(
            bound_observed(&ascii).chars().count(),
            types::MAX_WAIT_OBSERVED_CHARS
        );

        // Every char is 3 bytes, so a byte-index cut would land mid-codepoint.
        let multibyte = "\u{6f22}".repeat(types::MAX_WAIT_OBSERVED_CHARS + 50);
        let bounded = bound_observed(&multibyte);
        assert_eq!(bounded.chars().count(), types::MAX_WAIT_OBSERVED_CHARS);
        assert!(multibyte.starts_with(&bounded));

        let short = "https://example.com/order/confirmed";
        assert_eq!(bound_observed(short), short);
    }

    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::sync::Arc;

    use super::{
        clamp_js_timeout_ms, click_dispatch_phase_for_step, compact_ax_tree,
        driver_error_is_retryable, element_wait_missing_observation,
        ensure_automatic_download_modifier_support, iframe_hop_ordinal, is_document_body_inspect,
        is_missing_css_node, should_retry_click_target_detach,
        should_retry_plain_click_target_drift, should_retry_transient_click_loss,
        snapshot_iframe_owners, text_matches, validate_clip, wait_should_retry_replaced_context,
        ChromiumWorker, ClickDispatchPhase, HttpBridgeState,
    };
    use types::{
        ClickModifier, CommandError, ErrorCode, ErrorLayer, InspectCommand, PageId, SessionId,
        TargetSpec, TextMatch, WorkerId,
    };

    #[test]
    fn driver_error_retryable_matches_the_failure_class() {
        let not_retryable = [
            ErrorCode::InvalidRequest,
            ErrorCode::VerificationFailed,
            ErrorCode::TargetNotFound,
            ErrorCode::TargetAmbiguous,
            ErrorCode::NotFound,
            ErrorCode::PolicyDenied,
            ErrorCode::FrameNotFound,
        ];
        for code in not_retryable {
            assert!(
                !driver_error_is_retryable(code),
                "{code:?} must not be retryable"
            );
        }

        let retryable = [
            ErrorCode::BrowserCommandFailed,
            ErrorCode::BrowserLaunchFailed,
            ErrorCode::Internal,
            ErrorCode::ScreenshotCaptureFailed,
            ErrorCode::TargetDetached,
            ErrorCode::DeadlineExceeded,
        ];
        for code in retryable {
            assert!(
                driver_error_is_retryable(code),
                "{code:?} must be retryable"
            );
        }
    }

    #[test]
    fn validate_clip_rejects_dimensions_over_the_configured_maximum() {
        let error = validate_clip(-10.0, -10.0, 50_000.0, 50_000.0, 16_384)
            .expect_err("clip exceeding the maximum dimension must be rejected");
        assert_eq!(error.code, ErrorCode::InvalidRequest);
        assert!(!error.retryable);
    }

    #[test]
    fn validate_clip_rejects_negative_origin() {
        let error = validate_clip(-1.0, 0.0, 100.0, 100.0, 16_384)
            .expect_err("clip with a negative origin must be rejected");
        assert_eq!(error.code, ErrorCode::InvalidRequest);
        assert!(!error.retryable);
    }

    #[test]
    fn validate_clip_accepts_dimensions_within_the_maximum() {
        validate_clip(0.0, 0.0, 100.0, 100.0, 16_384).expect("clip within bounds must be accepted");
    }

    #[test]
    fn validate_clip_rejects_non_finite_dimensions() {
        let error = validate_clip(0.0, 0.0, f64::NAN, 100.0, 16_384)
            .expect_err("a non-finite dimension must be rejected");
        assert_eq!(error.code, ErrorCode::InvalidRequest);
        assert!(!error.retryable);
    }

    #[test]
    fn modified_download_clicks_fail_instead_of_dropping_native_modifiers() {
        assert!(ensure_automatic_download_modifier_support(&[]).is_ok());
        let error = ensure_automatic_download_modifier_support(&[ClickModifier::Shift])
            .expect_err("automatic download capture cannot preserve click modifiers");
        assert_eq!(error.code, ErrorCode::InvalidRequest);
        assert!(!error.retryable);
        assert!(error.message.contains("modifiers"));
    }

    /// A real Chrome transport blip mid-click is not reproducible in a unit
    /// test (there is no live CDP connection to interrupt); these tests
    /// cover the deterministic phase-mapping and retry-eligibility helpers
    /// `dispatch_click` and `dispatch_click_recovering_transient_loss` are
    /// built on instead.
    #[test]
    fn click_dispatch_phase_marks_only_the_release_step_as_after_press() {
        assert_eq!(
            click_dispatch_phase_for_step(0),
            ClickDispatchPhase::BeforePress
        );
        assert_eq!(
            click_dispatch_phase_for_step(1),
            ClickDispatchPhase::AfterPress
        );
    }

    #[test]
    fn transient_click_loss_retries_only_a_closed_session_error_before_press_once() {
        let closed_session = CommandError {
            code: ErrorCode::BrowserCommandFailed,
            message: "send failed because receiver is gone".into(),
            layer: ErrorLayer::Driver,
            retryable: true,
        };
        assert!(should_retry_transient_click_loss(
            ClickDispatchPhase::BeforePress,
            &closed_session,
            false
        ));
        assert!(
            !should_retry_transient_click_loss(
                ClickDispatchPhase::AfterPress,
                &closed_session,
                false
            ),
            "a closed-session error after the press must stay a failure"
        );
        assert!(
            !should_retry_transient_click_loss(
                ClickDispatchPhase::BeforePress,
                &closed_session,
                true
            ),
            "a second closed-session error on the same click must not be retried"
        );

        let unrelated_error = CommandError {
            code: ErrorCode::BrowserCommandFailed,
            message: "injected driver failure".into(),
            layer: ErrorLayer::Driver,
            retryable: true,
        };
        assert!(
            !should_retry_transient_click_loss(
                ClickDispatchPhase::BeforePress,
                &unrelated_error,
                false
            ),
            "an error that is not closed-session-shaped must not be retried by this path"
        );
    }

    #[test]
    fn non_boundary_click_retries_bounded_predispatch_stale_targets_only() {
        let stale = CommandError {
            code: ErrorCode::TargetNotFound,
            message: "stale".into(),
            layer: ErrorLayer::Driver,
            retryable: false,
        };
        let other = CommandError {
            code: ErrorCode::BrowserCommandFailed,
            message: "other".into(),
            layer: ErrorLayer::Driver,
            retryable: false,
        };

        assert!(should_retry_plain_click_target_drift(false, 0, &stale));
        assert!(should_retry_plain_click_target_drift(false, 1, &stale));
        assert!(should_retry_plain_click_target_drift(false, 2, &stale));
        assert!(!should_retry_plain_click_target_drift(false, 3, &stale));
        assert!(!should_retry_plain_click_target_drift(true, 0, &stale));
        assert!(!should_retry_plain_click_target_drift(false, 0, &other));
    }

    #[test]
    fn click_re_resolves_a_target_detached_before_dispatch_once_only() {
        let detached = CommandError {
            code: ErrorCode::BrowserCommandFailed,
            message: "ExceptionDetails: Error: target detached".into(),
            layer: ErrorLayer::Driver,
            retryable: false,
        };
        let dispatch_failure = CommandError {
            code: ErrorCode::BrowserCommandFailed,
            message: "Input.dispatchMouseEvent failed".into(),
            layer: ErrorLayer::Driver,
            retryable: false,
        };
        let stale = CommandError {
            code: ErrorCode::TargetNotFound,
            message: "target detached".into(),
            layer: ErrorLayer::Driver,
            retryable: false,
        };

        assert!(should_retry_click_target_detach(false, &detached));
        assert!(!should_retry_click_target_detach(true, &detached));
        let preflight_detached =
            super::pointer_check((super::PointerHit::Detached, None)).unwrap_err();
        assert!(should_retry_click_target_detach(false, &preflight_detached));
        assert!(!should_retry_click_target_detach(true, &preflight_detached));
        let page_lost = types::CommandError {
            code: ErrorCode::TargetDetached,
            message: "the browser target is gone (crashed or closed)".into(),
            layer: types::ErrorLayer::Driver,
            retryable: true,
        };
        assert!(!should_retry_click_target_detach(false, &page_lost));
        assert!(!should_retry_click_target_detach(false, &dispatch_failure));
        // A stale node is the bounded drift retry's case, not this one.
        assert!(!should_retry_click_target_detach(false, &stale));
    }

    #[tokio::test]
    async fn dropping_a_worker_aborts_its_owned_background_listeners() {
        let root = tempfile::tempdir().unwrap();
        let worker = chromium_worker_without_browser(root.path());
        let (har_closed, har_receiver) = tokio::sync::oneshot::channel::<()>();
        let (dialog_closed, dialog_receiver) = tokio::sync::oneshot::channel::<()>();
        let har = tokio::spawn(async move {
            std::future::pending::<()>().await;
            drop(har_closed);
        });
        let dialog = tokio::spawn(async move {
            std::future::pending::<()>().await;
            drop(dialog_closed);
        });
        let har_abort = har.abort_handle();
        let dialog_abort = dialog.abort_handle();
        worker.har_tasks.lock().await.insert(PageId::new(), har);
        worker
            .dialog_tasks
            .lock()
            .await
            .insert(PageId::new(), dialog);
        drop(worker);
        let har_result =
            tokio::time::timeout(std::time::Duration::from_secs(1), har_receiver).await;
        let dialog_result =
            tokio::time::timeout(std::time::Duration::from_secs(1), dialog_receiver).await;
        har_abort.abort();
        dialog_abort.abort();
        assert!(matches!(har_result, Ok(Err(_))));
        assert!(matches!(dialog_result, Ok(Err(_))));
    }

    #[tokio::test]
    async fn javascript_deadline_includes_waiting_for_the_page_handle() {
        let root = tempfile::tempdir().unwrap();
        let worker = chromium_worker_without_browser(root.path());
        let held_pages = worker.pages.lock().await;
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            crate::JavaScriptEngine::evaluate_javascript(
                &worker,
                &PageId::new(),
                &types::EvaluateJavaScriptCommand {
                    expression: "1 + 1".into(),
                    timeout_ms: 10,
                    await_promise: false,
                },
            ),
        )
        .await;
        drop(held_pages);
        let error = result
            .expect("the command deadline must cover page lookup")
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::DeadlineExceeded);
        assert!(error.retryable);
    }

    fn chromium_worker_without_browser(root: &std::path::Path) -> ChromiumWorker {
        let behavioral = super::BehavioralConfig::default().sanitize();
        let fingerprint = super::FingerprintConfig::default();
        ChromiumWorker {
            id: WorkerId::new(),
            profile_dir: root.join("profile"),
            profiles_root: root.to_path_buf(),
            disposable_profile: false,
            retained_profiles: Arc::default(),
            created_profile: false,
            pid_registry_path: None,
            debug_ws_url: None,
            upload_roots: Vec::new(),
            credentials: Vec::new(),
            download_dir: root.join("downloads"),
            upload_cache: super::Mutex::new(crate::upload::UploadCache::default()),
            session_id: SessionId::new(),
            artifacts: super::ArtifactStore::new(root.join("artifacts"), 1024, 1024),
            max_screenshot_dimension: 1024,
            max_js_result_bytes: 1024,
            max_js_timeout_ms: 1_000,
            browser: super::Mutex::new(None),
            shared_browser: false,
            pages: Arc::new(super::Mutex::new(super::HashMap::new())),
            closed_targets: Arc::new(super::Mutex::new(super::HashSet::new())),
            target_gates: Arc::new(super::Mutex::new(super::HashMap::new())),
            creation_gate: Arc::new(super::Mutex::new(())),
            confirmed_closed: Arc::new(super::Mutex::new(super::HashSet::new())),
            shared_locales: Arc::new(super::Mutex::new(super::HashMap::new())),
            destroyed_targets: Arc::new(super::Mutex::new(super::HashSet::new())),
            destroyed_task: super::Mutex::new(None),
            network_trackers: Arc::new(super::Mutex::new(super::HashMap::new())),
            page_health: Arc::default(),
            har_recorders: Arc::new(super::Mutex::new(super::HashMap::new())),
            har_tasks: Arc::new(super::Mutex::new(super::HashMap::new())),
            pending_dialogs: super::Arc::new(super::Mutex::new(super::HashMap::new())),
            dialog_tasks: Arc::new(super::Mutex::new(super::HashMap::new())),
            http_state: super::Mutex::new(HttpBridgeState::default()),
            handler_task: super::Mutex::new(None),
            fingerprint: super::Mutex::new(fingerprint.clone()),
            fingerprint_enabled: super::AtomicBool::new(fingerprint.enabled),
            fingerprint_plan: super::Mutex::new(None),
            humanization_enabled: super::AtomicBool::new(false),
            extension_windows: None,
            extension_windows_enabled: super::AtomicBool::new(false),
            page_errors_enabled: super::AtomicBool::new(false),
            typing_simulator: super::TypingSimulator::new(behavioral.typing.clone()),
            mouse_simulator: super::BezierMouseSimulator::new(behavioral.mouse.clone()),
            session_jitter: behavioral.session_jitter,
            session_random: super::Mutex::new(super::SessionRandom::new(1)),
            headless: true,
            input_gate: super::Mutex::new(()),
        }
    }

    #[test]
    fn headed_pages_open_as_tabs_and_headless_pages_as_windows() {
        let headed = super::blank_page(false);
        assert_eq!(headed.new_window, None);
        assert_eq!(headed.background, Some(true));
        let headless = super::blank_page(true);
        assert_eq!(headless.new_window, Some(true));
        assert_eq!(headless.background, Some(true));
    }

    #[tokio::test]
    async fn reconnect_live_process_names_a_missing_browser_handle() {
        // The other three reattach-failure reasons ("browser process
        // exited", "no debug websocket url", "CDP connect: <error>") all
        // require `self.browser` to hold a live `chromiumoxide::Browser`
        // (a real CDP connection), which this child-less fixture cannot
        // provide -- they are exercised by live-Chromium
        // runs instead, not by a unit test.
        let temp = tempfile::tempdir().expect("temporary worker root");
        let worker = chromium_worker_without_browser(temp.path());

        let error = worker
            .reconnect_live_process_impl()
            .await
            .expect_err("no browser handle to reattach to");

        assert_eq!(error.code, ErrorCode::BrowserCommandFailed);
        assert_eq!(error.message, "reattach failed: browser handle missing");
        assert!(!error.retryable);
    }

    #[tokio::test]
    async fn unregistering_a_page_invalidates_its_cached_har_collector() {
        let temp = tempfile::tempdir().expect("temporary worker root");
        let worker = chromium_worker_without_browser(temp.path());
        let page_id = PageId::new();
        worker.har_recorders.lock().await.insert(
            page_id.clone(),
            std::sync::Arc::new(crate::HarRecorder::default()),
        );
        worker
            .har_tasks
            .lock()
            .await
            .insert(page_id.clone(), tokio::spawn(std::future::pending::<()>()));

        worker.unregister_page(&page_id).await;

        assert!(!worker.har_recorders.lock().await.contains_key(&page_id));
        assert!(!worker.har_tasks.lock().await.contains_key(&page_id));
    }

    #[tokio::test]
    async fn recovery_preserves_entries_while_detaching_the_old_har_task() {
        let temp = tempfile::tempdir().expect("temporary worker root");
        let worker = chromium_worker_without_browser(temp.path());
        let page_id = PageId::new();
        let recorder = std::sync::Arc::new(crate::HarRecorder::default());
        recorder
            .record(crate::HarEntry {
                url: "https://example.test/before-crash".into(),
                method: "GET".into(),
                status: Some(200),
                status_text: Some("OK".into()),
                redirect_url: None,
                started_unix_ms: 1.0,
                elapsed_ms: Some(2.0),
                transfer_bytes: Some(3),
                mime_type: Some("text/plain".into()),
                error_text: None,
            })
            .await;
        worker
            .har_recorders
            .lock()
            .await
            .insert(page_id.clone(), recorder.clone());
        worker
            .har_tasks
            .lock()
            .await
            .insert(page_id.clone(), tokio::spawn(std::future::pending::<()>()));

        let (_, recovered) = worker.unregister_page_state(&page_id, true).await;

        let recovered = recovered.expect("recovery retains the recorder");
        assert!(std::sync::Arc::ptr_eq(&recorder, &recovered));
        let entries = recovered.take(false).await;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].url, "https://example.test/before-crash");
        assert!(!worker.har_tasks.lock().await.contains_key(&page_id));
    }

    #[test]
    fn element_wait_recognizes_an_unscoped_css_query() {
        let target = TargetSpec {
            css: Some("a[href='/customers/cus_atlas']".into()),
            ..TargetSpec::default()
        };

        assert_eq!(
            crate::targeting::css_only_selector(&target),
            Some("a[href='/customers/cus_atlas']")
        );
    }

    #[test]
    fn element_wait_treats_chromes_missing_node_as_not_yet_present() {
        let error = types::CommandError {
            code: ErrorCode::BrowserCommandFailed,
            message: "Error -32000: Could not find node with given id".into(),
            layer: types::ErrorLayer::Driver,
            retryable: false,
        };

        assert!(is_missing_css_node(&error));
    }

    #[test]
    fn document_body_inspect_covers_bare_and_css_body() {
        assert!(is_document_body_inspect(&InspectCommand::default()));
        assert!(is_document_body_inspect(&InspectCommand {
            selector: Some("body".into()),
            target: None,
            include_html: true,
        }));
        assert!(is_document_body_inspect(&InspectCommand {
            selector: Some("HTML".into()),
            target: None,
            include_html: false,
        }));
        assert!(!is_document_body_inspect(&InspectCommand {
            selector: Some("#ok".into()),
            target: None,
            include_html: false,
        }));
        assert!(!is_document_body_inspect(&InspectCommand {
            selector: Some("body".into()),
            target: Some(TargetSpec {
                role: Some("button".into()),
                ..TargetSpec::default()
            }),
            include_html: false,
        }));
    }

    #[test]
    fn element_wait_treats_unmapped_frame_as_not_yet_present() {
        let error = types::CommandError {
            code: ErrorCode::FrameNotFound,
            message: "frame path component 0 did not map to a child frame".into(),
            layer: types::ErrorLayer::Driver,
            retryable: false,
        };

        assert_eq!(
            element_wait_missing_observation(&types::ElementState::Visible, &error),
            Some(false)
        );
    }

    #[test]
    fn element_wait_treats_unattached_shadow_as_not_yet_present() {
        let error = types::CommandError {
            code: ErrorCode::ShadowRootUnavailable,
            message: "shadow path component 0 has no attached shadow root".into(),
            layer: types::ErrorLayer::Driver,
            retryable: false,
        };

        assert_eq!(
            element_wait_missing_observation(&types::ElementState::Visible, &error),
            Some(false)
        );
    }

    #[test]
    fn detached_element_wait_accepts_target_loss_between_resolution_and_probe() {
        let error = types::CommandError {
            code: ErrorCode::BrowserCommandFailed,
            message: "ExceptionDetails: Error: target detached".into(),
            layer: types::ErrorLayer::Driver,
            retryable: false,
        };

        assert_eq!(
            element_wait_missing_observation(&types::ElementState::Detached, &error),
            Some(true)
        );
        assert_eq!(
            element_wait_missing_observation(&types::ElementState::Hidden, &error),
            Some(true)
        );
        assert_eq!(
            element_wait_missing_observation(&types::ElementState::Visible, &error),
            Some(false)
        );
    }

    #[test]
    fn detached_element_wait_accepts_a_node_gone_from_a_replaced_document() {
        let error = types::CommandError {
            code: ErrorCode::BrowserCommandFailed,
            message: "Error -32000: Node with given id does not belong to the document".into(),
            layer: types::ErrorLayer::Driver,
            retryable: false,
        };

        assert_eq!(
            element_wait_missing_observation(&types::ElementState::Detached, &error),
            Some(true)
        );
        assert_eq!(
            element_wait_missing_observation(&types::ElementState::Visible, &error),
            Some(false)
        );
    }

    #[test]
    fn element_wait_does_not_swallow_page_target_loss() {
        let error = types::CommandError {
            code: ErrorCode::TargetDetached,
            message: "the browser target is gone (crashed or closed)".into(),
            layer: types::ErrorLayer::Driver,
            retryable: true,
        };

        assert_eq!(
            element_wait_missing_observation(&types::ElementState::Detached, &error),
            None
        );
        assert_eq!(
            element_wait_missing_observation(&types::ElementState::Visible, &error),
            None
        );
    }

    #[test]
    fn waits_retry_only_execution_context_replacement() {
        let replaced = types::CommandError {
            code: ErrorCode::BrowserCommandFailed,
            message: "Error -32000: Cannot find context with specified id".into(),
            layer: types::ErrorLayer::Driver,
            retryable: false,
        };
        assert!(wait_should_retry_replaced_context(&replaced));

        let target_gone = types::CommandError {
            code: ErrorCode::TargetDetached,
            message: "the browser target is gone (crashed or closed)".into(),
            layer: types::ErrorLayer::Driver,
            retryable: true,
        };
        assert!(!wait_should_retry_replaced_context(&target_gone));

        let unrelated = types::CommandError {
            code: ErrorCode::BrowserCommandFailed,
            message: "permission denied".into(),
            layer: types::ErrorLayer::Driver,
            retryable: false,
        };
        assert!(!wait_should_retry_replaced_context(&unrelated));
    }

    #[test]
    fn snapshot_iframe_owners_follow_ignored_wrappers_and_exclude_siblings() {
        let raw: Vec<chromiumoxide::cdp::browser_protocol::accessibility::AxNode> =
            serde_json::from_value(serde_json::json!([
                {"nodeId":"root","ignored":true,"childIds":["selected","outside"]},
                {"nodeId":"selected","ignored":true,"childIds":["nested","hidden","missing"]},
                {"nodeId":"nested","ignored":true,"childIds":["frame","control","selected"]},
                {"nodeId":"frame","ignored":false,"backendDOMNodeId":3,
                    "role":{"type":"role","value":"Iframe"}},
                {"nodeId":"outside","ignored":false,"backendDOMNodeId":4,
                    "role":{"type":"role","value":"Iframe"}},
                {"nodeId":"hidden","ignored":true,"backendDOMNodeId":5,
                    "role":{"type":"role","value":"Iframe"}},
                {"nodeId":"control","ignored":false,"backendDOMNodeId":6,
                    "role":{"type":"role","value":"button"}}
            ]))
            .expect("valid CDP AX fixture");
        assert_eq!(
            serde_json::to_value(snapshot_iframe_owners(&raw, Some("selected"))).unwrap(),
            serde_json::json!([3])
        );
        assert!(snapshot_iframe_owners(&raw, Some("missing")).is_empty());
        let expected =
            serde_json::from_value::<std::collections::HashSet<_>>(serde_json::json!([3, 4]))
                .unwrap();
        assert_eq!(snapshot_iframe_owners(&raw, None), expected);
    }

    #[test]
    fn accessibility_snapshot_preserves_form_state_and_redacts_masked_values() {
        let raw: Vec<chromiumoxide::cdp::browser_protocol::accessibility::AxNode> = serde_json::from_value(serde_json::json!([{
            "nodeId": "root",
            "ignored": true,
            "childIds": ["1", "2"]
        }, {
            "nodeId": "1",
            "ignored": false,
            "parentId": "root",
            "role": {"type": "role", "value": "textbox"},
            "name": {"type": "computedString", "value": "Password"},
            "description": {"type": "computedString", "value": "At least eight characters"},
            "value": {"type": "string", "value": "••••••••"},
            "properties": [
                {"name": "required", "value": {"type": "boolean", "value": true}},
                {"name": "invalid", "value": {"type": "token", "value": "true"}},
                {"name": "readonly", "value": {"type": "boolean", "value": false}},
                {"name": "autocomplete", "value": {"type": "token", "value": "current-password"}}
            ]
        }, {
            "nodeId": "2",
            "ignored": false,
            "parentId": "root",
            "role": {"type": "role", "value": "textbox"},
            "name": {"type": "computedString", "value": "Password"},
            "value": {"type": "string", "value": "••••"}
        }])).expect("valid CDP AX fixture");

        let (nodes, truncated) = compact_ax_tree(&raw, 10);
        assert!(!truncated);
        assert_eq!(nodes[0].value.as_deref(), Some("[redacted]"));
        assert_eq!(
            nodes[0].description.as_deref(),
            Some("At least eight characters")
        );
        assert_eq!(nodes[0].required, Some(true));
        assert_eq!(nodes[0].invalid, Some(true));
        assert_eq!(nodes[0].read_only, Some(false));
        assert_eq!(nodes[0].autocomplete.as_deref(), Some("current-password"));
        assert_eq!(nodes[0].target.as_ref().unwrap().role, "textbox");
        assert_eq!(
            nodes[0].target.as_ref().unwrap().accessible_name,
            "Password"
        );
        assert_eq!(nodes[0].target.as_ref().unwrap().ordinal, Some(0));
        assert_eq!(nodes[1].target.as_ref().unwrap().ordinal, Some(1));
    }

    fn iframe_candidate(id: &str, name: Option<&str>, visible: bool) -> dom_engine::Candidate {
        dom_engine::Candidate {
            id: id.into(),
            css: None,
            tag: None,
            test_id: None,
            role: Some("iframe".into()),
            name: name.map(str::to_string),
            label: None,
            text: String::new(),
            attributes: BTreeMap::new(),
            state: dom_engine::CandidateState {
                attached: true,
                visible,
                enabled: true,
            },
            frame_path: Vec::new(),
        }
    }

    #[test]
    fn iframe_hop_ordinal_for_unnamed_iframe_counts_every_visible_iframe() {
        // A named sibling sits between the two unnamed candidates; an
        // unnamed hop's ordinal must count through it (position 2 for
        // `two`), not group only with the other unnamed candidate (which
        // would give position 1).
        let one = iframe_candidate("one", None, true);
        let named = iframe_candidate("named", Some("Named"), true);
        let two = iframe_candidate("two", None, true);
        let visible = [&one, &named, &two];

        assert_eq!(iframe_hop_ordinal(&visible, &one), Some(0));
        assert_eq!(iframe_hop_ordinal(&visible, &two), Some(2));
    }

    #[test]
    fn iframe_hop_ordinal_for_named_iframe_counts_only_same_name_iframes() {
        let first_ada = iframe_candidate("a", Some("Ada"), true);
        let unnamed = iframe_candidate("u", None, true);
        let second_ada = iframe_candidate("b", Some("Ada"), true);
        let visible = [&first_ada, &unnamed, &second_ada];

        assert_eq!(iframe_hop_ordinal(&visible, &first_ada), Some(0));
        assert_eq!(iframe_hop_ordinal(&visible, &second_ada), Some(1));
    }

    #[test]
    fn iframe_hop_ordinal_is_none_for_a_single_match() {
        let only = iframe_candidate("only", None, true);
        let visible = [&only];
        assert_eq!(iframe_hop_ordinal(&visible, &only), None);
    }

    #[test]
    fn accessibility_snapshot_trims_surrounding_whitespace_from_the_name() {
        let raw: Vec<chromiumoxide::cdp::browser_protocol::accessibility::AxNode> =
            serde_json::from_value(serde_json::json!([{
                "nodeId": "root",
                "ignored": true,
                "childIds": ["1"]
            }, {
                "nodeId": "1",
                "ignored": false,
                "parentId": "root",
                "role": {"type": "role", "value": "textbox"},
                "name": {"type": "computedString", "value": "Name "}
            }]))
            .expect("valid CDP AX fixture");

        let (nodes, truncated) = compact_ax_tree(&raw, 10);
        assert!(!truncated);
        assert_eq!(nodes[0].name.as_deref(), Some("Name"));
        assert_eq!(nodes[0].target.as_ref().unwrap().accessible_name, "Name");
    }

    #[test]
    fn accessibility_snapshot_drops_named_inline_text_box_leaves() {
        let raw: Vec<chromiumoxide::cdp::browser_protocol::accessibility::AxNode> =
            serde_json::from_value(serde_json::json!([{
                "nodeId": "root",
                "ignored": true,
                "childIds": ["1"]
            }, {
                "nodeId": "1",
                "ignored": false,
                "parentId": "root",
                "role": {"type": "role", "value": "StaticText"},
                "name": {"type": "computedString", "value": "Priority saved"},
                "childIds": ["2"]
            }, {
                "nodeId": "2",
                "ignored": false,
                "parentId": "1",
                "role": {"type": "role", "value": "InlineTextBox"},
                "name": {"type": "computedString", "value": "Priority saved"}
            }]))
            .expect("valid CDP AX fixture");

        let (nodes, truncated) = compact_ax_tree(&raw, 10);
        assert!(!truncated);
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].role.as_deref(), Some("StaticText"));
        assert!(
            nodes[0].children.is_empty(),
            "InlineTextBox leaves must be pruned even when named"
        );
    }

    #[test]
    fn accessibility_snapshot_keeps_global_ordinal_when_duplicate_is_truncated() {
        let raw: Vec<chromiumoxide::cdp::browser_protocol::accessibility::AxNode> =
            serde_json::from_value(serde_json::json!([{
                "nodeId": "root",
                "ignored": true,
                "childIds": ["1", "2"]
            }, {
                "nodeId": "1",
                "ignored": false,
                "parentId": "root",
                "role": {"type": "role", "value": "textbox"},
                "name": {"type": "computedString", "value": "Phone"}
            }, {
                "nodeId": "2",
                "ignored": false,
                "parentId": "root",
                "role": {"type": "role", "value": "textbox"},
                "name": {"type": "computedString", "value": "Phone"}
            }]))
            .expect("valid CDP AX fixture");

        let (nodes, truncated) = compact_ax_tree(&raw, 1);

        assert!(truncated);
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].target.as_ref().unwrap().ordinal, Some(0));
    }

    /// Budget must be reserved for a node before its children are visited,
    /// or a deep subtree of leaves can consume the whole budget before any
    /// ancestor — including the root — gets a turn, leaving the snapshot
    /// with zero nodes no matter how large the cap is raised.
    #[test]
    fn compact_ax_tree_reserves_budget_before_descending_into_children() {
        let mut item_ids = Vec::new();
        let mut items = Vec::new();
        for i in 0..300 {
            let item_id = format!("item{i}");
            let text_id = format!("{item_id}-text");
            items.push(serde_json::json!({
                "nodeId": item_id,
                "ignored": false,
                "parentId": "list",
                "role": {"type": "role", "value": "listitem"},
                "childIds": [text_id]
            }));
            items.push(serde_json::json!({
                "nodeId": text_id,
                "ignored": false,
                "parentId": item_id,
                "role": {"type": "role", "value": "StaticText"},
                "name": {"type": "computedString", "value": format!("Item {i}")}
            }));
            item_ids.push(item_id);
        }

        let mut all = vec![
            serde_json::json!({
                "nodeId": "root",
                "ignored": false,
                "role": {"type": "role", "value": "RootWebArea"},
                "childIds": ["heading", "list"]
            }),
            serde_json::json!({
                "nodeId": "heading",
                "ignored": false,
                "parentId": "root",
                "role": {"type": "role", "value": "heading"},
                "name": {"type": "computedString", "value": "Fixture page"}
            }),
            serde_json::json!({
                "nodeId": "list",
                "ignored": false,
                "parentId": "root",
                "role": {"type": "role", "value": "list"},
                "childIds": item_ids
            }),
        ];
        all.extend(items);

        let raw: Vec<chromiumoxide::cdp::browser_protocol::accessibility::AxNode> =
            serde_json::from_value(serde_json::Value::Array(all)).expect("valid CDP AX fixture");

        let (nodes, truncated) = compact_ax_tree(&raw, 10);
        assert_eq!(nodes.len(), 1, "root must always be emitted");
        assert_eq!(super::count_a11y_nodes(&nodes), 10);
        assert!(truncated);

        let (nodes, truncated) = compact_ax_tree(&raw, 1);
        assert_eq!(nodes.len(), 1, "root must always be emitted");
        assert_eq!(super::count_a11y_nodes(&nodes), 1);
        assert!(truncated);

        let (nodes, truncated) = compact_ax_tree(&raw, 5000);
        assert_eq!(super::count_a11y_nodes(&nodes), raw.len());
        assert!(!truncated);
    }

    // These cover only the Chrome-specific layer: `WorkerId`-keyed PID-registry
    // paths and the "chrom" identity check. The reap/register/kill mechanics are
    // tested in `process_registry`.

    #[test]
    fn register_and_unregister_chrome_pid_round_trip_through_the_filesystem() {
        use tempfile::tempdir;
        use types::WorkerId;

        let registry_dir = tempdir().unwrap();
        let worker_id = WorkerId::new();
        let path = super::register_chrome_pid(registry_dir.path(), &worker_id, 4_242)
            .expect("registering a PID under a writable directory must succeed");
        assert_eq!(
            super::process_registry::read_registered_pid(&path),
            Some(4_242)
        );

        super::unregister_chrome_pid(&path);
        assert!(!path.exists());
    }

    #[test]
    fn register_chrome_pid_is_best_effort_under_an_unwritable_registry_dir() {
        use types::WorkerId;

        let unwritable = PathBuf::from("/this/path/does/not/exist/and/cannot/be/created");
        let worker_id = WorkerId::new();
        assert!(super::register_chrome_pid(&unwritable, &worker_id, 1).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn is_running_chrome_process_matches_on_a_chrom_substring_not_an_exact_name() {
        use std::process::Command;

        // `sleep` never contains "chrom", so a live non-Chrome process must
        // be identified as not Chrome.
        let mut child = Command::new("sleep").arg("5").spawn().unwrap();
        assert!(!super::is_running_chrome_process(child.id()));
        child.kill().unwrap();
        let _ = child.wait();
    }

    #[test]
    fn js_timeout_is_clamped_to_the_configured_ceiling_but_never_raised() {
        assert_eq!(clamp_js_timeout_ms(120_000, 30_000), 30_000);
        assert_eq!(clamp_js_timeout_ms(5_000, 30_000), 5_000);
        assert_eq!(clamp_js_timeout_ms(u64::MAX, 30_000), 30_000);
        assert_eq!(clamp_js_timeout_ms(0, 30_000), 0);
    }

    #[test]
    fn wait_text_matchers_are_bounded_and_deterministic() {
        assert!(text_matches(&TextMatch::Exact("ready".into()), "ready").unwrap());
        assert!(text_matches(&TextMatch::Contains("ead".into()), "ready").unwrap());
        assert!(text_matches(&TextMatch::Regex("^rea.*$".into()), "ready").unwrap());
        assert_eq!(
            text_matches(&TextMatch::Regex("x".repeat(257)), "ready")
                .unwrap_err()
                .code,
            ErrorCode::InvalidRequest
        );
    }

    #[test]
    fn document_web_area_roles_are_recognized() {
        assert!(super::is_page_scoped_text_target(&types::TargetSpec {
            role: Some("RootWebArea".into()),
            ..types::TargetSpec::default()
        }));
        assert!(super::is_page_scoped_text_target(&types::TargetSpec {
            role: Some("document".into()),
            ..types::TargetSpec::default()
        }));
        assert!(super::is_page_scoped_text_target(&types::TargetSpec {
            role: Some("main".into()),
            ..types::TargetSpec::default()
        }));
        assert!(super::is_page_scoped_text_target(&types::TargetSpec {
            css: Some("body".into()),
            ..types::TargetSpec::default()
        }));
        assert!(super::is_page_scoped_text_target(&types::TargetSpec {
            role: Some("main".into()),
            css: Some("body".into()),
            ..types::TargetSpec::default()
        }));
        assert!(super::is_page_scoped_text_target(&types::TargetSpec {
            role: Some("main".into()),
            css: Some("".into()),
            accessible_name: Some("".into()),
            ..types::TargetSpec::default()
        }));
        assert!(!super::is_page_scoped_text_target(&types::TargetSpec {
            role: Some("main".into()),
            css: Some("#content".into()),
            ..types::TargetSpec::default()
        }));
        assert!(!super::is_page_scoped_text_target(&types::TargetSpec {
            role: Some("status".into()),
            ..types::TargetSpec::default()
        }));
    }

    #[tokio::test]
    async fn remove_disposable_profile_dir_enforces_exact_path_and_no_symlink_follow() {
        let root = tempfile::tempdir().unwrap();
        let profiles_root = root.path().join("profiles");
        std::fs::create_dir_all(&profiles_root).unwrap();

        let session_id = SessionId::new();
        let valid_dir = profiles_root.join(session_id.0.to_string());
        std::fs::create_dir_all(&valid_dir).unwrap();
        std::fs::write(valid_dir.join("sentinel"), b"ok").unwrap();

        // Wrong path must not be removed.
        let outside_dir = root.path().join("outside");
        std::fs::create_dir_all(&outside_dir).unwrap();
        super::remove_disposable_profile_dir(&profiles_root, &session_id, &outside_dir).await;
        assert!(outside_dir.exists(), "outside path must not be removed");

        // Matching session dir must be removed.
        super::remove_disposable_profile_dir(&profiles_root, &session_id, &valid_dir).await;
        assert!(
            !valid_dir.exists(),
            "disposable session dir must be removed"
        );

        // Symlink at the exact session path must NOT be followed or removed.
        #[cfg(unix)]
        {
            let target_dir = root.path().join("symlink-target");
            std::fs::create_dir_all(&target_dir).unwrap();
            std::fs::write(target_dir.join("keep"), b"keep").unwrap();
            let symlink_session = SessionId::new();
            let symlink_path = profiles_root.join(symlink_session.0.to_string());
            std::os::unix::fs::symlink(&target_dir, &symlink_path).unwrap();
            super::remove_disposable_profile_dir(&profiles_root, &symlink_session, &symlink_path)
                .await;
            assert!(
                target_dir.join("keep").exists(),
                "symlink target must never be deleted"
            );
        }
    }

    #[tokio::test]
    async fn failed_relaunch_preserves_existing_profile() {
        use crate::WorkerFactory;
        let root = tempfile::tempdir().unwrap();
        let session = SessionId::new();
        let profiles = root.path().join("profiles");
        let profile = profiles.join(session.0.to_string());
        std::fs::create_dir_all(&profile).unwrap();
        std::fs::write(profile.join("sentinel"), b"keep").unwrap();
        let config = config::BrowserConfig {
            executable: Some(root.path().join("missing-chromium")),
            profiles_dir: profiles,
            downloads_dir: root.path().join("downloads"),
            ..Default::default()
        };
        let factory =
            super::ChromiumWorkerFactory::with_pid_registry_dir(config, root.path().join("pids"));
        assert!(factory.launch(&session).await.is_err());
        assert_eq!(std::fs::read(profile.join("sentinel")).unwrap(), b"keep");
    }

    #[tokio::test]
    async fn target_gates_are_shared_per_target_and_reclaimed() {
        let gates = super::Mutex::new(super::HashMap::new());
        let first = super::TargetId::new("first");
        let second = super::TargetId::new("second");
        let one = super::target_gate_for(&gates, &first).await;
        let again = super::target_gate_for(&gates, &first).await;
        assert!(Arc::ptr_eq(&one, &again));
        drop(one);
        drop(again);
        let _other = super::target_gate_for(&gates, &second).await;
        assert!(!gates.lock().await.contains_key(&first));
    }

    #[tokio::test]
    async fn final_disposal_retains_ownership_after_failed_relaunch() {
        use crate::WorkerFactory;
        let root = tempfile::tempdir().unwrap();
        let session = SessionId::new();
        let profiles = root.path().join("profiles");
        let profile = profiles.join(session.0.to_string());
        std::fs::create_dir_all(&profile).unwrap();
        let factory = super::ChromiumWorkerFactory::with_pid_registry_dir(
            config::BrowserConfig {
                executable: Some(root.path().join("missing")),
                profiles_dir: profiles,
                downloads_dir: root.path().join("downloads"),
                ..Default::default()
            },
            root.path().join("pids"),
        );
        factory
            .retained_profiles
            .lock()
            .await
            .insert(session.clone(), true);
        assert!(factory.launch(&session).await.is_err());
        assert!(profile.exists());
        factory.finalize_session(&session).await.unwrap();
        assert!(!profile.exists());
    }

    #[tokio::test]
    async fn final_disposal_refuses_unconfirmed_process_exit() {
        use crate::WorkerFactory;
        let root = tempfile::tempdir().unwrap();
        let session = SessionId::new();
        let profile = root.path().join("profiles").join(session.0.to_string());
        std::fs::create_dir_all(&profile).unwrap();
        let factory = super::ChromiumWorkerFactory::with_pid_registry_dir(
            config::BrowserConfig {
                profiles_dir: root.path().join("profiles"),
                ..Default::default()
            },
            root.path().join("pids"),
        );
        factory
            .retained_profiles
            .lock()
            .await
            .insert(session.clone(), false);
        assert!(factory.finalize_session(&session).await.is_err());
        assert!(profile.exists());
    }

    #[tokio::test]
    async fn cancelled_launch_only_removes_new_disposable_profile() {
        use crate::BrowserWorker;
        let root = tempfile::tempdir().unwrap();
        let profiles = root.path().join("profiles");
        for created in [false, true] {
            let mut worker = chromium_worker_without_browser(root.path());
            worker.profiles_root = profiles.clone();
            worker.disposable_profile = true;
            worker.created_profile = created;
            worker.profile_dir = profiles.join(worker.session_id.0.to_string());
            std::fs::create_dir_all(&worker.profile_dir).unwrap();
            std::fs::write(worker.profile_dir.join("sentinel"), b"keep").unwrap();
            worker.cancel_launch().await.unwrap();
            assert_eq!(worker.profile_dir.exists(), !created);
        }
    }

    #[tokio::test]
    async fn close_removes_disposable_profile_but_terminate_preserves_it() {
        use crate::BrowserWorker;

        let root = tempfile::tempdir().unwrap();
        let profiles_root = root.path().join("profiles");
        std::fs::create_dir_all(&profiles_root).unwrap();

        let mut close_worker = chromium_worker_without_browser(root.path());
        close_worker.profiles_root = profiles_root.clone();
        close_worker.disposable_profile = true;
        close_worker.profile_dir = profiles_root.join(close_worker.session_id.0.to_string());
        std::fs::create_dir_all(&close_worker.profile_dir).unwrap();

        let mut term_worker = chromium_worker_without_browser(root.path());
        term_worker.profiles_root = profiles_root.clone();
        term_worker.disposable_profile = true;
        term_worker.profile_dir = profiles_root.join(term_worker.session_id.0.to_string());
        std::fs::create_dir_all(&term_worker.profile_dir).unwrap();

        term_worker.terminate().await.unwrap();
        assert!(
            term_worker.profile_dir.exists(),
            "terminate() must preserve disposable profile for crash recovery"
        );

        close_worker.close().await.unwrap();
        assert!(
            !close_worker.profile_dir.exists(),
            "close() must reclaim disposable profile directory"
        );
    }
}
