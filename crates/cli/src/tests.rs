use super::doctor::{
    check_bootstrap_expiry, check_vision_acp, check_vision_provider, check_vision_upstream_key,
    run_doctor, run_doctor_fix, run_doctor_with_profile, vision_auth_discovery_check,
    vision_endpoint_unreachable_detail, DoctorColorMode, DoctorFixOptions, DoctorFixStatus,
    DoctorReport, DoctorStatus, BOOTSTRAP_EXPIRY_WARN_DAYS,
};
use super::*;
use auth_broker::{AuthCapabilities, AuthStrategy};
use clap::Parser;
use companion_protocol::{BrowserEngine, BrowserIdentity, CompanionCapabilities, PROTOCOL_VERSION};
use config::VisionConfig;
use config::VisionProviderConfig;
use std::collections::BTreeMap;
use types::{CompanionId, ProfileId};

fn sample_native_connect_request() -> NativeConnectRequest {
    NativeConnectRequest {
        protocol_version: PROTOCOL_VERSION,
        companion_id: CompanionId::new(),
        profile_id: ProfileId::new(),
        identity: BrowserIdentity {
            engine: BrowserEngine::Firefox,
            browser_name: "Firefox".into(),
            browser_version: "stable".into(),
            os: "macos".into(),
            profile_label: "default-release".into(),
        },
        capabilities: CompanionCapabilities {
            observe: true,
            navigate: true,
            native_input: false,
            tabs: true,
            frames: true,
            native_dialogs: false,
        },
        extension_build_id: None,
    }
}

#[test]
fn doctor_render_plain_preserves_status_text_without_ansi() {
    let mut report = DoctorReport::default();
    report.ok("config", "loaded".to_string());
    report.warn("model", "not loaded".to_string());
    report.fail("health", "unreachable".to_string());

    let mut output = Vec::new();
    report
        .render_to(&mut output, DoctorColorMode::Never)
        .unwrap();

    assert_eq!(
        String::from_utf8(output).unwrap(),
        "next: bobby doctor --fix\n\n[ok] config: loaded\n[warn] model: not loaded\n[fail] health: unreachable · fix: bobby doctor --fix\ndoctor: 1 failure(s), 1 warning(s)\n"
    );
}

#[test]
fn doctor_render_color_distinguishes_each_severity() {
    let mut report = DoctorReport::default();
    report.ok("config", "loaded".to_string());
    report.warn("model", "not loaded".to_string());
    report.fail("health", "unreachable".to_string());

    let mut output = Vec::new();
    report
        .render_to(&mut output, DoctorColorMode::Always)
        .unwrap();
    let output = String::from_utf8(output).unwrap();

    assert!(output.contains("[\u{1b}[32mok\u{1b}[0m] config: loaded"));
    assert!(output.contains("[\u{1b}[33mwarn\u{1b}[0m] model: not loaded"));
    assert!(
        output.contains("[\u{1b}[31mfail\u{1b}[0m] health: unreachable · fix: bobby doctor --fix")
    );
}

#[test]
fn doctor_render_color_keeps_zero_summary_counts_green() {
    let mut report = DoctorReport::default();
    report.ok("config", "loaded".to_string());
    let mut output = Vec::new();

    report
        .render_to(&mut output, DoctorColorMode::Always)
        .unwrap();
    let output = String::from_utf8(output).unwrap();

    assert!(output.contains("\u{1b}[32m0 failure(s)\u{1b}[0m"));
    assert!(output.contains("\u{1b}[32m0 warning(s)\u{1b}[0m"));
}

#[test]
fn doctor_cli_parses_fix_and_explicit_model_download() {
    let cli = Cli::try_parse_from(["bobby", "doctor", "--fix", "--download-model"])
        .expect("doctor repair flags should parse together");

    match cli.command {
        Some(CliCommand::Doctor {
            fix,
            download_model,
            ..
        }) => {
            assert!(fix);
            assert!(download_model);
        }
        _ => panic!("expected doctor command"),
    }
}

#[test]
fn doctor_cli_rejects_model_download_without_fix() {
    assert!(Cli::try_parse_from(["bobby", "doctor", "--download-model"]).is_err());
}

#[test]
fn doctor_cli_requires_explicit_fix_for_idempotency_downgrade() {
    assert!(Cli::try_parse_from(["bobby", "doctor", "--fix", "--downgrade-idempotency"]).is_ok());
    assert!(Cli::try_parse_from(["bobby", "doctor", "--downgrade-idempotency"]).is_err());
}

#[test]
fn doctor_cli_parses_json() {
    let cli = Cli::try_parse_from(["bobby", "doctor", "--json"]).unwrap();
    match cli.command {
        Some(CliCommand::Doctor { json, fix, .. }) => {
            assert!(json);
            assert!(!fix);
        }
        _ => panic!("expected doctor command"),
    }
}

#[test]
fn doctor_cli_parses_deployment_profile() {
    let cli = Cli::try_parse_from(["bobby", "doctor", "--profile", "headless-ci"]).unwrap();
    match cli.command {
        Some(CliCommand::Doctor { profile, .. }) => assert_eq!(
            profile,
            Some(deployment_profiles::DeploymentProfile::HeadlessCi)
        ),
        _ => panic!("expected doctor command"),
    }
}

#[test]
fn doctor_does_not_rewrite_bootstrap_capabilities() {
    let _lock = DOCTOR_ENV_LOCK.lock().unwrap();
    let _env = DoctorEnvGuard::clear();
    let root = tempfile::tempdir().unwrap();
    let config = doctor_config_fixture(root.path());
    let bootstrap = root.path().join("bootstrap.env");
    let material =
        bootstrap_local::generate_bootstrap(jiff::SignedDuration::from_hours(720)).unwrap();
    bootstrap_local::write_bootstrap_env(&bootstrap, &material, true).unwrap();
    let original = std::fs::read_to_string(&bootstrap).unwrap();
    let stripped = original.replace(",browser:fingerprint", "");
    assert_ne!(stripped, original);
    std::fs::write(&bootstrap, &stripped).unwrap();

    let report = run_doctor(Some(config), Some(bootstrap.clone()), false).unwrap();
    assert_eq!(std::fs::read_to_string(&bootstrap).unwrap(), stripped);
    assert_eq!(
        report.check("bootstrap-capabilities").unwrap().status,
        DoctorStatus::Warn
    );
}

#[test]
fn doctor_does_not_create_missing_storage_dirs() {
    let _lock = DOCTOR_ENV_LOCK.lock().unwrap();
    let env = DoctorEnvGuard::clear();
    env.set(
        "AUTOMATION_RUNTIME_BROWSER_SELECTION",
        r#"{"preference":{"mode":"managedChromium"}}"#,
    );
    let root = tempfile::tempdir().unwrap();
    let missing = root.path().join("not-created");
    let config = root.path().join("config.toml");
    std::fs::write(
        &config,
        format!(
            r#"[storage]
journal_path = "{0}/journal.jsonl"
checkpoints_dir = "{0}/checkpoints"
authority_path = "{0}/authority.json"
scheduler_journal_path = "{0}/scheduler-jobs.jsonl"

[browser]
artifacts_dir = "{0}/artifacts"
profiles_dir = "{1}/profiles"
headless = true
max_active = 1
upload_roots = []
downloads_dir = "{1}/downloads"
max_artifact_bytes = 1048576
max_screenshot_dimension = 1024
max_js_result_bytes = 65536
max_js_timeout_ms = 5000
"#,
            missing.display(),
            root.path().display(),
        ),
    )
    .unwrap();

    let report = run_doctor(
        Some(config),
        Some(root.path().join("missing-bootstrap.env")),
        false,
    )
    .unwrap();
    assert!(!missing.exists());
    assert_eq!(
        report.check("storage-journal-dir").unwrap().status,
        DoctorStatus::Fail
    );
}

#[test]
fn vision_connect_cli_supports_explicit_activation_and_download_consent() {
    let cli = Cli::try_parse_from([
        "bobby",
        "vision",
        "connect",
        "--yes",
        "--provider",
        "mlx",
        "--activate",
        "--download-model",
    ])
    .unwrap();
    match cli.command {
        Some(CliCommand::Vision {
            command: VisionCommands::Connect(args),
        }) => {
            assert!(args.activate);
            assert!(args.download_model);
        }
        _ => panic!("expected vision connect"),
    }
    assert!(Cli::try_parse_from([
        "bobby",
        "vision",
        "connect",
        "--yes",
        "--provider",
        "mlx",
        "--download-model",
    ])
    .is_err());
}

#[test]
fn doctor_fix_normalizes_selected_vision_once_without_changing_model() {
    let root = tempfile::tempdir().unwrap();
    let config_path = root.path().join("config.toml");
    std::fs::write(
        &config_path,
        r#"
[vision]
provider = "mlx"

[vision.providers.mlx]
base_url = "http://127.0.0.1:19101"
model = "mlx-community/example-selected"
"#,
    )
    .unwrap();

    assert!(super::doctor::repair_vision_config(&config_path).unwrap());
    let first = std::fs::read_to_string(&config_path).unwrap();
    assert!(first.contains("mlx-community/example-selected"));
    assert!(first.contains("[nodes.vision]"));

    assert!(!super::doctor::repair_vision_config(&config_path).unwrap());
    assert_eq!(std::fs::read_to_string(&config_path).unwrap(), first);
}

#[test]
fn native_host_descriptor_reads_do_not_trigger_refresh() {
    use notify::event::{AccessKind, AccessMode, CreateKind, ModifyKind, RemoveKind};
    use notify::{Event, EventKind};
    let path = Path::new("descriptor.json");
    for kind in [
        AccessKind::Read,
        AccessKind::Open(AccessMode::Read),
        AccessKind::Open(AccessMode::Any),
        AccessKind::Close(AccessMode::Read),
    ] {
        let event = Event::new(EventKind::Access(kind)).add_path(path.to_path_buf());
        assert!(!descriptor_event_requires_refresh(&event, path), "{kind:?}");
    }
    for kind in [
        EventKind::Create(CreateKind::File),
        EventKind::Modify(ModifyKind::Any),
        EventKind::Remove(RemoveKind::File),
        EventKind::Access(AccessKind::Close(AccessMode::Write)),
    ] {
        let event = Event::new(kind).add_path(path.to_path_buf());
        assert!(descriptor_event_requires_refresh(&event, path), "{kind:?}");
        assert!(!descriptor_event_requires_refresh(
            &event,
            Path::new("other.json")
        ));
    }
}

