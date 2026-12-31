//! Chromium process launch, profile verification, PID tracking, and teardown.

use super::*;

pub(super) const CHROME_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);
/// Below this size `/dev/shm` cannot hold Chrome's shared memory, as in a
/// container's 64 MiB default.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const MIN_DEV_SHM_BYTES: u64 = 1 << 30;

/// Chrome keeps shared memory in `/dev/shm`; only a missing or small one
/// needs it moved to disk, which is slow when a page holds many responses.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(super) fn shared_memory_needs_disk(dev_shm_bytes: Option<u64>) -> bool {
    dev_shm_bytes.is_none_or(|bytes| bytes < MIN_DEV_SHM_BYTES)
}

/// The launch switch that moves shared memory to disk. The launcher adds the
/// leading dashes.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(super) const SHARED_MEMORY_ON_DISK: &str = "disable-dev-shm-usage";

/// Only a hidden page, or one whose visibility cannot be read, is brought to
/// front before input.
pub(super) fn needs_bring_to_front(visibility: Option<&str>) -> bool {
    visibility != Some("visible")
}

#[cfg(target_os = "linux")]
// The `statvfs` field types differ between targets.
#[allow(clippy::useless_conversion)]
pub(super) fn dev_shm_bytes() -> Option<u64> {
    let path = std::ffi::CString::new("/dev/shm").ok()?;
    let mut stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    if unsafe { libc::statvfs(path.as_ptr(), stats.as_mut_ptr()) } != 0 {
        return None;
    }
    let stats = unsafe { stats.assume_init() };
    Some(u64::from(stats.f_blocks).saturating_mul(u64::from(stats.f_frsize)))
}
/// How long a Chrome start may take to open its DevTools endpoint.
pub(super) const CHROME_LAUNCH_TIMEOUT: Duration = Duration::from_secs(20);
/// How long a connection to a running Chrome's DevTools endpoint may take.
pub(super) const CHROME_ATTACH_TIMEOUT: Duration = Duration::from_secs(2);

/// Closes a session's pages on a browser other sessions share. A page that is
/// already gone needs no close.
pub(super) async fn close_session_pages(pages: Vec<Page>) {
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
pub(super) fn link_native_messaging_hosts(source_dir: &Path, profile_dir: &Path) {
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
pub(super) async fn attach_or_launch_shared_browser(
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
pub(super) fn verify_profile_can_launch(profile_dir: &Path) -> Result<(), CommandError> {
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
pub(super) fn profile_owner_is_proven_dead(profile_dir: &Path) -> bool {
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
pub(super) fn profile_owner_is_proven_dead(_profile_dir: &Path) -> bool {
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
pub(super) async fn wait_for_page(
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
pub(super) const EXTENSION_WINDOW_READ_INTERVAL: Duration = Duration::from_millis(100);
pub(super) const POPUP_DIAGNOSTIC_TIMEOUT: Duration = Duration::from_secs(2);

/// The open tab an extension window names by its site.
pub(super) enum SiteTab {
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
    pub(super) fn named(&self) -> crate::extension_windows::Named {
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
pub(super) async fn watch_targets(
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
pub(super) fn spawn_detached_chrome(config: &ChromiumConfig) -> Result<(), CommandError> {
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

pub(super) fn shared_chrome_launch_args(config: &ChromiumConfig) -> Vec<String> {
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
pub(super) fn verified_headless_command_line(command_line: &str) -> bool {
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
pub(super) async fn shutdown_browser(browser: &mut Browser) -> Result<(), CommandError> {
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
    pub(super) retained_profiles: Arc<Mutex<HashMap<SessionId, bool>>>,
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

    pub(super) fn chromium_config(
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
pub(super) fn default_pid_registry_dir() -> PathBuf {
    std::env::temp_dir().join("bobby-browser-chromium-workers")
}

/// Records `pid` as the Chrome process backing `worker_id`, so a later process
/// can recognize and reap it if this one never calls `close`/`terminate`.
/// Returns `None` on any I/O failure: recording never blocks a launch.
pub(super) fn register_chrome_pid(
    registry_dir: &Path,
    worker_id: &WorkerId,
    pid: u32,
) -> Option<PathBuf> {
    process_registry::register_pid(registry_dir, &worker_id.0.to_string(), pid)
}

pub(super) fn unregister_chrome_pid(path: &Path) {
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
pub(super) fn reap_orphaned_chrome_processes(registry_dir: &Path) {
    process_registry::reap_orphaned_processes(
        registry_dir,
        is_running_chrome_process,
        process_registry::kill_process,
    );
}

/// Matches on a "chrom" substring rather than an exact name since the
/// Chrome/Chromium binary name varies by platform and channel
/// (`google-chrome-stable`, `Google Chrome`, `chromium`, ...).
pub(super) fn is_running_chrome_process(pid: u32) -> bool {
    process_registry::process_command_name(pid).is_some_and(|name| name.contains("chrom"))
}

pub(super) async fn remove_disposable_profile_dir(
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

impl ChromiumWorker {
    pub(super) async fn shutdown(&self, remove_profile: bool) -> Result<(), CommandError> {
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
}
