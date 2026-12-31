use super::bound_observed;

#[test]
fn page_health_ignores_request_failures_after_url_eviction() {
    use super::observers::request_failure;
    use crate::page_health::PendingRequestUrls;
    use chromiumoxide::cdp::browser_protocol::network::{EventLoadingFailed, RequestId};
    use types::PageHealthKind;

    let mut urls = PendingRequestUrls::new(1);
    urls.insert(
        RequestId::new("extension"),
        "chrome-extension://probe/icon.png".into(),
        None,
    );
    urls.insert(
        RequestId::new("current"),
        "https://example.test/resource".into(),
        None,
    );

    let mut event: EventLoadingFailed = serde_json::from_value(serde_json::json!({
        "requestId": "extension",
        "timestamp": 1.0,
        "type": "Image",
        "errorText": "net::ERR_FAILED",
        "canceled": false,
    }))
    .unwrap();
    assert!(request_failure(&mut urls, &event).is_none());

    event.request_id = RequestId::new("current");
    assert_eq!(
        request_failure(&mut urls, &event),
        Some((
            PageHealthKind::RequestFailed,
            "net::ERR_FAILED".into(),
            Some("https://example.test/resource".into()),
            false,
        )),
    );
}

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
            assert_headless_profile_reuse_refused(Some("--profile-label=private-canary"), false)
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
    let args =
        |factory: ChromiumWorkerFactory| factory.chromium_config(dir, true).unwrap().launch_args();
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
    let disposable = ChromiumWorkerFactory::with_pid_registry_dir(config, registry.path().into());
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
    clamp_js_timeout_ms, click_dispatch_phase_for_step, compact_ax_tree, driver_error_is_retryable,
    element_wait_missing_observation, ensure_automatic_download_modifier_support,
    iframe_hop_ordinal, is_document_body_inspect, is_missing_css_node,
    should_retry_click_target_detach, should_retry_plain_click_target_drift,
    should_retry_transient_click_loss, snapshot_iframe_owners, text_matches, validate_clip,
    wait_should_retry_replaced_context, ChromiumWorker, ClickDispatchPhase, HttpBridgeState,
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
        !should_retry_transient_click_loss(ClickDispatchPhase::AfterPress, &closed_session, false),
        "a closed-session error after the press must stay a failure"
    );
    assert!(
        !should_retry_transient_click_loss(ClickDispatchPhase::BeforePress, &closed_session, true),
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
    let preflight_detached = super::pointer_check((super::PointerHit::Detached, None)).unwrap_err();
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
    let har_result = tokio::time::timeout(std::time::Duration::from_secs(1), har_receiver).await;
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
        serde_json::from_value::<std::collections::HashSet<_>>(serde_json::json!([3, 4])).unwrap();
    assert_eq!(snapshot_iframe_owners(&raw, None), expected);
}

#[test]
fn accessibility_snapshot_preserves_form_state_and_redacts_masked_values() {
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
        }]))
        .expect("valid CDP AX fixture");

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
        super::remove_disposable_profile_dir(&profiles_root, &symlink_session, &symlink_path).await;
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

#[test]
fn chromium_initiator_classifies_direct_url_and_ignores_stack_frame() {
    use chromiumoxide::cdp::browser_protocol::network::Initiator;

    let mut direct: Initiator = serde_json::from_value(serde_json::json!({
        "type": "parser",
        "url": "chrome-extension://abcdef/content.js"
    }))
    .unwrap();
    assert_eq!(super::chromium_initiator_is_extension(&direct), Some(true));
    direct.url = Some("https://example.test/".to_owned());
    assert_eq!(super::chromium_initiator_is_extension(&direct), Some(false));

    let from_stack: Initiator = serde_json::from_value(serde_json::json!({
        "type": "script",
        "url": "   ",
        "stack": {
            "callFrames": [{
                "functionName": "probe",
                "scriptId": "1",
                "url": "chrome-extension://abcdef/bg.js",
                "lineNumber": 0,
                "columnNumber": 0
            }]
        }
    }))
    .unwrap();
    assert_eq!(super::chromium_initiator_is_extension(&from_stack), None);

    let empty: Initiator = serde_json::from_value(serde_json::json!({
        "type": "other"
    }))
    .unwrap();
    assert_eq!(super::chromium_initiator_is_extension(&empty), None);
}