#[tokio::test]
async fn native_host_recovers_restarted_owner_on_the_same_port() {
    use companion_core::{CompanionServer, CompanionServerConfig};
    let root = tempfile::tempdir().unwrap();
    let descriptor = root.path().join("descriptor.json");
    let server_config = |bind_addr| CompanionServerConfig {
        bind_addr,
        pairing_code_ttl: Duration::from_secs(60),
        attachment_ttl: Duration::from_secs(60),
    };
    let first = CompanionServer::bind_loopback(server_config("127.0.0.1:0".parse().unwrap()))
        .await
        .unwrap();
    let addr = first.local_addr();
    let code = first.registry().issue_pairing_code().await;
    std::fs::write(
        &descriptor,
        serde_json::to_vec(&NativeHostDescriptor {
            endpoint: format!("ws://{addr}/v1/companion"),
            pairing_code: code.clone(),
            ownership_id: uuid::Uuid::new_v4().to_string(),
        })
        .unwrap(),
    )
    .unwrap();
    let config = follow_native_host_descriptor(
        NativeHostConfig::new(format!("ws://{addr}/v1/companion"), code),
        descriptor.clone(),
    )
    .unwrap();
    let (stream, mut extension) = tokio::io::duplex(2 * companion_core::MAX_NATIVE_MESSAGE_BYTES);
    let (reader, writer) = tokio::io::split(stream);
    let host = tokio::spawn(companion_core::run_native_host(reader, writer, config));
    companion_core::write_native_message(
        &mut extension,
        &serde_json::json!({"kind":"pair","input":sample_native_connect_request()}),
    )
    .await
    .unwrap();
    assert_eq!(
        companion_core::read_native_message(&mut extension)
            .await
            .unwrap()
            .unwrap()["kind"],
        "paired"
    );
    first.disconnect_clients();
    drop(first);
    let second = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Ok(server) = CompanionServer::bind_loopback(server_config(addr)).await {
                break server;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    std::fs::write(
        &descriptor,
        serde_json::to_vec(&NativeHostDescriptor {
            endpoint: format!("ws://{addr}/v1/companion"),
            pairing_code: second.registry().issue_pairing_code().await,
            ownership_id: uuid::Uuid::new_v4().to_string(),
        })
        .unwrap(),
    )
    .unwrap();
    let message = tokio::time::timeout(
        Duration::from_secs(2),
        companion_core::read_native_message(&mut extension),
    )
    .await
    .unwrap()
    .unwrap()
    .unwrap();
    assert_eq!(
        message["kind"], "paired",
        "a new owner must recover even when its endpoint is unchanged"
    );
    drop(extension);
    host.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_descriptor_change_is_reported_without_a_file_event() {
    let root = tempfile::tempdir().unwrap();
    let descriptor = root.path().join("descriptor.json");
    let (changed, mut changes) = tokio::sync::watch::channel(0_u64);
    recheck_descriptor(
        descriptor.clone(),
        std::sync::Arc::new(changed),
        Duration::from_millis(20),
    );
    std::fs::write(&descriptor, b"{}").unwrap();
    tokio::time::timeout(Duration::from_secs(5), changes.changed())
        .await
        .expect("the recheck must report the new descriptor")
        .unwrap();
}

#[tokio::test]
async fn a_descriptor_replacement_with_matching_metadata_is_reported_without_a_file_event() {
    let root = tempfile::tempdir().unwrap();
    let descriptor = root.path().join("descriptor.json");
    let pending = root.path().join("pending.json");
    let modified = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    for (path, port) in [(&descriptor, 4010), (&pending, 4011)] {
        let file = std::fs::File::create(path).unwrap();
        serde_json::to_writer(
            &file,
            &NativeHostDescriptor {
                endpoint: format!("ws://127.0.0.1:{port}/v1/companion"),
                pairing_code: "pairing-code".into(),
                ownership_id: "owner".into(),
            },
        )
        .unwrap();
        file.set_modified(modified).unwrap();
    }
    let original = std::fs::metadata(&descriptor).unwrap();
    let (changed, mut changes) = tokio::sync::watch::channel(0_u64);
    recheck_descriptor(
        descriptor.clone(),
        std::sync::Arc::new(changed),
        Duration::from_millis(20),
    );

    std::fs::rename(pending, &descriptor).unwrap();
    let replacement = std::fs::metadata(&descriptor).unwrap();
    assert_eq!(original.len(), replacement.len());
    assert_eq!(
        original.modified().unwrap(),
        replacement.modified().unwrap()
    );

    tokio::time::timeout(Duration::from_secs(5), changes.changed())
        .await
        .expect("the recheck must report the replaced descriptor")
        .unwrap();
}

#[tokio::test]
async fn native_host_follows_atomic_descriptor_reassignment() {
    use companion_core::{CompanionServer, CompanionServerConfig};
    let root = tempfile::tempdir().unwrap();
    let descriptor = root.path().join("descriptor.json");
    let first = CompanionServer::bind_loopback(CompanionServerConfig {
        bind_addr: "127.0.0.1:0".parse().unwrap(),
        pairing_code_ttl: Duration::from_secs(60),
        attachment_ttl: Duration::from_secs(60),
    })
    .await
    .unwrap();
    let second = CompanionServer::bind_loopback(CompanionServerConfig {
        bind_addr: "127.0.0.1:0".parse().unwrap(),
        pairing_code_ttl: Duration::from_secs(60),
        attachment_ttl: Duration::from_secs(60),
    })
    .await
    .unwrap();
    let config = follow_native_host_descriptor(
        NativeHostConfig::new(
            format!("ws://{}/v1/companion", first.local_addr()),
            first.registry().issue_pairing_code().await,
        ),
        descriptor.clone(),
    )
    .unwrap();
    let (stream, mut extension) = tokio::io::duplex(2 * companion_core::MAX_NATIVE_MESSAGE_BYTES);
    let (reader, writer) = tokio::io::split(stream);
    let host = tokio::spawn(companion_core::run_native_host(reader, writer, config));
    companion_core::write_native_message(
        &mut extension,
        &serde_json::json!({"kind":"pair","input":sample_native_connect_request()}),
    )
    .await
    .unwrap();
    assert_eq!(
        companion_core::read_native_message(&mut extension)
            .await
            .unwrap()
            .unwrap()["kind"],
        "paired"
    );
    let pending = root.path().join("pending.json");
    std::fs::write(
        &pending,
        serde_json::to_vec(&NativeHostDescriptor {
            endpoint: format!("ws://{}/v1/companion", second.local_addr()),
            pairing_code: second.registry().issue_pairing_code().await,
            ownership_id: uuid::Uuid::new_v4().to_string(),
        })
        .unwrap(),
    )
    .unwrap();
    std::fs::hard_link(&pending, &descriptor).unwrap();
    std::fs::remove_file(pending).unwrap();
    let paired = tokio::time::timeout(
        Duration::from_secs(5),
        companion_core::read_native_message(&mut extension),
    )
    .await
    .expect("native relay must follow the published fallback endpoint")
    .unwrap()
    .unwrap();
    assert_eq!(paired["kind"], "paired");
    drop(extension);
    host.await.unwrap().unwrap();
}

#[tokio::test]
async fn native_host_enroll_maps_missing_defaults() {
    let root = tempfile::tempdir().unwrap();
    let enroll = NativeHostFirefoxEnroll::new(root.path().to_path_buf(), Duration::from_secs(5));
    let error = enroll
        .enroll_and_wait_for_pair(sample_native_connect_request())
        .await
        .unwrap_err();
    assert_eq!(error, EnrollHostError::DefaultsMissing);
    assert_eq!(error.code(), "defaultsMissing");
}

#[tokio::test]
async fn native_host_enroll_maps_missing_bidi_endpoint() {
    let root = tempfile::tempdir().unwrap();
    let profile_dir = root.path().join("firefox-profile");
    std::fs::create_dir_all(&profile_dir).unwrap();
    let defaults = FirefoxEnrollDefaults {
        profile_dir,
        companion_bind: "127.0.0.1:9876".parse().unwrap(),
        descriptor_path: root.path().join("firefox-native-host-descriptor.json"),
    };
    write_enroll_defaults(&enroll_defaults_path(root.path()), &defaults).unwrap();
    let enroll = NativeHostFirefoxEnroll::new(root.path().to_path_buf(), Duration::from_secs(5));
    let error = enroll
        .enroll_and_wait_for_pair(sample_native_connect_request())
        .await
        .unwrap_err();
    assert_eq!(error, EnrollHostError::BidiMissing);
    assert_eq!(error.code(), "bidiMissing");
}

fn write_test_bidi_endpoint(profile_dir: &Path) {
    std::fs::create_dir_all(profile_dir).unwrap();
    std::fs::write(
        profile_dir.join("WebDriverBiDiServer.json"),
        br#"{"ws_host":"127.0.0.1","ws_port":9222}"#,
    )
    .unwrap();
}

#[tokio::test]
async fn native_host_enroll_uses_live_descriptor_without_temp_bind() {
    use companion_core::{CompanionServer, CompanionServerConfig};

    let root = tempfile::tempdir().unwrap();
    let profile_dir = root.path().join("firefox-profile");
    write_test_bidi_endpoint(&profile_dir);

    let server = CompanionServer::bind_loopback(CompanionServerConfig {
        bind_addr: "127.0.0.1:0".parse().unwrap(),
        pairing_code_ttl: Duration::from_secs(60),
        attachment_ttl: Duration::from_secs(300),
    })
    .await
    .unwrap();
    let bind = server.local_addr();
    let pairing_code = server.registry().issue_pairing_code().await;
    let descriptor_path = root.path().join("firefox-native-host-descriptor.json");
    let descriptor = NativeHostDescriptor {
        endpoint: format!("ws://{bind}/v1/companion"),
        pairing_code: pairing_code.clone(),
        ownership_id: uuid::Uuid::new_v4().to_string(),
    };
    std::fs::write(&descriptor_path, serde_json::to_vec(&descriptor).unwrap()).unwrap();

    let defaults = FirefoxEnrollDefaults {
        profile_dir,
        // Same bind serve holds — bootstrap would AddrInUse if attempted.
        companion_bind: bind,
        descriptor_path,
    };
    write_enroll_defaults(&enroll_defaults_path(root.path()), &defaults).unwrap();

    let enroll = NativeHostFirefoxEnroll::new(root.path().to_path_buf(), Duration::from_secs(5));
    let config = enroll
        .enroll_and_wait_for_pair(sample_native_connect_request())
        .await
        .expect("live descriptor enroll must succeed without temp bind");
    let state = enroll.state.lock().await;
    assert!(state.used_live_descriptor);
    assert!(state.enrollment.is_none());
    drop(state);

    // Config must authenticate against the live listener.
    let request = config
        .pair_request(sample_native_connect_request())
        .expect("pair request from live descriptor");
    let _ = request;
    assert!(pairing_code.len() > 8);
    drop(server);
}

#[tokio::test]
async fn native_host_enroll_reassigns_occupied_port_without_live_descriptor() {
    let root = tempfile::tempdir().unwrap();
    let profile_dir = root.path().join("firefox-profile");
    write_test_bidi_endpoint(&profile_dir);

    let holder = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let bind = holder.local_addr().unwrap();
    let defaults = FirefoxEnrollDefaults {
        profile_dir,
        companion_bind: bind,
        // No descriptor file — live path unavailable.
        descriptor_path: root.path().join("missing-descriptor.json"),
    };
    write_enroll_defaults(&enroll_defaults_path(root.path()), &defaults).unwrap();

    let enroll = NativeHostFirefoxEnroll::new(root.path().to_path_buf(), Duration::from_secs(5));
    let _config = enroll
        .enroll_and_wait_for_pair(sample_native_connect_request())
        .await
        .expect("native-host enrollment must reassign an occupied port");
    let descriptor: NativeHostDescriptor = serde_json::from_slice(
        &std::fs::read(root.path().join("missing-descriptor.json")).unwrap(),
    )
    .unwrap();
    assert_ne!(
        Url::parse(&descriptor.endpoint).unwrap().port(),
        Some(bind.port())
    );
    drop(holder);
}

#[cfg(unix)]
#[test]
fn installed_native_host_wrapper_passes_descriptor_without_environment_injection() {
    let root = std::env::temp_dir().join(format!(
        "bobby-native-host-install-{}",
        uuid::Uuid::new_v4()
    ));
    let wrapper = root.join("firefox-native-host");
    let manifest = root.join("com.bobby_browser.companion.json");
    let descriptor = root.join("dynamic-descriptor.json");
    let config = NativeHostInstallConfig {
        wrapper_path: wrapper.clone(),
        manifest_path: manifest.clone(),
        cli_path: PathBuf::from("/bin/echo"),
        descriptor_path: descriptor.clone(),
    };
    install_native_host(config.clone()).unwrap();
    install_native_host(config).unwrap();
    let output = std::process::Command::new(&wrapper)
        .env_remove("AUTOMATION_RUNTIME_FIREFOX_DESCRIPTOR")
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("firefox-native-host --descriptor"));
    assert!(stdout.contains(descriptor.to_str().unwrap()));
    assert!(!stdout.contains("AUTOMATION_RUNTIME_FIREFOX_DESCRIPTOR"));
    let installed: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&manifest).unwrap()).unwrap();
    assert_eq!(installed["path"], wrapper.to_string_lossy().as_ref());
    assert!(!String::from_utf8_lossy(&std::fs::read(&wrapper).unwrap()).contains("pairing"));
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(
        std::fs::metadata(&wrapper).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::metadata(&manifest).unwrap().permissions().mode() & 0o777,
        0o600
    );
    std::fs::remove_file(wrapper).unwrap();
    std::fs::remove_file(manifest).unwrap();
    std::fs::remove_file(root.join("com.bobby_browser.companion.install.lock")).unwrap();
    std::fs::remove_dir(root).unwrap();
}

#[test]
fn native_host_installation_never_clobbers_operator_owned_files() {
    let root = std::env::temp_dir().join(format!(
        "bobby-native-host-no-clobber-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&root).unwrap();
    let wrapper = root.join("firefox-native-host");
    let manifest = root.join("com.bobby_browser.companion.json");
    let original = b"operator-owned";
    std::fs::write(&wrapper, original).unwrap();
    let result = install_native_host(NativeHostInstallConfig {
        wrapper_path: wrapper.clone(),
        manifest_path: manifest.clone(),
        cli_path: PathBuf::from("/bin/echo"),
        descriptor_path: root.join("dynamic-descriptor.json"),
    });
    assert!(result.is_err());
    assert_eq!(std::fs::read(&wrapper).unwrap(), original);
    assert!(!manifest.exists());
    std::fs::remove_file(wrapper).unwrap();
    std::fs::remove_file(root.join("com.bobby_browser.companion.install.lock")).unwrap();
    std::fs::remove_dir(root).unwrap();
}

#[test]
fn native_host_wrapper_ownership_requires_exact_generated_grammar() {
    for managed in [
        b"#!/bin/sh\nexec '/opt/bobby' firefox-native-host --descriptor '/tmp/descriptor.json'\n"
            .as_slice(),
        b"#!/bin/sh\nexec '/opt/bob'\\''by' firefox-native-host --descriptor '/tmp/descriptor with space.json'\n"
            .as_slice(),
    ] {
        assert!(is_bobby_managed_wrapper(managed), "managed: {managed:?}");
    }

    for operator_owned in [
        b"#!/bin/sh\n# example firefox-native-host --descriptor config.json\nexec /opt/operator\n"
            .as_slice(),
        b"#!/bin/sh\nexec /opt/operator\nprintf ' firefox-native-host --descriptor '\n"
            .as_slice(),
        b"#!/bin/sh\n'/opt/bobby' firefox-native-host --descriptor '/tmp/descriptor.json'\n"
            .as_slice(),
        b"#!/bin/sh\nexec '/opt/bobby' firefox-native-host --descriptor '/tmp/descriptor.json'\necho extra\n"
            .as_slice(),
        b"#!/bin/sh\nexec '/opt/bobby firefox-native-host --descriptor '/tmp/descriptor.json'\n"
            .as_slice(),
        b"#!/bin/sh\nexec '/opt/bobby' other-command --descriptor '/tmp/descriptor.json'\n"
            .as_slice(),
        b"\xff\xfe".as_slice(),
    ] {
        assert!(
            !is_bobby_managed_wrapper(operator_owned),
            "operator-owned: {operator_owned:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn native_host_installation_upgrades_bobby_managed_files() {
    let root = std::env::temp_dir().join(format!(
        "bobby-native-host-upgrade-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&root).unwrap();
    let wrapper = root.join("firefox-native-host");
    let manifest = root.join("com.bobby_browser.companion.json");
    let descriptor = root.join("dynamic-descriptor.json");
    let first = NativeHostInstallConfig {
        wrapper_path: wrapper.clone(),
        manifest_path: manifest.clone(),
        cli_path: PathBuf::from("/bin/echo"),
        descriptor_path: descriptor.clone(),
    };
    install_native_host(first).unwrap();

    // Stale key order + different bobby path (common upgrade / make firefox case).
    let stale_manifest = br#"{
  "name": "com.bobby_browser.companion",
  "description": "Bobby Browser Firefox companion native host",
  "path": "/tmp/old-wrapper",
  "type": "stdio",
  "allowed_extensions": [
"firefox-companion@bobby-browser.local"
  ]
}"#;
    std::fs::write(&manifest, stale_manifest).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&manifest).unwrap().permissions();
        perms.set_mode(0o600);
        std::fs::set_permissions(&manifest, perms).unwrap();
    }
    std::fs::write(
        &wrapper,
        b"#!/bin/sh\nexec '/old/bobby' firefox-native-host --descriptor '/old/descriptor.json'\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&wrapper).unwrap().permissions();
        perms.set_mode(0o700);
        std::fs::set_permissions(&wrapper, perms).unwrap();
    }

    let upgraded = NativeHostInstallConfig {
        wrapper_path: wrapper.clone(),
        manifest_path: manifest.clone(),
        cli_path: PathBuf::from("/usr/bin/true"),
        descriptor_path: descriptor.clone(),
    };
    install_native_host(upgraded.clone()).unwrap();
    install_native_host(upgraded).unwrap();

    let wrapper_text = String::from_utf8(std::fs::read(&wrapper).unwrap()).unwrap();
    assert!(wrapper_text.contains("/usr/bin/true"));
    assert!(!wrapper_text.contains("/old/bobby"));
    let installed: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&manifest).unwrap()).unwrap();
    assert_eq!(installed["path"], wrapper.to_string_lossy().as_ref());
    assert_eq!(
        installed["allowed_extensions"][0],
        "firefox-companion@bobby-browser.local"
    );

    std::fs::remove_file(wrapper).unwrap();
    std::fs::remove_file(manifest).unwrap();
    std::fs::remove_file(root.join("com.bobby_browser.companion.install.lock")).unwrap();
    std::fs::remove_dir(root).unwrap();
}

#[test]
fn native_host_manifest_conflict_rolls_back_wrapper_created_by_attempt() {
    let root = std::env::temp_dir().join(format!(
        "bobby-native-host-manifest-conflict-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&root).unwrap();
    let wrapper = root.join("firefox-native-host");
    let manifest = root.join("com.bobby_browser.companion.json");
    let original = b"operator-owned-manifest";
    std::fs::write(&manifest, original).unwrap();

    let result = install_native_host(NativeHostInstallConfig {
        wrapper_path: wrapper.clone(),
        manifest_path: manifest.clone(),
        cli_path: PathBuf::from("/bin/echo"),
        descriptor_path: root.join("dynamic-descriptor.json"),
    });

    assert!(result.is_err());
    assert!(!wrapper.exists());
    assert_eq!(std::fs::read(&manifest).unwrap(), original);
    std::fs::remove_file(manifest).unwrap();
    std::fs::remove_file(root.join("com.bobby_browser.companion.install.lock")).unwrap();
    std::fs::remove_dir(root).unwrap();
}

#[cfg(unix)]
#[test]
fn native_host_replacement_rollback_restores_original_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let root = std::env::temp_dir().join(format!(
        "bobby-native-host-rollback-mode-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&root).unwrap();
    let wrapper = root.join("firefox-native-host");
    let original =
        b"#!/bin/sh\nexec '/old/bobby' firefox-native-host --descriptor '/old/descriptor.json'\n";
    std::fs::write(&wrapper, original).unwrap();
    let mut permissions = std::fs::metadata(&wrapper).unwrap().permissions();
    permissions.set_mode(0o750);
    std::fs::set_permissions(&wrapper, permissions).unwrap();

    let outcome = install_exact_file(
        &wrapper,
        b"#!/bin/sh\nexec '/new/bobby' firefox-native-host --descriptor '/new/descriptor.json'\n",
        0o700,
        NativeHostFileKind::Wrapper,
    )
    .unwrap();
    outcome.rollback(&wrapper).unwrap();

    assert_eq!(std::fs::read(&wrapper).unwrap(), original);
    assert_eq!(
        std::fs::metadata(&wrapper).unwrap().permissions().mode() & 0o777,
        0o750
    );
    std::fs::remove_file(wrapper).unwrap();
    std::fs::remove_dir(root).unwrap();
}

#[test]
fn native_host_replacement_rollback_reports_restore_failure() {
    let root = std::env::temp_dir().join(format!(
        "bobby-native-host-rollback-failure-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&root).unwrap();
    let wrapper = root.join("firefox-native-host");
    std::fs::write(
        &wrapper,
        b"#!/bin/sh\nexec '/old/bobby' firefox-native-host --descriptor '/old/descriptor.json'\n",
    )
    .unwrap();
    let outcome = install_exact_file(
        &wrapper,
        b"#!/bin/sh\nexec '/new/bobby' firefox-native-host --descriptor '/new/descriptor.json'\n",
        0o700,
        NativeHostFileKind::Wrapper,
    )
    .unwrap();
    std::fs::remove_file(&wrapper).unwrap();
    std::fs::create_dir(&wrapper).unwrap();

    let error = outcome.rollback(&wrapper).unwrap_err();
    assert_ne!(error.kind(), std::io::ErrorKind::NotFound);

    std::fs::remove_dir(wrapper).unwrap();
    std::fs::remove_dir(root).unwrap();
}

#[cfg(unix)]
#[test]
fn concurrent_identical_native_host_installers_are_both_successful() {
    let root = std::env::temp_dir().join(format!(
        "bobby-native-host-concurrent-{}",
        uuid::Uuid::new_v4()
    ));
    let config = NativeHostInstallConfig {
        wrapper_path: root.join("firefox-native-host"),
        manifest_path: root.join("com.bobby_browser.companion.json"),
        cli_path: PathBuf::from("/bin/echo"),
        descriptor_path: root.join("dynamic-descriptor.json"),
    };
    let barrier = Arc::new(std::sync::Barrier::new(3));
    let attempts = (0..2)
        .map(|_| {
            let config = config.clone();
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                install_native_host(config)
            })
        })
        .collect::<Vec<_>>();
    barrier.wait();
    for attempt in attempts {
        attempt.join().unwrap().unwrap();
    }
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(
        std::fs::metadata(&config.wrapper_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::metadata(&config.manifest_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    std::fs::remove_file(config.wrapper_path).unwrap();
    std::fs::remove_file(config.manifest_path).unwrap();
    std::fs::remove_file(root.join("com.bobby_browser.companion.install.lock")).unwrap();
    std::fs::remove_dir(root).unwrap();
}

#[test]
fn runtime_stop_clap_parses_disconnect_agents() {
    use clap::Parser;
    for (args, expected) in [
        (vec!["bobby", "runtime", "stop"], false),
        (
            vec!["bobby", "runtime", "stop", "--disconnect-agents"],
            true,
        ),
    ] {
        match Cli::try_parse_from(args).unwrap().command {
            Some(CliCommand::Runtime {
                command: runtime_scopes::RuntimeCommand::Stop { disconnect_agents },
            }) => assert_eq!(disconnect_agents, expected),
            _ => panic!("unexpected parse"),
        }
    }
}

#[test]
fn runtime_restart_clap_parses_with_and_without_force() {
    use clap::Parser;
    let plain = Cli::try_parse_from(["bobby", "runtime", "restart"]).unwrap();
    assert!(matches!(
        plain.command,
        Some(CliCommand::Runtime {
            command: runtime_scopes::RuntimeCommand::Restart {
                force: false,
                disconnect_agents: false
            }
        })
    ));
    let forced = Cli::try_parse_from([
        "bobby",
        "--team",
        "dev",
        "runtime",
        "restart",
        "--force",
        "--disconnect-agents",
    ])
    .unwrap();
    assert!(matches!(
        forced.command,
        Some(CliCommand::Runtime {
            command: runtime_scopes::RuntimeCommand::Restart {
                force: true,
                disconnect_agents: true
            }
        })
    ));
}

#[test]
fn jobs_submit_clap_parses_required_name() {
    use clap::Parser;
    let cli = Cli::try_parse_from([
        "bobby",
        "jobs",
        "submit",
        "--name",
        "echo",
        "--payload",
        r#"{"ok":true}"#,
        "--priority",
        "high",
        "--max-retries",
        "1",
        "--timeout-ms",
        "5000",
        "--idempotency-key",
        "k1",
    ])
    .unwrap();
    match cli.command {
        Some(CliCommand::Jobs {
            command:
                JobsCommand::Submit {
                    name,
                    payload,
                    priority,
                    max_retries,
                    timeout_ms,
                    idempotency_key,
                    ..
                },
        }) => {
            assert_eq!(name, "echo");
            assert_eq!(payload, r#"{"ok":true}"#);
            assert_eq!(priority, jobs_client::JobPriorityArg::High);
            assert_eq!(max_retries, 1);
            assert_eq!(timeout_ms, Some(5000));
            assert_eq!(idempotency_key.as_deref(), Some("k1"));
        }
        _ => panic!("unexpected jobs submit parse"),
    }
}

#[test]
fn jobs_status_and_cancel_clap_parse_job_id() {
    use clap::Parser;
    let status = Cli::try_parse_from(["bobby", "jobs", "status", "job-123"]).unwrap();
    match status.command {
        Some(CliCommand::Jobs {
            command: JobsCommand::Status { job_id, .. },
        }) => assert_eq!(job_id, "job-123"),
        _ => panic!("unexpected status parse"),
    }
    let cancel = Cli::try_parse_from(["bobby", "jobs", "cancel", "job-456"]).unwrap();
    match cancel.command {
        Some(CliCommand::Jobs {
            command: JobsCommand::Cancel { job_id, .. },
        }) => assert_eq!(job_id, "job-456"),
        _ => panic!("unexpected cancel parse"),
    }
}

#[test]
fn openshell_clap_parses_install_provision_revoke() {
    use clap::Parser;
    let install = Cli::try_parse_from([
        "bobby",
        "openshell",
        "install",
        "--mcp-host",
        "host.containers.internal",
        "--mcp-port",
        "8888",
    ])
    .unwrap();
    match install.command {
        Some(CliCommand::Openshell {
            command:
                OpenshellCommand::Install {
                    mcp_host,
                    mcp_port,
                    agent,
                    agent_binary,
                    ..
                },
        }) => {
            assert_eq!(mcp_host, "host.containers.internal");
            assert_eq!(mcp_port, 8888);
            assert_eq!(agent, openshell::OpenshellAgent::Codex);
            assert_eq!(agent_binary, None);
        }
        _ => panic!("unexpected openshell install parse"),
    }
    let claude =
        Cli::try_parse_from(["bobby", "openshell", "install", "--agent", "claude"]).unwrap();
    match claude.command {
        Some(CliCommand::Openshell {
            command: OpenshellCommand::Install { agent, .. },
        }) => assert_eq!(agent, openshell::OpenshellAgent::Claude),
        _ => panic!("unexpected Claude OpenShell install parse"),
    }
    let custom = Cli::try_parse_from([
        "bobby",
        "openshell",
        "install",
        "--agent-binary",
        "/opt/agents/custom",
    ])
    .unwrap();
    match custom.command {
        Some(CliCommand::Openshell {
            command: OpenshellCommand::Install { agent_binary, .. },
        }) => assert_eq!(agent_binary.as_deref(), Some("/opt/agents/custom")),
        _ => panic!("unexpected custom-binary OpenShell install parse"),
    }
    let provision = Cli::try_parse_from([
        "bobby",
        "openshell",
        "provision",
        "--sandbox",
        "demo-1",
        "--capabilities-preset",
        "agent",
    ])
    .unwrap();
    match provision.command {
        Some(CliCommand::Openshell {
            command:
                OpenshellCommand::Provision {
                    sandbox,
                    capabilities_preset,
                    ..
                },
        }) => {
            assert_eq!(sandbox, "demo-1");
            assert_eq!(
                capabilities_preset,
                openshell::OpenshellCapabilityPreset::Agent
            );
        }
        _ => panic!("unexpected openshell provision parse"),
    }
    let revoke =
        Cli::try_parse_from(["bobby", "openshell", "revoke", "--sandbox", "demo-1"]).unwrap();
    match revoke.command {
        Some(CliCommand::Openshell {
            command: OpenshellCommand::Revoke { sandbox, .. },
        }) => assert_eq!(sandbox, "demo-1"),
        _ => panic!("unexpected openshell revoke parse"),
    }
}

#[test]
fn context_command_parses() {
    use clap::Parser;
    let parsed = Cli::try_parse_from([
        "bobby",
        "context",
        "forget",
        "https://example.com",
        "--profile",
        "profile-a",
    ])
    .unwrap();
    match parsed.command {
        Some(CliCommand::Context {
            config: None,
            command:
                ContextCommands::Forget {
                    site,
                    profile,
                    dir: None,
                },
        }) => {
            assert_eq!(site, "https://example.com");
            assert_eq!(profile, "profile-a");
        }
        _ => panic!("unexpected context parse"),
    }
}

#[tokio::test]
async fn context_forget_is_immediate_and_total() {
    let root = tempfile::tempdir().unwrap();
    let (store, _) = context_store::ContextStore::open(root.path(), "profile-a")
        .await
        .unwrap();
    let mut intents = std::collections::BTreeMap::new();
    intents.insert(
        "fill".to_string(),
        context_store::IntentStats {
            success_count: 1,
            failure_count: 0,
            last_verified_day: Some(100),
            source: None,
        },
    );
    let mut forms = std::collections::BTreeMap::new();
    forms.insert(
        "page".to_string(),
        context_store::FormContext {
            controls: vec![context_store::ControlContext {
                role: "textbox".into(),
                accessible_name: "Email".into(),
                ordinal: None,
                form_membership: "page".into(),
                intents,
            }],
        },
    );
    let mut pages = std::collections::BTreeMap::new();
    pages.insert(
        "/login".to_string(),
        context_store::PageContext {
            forms,
            ..Default::default()
        },
    );
    store
        .upsert_site(
            "https://example.com",
            context_store::SiteContext {
                pages,
                ..context_store::SiteContext::default()
            },
        )
        .await;
    assert!(store.flush().await.is_empty());
    drop(store);

    run_context(
        ContextCommands::Forget {
            site: "https://example.com".to_string(),
            profile: "profile-a".to_string(),
            dir: Some(root.path().to_path_buf()),
        },
        Some(root.path().join("missing-config.toml")),
    )
    .await
    .unwrap();

    let (reopened, report) = context_store::ContextStore::open(root.path(), "profile-a")
        .await
        .unwrap();
    assert_eq!(report.sites_loaded, 0);
    assert!(reopened.list_sites().await.is_empty());
    assert!(std::fs::read_dir(reopened.root())
        .unwrap()
        .all(|entry| !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .ends_with(".json")));
}

#[test]
fn doctor_report_counts_and_indexes_checks() {
    let mut report = DoctorReport::default();
    report.ok("a", "fine".to_string());
    report.warn("b", "meh".to_string());
    report.fail("c", "broken".to_string());
    report.fail("d", "also broken".to_string());

    assert_eq!(report.failures(), 2);
    assert_eq!(report.warnings(), 1);
    assert_eq!(report.check("c").unwrap().status, DoctorStatus::Fail);
    assert!(report.check("missing").is_none());
}

#[test]
fn doctor_json_includes_groups_and_null_next_when_healthy() {
    let mut report = DoctorReport::default();
    report.ok("config", "built-in defaults (no config file)".to_string());
    report.ok("healthz", "not running".to_string());
    let mut buf = Vec::new();
    report.render_json_to(&mut buf).unwrap();
    let v: serde_json::Value = serde_json::from_slice(&buf).unwrap();
    assert_eq!(v["version"], 1);
    assert_eq!(v["failures"], 0);
    assert!(v["nextAction"].is_null());
    assert_eq!(v["groups"][0]["name"], "setup");
    assert_eq!(v["groups"][1]["name"], "runtime");
}

#[test]
fn doctor_next_action_prefers_first_fail() {
    let mut report = DoctorReport::default();
    report.warn("healthz", "down".to_string());
    report.fail("bootstrap-expiry", "expired".to_string());
    let next = report.next_action().unwrap();
    assert_eq!(next.command, "bobby init --force");
}

#[test]
fn bootstrap_expiry_check_fails_when_expired_warns_when_near_and_passes_beyond() {
    let expired =
        check_bootstrap_expiry(types::WireTimestamp::now() - jiff::SignedDuration::from_hours(1));
    assert_eq!(expired.status, DoctorStatus::Fail);
    assert!(expired.detail.contains("expired"));

    let soon = check_bootstrap_expiry(
        types::WireTimestamp::now()
            + jiff::SignedDuration::from_hours(
                (BOOTSTRAP_EXPIRY_WARN_DAYS - 1)
                    .checked_mul(24)
                    .expect("duration overflow"),
            ),
    );
    assert_eq!(soon.status, DoctorStatus::Warn);
    assert!(soon.detail.contains("expires in"));

    let later = check_bootstrap_expiry(
        types::WireTimestamp::now()
            + jiff::SignedDuration::from_hours(
                (BOOTSTRAP_EXPIRY_WARN_DAYS + 10)
                    .checked_mul(24)
                    .expect("duration overflow"),
            ),
    );
    assert_eq!(later.status, DoctorStatus::Ok);
    assert!(later.detail.contains("valid"));
}

/// `run_doctor` reads process env; serialize these tests and restore every
/// variable they touch so they cannot leak into each other or the host.
struct DoctorEnvGuard {
    saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
    _home: tempfile::TempDir,
}

impl DoctorEnvGuard {
    const VARS: [&'static str; 12] = [
        "AUTOMATION_RUNTIME_BROWSER_SELECTION",
        "AUTOMATION_RUNTIME_BOOTSTRAP_TOKEN",
        "AUTOMATION_RUNTIME_BOOTSTRAP_PRINCIPAL",
        "AUTOMATION_RUNTIME_BOOTSTRAP_CAPABILITIES",
        "AUTOMATION_RUNTIME_BOOTSTRAP_EXPIRES_AT",
        "BOBBY_BROWSER_BOOTSTRAP_ENV",
        "BOBBY_BROWSER_SCOPE_DIR",
        "BOBBY_VISION_TOKEN",
        "HOME",
        "OPENAI_API_KEY",
        "PATH",
        "XDG_CONFIG_HOME",
    ];

    /// Clears the variables and gives doctor an empty home, so it never
    /// reads this machine's scope, running runtime, or host configs.
    fn clear() -> Self {
        let saved = Self::VARS
            .iter()
            .map(|name| {
                let value = std::env::var_os(name);
                unsafe { std::env::remove_var(name) };
                (*name, value)
            })
            .collect();
        let home = tempfile::tempdir().unwrap();
        #[cfg(target_os = "macos")]
        std::fs::create_dir_all(home.path().join("Library/Application Support")).unwrap();
        unsafe {
            std::env::set_var("HOME", home.path());
            std::env::set_var("XDG_CONFIG_HOME", home.path().join(".config"));
        }
        Self { saved, _home: home }
    }

    fn set(&self, name: &str, value: &str) {
        assert!(Self::VARS.contains(&name));
        unsafe { std::env::set_var(name, value) };
    }
}

impl Drop for DoctorEnvGuard {
    fn drop(&mut self) {
        for (name, value) in &self.saved {
            match value {
                Some(value) => unsafe { std::env::set_var(name, value) },
                None => unsafe { std::env::remove_var(name) },
            }
        }
    }
}

use crate::onboarding::INSTALL_ENV_LOCK as DOCTOR_ENV_LOCK;

fn doctor_config_fixture(root: &Path) -> PathBuf {
    let path = root.join("config.toml");
    let text = format!(
        r#"[server]
host = "127.0.0.1"
port = 17987

[browser]
profiles_dir = "{0}/profiles"
headless = true
max_active = 1
upload_roots = []
downloads_dir = "{0}/downloads"
artifacts_dir = "{0}/artifacts"
max_artifact_bytes = 1048576
max_screenshot_dimension = 1024
max_js_result_bytes = 65536
max_js_timeout_ms = 5000

[storage]
journal_path = "{0}/storage/journal.jsonl"
checkpoints_dir = "{0}/storage/checkpoints"
authority_path = "{0}/storage/authority.json"
scheduler_journal_path = "{0}/storage/scheduler-jobs.jsonl"
"#,
        root.display()
    );
    std::fs::write(&path, text).unwrap();
    for dir in [
        "profiles",
        "downloads",
        "artifacts",
        "storage",
        "storage/checkpoints",
    ] {
        std::fs::create_dir_all(root.join(dir)).unwrap();
    }
    path
}

#[test]
fn doctor_validates_the_selected_deployment_profile() {
    let _lock = DOCTOR_ENV_LOCK.lock().unwrap();
    let env = DoctorEnvGuard::clear();
    env.set(
        "AUTOMATION_RUNTIME_BROWSER_SELECTION",
        r#"{"preference":{"mode":"managedChromium"}}"#,
    );
    let root = tempfile::tempdir().unwrap();
    let config = doctor_config_fixture(root.path());
    let bootstrap = root.path().join("bootstrap.env");
    let material =
        bootstrap_local::generate_bootstrap(jiff::SignedDuration::from_hours(720)).unwrap();
    bootstrap_local::write_bootstrap_env(&bootstrap, &material, true).unwrap();

    let report = run_doctor_with_profile(
        Some(config),
        Some(bootstrap),
        false,
        Some(deployment_profiles::DeploymentProfile::HeadlessCi),
    )
    .unwrap();
    for name in [
        "deployment-profile",
        "deployment-transport",
        "deployment-auth",
        "deployment-bind",
        "deployment-browser",
        "deployment-storage",
    ] {
        assert_eq!(report.check(name).unwrap().status, DoctorStatus::Ok);
    }
}

#[test]
fn doctor_flags_a_malformed_config_and_skips_dependent_checks() {
    let _lock = DOCTOR_ENV_LOCK.lock().unwrap();
    let env = DoctorEnvGuard::clear();
    env.set(
        "AUTOMATION_RUNTIME_BROWSER_SELECTION",
        r#"{"preference":{"mode":"managedChromium"}}"#,
    );
    let root = tempfile::tempdir().unwrap();
    let config = root.path().join("config.toml");
    std::fs::write(&config, "not = [valid").unwrap();

    let report = run_doctor(
        Some(config),
        Some(root.path().join("missing-bootstrap.env")),
        false,
    )
    .unwrap();

    assert_eq!(report.failures(), 1, "{:?}", report.checks);
    assert_eq!(report.check("config").unwrap().status, DoctorStatus::Fail);
    assert!(report.check("engine-satisfiability").is_none());
    assert!(report.check("storage-journal-dir").is_none());
    assert_eq!(
        report.check("browser-selection").unwrap().status,
        DoctorStatus::Ok
    );
}

#[test]
fn doctor_accepts_a_valid_config_and_a_satisfiable_selection() {
    let _lock = DOCTOR_ENV_LOCK.lock().unwrap();
    let env = DoctorEnvGuard::clear();
    env.set(
        "AUTOMATION_RUNTIME_BROWSER_SELECTION",
        r#"{"preference":{"mode":"managedChromium"}}"#,
    );
    let root = tempfile::tempdir().unwrap();
    let config = doctor_config_fixture(root.path());
    let bootstrap = root.path().join("bootstrap.env");
    let material =
        bootstrap_local::generate_bootstrap(jiff::SignedDuration::from_hours(720)).unwrap();
    bootstrap_local::write_bootstrap_env(&bootstrap, &material, true).unwrap();

    let report = run_doctor(Some(config), Some(bootstrap), false).unwrap();

    assert_eq!(report.failures(), 0, "{:?}", report.checks);
    assert_eq!(report.check("config").unwrap().status, DoctorStatus::Ok);
    assert_eq!(
        report.check("browser-selection").unwrap().status,
        DoctorStatus::Ok
    );
    assert_eq!(
        report.check("engine-satisfiability").unwrap().status,
        DoctorStatus::Ok
    );
    assert!(
        !report
            .check("mcp-handshake")
            .unwrap()
            .detail
            .contains("deferred until Firefox"),
        "Chromium-only installs must still validate the MCP gateway"
    );
    assert_eq!(
        report.check("artifacts-dir").unwrap().status,
        DoctorStatus::Ok
    );
    assert!(root.path().join("artifacts").is_dir());
}

#[test]
fn doctor_fails_on_an_unparseable_browser_selection() {
    let _lock = DOCTOR_ENV_LOCK.lock().unwrap();
    let env = DoctorEnvGuard::clear();
    env.set("AUTOMATION_RUNTIME_BROWSER_SELECTION", "{not json");
    let root = tempfile::tempdir().unwrap();
    let config = doctor_config_fixture(root.path());

    let report = run_doctor(
        Some(config),
        Some(root.path().join("missing-bootstrap.env")),
        false,
    )
    .unwrap();

    assert_eq!(report.failures(), 1, "{:?}", report.checks);
    assert_eq!(
        report.check("browser-selection").unwrap().status,
        DoctorStatus::Fail
    );
    assert!(report.check("engine-satisfiability").is_none());
}

#[test]
fn policy_from_flags_maps_cli_vision_switches() {
    assert_eq!(policy_from_flags(false, false), VisionSpawnPolicy::Auto);
    assert_eq!(policy_from_flags(true, false), VisionSpawnPolicy::ForceOn);
    assert_eq!(policy_from_flags(false, true), VisionSpawnPolicy::Off);
}

#[test]
fn install_and_setup_parse_vision_provider_training_and_download_flags() {
    for command in ["install", "setup"] {
        let cli = Cli::try_parse_from([
            "bobby",
            command,
            "--vision",
            "--vision-provider",
            "mlx",
            "--vision-model",
            "mlx-community/Qwen2.5-VL-7B-Instruct-4bit",
            "--download-vision-model",
            "--collect-training-data",
            "--training-data-dir",
            "training",
            "--yes",
        ])
        .unwrap();
        match cli.command {
            Some(CliCommand::Install {
                vision,
                no_vision,
                vision_provider,
                vision_model,
                download_vision_model,
                collect_training_data,
                training_data_dir,
                ..
            }) => {
                assert!(vision);
                assert!(!no_vision);
                assert_eq!(vision_provider.as_deref(), Some("mlx"));
                assert_eq!(
                    vision_model.as_deref(),
                    Some("mlx-community/Qwen2.5-VL-7B-Instruct-4bit")
                );
                assert!(download_vision_model);
                assert!(collect_training_data);
                assert_eq!(training_data_dir, Some(PathBuf::from("training")));
            }
            _ => panic!("unexpected install/setup parse"),
        }
    }
}

#[test]
fn install_parses_openclaw_and_hermes_skill_flags() {
    let cli = Cli::try_parse_from([
        "bobby",
        "install",
        "--skill-openclaw",
        "--skill-hermes",
        "--yes",
    ])
    .unwrap();
    match cli.command {
        Some(CliCommand::Install {
            skill_openclaw,
            skill_hermes,
            yes,
            ..
        }) => {
            assert!(skill_openclaw);
            assert!(skill_hermes);
            assert!(yes);
        }
        _ => panic!("unexpected install parse"),
    }
}

#[test]
fn install_parses_restart_runtime_flag() {
    let cli = Cli::try_parse_from(["bobby", "install", "--yes", "--restart-runtime"]).unwrap();
    match cli.command {
        Some(CliCommand::Install {
            restart_runtime,
            yes,
            ..
        }) => {
            assert!(restart_runtime);
            assert!(yes);
        }
        _ => panic!("unexpected install parse"),
    }
    match Cli::try_parse_from(["bobby", "install", "--disconnect-agents"])
        .unwrap()
        .command
    {
        Some(CliCommand::Install {
            disconnect_agents, ..
        }) => assert!(disconnect_agents),
        _ => panic!("unexpected install parse"),
    }
    match Cli::try_parse_from(["bobby", "install"]).unwrap().command {
        Some(CliCommand::Install {
            restart_runtime, ..
        }) => assert!(!restart_runtime),
        _ => panic!("unexpected install parse"),
    }
}

#[test]
fn install_rejects_conflicting_vision_switches_at_parse_time() {
    assert!(Cli::try_parse_from(["bobby", "install", "--vision", "--no-vision"]).is_err());
    assert!(Cli::try_parse_from([
        "bobby",
        "install",
        "--collect-training-data",
        "--no-collect-training-data"
    ])
    .is_err());
}

#[test]
fn vision_connect_clap_parses_nested_subcommand() {
    use clap::Parser;
    let cli = Cli::try_parse_from([
        "bobby",
        "vision",
        "connect",
        "--yes",
        "--provider",
        "lmstudio",
        "--config",
        "/tmp/config.toml",
    ])
    .unwrap();
    match cli.command {
        Some(CliCommand::Vision {
            command:
                VisionCommands::Connect(VisionConnectArgs {
                    yes,
                    provider,
                    config,
                    ..
                }),
        }) => {
            assert!(yes);
            assert_eq!(provider.as_deref(), Some("lmstudio"));
            assert_eq!(config.as_deref(), Some(Path::new("/tmp/config.toml")));
        }
        _ => panic!("unexpected vision connect parse"),
    }
}

#[test]
fn vision_connect_clap_parses_legacy_alias() {
    use clap::Parser;
    let cli =
        Cli::try_parse_from(["bobby", "vision-connect", "--yes", "--provider", "openai"]).unwrap();
    match cli.command {
        Some(CliCommand::VisionConnect(VisionConnectArgs { yes, provider, .. })) => {
            assert!(yes);
            assert_eq!(provider.as_deref(), Some("openai"));
        }
        _ => panic!("unexpected vision-connect alias parse"),
    }
}

#[test]
fn vision_login_clap_parses_named_profile() {
    use clap::Parser;
    let cli = Cli::try_parse_from([
        "bobby",
        "vision",
        "login",
        "codex",
        "--config",
        "/tmp/config.toml",
    ])
    .unwrap();
    match cli.command {
        Some(CliCommand::Vision {
            command: VisionCommands::Login(VisionLoginArgs { name, config }),
        }) => {
            assert_eq!(name, "codex");
            assert_eq!(config.as_deref(), Some(Path::new("/tmp/config.toml")));
        }
        _ => panic!("unexpected vision login parse"),
    }
}

#[test]
fn vision_provider_check_warns_when_profile_missing() {
    let vision = VisionConfig {
        provider: Some("ghost".into()),
        ..VisionConfig::default()
    };
    let check = check_vision_provider(&vision).unwrap();
    assert_eq!(check.status, DoctorStatus::Warn);
    assert_eq!(check.name, "vision-config");
    assert!(check.detail.contains("ghost"));
}

#[test]
fn vision_upstream_key_skipped_for_local_provider() {
    let vision = VisionConfig {
        provider: Some("lmstudio".into()),
        providers: BTreeMap::from([(
            "lmstudio".into(),
            VisionProviderConfig {
                base_url: "http://127.0.0.1:1234/v1".into(),
                model: "local-model".into(),
                api_key_env: None,
            },
        )]),
        ..VisionConfig::default()
    };
    assert!(check_vision_upstream_key(&vision).is_none());
}

#[test]
fn doctor_acp_checks_are_separate_and_do_not_call_a_model() {
    let config = AppConfig::from_toml_str(
        r#"
[vision]
backend = "acp"
profile = "fake"
[vision.acp_profiles.fake]
command = "definitely-not-a-real-acp-harness"
auth = "oauth-device-code"
"#,
    )
    .unwrap();
    let checks = check_vision_acp(&config);
    assert_eq!(checks.len(), 3);
    assert_eq!(checks[0].name, "vision-routing");
    assert_eq!(checks[1].name, "vision-acp-reachability");
    assert_eq!(checks[2].name, "vision-auth-path");
    assert!(checks[2].detail.contains("could not discover"));
}

#[test]
fn doctor_auth_path_warns_when_configured_strategy_is_not_advertised() {
    let check = vision_auth_discovery_check(
        AuthStrategy::OAuthDeviceCode,
        Ok(AuthCapabilities::new([AuthStrategy::Advertised])),
    );
    assert_eq!(check.status, DoctorStatus::Warn);
    assert!(check.detail.contains("OAuthDeviceCode"));
    assert!(check.detail.contains("Advertised"));
    assert!(check.detail.contains("misconfigured"));
}

#[test]
fn vision_endpoint_unreachable_detail_distinguishes_loopback_from_external() {
    let loopback = vision_endpoint_unreachable_detail("http://127.0.0.1:9100/vision");
    assert!(loopback.contains("no vision provider is selected"));
    assert!(loopback.contains("bobby vision connect"));
    assert!(!loopback.contains("vision-proxy"));

    let external = vision_endpoint_unreachable_detail("https://vision.example.com/propose");
    assert!(external.contains("external vision endpoint"));
    assert!(!external.contains("auto-spawn"));
}

#[test]
fn doctor_warns_when_vision_assist_has_no_route() {
    let _lock = DOCTOR_ENV_LOCK.lock().unwrap();
    let _env = DoctorEnvGuard::clear();
    let root = tempfile::tempdir().unwrap();
    let config = root.path().join("config.toml");
    std::fs::write(&config, "").unwrap();
    let bootstrap = root.path().join("bootstrap.env");
    let material =
        bootstrap_local::generate_bootstrap(jiff::SignedDuration::from_hours(720)).unwrap();
    bootstrap_local::write_bootstrap_env(&bootstrap, &material, true).unwrap();

    let report = run_doctor(Some(config), Some(bootstrap), false).unwrap();
    let check = report.check("vision-route").expect("vision-route check");
    assert_eq!(check.status, DoctorStatus::Warn);
    assert!(check.detail.contains("bobby vision connect"));
}

#[test]
fn doctor_ok_when_vision_assist_has_endpoint_route() {
    let _lock = DOCTOR_ENV_LOCK.lock().unwrap();
    let _env = DoctorEnvGuard::clear();
    let root = tempfile::tempdir().unwrap();
    let config = root.path().join("config.toml");
    std::fs::write(
        &config,
        r#"[vision]
endpoint_url = "http://127.0.0.1:9100/vision"
"#,
    )
    .unwrap();
    let bootstrap = root.path().join("bootstrap.env");
    let material =
        bootstrap_local::generate_bootstrap(jiff::SignedDuration::from_hours(720)).unwrap();
    bootstrap_local::write_bootstrap_env(&bootstrap, &material, true).unwrap();

    let report = run_doctor(Some(config), Some(bootstrap), false).unwrap();
    let check = report.check("vision-route").expect("vision-route check");
    assert_eq!(check.status, DoctorStatus::Ok);
    let gate = report
        .check("vision-session-gate")
        .expect("vision-session-gate check");
    assert_eq!(gate.status, DoctorStatus::Ok);
    assert!(gate.detail.contains("executionPolicy.visionAssist"));
    let js_gate = report
        .check("javascript-session-gate")
        .expect("javascript-session-gate check");
    assert_eq!(js_gate.status, DoctorStatus::Ok);
    assert!(js_gate
        .detail
        .contains("executionPolicy.javascriptEvaluation"));
    let jobs = report.check("job-handlers").expect("job-handlers check");
    assert_eq!(jobs.status, DoctorStatus::Ok);
    assert!(jobs.detail.contains("echo"));
    assert!(jobs.detail.contains("sleep"));
    assert!(jobs.detail.contains("http_probe"));
    assert!(jobs.detail.contains("http_wait"));
    assert!(jobs.detail.contains("http_fetch"));
}

#[test]
fn doctor_warns_on_dual_vision_and_nodes_config() {
    let _lock = DOCTOR_ENV_LOCK.lock().unwrap();
    let _env = DoctorEnvGuard::clear();
    let root = tempfile::tempdir().unwrap();
    let config = root.path().join("config.toml");
    std::fs::write(
        &config,
        r#"[vision]
endpoint_url = "https://legacy.example/propose"

[nodes.local]
kind = "vision"
endpoint_url = "http://127.0.0.1:8080/propose"
"#,
    )
    .unwrap();
    let bootstrap = root.path().join("bootstrap.env");
    let material =
        bootstrap_local::generate_bootstrap(jiff::SignedDuration::from_hours(720)).unwrap();
    bootstrap_local::write_bootstrap_env(&bootstrap, &material, true).unwrap();

    let report = run_doctor(Some(config), Some(bootstrap), false).unwrap();
    let check = report
        .check("vision-config-dual")
        .expect("vision-config-dual check");
    assert_eq!(check.status, DoctorStatus::Warn);
    assert!(check.detail.contains("[nodes] wins"));
    let route = report.check("vision-route").expect("vision-route check");
    assert_eq!(route.status, DoctorStatus::Ok);
}

#[test]
fn doctor_reports_agent_bootstrap_preset() {
    let _lock = DOCTOR_ENV_LOCK.lock().unwrap();
    let _env = DoctorEnvGuard::clear();
    let root = tempfile::tempdir().unwrap();
    let config = root.path().join("config.toml");
    std::fs::write(&config, "").unwrap();
    let bootstrap = root.path().join("bootstrap.env");
    let material = bootstrap_local::generate_bootstrap_for_preset(
        jiff::SignedDuration::from_hours(720),
        bootstrap_local::BootstrapPreset::Agent,
    )
    .unwrap();
    bootstrap_local::write_bootstrap_env(&bootstrap, &material, true).unwrap();

    let report = run_doctor(Some(config), Some(bootstrap), false).unwrap();
    let check = report
        .check("bootstrap-preset")
        .expect("bootstrap-preset check");
    assert_eq!(check.status, DoctorStatus::Ok);
    assert!(check.detail.contains("agent"));
    assert!(check.detail.contains("no authority:admin"));
}

#[test]
fn doctor_warns_when_a_host_preset_holds_more_than_its_floor() {
    let _lock = DOCTOR_ENV_LOCK.lock().unwrap();
    let _env = DoctorEnvGuard::clear();
    let root = tempfile::tempdir().unwrap();
    let config = root.path().join("config.toml");
    std::fs::write(&config, "").unwrap();
    let bootstrap = root.path().join("bootstrap.env");
    let material = bootstrap_local::generate_bootstrap_for_preset(
        jiff::SignedDuration::from_hours(720),
        bootstrap_local::BootstrapPreset::Claude,
    )
    .unwrap();
    bootstrap_local::write_bootstrap_env(&bootstrap, &material, true).unwrap();

    let report = run_doctor(Some(config.clone()), Some(bootstrap.clone()), false).unwrap();
    let check = report.check("bootstrap-preset").expect("bootstrap-preset");
    assert_eq!(check.status, DoctorStatus::Ok, "{check:?}");
    assert!(check.detail.starts_with("claude ("), "{check:?}");
    assert!(
        report
            .check("bootstrap-capabilities")
            .is_none_or(|check| !check.detail.contains("browser:fingerprint")),
        "a claude credential is not expected to hold browser:fingerprint"
    );

    let widened = std::fs::read_to_string(&bootstrap)
        .unwrap()
        .replace("session:read,", "session:read,javascript:evaluate,");
    std::fs::write(&bootstrap, widened).unwrap();
    let report = run_doctor(Some(config), Some(bootstrap), false).unwrap();
    let check = report.check("bootstrap-preset").expect("bootstrap-preset");
    assert_eq!(check.status, DoctorStatus::Warn, "{check:?}");
    assert!(check.detail.contains("javascript:evaluate"), "{check:?}");
    assert!(check.detail.contains("--preset claude"), "{check:?}");
}

#[test]
fn doctor_fix_rotates_expired_agent_bootstrap() {
    let _lock = DOCTOR_ENV_LOCK.lock().unwrap();
    let env = DoctorEnvGuard::clear();
    env.set(
        "AUTOMATION_RUNTIME_BROWSER_SELECTION",
        r#"{"preference":{"mode":"managedChromium"}}"#,
    );
    let root = tempfile::tempdir().unwrap();
    let config = doctor_config_fixture(root.path());
    let bootstrap = root.path().join("bootstrap.env");
    let material = bootstrap_local::generate_bootstrap_for_preset(
        jiff::SignedDuration::from_hours(-1),
        bootstrap_local::BootstrapPreset::Agent,
    )
    .unwrap();
    bootstrap_local::write_bootstrap_env(&bootstrap, &material, true).unwrap();
    let old_token = material.bearer().to_string();

    let report = run_doctor_fix(DoctorFixOptions {
        config: Some(config),
        bootstrap_env: Some(bootstrap.clone()),
        check_health: false,
        download_model: false,
        profile: None,
    })
    .unwrap();

    let after = std::fs::read_to_string(&bootstrap).unwrap();
    assert!(!after.contains(&old_token), "token must rotate");
    assert!(after.contains("bobby-bootstrap-preset: agent"));
    assert!(
        !after.contains("authority:admin"),
        "agent preset must not widen"
    );
    let loaded = bootstrap_local::load_startup_from_env_file(&bootstrap).unwrap();
    assert!(loaded.expires_at() > types::WireTimestamp::now());
    let action = report
        .actions
        .iter()
        .find(|action| action.name == "bootstrap")
        .unwrap();
    assert_eq!(action.status, DoctorFixStatus::Fixed);
    assert!(action.detail.contains("rotated"));
}

/// Answers every request with an Ollama model listing that holds only `qwen3:8b`.
fn fake_ollama_serving_only_qwen3_8b() -> String {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut request = [0_u8; 2048];
            let _ = stream.read(&mut request);
            let body = r#"{"object":"list","data":[{"id":"qwen3:8b"}]}"#;
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    format!("http://{address}")
}

#[test]
fn doctor_fix_selects_the_installed_tag_of_an_untagged_ollama_model() {
    let _lock = DOCTOR_ENV_LOCK.lock().unwrap();
    let _env = DoctorEnvGuard::clear();
    let root = tempfile::tempdir().unwrap();
    let config = root.path().join("config.toml");
    std::fs::write(
        &config,
        format!(
            "[vision]\nprovider = \"ollama\"\n\n[vision.providers.ollama]\nbase_url = \"{}\"\nmodel = \"qwen3\"\n",
            fake_ollama_serving_only_qwen3_8b()
        ),
    )
    .unwrap();

    let report = run_doctor_fix(DoctorFixOptions {
        config: Some(config.clone()),
        bootstrap_env: Some(root.path().join("bootstrap.env")),
        check_health: false,
        download_model: false,
        profile: None,
    })
    .unwrap();

    let action = report
        .actions
        .iter()
        .find(|action| action.name == "vision-model")
        .expect("doctor --fix reports the vision model it selected");
    assert_eq!(action.status, DoctorFixStatus::Fixed, "{}", action.detail);
    let loaded = AppConfig::load(&config).unwrap();
    assert_eq!(
        loaded.vision.selected_provider().unwrap().1.model,
        "qwen3:8b"
    );
    assert_eq!(
        report.post_fix.check("vision-readiness").unwrap().status,
        DoctorStatus::Ok
    );
}

#[test]
fn doctor_fix_generates_missing_private_credentials() {
    let _lock = DOCTOR_ENV_LOCK.lock().unwrap();
    let _env = DoctorEnvGuard::clear();
    let root = tempfile::tempdir().unwrap();
    let bootstrap = root.path().join("bootstrap.env");
    let config = root.path().join("config.toml");
    std::fs::write(
        &config,
        r#"[vision]
provider = "lmstudio"

[vision.providers.lmstudio]
base_url = "http://127.0.0.1:1234/v1"
model = "local-model"

[nodes.vision]
kind = "vision"
endpoint_url = "http://127.0.0.1:9100/vision"
token_env = "BOBBY_VISION_TOKEN"
"#,
    )
    .unwrap();

    let report = run_doctor_fix(DoctorFixOptions {
        config: Some(config),
        bootstrap_env: Some(bootstrap.clone()),
        check_health: false,
        download_model: false,
        profile: None,
    })
    .unwrap();

    assert!(bootstrap.is_file());
    assert!(root.path().join("vision.env").is_file());
    for name in ["bootstrap", "vision-token"] {
        assert_eq!(
            report
                .actions
                .iter()
                .find(|action| action.name == name)
                .unwrap()
                .status,
            DoctorFixStatus::Fixed
        );
    }
    assert_eq!(
        report.post_fix.check("vision-token").unwrap().status,
        DoctorStatus::Ok,
        "post-fix doctor must read the token beside --bootstrap-env"
    );
}

#[test]
fn doctor_warns_on_missing_vision_provider_profile() {
    let _lock = DOCTOR_ENV_LOCK.lock().unwrap();
    let _env = DoctorEnvGuard::clear();
    let root = tempfile::tempdir().unwrap();
    let config = root.path().join("config.toml");
    std::fs::write(
        &config,
        r#"[vision]
provider = "ghost"
endpoint_url = "http://127.0.0.1:9100/vision"
"#,
    )
    .unwrap();

    let report = run_doctor(
        Some(config),
        Some(root.path().join("missing-bootstrap.env")),
        false,
    )
    .unwrap();

    assert_eq!(
        report.check("vision-config").unwrap().status,
        DoctorStatus::Warn
    );
    assert!(report.check("vision-upstream-key").is_none());
}

#[test]
fn doctor_warns_when_upstream_api_key_env_is_empty() {
    let _lock = DOCTOR_ENV_LOCK.lock().unwrap();
    let _env = DoctorEnvGuard::clear();
    let root = tempfile::tempdir().unwrap();
    let config = root.path().join("config.toml");
    std::fs::write(
        &config,
        r#"[vision]
provider = "openai"
endpoint_url = "http://127.0.0.1:9100/vision"

[vision.providers.openai]
base_url = "https://api.openai.com/v1"
model = "gpt-4o-mini"
api_key_env = "OPENAI_API_KEY"
"#,
    )
    .unwrap();

    let report = run_doctor(
        Some(config),
        Some(root.path().join("missing-bootstrap.env")),
        false,
    )
    .unwrap();

    assert_eq!(
        report.check("vision-upstream-key").unwrap().status,
        DoctorStatus::Warn
    );
    assert!(report
        .check("vision-upstream-key")
        .unwrap()
        .detail
        .contains("OPENAI_API_KEY"));
}

#[test]
fn serve_reads_engine_capture_from_config_independently_of_proxy_logging() {
    use clap::Parser;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("config.toml");
    let corpus = root.path().join("selector");
    let config = format!(
        "[vision]\ncorpus_mode = 'structural'\ncorpus_dir = {}\n",
        toml::Value::String(corpus.display().to_string())
    );
    std::fs::write(&path, config).unwrap();
    let cli = Cli::try_parse_from([
        "bobby",
        "serve",
        "--vision",
        "--config",
        path.to_str().unwrap(),
    ])
    .unwrap();
    let Some(CliCommand::Serve {
        config: Some(file),
        vision: true,
        ..
    }) = cli.command
    else {
        panic!("expected the configured vision route")
    };
    let vision = AppConfig::load(&file).unwrap().vision;
    assert_eq!(vision.corpus_dir, Some(corpus));
    assert_eq!(vision.corpus_mode, config::VisionCorpusMode::Structural);
    assert!(!vision.collect_training_data);
    assert!(
        Cli::try_parse_from(["bobby", "serve", "--vision", "--collect-training-data"]).is_err()
    );
}

#[test]
fn serve_and_mcp_stdio_reject_conflicting_vision_flags() {
    use clap::Parser;
    assert!(Cli::try_parse_from(["bobby", "serve", "--vision", "--no-vision"]).is_err());
    assert!(Cli::try_parse_from(["bobby", "mcp-stdio", "--vision", "--no-vision"]).is_err());
    assert!(Cli::try_parse_from(["bobby", "acp-stdio", "--vision", "--no-vision"]).is_err());
}

#[test]
fn acp_stdio_command_parses() {
    use clap::Parser;
    let cli = Cli::try_parse_from(["bobby", "acp-stdio"]).unwrap();
    assert!(matches!(cli.command, Some(CliCommand::AcpStdio { .. })));
}

#[test]
fn doctor_warns_when_sidecar_gateways_are_missing() {
    let _lock = DOCTOR_ENV_LOCK.lock().unwrap();
    let _env = DoctorEnvGuard::clear();
    // Clear PATH so siblings of the test harness are the only candidates;
    // the cargo test binary has no mcp-gateway / acp-gateway next to it.
    let previous = std::env::var_os("PATH");
    unsafe { std::env::set_var("PATH", "") };
    let root = tempfile::tempdir().unwrap();
    let report = run_doctor(
        Some(root.path().join("missing-config.toml")),
        Some(root.path().join("missing-bootstrap.env")),
        false,
    )
    .unwrap();
    assert_eq!(
        report.check("mcp-gateway").unwrap().status,
        DoctorStatus::Warn
    );
    assert_eq!(
        report.check("acp-gateway").unwrap().status,
        DoctorStatus::Warn
    );
    assert!(report
        .check("mcp-gateway")
        .unwrap()
        .detail
        .contains("bobby install --cli"));
    assert!(
        report.check("sidecar-version").is_none(),
        "sidecar-version is omitted when both gateways are missing"
    );
    match previous {
        Some(value) => unsafe { std::env::set_var("PATH", value) },
        None => unsafe { std::env::remove_var("PATH") },
    }
}

#[test]
fn cdp_command_parses_port_override() {
    use clap::Parser;
    let cli = Cli::try_parse_from(["bobby", "cdp", "--cdp-port", "9333"]).unwrap();
    match cli.command {
        Some(CliCommand::Cdp {
            cdp_port,
            vision,
            no_vision,
            ..
        }) => {
            assert_eq!(cdp_port, Some(9333));
            assert!(!vision);
            assert!(!no_vision);
        }
        _ => panic!("expected Cdp command"),
    }
}

#[test]
fn doctor_reports_cdp_listen_when_enabled_in_config() {
    let _lock = DOCTOR_ENV_LOCK.lock().unwrap();
    let env = DoctorEnvGuard::clear();
    env.set(
        "AUTOMATION_RUNTIME_BROWSER_SELECTION",
        r#"{"preference":{"mode":"managedChromium"}}"#,
    );
    let root = tempfile::tempdir().unwrap();
    let config = doctor_config_fixture(root.path());
    let mut text = std::fs::read_to_string(&config).unwrap();
    text.push_str(
        r#"
[cdp]
enabled = true
host = "127.0.0.1"
port = 9333
"#,
    );
    std::fs::write(&config, text).unwrap();

    let report = run_doctor(
        Some(config),
        Some(root.path().join("missing-bootstrap.env")),
        false,
    )
    .unwrap();

    let check = report.check("cdp-listen").expect("cdp-listen check");
    assert_eq!(check.status, DoctorStatus::Ok);
    assert!(check.detail.contains("127.0.0.1:9333"));
}

#[cfg(unix)]
#[test]
fn sidecar_version_reads_stdout_within_timeout() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("fake-gateway");
    std::fs::write(&script, "#!/bin/sh\necho 0.0.0\n").unwrap();
    let mut perms = std::fs::metadata(&script).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&script, perms).unwrap();
    assert_eq!(
        onboarding::sidecar_version_within(&script, std::time::Duration::from_secs(30)).unwrap(),
        "0.0.0"
    );
}

#[test]
fn doctor_fails_command_journal_torn_tail_without_rewriting() {
    let _lock = DOCTOR_ENV_LOCK.lock().unwrap();
    let env = DoctorEnvGuard::clear();
    env.set(
        "AUTOMATION_RUNTIME_BROWSER_SELECTION",
        r#"{"preference":{"mode":"managedChromium"}}"#,
    );
    let root = tempfile::tempdir().unwrap();
    let config = doctor_config_fixture(root.path());
    let journal = root.path().join("storage/journal.jsonl");
    let complete = concat!(
        r#"{"sequence":0,"recordedAt":"2026-07-22T16:31:49.071530Z","commandId":"00000000-0000-4000-8000-000000000001","phase":"accepted","envelope":null,"outcome":null}"#,
        "\n"
    );
    let mut bytes = complete.as_bytes().to_vec();
    bytes.extend_from_slice(br#"{"sequence":1"#);
    std::fs::write(&journal, &bytes).unwrap();

    let report = run_doctor(
        Some(config),
        Some(root.path().join("missing-bootstrap.env")),
        false,
    )
    .unwrap();
    assert_eq!(std::fs::read(&journal).unwrap(), bytes);
    let check = report.check("command-journal").expect("command-journal");
    assert_eq!(check.status, DoctorStatus::Fail);
    assert!(check.detail.contains("torn"), "{check:?}");
    assert!(check.detail.contains("preserve") && check.detail.contains("reconcile"));
}

#[test]
fn doctor_healthz_unreachable_is_ok_not_running() {
    let _lock = DOCTOR_ENV_LOCK.lock().unwrap();
    let env = DoctorEnvGuard::clear();
    env.set(
        "AUTOMATION_RUNTIME_BROWSER_SELECTION",
        r#"{"preference":{"mode":"managedChromium"}}"#,
    );
    let port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let root = tempfile::tempdir().unwrap();
    let config = doctor_config_fixture(root.path());
    let mut text = std::fs::read_to_string(&config).unwrap();
    text = text.replace("port = 17987", &format!("port = {port}"));
    std::fs::write(&config, text).unwrap();

    let report = run_doctor(
        Some(config),
        Some(root.path().join("missing-bootstrap.env")),
        true,
    )
    .unwrap();
    let check = report.check("healthz").expect("healthz");
    assert_eq!(check.status, DoctorStatus::Ok);
    assert!(check.detail.contains("not running"), "{check:?}");
    assert!(report.check("jobs-queue").is_none());
}
