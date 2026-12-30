use config::BrowserConfig;
use std::path::PathBuf;

fn chrome_executable() -> PathBuf {
    std::env::var("BOBBY_CHROME_EXECUTABLE")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            PathBuf::from("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome")
        })
}

use network_engine::state::{HttpCookie, ResponseStateDelta};
use std::collections::BTreeMap;
use types::{
    AccessibilityNode, AccessibilitySnapshotCommand, CaptureScreenshotCommand,
    ClickAndWaitForDownloadCommand, ClickAndWaitForPopupCommand, ClickCommand, ClickModifier,
    ClosePageCommand, ControlAction, ControlActionCommand, DialogAction, ElementState, ErrorCode,
    EvaluateJavaScriptCommand, Evidence, HandleDialogCommand, InspectCommand, ListPagesCommand,
    NavigateCommand, NetworkLogCommand, OpenPageCommand, PageId, ScreenshotMode, SessionId,
    TargetSpec, TextMatch, TypeTextCommand, UploadFilesCommand, WaitCondition, WaitForCommand,
    WaitUntil,
};
use worker_pool::{
    resolve_upload_paths, session_download_dir, ChromiumWorkerFactory, WorkerFactory,
};

#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn shared_pointer_classifier_reports_live_dom_verdicts() {
    let root = tempfile::tempdir().unwrap();
    let factory = ChromiumWorkerFactory::new(BrowserConfig {
        executable: Some(chrome_executable()),
        profiles_dir: root.path().join("profiles"),
        headless: true,
        max_active: 1,
        upload_roots: vec![root.path().to_path_buf()],
        downloads_dir: root.path().join("downloads"),
        artifacts_dir: root.path().join("artifacts"),
        max_artifact_bytes: 8 * 1024 * 1024,
        max_screenshot_dimension: 16_384,
        max_js_result_bytes: 64 * 1024,
        max_js_timeout_ms: 30_000,
    });
    let worker = factory.launch(&SessionId::new()).await.unwrap();
    let page = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page.clone())
        .await
        .unwrap();
    worker_pool::navigation_or_default(worker.navigation())
        .navigate(
            &page,
            &NavigateCommand {
                url: "data:text/html,<!doctype html><title>Pointer fixture</title>".into(),
                wait_until: WaitUntil::Interactive,
                timeout_ms: 10_000,
            },
        )
        .await
        .unwrap();
    let expression = r#"(() => {
        document.body.innerHTML = `<style>
          button {position:fixed;width:80px;height:40px;top:20px}
          #reachable {left:20px} #covered {left:120px}
          #outside {left:-200px} #partial {left:-20px;top:80px}
          #cover {position:fixed;left:120px;top:20px;width:80px;height:40px;z-index:2}
          #zero {left:220px;width:0;height:0;padding:0;border:0}
          #reachable span {display:block;width:100%;height:100%}
        </style><button id=reachable><span>Child</span></button>
        <button id=covered>Covered</button><div id=cover></div>
        <button id=outside>Outside</button><button id=partial>Partial</button>
        <button id=zero></button>`;
        const classify = CLASSIFIER;
        return ['reachable', 'covered', 'outside', 'partial', 'zero']
          .map(id => classify(document.getElementById(id)))
          .concat(classify(document.createElement('button')));
    })()"#
        .replace("CLASSIFIER", worker_pool::pointer_hit_function());
    let result = worker_pool::javascript_or_default(worker.javascript())
        .evaluate_javascript(
            &page,
            &EvaluateJavaScriptCommand {
                expression,
                timeout_ms: 5_000,
                await_promise: false,
            },
        )
        .await
        .unwrap();
    match result.as_slice() {
        [Evidence::JavaScriptResult { value, truncated }] => {
            assert!(!truncated);
            assert_eq!(
                value,
                &serde_json::json!([
                    "ok",
                    "obscured",
                    "out-of-bounds",
                    "ok",
                    "out-of-bounds",
                    "detached"
                ])
            );
        }
        other => panic!("expected classifier results, got {other:?}"),
    }
    worker.close().await.unwrap();
}

fn cookie(name: &str, value: &str) -> HttpCookie {
    HttpCookie {
        name: name.into(),
        value: value.into(),
        domain: String::new(),
        host_only: true,
        path: "/".into(),
        secure: false,
        http_only: false,
        same_site: None,
        expires_unix: None,
        priority: None,
        source_scheme: None,
        source_port: None,
        partition_key: None,
    }
}

#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn har_reports_request_duration_instead_of_monotonic_uptime() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let fixture = tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut request = [0_u8; 1024];
                let _ = stream.read(&mut request).await;
                tokio::time::sleep(std::time::Duration::from_millis(120)).await;
                stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 9\r\nConnection: close\r\n\r\n<p>ok</p>",
                    )
                    .await
                    .unwrap();
            });
        }
    });
    let url = format!("http://{address}/timed");
    let root = tempfile::tempdir().unwrap();
    let session_id = SessionId::new();
    let factory = ChromiumWorkerFactory::new(BrowserConfig {
        executable: Some(chrome_executable()),
        profiles_dir: root.path().join("profiles"),
        headless: true,
        max_active: 1,
        upload_roots: vec![root.path().to_path_buf()],
        downloads_dir: root.path().join("downloads"),
        artifacts_dir: root.path().join("artifacts"),
        max_artifact_bytes: 8 * 1024 * 1024,
        max_screenshot_dimension: 16_384,
        max_js_result_bytes: 64 * 1024,
        max_js_timeout_ms: 30_000,
    });
    let worker = factory.launch(&session_id).await.unwrap();
    let page_id = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page_id.clone())
        .await
        .unwrap();
    worker_pool::events_or_default(worker.events())
        .network_log(&page_id, &NetworkLogCommand { clear: true })
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    worker_pool::navigation_or_default(worker.navigation())
        .navigate(
            &page_id,
            &NavigateCommand {
                url: url.clone(),
                wait_until: WaitUntil::Interactive,
                timeout_ms: 10_000,
            },
        )
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    let evidence = worker_pool::events_or_default(worker.events())
        .network_log(&page_id, &NetworkLogCommand { clear: false })
        .await
        .unwrap();
    let artifact_id = match &evidence[0] {
        Evidence::HarArtifact {
            artifact_id,
            entries,
            ..
        } => {
            assert!(*entries > 0, "the delayed request must be recorded");
            artifact_id
        }
        other => panic!("unexpected evidence: {other:?}"),
    };
    let artifact = root
        .path()
        .join("artifacts")
        .join(session_id.0.to_string())
        .join(artifact_id)
        .join(format!("{artifact_id}.har"));
    let document: serde_json::Value =
        serde_json::from_slice(&std::fs::read(artifact).unwrap()).unwrap();
    let entry = document["log"]["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["request"]["url"] == url)
        .expect("HAR contains the delayed navigation request");
    let elapsed_ms = entry["time"].as_f64().unwrap();
    assert!(
        (100.0..2_000.0).contains(&elapsed_ms),
        "HAR time must be an elapsed request duration, got {elapsed_ms}ms"
    );
    assert_eq!(
        entry["response"]["statusText"], "OK",
        "HAR preserves the HTTP response status text"
    );

    worker.close().await.unwrap();
    fixture.abort();
}

#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn har_preserves_redirect_responses_that_reuse_a_request_id() {
    let fixture = test_site::spawn().await;
    let redirect_url = format!("{}/redirect-static", fixture.base_url());
    let final_url = format!("{}/static", fixture.base_url());
    let root = tempfile::tempdir().unwrap();
    let session_id = SessionId::new();
    let factory = ChromiumWorkerFactory::new(BrowserConfig {
        executable: Some(chrome_executable()),
        profiles_dir: root.path().join("profiles"),
        headless: true,
        max_active: 1,
        upload_roots: vec![root.path().to_path_buf()],
        downloads_dir: root.path().join("downloads"),
        artifacts_dir: root.path().join("artifacts"),
        max_artifact_bytes: 8 * 1024 * 1024,
        max_screenshot_dimension: 16_384,
        max_js_result_bytes: 64 * 1024,
        max_js_timeout_ms: 30_000,
    });
    let worker = factory.launch(&session_id).await.unwrap();
    let page_id = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page_id.clone())
        .await
        .unwrap();
    worker_pool::events_or_default(worker.events())
        .network_log(&page_id, &NetworkLogCommand { clear: true })
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    worker_pool::navigation_or_default(worker.navigation())
        .navigate(
            &page_id,
            &NavigateCommand {
                url: redirect_url.clone(),
                wait_until: WaitUntil::Interactive,
                timeout_ms: 10_000,
            },
        )
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    let evidence = worker_pool::events_or_default(worker.events())
        .network_log(&page_id, &NetworkLogCommand { clear: false })
        .await
        .unwrap();
    let artifact_id = match &evidence[0] {
        Evidence::HarArtifact { artifact_id, .. } => artifact_id,
        other => panic!("unexpected evidence: {other:?}"),
    };
    let artifact = root
        .path()
        .join("artifacts")
        .join(session_id.0.to_string())
        .join(artifact_id)
        .join(format!("{artifact_id}.har"));
    let document: serde_json::Value =
        serde_json::from_slice(&std::fs::read(artifact).unwrap()).unwrap();
    let entries = document["log"]["entries"].as_array().unwrap();
    let redirect = entries
        .iter()
        .find(|entry| entry["request"]["url"] == redirect_url)
        .expect("HAR retains the redirect request");
    assert_eq!(redirect["response"]["status"], 302);
    assert_eq!(
        redirect["response"]["redirectURL"], final_url,
        "HAR records the redirect destination"
    );
    assert!(
        entries
            .iter()
            .any(|entry| entry["request"]["url"] == final_url),
        "HAR retains the final request"
    );

    worker.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn navigating_to_a_download_response_fails_fast_instead_of_hanging_to_the_deadline() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let fixture = tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut request = [0_u8; 1024];
                let read = stream.read(&mut request).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&request[..read]);
                if request.starts_with("GET /ok") {
                    let body = "<!doctype html><title>OK</title><p id=\"ok\">ok fixture</p>";
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    stream.write_all(response.as_bytes()).await.unwrap();
                } else {
                    stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Disposition: attachment; filename=file.bin\r\nContent-Length: 3\r\nConnection: close\r\n\r\nbin",
                        )
                        .await
                        .unwrap();
                }
            });
        }
    });
    let download_url = format!("http://{address}/file.bin");
    let ok_url = format!("http://{address}/ok");
    let root = tempfile::tempdir().unwrap();
    let session_id = SessionId::new();
    let factory = ChromiumWorkerFactory::new(BrowserConfig {
        executable: Some(chrome_executable()),
        profiles_dir: root.path().join("profiles"),
        headless: true,
        max_active: 1,
        upload_roots: vec![root.path().to_path_buf()],
        downloads_dir: root.path().join("downloads"),
        artifacts_dir: root.path().join("artifacts"),
        max_artifact_bytes: 8 * 1024 * 1024,
        max_screenshot_dimension: 16_384,
        max_js_result_bytes: 64 * 1024,
        max_js_timeout_ms: 30_000,
    });
    let worker = factory.launch(&session_id).await.unwrap();
    let page_id = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page_id.clone())
        .await
        .unwrap();

    let started = std::time::Instant::now();
    let result = worker_pool::navigation_or_default(worker.navigation())
        .navigate(
            &page_id,
            &NavigateCommand {
                url: download_url.clone(),
                wait_until: WaitUntil::Interactive,
                timeout_ms: 10_000,
            },
        )
        .await;
    let elapsed = started.elapsed();
    let error = result.expect_err("navigating to a download response must not report success");
    assert!(
        elapsed < std::time::Duration::from_secs(5),
        "navigation to a download must fail fast instead of waiting for the deadline, took {elapsed:?}"
    );
    assert!(
        !error.retryable,
        "an aborted download navigation is not retryable, retrying reaches the same download"
    );
    assert!(
        error.message.contains("download_url"),
        "error must point the caller at download_url, got: {}",
        error.message
    );

    let started = std::time::Instant::now();
    worker_pool::navigation_or_default(worker.navigation())
        .navigate(
            &page_id,
            &NavigateCommand {
                url: ok_url.clone(),
                wait_until: WaitUntil::Interactive,
                timeout_ms: 10_000,
            },
        )
        .await
        .unwrap();
    let elapsed = started.elapsed();
    assert!(
        elapsed < std::time::Duration::from_secs(5),
        "the navigation after an aborted download must not wait on the freed slot, took {elapsed:?}"
    );
    let observed = worker_pool::observation_or_default(worker.observation())
        .inspect(
            &page_id,
            &InspectCommand {
                selector: Some("#ok".into()),
                target: None,
                include_html: false,
            },
        )
        .await
        .unwrap();
    assert!(
        observed
            .iter()
            .any(|item| matches!(item, Evidence::Inspection { text, .. } if text == "ok fixture")),
        "expected the /ok fixture text, got {observed:?}"
    );

    worker.close().await.unwrap();
    fixture.abort();
}

#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn navigation_completes_when_a_frame_stops_loading_without_a_load_event() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let fixture = tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut request = [0_u8; 1024];
                let read = stream.read(&mut request).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&request[..read]);
                if request.starts_with("GET /slow") {
                    tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                }
                let body = if request.starts_with("GET /slow") {
                    "<!doctype html><title>Slow</title>"
                } else {
                    "<!doctype html><title>Parent</title><p id=\"ok\">parent</p>\
                     <iframe src=\"/slow\"></iframe>\
                     <script>setTimeout(() => document.querySelector('iframe').contentWindow.stop(), 300);</script>"
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });
    let root = tempfile::tempdir().unwrap();
    let factory = ChromiumWorkerFactory::new(BrowserConfig {
        executable: Some(chrome_executable()),
        profiles_dir: root.path().join("profiles"),
        headless: true,
        max_active: 1,
        upload_roots: vec![root.path().to_path_buf()],
        downloads_dir: root.path().join("downloads"),
        artifacts_dir: root.path().join("artifacts"),
        max_artifact_bytes: 8 * 1024 * 1024,
        max_screenshot_dimension: 16_384,
        max_js_result_bytes: 64 * 1024,
        max_js_timeout_ms: 30_000,
    });
    let worker = factory.launch(&SessionId::new()).await.unwrap();
    let page_id = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page_id.clone())
        .await
        .unwrap();

    let started = std::time::Instant::now();
    let evidence = worker_pool::navigation_or_default(worker.navigation())
        .navigate(
            &page_id,
            &NavigateCommand {
                url: format!("http://{address}/parent"),
                wait_until: WaitUntil::Interactive,
                timeout_ms: 10_000,
            },
        )
        .await
        .expect("a frame whose load was stopped must not hold the navigation to its deadline");
    let elapsed = started.elapsed();
    assert!(
        elapsed < std::time::Duration::from_secs(5),
        "navigation must complete once the stopped frame settles, took {elapsed:?}"
    );
    assert!(
        evidence
            .iter()
            .any(|item| matches!(item, Evidence::Navigation { title, .. } if title == "Parent")),
        "expected the parent document, got {evidence:?}"
    );

    worker.close().await.unwrap();
    fixture.abort();
}

#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn network_log_reports_networkrecordingstarted_only_on_the_attaching_call() {
    let fixture = test_site::spawn().await;
    let root = tempfile::tempdir().unwrap();
    let session_id = SessionId::new();
    let factory = ChromiumWorkerFactory::new(BrowserConfig {
        executable: Some(chrome_executable()),
        profiles_dir: root.path().join("profiles"),
        headless: true,
        max_active: 1,
        upload_roots: vec![root.path().to_path_buf()],
        downloads_dir: root.path().join("downloads"),
        artifacts_dir: root.path().join("artifacts"),
        max_artifact_bytes: 8 * 1024 * 1024,
        max_screenshot_dimension: 16_384,
        max_js_result_bytes: 64 * 1024,
        max_js_timeout_ms: 30_000,
    });
    let worker = factory.launch(&session_id).await.unwrap();
    let page_id = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page_id.clone())
        .await
        .unwrap();

    let events = worker_pool::events_or_default(worker.events());
    events.watch_network_activity(&page_id).await;
    worker_pool::navigation_or_default(worker.navigation())
        .navigate(
            &page_id,
            &NavigateCommand {
                url: format!("{}?before=explicit", fixture.base_url()),
                wait_until: WaitUntil::Interactive,
                timeout_ms: 10_000,
            },
        )
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            if matches!(
                events.network_activity(&page_id, 0.0).await,
                Some(Evidence::NetworkActivity { requests })
                    if requests.iter().any(|request| !request.pending)
            ) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("pre-HAR navigation should be captured as diagnostic activity");

    let first = worker_pool::events_or_default(worker.events())
        .network_log(&page_id, &NetworkLogCommand { clear: false })
        .await
        .unwrap();
    assert!(
        first.iter().any(|evidence| matches!(
            evidence,
            Evidence::Configuration { name, value }
                if name == "networkRecordingStarted" && value == "true"
        )),
        "the attaching call must report networkRecordingStarted: {first:?}"
    );
    assert!(matches!(first[0], Evidence::HarArtifact { entries: 0, .. }));

    worker_pool::navigation_or_default(worker.navigation())
        .navigate(
            &page_id,
            &NavigateCommand {
                url: fixture.base_url(),
                wait_until: WaitUntil::Interactive,
                timeout_ms: 10_000,
            },
        )
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    let second = worker_pool::events_or_default(worker.events())
        .network_log(&page_id, &NetworkLogCommand { clear: false })
        .await
        .unwrap();
    let entries = match &second[0] {
        Evidence::HarArtifact { entries, .. } => *entries,
        other => panic!("unexpected evidence: {other:?}"),
    };
    assert!(entries > 0, "the navigation request must be recorded");
    assert!(
        !second.iter().any(|evidence| matches!(
            evidence,
            Evidence::Configuration { name, .. } if name == "networkRecordingStarted"
        )),
        "an already-attached collector must not report networkRecordingStarted again: {second:?}"
    );

    worker.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn synchronizes_versioned_http_state() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let fixture = tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut request = [0_u8; 1024];
                let _ = stream.read(&mut request).await;
                stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nSet-Cookie: session=alpha; HttpOnly; SameSite=Lax; Path=/\r\nContent-Length: 32\r\nConnection: close\r\n\r\n<title>HTTP state fixture</title>")
                    .await
                    .unwrap();
            });
        }
    });
    let state_url = format!("http://{address}/state");
    let root = tempfile::tempdir().unwrap();
    let factory = ChromiumWorkerFactory::new(BrowserConfig {
        executable: Some(chrome_executable()),
        profiles_dir: root.path().join("profiles"),
        headless: true,
        max_active: 1,
        upload_roots: vec![root.path().to_path_buf()],
        downloads_dir: root.path().join("downloads"),
        artifacts_dir: root.path().join("artifacts"),
        max_artifact_bytes: 8 * 1024 * 1024,
        max_screenshot_dimension: 16_384,
        max_js_result_bytes: 64 * 1024,
        max_js_timeout_ms: 30_000,
    });
    let worker = factory.launch(&SessionId::new()).await.unwrap();
    let page_id = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page_id.clone())
        .await
        .unwrap();
    worker_pool::navigation_or_default(worker.navigation())
        .navigate(
            &page_id,
            &NavigateCommand {
                url: state_url.clone(),
                wait_until: WaitUntil::Interactive,
                timeout_ms: 10_000,
            },
        )
        .await
        .unwrap();

    let snapshot = worker_pool::web_state_or_default(worker.web_state())
        .http_state(&page_id)
        .await
        .unwrap();
    assert_eq!(snapshot.current_url, state_url);
    assert!(snapshot
        .cookies
        .iter()
        .any(|cookie| { cookie.name == "session" && cookie.value == "alpha" && cookie.http_only }));
    assert!(!snapshot.user_agent.is_empty());

    let mut unrelated = cookie("unrelated", "blocked");
    unrelated.domain = "example.invalid".into();
    let mut nonfinite = cookie("nonfinite", "blocked");
    nonfinite.expires_unix = Some(f64::NAN);
    let mut invalid_expiry = cookie("invalid-expiry", "blocked");
    invalid_expiry.expires_unix = Some(-1.0);
    let mut secure_over_http = cookie("secure", "blocked");
    secure_over_http.secure = true;
    for rejected in [unrelated, nonfinite, invalid_expiry, secure_over_http] {
        let error = worker_pool::web_state_or_default(worker.web_state())
            .commit_http_state(
                &page_id,
                snapshot.version,
                ResponseStateDelta {
                    cookies: vec![rejected],
                    cache_validators: BTreeMap::new(),
                },
            )
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidRequest);
        let unchanged = worker_pool::web_state_or_default(worker.web_state())
            .http_state(&page_id)
            .await
            .unwrap();
        assert_eq!(unchanged.version, snapshot.version);
        assert_eq!(unchanged.cookies.len(), snapshot.cookies.len());
    }

    worker_pool::web_state_or_default(worker.web_state())
        .commit_http_state(
            &page_id,
            snapshot.version,
            ResponseStateDelta {
                cookies: Vec::new(),
                cache_validators: BTreeMap::from([("state".into(), "fixture-v1".into())]),
            },
        )
        .await
        .expect("empty cookie delta commits validators without invalid CDP call");
    let snapshot = worker_pool::web_state_or_default(worker.web_state())
        .http_state(&page_id)
        .await
        .unwrap();
    assert_eq!(
        snapshot.cache_validators.get("state").unwrap(),
        "fixture-v1"
    );

    let mut direct = cookie("direct", "beta");
    direct.source_scheme = Some("NonSecure".into());
    worker_pool::web_state_or_default(worker.web_state())
        .commit_http_state(
            &page_id,
            snapshot.version,
            ResponseStateDelta {
                cookies: vec![direct],
                cache_validators: BTreeMap::new(),
            },
        )
        .await
        .unwrap();
    let committed = worker_pool::web_state_or_default(worker.web_state())
        .http_state(&page_id)
        .await
        .unwrap();
    assert!(committed
        .cookies
        .iter()
        .any(|cookie| cookie.name == "direct" && cookie.value == "beta"));

    let conflict = worker_pool::web_state_or_default(worker.web_state())
        .commit_http_state(
            &page_id,
            snapshot.version,
            ResponseStateDelta {
                cookies: Vec::new(),
                cache_validators: BTreeMap::new(),
            },
        )
        .await
        .unwrap_err();
    assert_eq!(conflict.code, ErrorCode::HttpStateConflict);

    for sequence in 0..16 {
        let before = worker_pool::web_state_or_default(worker.web_state())
            .http_state(&page_id)
            .await
            .unwrap();
        let name = format!("coherent-{sequence}");
        let expected_name = name.clone();
        let (observed, committed) = tokio::join!(
            worker_pool::web_state_or_default(worker.web_state()).http_state(&page_id),
            worker_pool::web_state_or_default(worker.web_state()).commit_http_state(
                &page_id,
                before.version,
                ResponseStateDelta {
                    cookies: vec![cookie(&name, "set")],
                    cache_validators: BTreeMap::new(),
                },
            )
        );
        committed.unwrap();
        let observed = observed.unwrap();
        let contains_commit = observed
            .cookies
            .iter()
            .any(|cookie| cookie.name == expected_name);
        assert!(
            (observed.version == before.version && !contains_commit)
                || (observed.version == before.version + 1 && contains_commit),
            "snapshot mixed cookie state and version"
        );
    }
    worker.close().await.unwrap();
    fixture.abort();
}

#[test]
fn upload_paths_are_canonical_and_confined_to_roots() {
    let root = tempfile::tempdir().unwrap();
    let allowed = root.path().join("allowed");
    std::fs::create_dir(&allowed).unwrap();
    let file = allowed.join("resume.txt");
    std::fs::write(&file, b"Ada").unwrap();
    let outside = root.path().join("outside.txt");
    std::fs::write(&outside, b"nope").unwrap();

    assert_eq!(
        resolve_upload_paths(&[allowed], std::slice::from_ref(&file)).unwrap(),
        vec![file.canonicalize().unwrap()]
    );
    let error = resolve_upload_paths(&[root.path().join("allowed")], &[outside]).unwrap_err();
    assert_eq!(error.code, types::ErrorCode::PolicyDenied);
}

#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn correlates_popup_and_download_before_clicking() {
    let fixture = test_site::spawn().await;
    let root = tempfile::tempdir().unwrap();
    let factory = ChromiumWorkerFactory::new(BrowserConfig {
        executable: Some(chrome_executable()),
        profiles_dir: root.path().join("profiles"),
        headless: true,
        max_active: 1,
        upload_roots: vec![root.path().to_path_buf()],
        downloads_dir: root.path().join("downloads"),
        artifacts_dir: root.path().join("artifacts"),
        max_artifact_bytes: 8 * 1024 * 1024,
        max_screenshot_dimension: 16_384,
        max_js_result_bytes: 64 * 1024,
        max_js_timeout_ms: 30_000,
    });
    let worker = factory.launch(&SessionId::new()).await.unwrap();
    let page_id = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page_id.clone())
        .await
        .unwrap();
    worker_pool::navigation_or_default(worker.navigation())
        .navigate(
            &page_id,
            &NavigateCommand {
                url: fixture.base_url(),
                wait_until: WaitUntil::Interactive,
                timeout_ms: 10_000,
            },
        )
        .await
        .unwrap();

    let popup = worker_pool::events_or_default(worker.events())
        .click_and_wait_for_popup(
            &page_id,
            &ClickAndWaitForPopupCommand {
                selector: "#root-popup".into(),
                target: None,
                timeout_ms: 5_000,
            },
        )
        .await
        .unwrap();
    println!("popup={popup:?}");
    assert!(matches!(&popup[0], types::Evidence::Popup { title, .. } if title == "Popup"));
    // Bound resolution and dispatch too, not only the download event waits.
    let download = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        worker_pool::events_or_default(worker.events()).click_and_wait_for_download(
            &page_id,
            &ClickAndWaitForDownloadCommand {
                selector: "#download".into(),
                target: None,
                timeout_ms: 5_000,
            },
        ),
    )
    .await
    .expect("download target resolution and dispatch must finish within the deadline")
    .unwrap();
    println!("download={download:?}");
    assert!(
        matches!(&download[0], types::Evidence::Download { filename, bytes, sha256, .. } if filename == "workflow-fixture.bin" && *bytes == 20 && sha256.len() == 64)
    );
    worker.close().await.unwrap();
    println!("closed");
}

#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn click_download_ignores_another_tabs_download_while_waiting_for_the_popup() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let popup_requested = std::sync::Arc::new(tokio::sync::Notify::new());
    let unrelated_sent = std::sync::Arc::new(tokio::sync::Notify::new());
    let fixture_popup_requested = popup_requested.clone();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let popup_requested = fixture_popup_requested.clone();
            let unrelated_sent = unrelated_sent.clone();
            tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut request = [0_u8; 4096];
                let read = stream.read(&mut request).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&request[..read]);
                let (content_type, disposition, body) = if request.starts_with("GET /file ") {
                    popup_requested.notify_one();
                    unrelated_sent.notified().await;
                    // Let Chromium finish writing the other tab's download first.
                    tokio::time::sleep(std::time::Duration::from_millis(800)).await;
                    (
                        "application/octet-stream",
                        "Content-Disposition: attachment; filename=attachment.bin\r\n",
                        "attachment",
                    )
                } else if request.starts_with("GET /other-file ") {
                    (
                        "application/octet-stream",
                        "Content-Disposition: attachment; filename=other.bin\r\n",
                        "unrelated",
                    )
                } else if request.starts_with("GET /other ") {
                    ("text/html", "", "<a id=save href=/other-file>Other</a>")
                } else {
                    (
                        "text/html",
                        "",
                        "<a id=save href=/file target=_blank>Save</a>",
                    )
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\n{disposition}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len(),
                );
                if stream.write_all(response.as_bytes()).await.is_ok()
                    && request.starts_with("GET /other-file ")
                {
                    unrelated_sent.notify_one();
                }
            });
        }
    });
    let root = tempfile::tempdir().unwrap();
    let factory = ChromiumWorkerFactory::new(BrowserConfig {
        executable: Some(chrome_executable()),
        profiles_dir: root.path().join("profiles"),
        headless: true,
        max_active: 1,
        upload_roots: vec![root.path().to_path_buf()],
        downloads_dir: root.path().join("downloads"),
        artifacts_dir: root.path().join("artifacts"),
        max_artifact_bytes: 8 * 1024 * 1024,
        max_screenshot_dimension: 16_384,
        max_js_result_bytes: 64 * 1024,
        max_js_timeout_ms: 30_000,
    });
    let worker = factory.launch(&SessionId::new()).await.unwrap();
    let page_id = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page_id.clone())
        .await
        .unwrap();
    worker_pool::navigation_or_default(worker.navigation())
        .navigate(
            &page_id,
            &NavigateCommand {
                url: format!("http://{address}/"),
                wait_until: WaitUntil::Interactive,
                timeout_ms: 10_000,
            },
        )
        .await
        .unwrap();

    let other_page = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(other_page.clone())
        .await
        .unwrap();
    worker_pool::navigation_or_default(worker.navigation())
        .navigate(
            &other_page,
            &NavigateCommand {
                url: format!("http://{address}/other"),
                wait_until: WaitUntil::Interactive,
                timeout_ms: 10_000,
            },
        )
        .await
        .unwrap();
    let events = worker_pool::events_or_default(worker.events());
    let command = ClickAndWaitForDownloadCommand {
        selector: "#save".into(),
        target: None,
        timeout_ms: 8_000,
    };
    let (download, _) = tokio::join!(
        events.click_and_wait_for_download(&page_id, &command),
        async {
            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                popup_requested.notified(),
            )
            .await
            .expect("the click must request the popup download");
            worker_pool::input_or_default(worker.input())
                .click(
                    &other_page,
                    &ClickCommand {
                        selector: "#save".into(),
                        target: None,
                        boundary: false,
                        expected_url: None,
                        modifiers: Vec::new(),
                    },
                )
                .await
                .unwrap();
        }
    );
    let download = download.unwrap();
    let types::Evidence::Download {
        path,
        bytes,
        sha256,
        saved_to,
        ..
    } = &download[0]
    else {
        panic!("expected download evidence, got {download:?}");
    };
    assert_eq!(*bytes, 10);
    assert_eq!(std::fs::read(path).unwrap(), b"attachment");
    use sha2::Digest;
    assert_eq!(*sha256, hex::encode(sha2::Sha256::digest(b"attachment")));
    assert!(saved_to
        .as_deref()
        .is_some_and(|saved| saved.ends_with("attachment.bin")));
    worker.close().await.unwrap();
}

#[cfg(unix)]
#[test]
fn upload_paths_reject_symlink_escapes() {
    use std::os::unix::fs::symlink;
    let root = tempfile::tempdir().unwrap();
    let allowed = root.path().join("allowed");
    std::fs::create_dir(&allowed).unwrap();
    let outside = root.path().join("outside.txt");
    std::fs::write(&outside, b"nope").unwrap();
    let link = allowed.join("escape.txt");
    symlink(&outside, &link).unwrap();

    assert_eq!(
        resolve_upload_paths(&[allowed], &[link]).unwrap_err().code,
        types::ErrorCode::PolicyDenied
    );
}

#[test]
fn download_directories_are_session_private() {
    let root = PathBuf::from("/downloads");
    let first = SessionId::new();
    let second = SessionId::new();
    assert_ne!(
        session_download_dir(&root, &first),
        session_download_dir(&root, &second)
    );
}

#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn drives_a_real_chromium_page() {
    let profiles = tempfile::tempdir().unwrap();
    let upload = profiles.path().join("resume.txt");
    std::fs::write(&upload, b"Ada Lovelace").unwrap();
    let factory = ChromiumWorkerFactory::new(BrowserConfig {
        executable: Some(chrome_executable()),
        profiles_dir: profiles.path().to_path_buf(),
        headless: true,
        max_active: 8,
        upload_roots: vec![profiles.path().to_path_buf()],
        downloads_dir: profiles.path().join("downloads"),
        artifacts_dir: profiles.path().join("artifacts"),
        max_artifact_bytes: 8 * 1024 * 1024,
        max_screenshot_dimension: 16_384,
        max_js_result_bytes: 64 * 1024,
        max_js_timeout_ms: 30_000,
    });
    let worker = factory.launch(&SessionId::new()).await.unwrap();
    let page_id = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page_id.clone())
        .await
        .unwrap();
    worker_pool::navigation_or_default(worker.navigation()).navigate(
            &page_id,
            &NavigateCommand {
                url: "data:text/html,<title>Worker Proof</title><input id='name'><input id='resume' type='file'>".into(),
                wait_until: WaitUntil::Interactive,
                timeout_ms: 10_000,
            },
        )
        .await
        .unwrap();
    worker_pool::input_or_default(worker.input())
        .type_text(
            &page_id,
            &TypeTextCommand {
                selector: "#name".into(),
                target: None,
                value: "Ada".into(),
                clear_first: true,
                expected_url: None,
            },
        )
        .await
        .unwrap();
    let evidence = worker_pool::observation_or_default(worker.observation())
        .inspect(
            &page_id,
            &InspectCommand {
                selector: Some("#name".into()),
                target: None,
                include_html: false,
            },
        )
        .await
        .unwrap();
    assert!(format!("{evidence:?}").contains("Ada"));
    let upload_evidence = worker_pool::input_or_default(worker.input())
        .upload_files(
            &page_id,
            &UploadFilesCommand {
                selector: "#resume".into(),
                target: None,
                paths: vec![upload.to_string_lossy().into_owned()],
            },
        )
        .await
        .unwrap();
    let serialized = serde_json::to_value(&upload_evidence).unwrap();
    let reference = serialized[0]["paths"][0].as_str().unwrap();
    let digest = reference.strip_prefix("upload://source/").unwrap();
    assert_eq!(digest.len(), 64);
    assert!(digest.bytes().all(|byte| byte.is_ascii_hexdigit()));
    assert!(!serialized.to_string().contains("resume.txt"));
    assert!(!serialized
        .to_string()
        .contains(profiles.path().to_str().unwrap()));
    let selected = worker_pool::javascript_or_default(worker.javascript()).evaluate_javascript(
            &page_id,
            &EvaluateJavaScriptCommand {
                expression: "(async () => { const files = document.querySelector('#resume').files; return { count: files.length, name: files[0].name, text: await files[0].text() }; })()".into(),
                timeout_ms: 5_000,
                await_promise: true,
            },
        )
        .await
        .unwrap();
    assert!(
        matches!(selected.as_slice(),
            [Evidence::JavaScriptResult { value, truncated: false }]
            if value == &serde_json::json!({"count": 1, "name": "resume.txt", "text": "Ada Lovelace"})
        ),
        "unexpected selected file: {selected:?}"
    );
    let opened = worker_pool::tabs_or_default(worker.tabs())
        .open_page_command(&OpenPageCommand {
            url: Some("data:text/html,<title>Second Page</title>".into()),
        })
        .await
        .unwrap();
    let second_page = match &opened[0] {
        types::Evidence::Page { page_id, title, .. } => {
            assert_eq!(title, "Second Page");
            page_id.clone()
        }
        other => panic!("unexpected evidence: {other:?}"),
    };
    let listed = worker_pool::tabs_or_default(worker.tabs())
        .list_pages(&ListPagesCommand)
        .await
        .unwrap();
    assert!(matches!(&listed[0], types::Evidence::Pages { pages } if pages.len() == 2));
    worker_pool::tabs_or_default(worker.tabs())
        .close_page_command(&ClosePageCommand {
            page_id: second_page,
        })
        .await
        .unwrap();
    let listed = worker_pool::tabs_or_default(worker.tabs())
        .list_pages(&ListPagesCommand)
        .await
        .unwrap();
    assert!(matches!(&listed[0], types::Evidence::Pages { pages } if pages.len() == 1));
    worker.close().await.unwrap();
}

/// Typing into a readonly, disabled, or otherwise non-editable control must
/// fail fast with `InvalidRequest` rather than dispatch key events at it —
/// on macOS headless Chrome, dispatching keys into a target that never
/// accepts them pins the browser process at 100% CPU permanently.
#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn refuses_to_type_into_readonly_and_disabled_controls() {
    let profiles = tempfile::tempdir().unwrap();
    let factory = ChromiumWorkerFactory::new(BrowserConfig {
        executable: Some(chrome_executable()),
        profiles_dir: profiles.path().to_path_buf(),
        headless: true,
        max_active: 8,
        upload_roots: vec![profiles.path().to_path_buf()],
        downloads_dir: profiles.path().join("downloads"),
        artifacts_dir: profiles.path().join("artifacts"),
        max_artifact_bytes: 8 * 1024 * 1024,
        max_screenshot_dimension: 16_384,
        max_js_result_bytes: 64 * 1024,
        max_js_timeout_ms: 30_000,
    });
    let worker = factory.launch(&SessionId::new()).await.unwrap();
    let page_id = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page_id.clone())
        .await
        .unwrap();
    worker_pool::navigation_or_default(worker.navigation()).navigate(
            &page_id,
            &NavigateCommand {
                url: "data:text/html,<input id=ro readonly value=ro><input id=dis disabled><input id=ok>".into(),
                wait_until: WaitUntil::Interactive,
                timeout_ms: 10_000,
            },
        )
        .await
        .unwrap();

    fn type_command(selector: &str) -> TypeTextCommand {
        TypeTextCommand {
            selector: selector.into(),
            target: None,
            value: "x".into(),
            clear_first: false,
            expected_url: None,
        }
    }

    let readonly_result = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        worker_pool::input_or_default(worker.input()).type_text(&page_id, &type_command("#ro")),
    )
    .await
    .expect("typing into a readonly input must not hang");
    let error = readonly_result.expect_err("typing into a readonly input must be refused");
    assert_eq!(error.code, ErrorCode::InvalidRequest);
    assert!(!error.retryable);

    let disabled_result = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        worker_pool::input_or_default(worker.input()).type_text(&page_id, &type_command("#dis")),
    )
    .await
    .expect("typing into a disabled input must not hang");
    let error = disabled_result.expect_err("typing into a disabled input must be refused");
    assert_eq!(error.code, ErrorCode::InvalidRequest);
    assert!(!error.retryable);

    tokio::time::timeout(
        std::time::Duration::from_secs(15),
        worker_pool::input_or_default(worker.input()).type_text(&page_id, &type_command("#ok")),
    )
    .await
    .expect("typing into an editable input must not hang")
    .expect("typing into an editable input must succeed");

    worker.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn types_unicode_and_newlines_into_a_textarea() {
    let profiles = tempfile::tempdir().unwrap();
    let factory = ChromiumWorkerFactory::new(BrowserConfig {
        executable: Some(chrome_executable()),
        profiles_dir: profiles.path().to_path_buf(),
        headless: true,
        max_active: 8,
        upload_roots: vec![profiles.path().to_path_buf()],
        downloads_dir: profiles.path().join("downloads"),
        artifacts_dir: profiles.path().join("artifacts"),
        max_artifact_bytes: 8 * 1024 * 1024,
        max_screenshot_dimension: 16_384,
        max_js_result_bytes: 64 * 1024,
        max_js_timeout_ms: 30_000,
    });
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        let worker = factory.launch(&SessionId::new()).await.unwrap();
        let page_id = PageId::new();
        worker_pool::tabs_or_default(worker.tabs())
            .open_page(page_id.clone())
            .await
            .unwrap();
        worker_pool::navigation_or_default(worker.navigation())
            .navigate(
                &page_id,
                &NavigateCommand {
                    url: "data:text/html,<textarea id='t'></textarea><input id='i'>".into(),
                    wait_until: WaitUntil::Interactive,
                    timeout_ms: 10_000,
                },
            )
            .await
            .unwrap();
        let textarea_value = "Zoë 日本 🧪\nline2";
        worker_pool::input_or_default(worker.input())
            .type_text(
                &page_id,
                &TypeTextCommand {
                    selector: "#t".into(),
                    target: None,
                    value: textarea_value.into(),
                    clear_first: true,
                    expected_url: None,
                },
            )
            .await
            .unwrap();
        let input_value = "naïve";
        worker_pool::input_or_default(worker.input())
            .type_text(
                &page_id,
                &TypeTextCommand {
                    selector: "#i".into(),
                    target: None,
                    value: input_value.into(),
                    clear_first: true,
                    expected_url: None,
                },
            )
            .await
            .unwrap();
        let textarea_evidence = worker_pool::observation_or_default(worker.observation())
            .inspect(
                &page_id,
                &InspectCommand {
                    selector: Some("#t".into()),
                    target: None,
                    include_html: false,
                },
            )
            .await
            .unwrap();
        let textarea_text = match &textarea_evidence[0] {
            Evidence::Inspection { text, .. } => text.clone(),
            other => panic!("unexpected evidence: {other:?}"),
        };
        assert_eq!(textarea_text, textarea_value);
        let input_evidence = worker_pool::observation_or_default(worker.observation())
            .inspect(
                &page_id,
                &InspectCommand {
                    selector: Some("#i".into()),
                    target: None,
                    include_html: false,
                },
            )
            .await
            .unwrap();
        let input_text = match &input_evidence[0] {
            Evidence::Inspection { text, .. } => text.clone(),
            other => panic!("unexpected evidence: {other:?}"),
        };
        assert_eq!(input_text, input_value);
        worker.close().await.unwrap();
    })
    .await
    .expect("test timed out");
}

#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn type_text_reports_the_typed_control_kind_and_the_committed_value() {
    let profiles = tempfile::tempdir().unwrap();
    let factory = ChromiumWorkerFactory::new(BrowserConfig {
        executable: Some(chrome_executable()),
        profiles_dir: profiles.path().to_path_buf(),
        headless: true,
        max_active: 8,
        upload_roots: vec![profiles.path().to_path_buf()],
        downloads_dir: profiles.path().join("downloads"),
        artifacts_dir: profiles.path().join("artifacts"),
        max_artifact_bytes: 8 * 1024 * 1024,
        max_screenshot_dimension: 16_384,
        max_js_result_bytes: 64 * 1024,
        max_js_timeout_ms: 30_000,
    });
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        let worker = factory.launch(&SessionId::new()).await.unwrap();
        let page_id = PageId::new();
        worker_pool::tabs_or_default(worker.tabs()).open_page(page_id.clone()).await.unwrap();
        worker_pool::navigation_or_default(worker.navigation()).navigate(
                &page_id,
                &NavigateCommand {
                    url: "data:text/html,<input id='text' value='prefilled'><input id='cb' type='checkbox'><select id='sel'><option value='basic'>Basic</option><option value='pro'>Pro plan</option></select>".into(),
                    wait_until: WaitUntil::Interactive,
                    timeout_ms: 10_000,
                },
            )
            .await
            .unwrap();

        fn element_text(evidence: &[Evidence]) -> Option<String> {
            evidence.iter().find_map(|item| match item {
                Evidence::Element { text, .. } => text.clone(),
                _ => None,
            })
        }
        fn typed_control_kind(evidence: &[Evidence]) -> Option<String> {
            evidence.iter().find_map(|item| match item {
                Evidence::Configuration { name, value } if name == "typedControlKind" => {
                    Some(value.clone())
                }
                _ => None,
            })
        }

        let text_evidence = worker_pool::input_or_default(worker.input()).type_text(
                &page_id,
                &TypeTextCommand {
                    selector: "#text".into(),
                    target: None,
                    value: "x".into(),
                    clear_first: false,
                    expected_url: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(
            element_text(&text_evidence).as_deref(),
            Some("prefilledx")
        );
        assert_eq!(typed_control_kind(&text_evidence).as_deref(), Some("text"));

        let checkbox_evidence = worker_pool::input_or_default(worker.input()).type_text(
                &page_id,
                &TypeTextCommand {
                    selector: "#cb".into(),
                    target: None,
                    value: "true".into(),
                    clear_first: false,
                    expected_url: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(element_text(&checkbox_evidence).as_deref(), Some("true"));
        assert_eq!(
            typed_control_kind(&checkbox_evidence).as_deref(),
            Some("checkable")
        );

        let select_evidence = worker_pool::input_or_default(worker.input()).type_text(
                &page_id,
                &TypeTextCommand {
                    selector: "#sel".into(),
                    target: None,
                    value: "Pro plan".into(),
                    clear_first: false,
                    expected_url: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(element_text(&select_evidence).as_deref(), Some("pro"));
        assert_eq!(
            typed_control_kind(&select_evidence).as_deref(),
            Some("select")
        );

        worker.close().await.unwrap();
    })
    .await
    .expect("test timed out");
}

#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn control_action_set_text_without_clear_first_still_clears_before_typing() {
    let profiles = tempfile::tempdir().unwrap();
    let factory = ChromiumWorkerFactory::new(BrowserConfig {
        executable: Some(chrome_executable()),
        profiles_dir: profiles.path().to_path_buf(),
        headless: true,
        max_active: 1,
        upload_roots: vec![profiles.path().to_path_buf()],
        downloads_dir: profiles.path().join("downloads"),
        artifacts_dir: profiles.path().join("artifacts"),
        max_artifact_bytes: 8 * 1024 * 1024,
        max_screenshot_dimension: 16_384,
        max_js_result_bytes: 64 * 1024,
        max_js_timeout_ms: 30_000,
    });
    let worker = factory.launch(&SessionId::new()).await.unwrap();
    let page_id = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page_id.clone())
        .await
        .unwrap();
    worker_pool::navigation_or_default(worker.navigation())
        .navigate(
            &page_id,
            &NavigateCommand {
                url: "data:text/html,<input id=name aria-label=Name value=prefilled>".into(),
                wait_until: WaitUntil::Interactive,
                timeout_ms: 10_000,
            },
        )
        .await
        .unwrap();

    let form_snapshot = worker_pool::observation_or_default(worker.observation())
        .form_snapshot(&page_id, None)
        .await
        .unwrap();
    let snapshot = form_snapshot
        .iter()
        .find_map(|item| match item {
            Evidence::FormSnapshot { snapshot } => Some(snapshot),
            _ => None,
        })
        .expect("form snapshot evidence");
    let name_field = snapshot
        .unowned_controls
        .iter()
        .find(|control| control.accessible_name.as_deref() == Some("Name"))
        .expect("Name control");
    let target = name_field.target.clone().unwrap();

    // The wire body carries no `clearFirst`; ControlAction::SetText must still
    // default to replace semantics.
    let action: ControlAction =
        serde_json::from_value(serde_json::json!({"kind":"setText","value":"x"})).unwrap();
    let evidence = worker_pool::input_or_default(worker.input())
        .control_action(&page_id, &ControlActionCommand { target, action })
        .await
        .unwrap();
    assert!(evidence.iter().any(|item| matches!(
        item,
        Evidence::ControlAction { action }
            if action.state == types::FormControlState::Text { value: "x".into() }
    )));

    worker.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn control_action_set_text_verifies_a_multi_line_textarea_value() {
    let profiles = tempfile::tempdir().unwrap();
    let factory = ChromiumWorkerFactory::new(BrowserConfig {
        executable: Some(chrome_executable()),
        profiles_dir: profiles.path().to_path_buf(),
        headless: true,
        max_active: 1,
        upload_roots: vec![profiles.path().to_path_buf()],
        downloads_dir: profiles.path().join("downloads"),
        artifacts_dir: profiles.path().join("artifacts"),
        max_artifact_bytes: 8 * 1024 * 1024,
        max_screenshot_dimension: 16_384,
        max_js_result_bytes: 64 * 1024,
        max_js_timeout_ms: 30_000,
    });
    let worker = factory.launch(&SessionId::new()).await.unwrap();
    let page_id = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page_id.clone())
        .await
        .unwrap();
    worker_pool::navigation_or_default(worker.navigation())
        .navigate(
            &page_id,
            &NavigateCommand {
                url: "data:text/html,<textarea id=essay aria-label=Essay></textarea>".into(),
                wait_until: WaitUntil::Interactive,
                timeout_ms: 10_000,
            },
        )
        .await
        .unwrap();
    let form_snapshot = worker_pool::observation_or_default(worker.observation())
        .form_snapshot(&page_id, None)
        .await
        .unwrap();
    let target = form_snapshot
        .iter()
        .find_map(|item| match item {
            Evidence::FormSnapshot { snapshot } => snapshot
                .unowned_controls
                .iter()
                .find(|control| control.accessible_name.as_deref() == Some("Essay"))
                .and_then(|control| control.target.clone()),
            _ => None,
        })
        .expect("Essay control target");

    let essay = "First paragraph.\n\nSecond paragraph.";
    let result = worker_pool::input_or_default(worker.input())
        .control_action(
            &page_id,
            &ControlActionCommand {
                target,
                action: ControlAction::SetText {
                    value: essay.into(),
                    clear_first: true,
                },
            },
        )
        .await;
    assert!(result.is_ok(), "{result:?}");
    let shown = worker_pool::observation_or_default(worker.observation())
        .inspect(
            &page_id,
            &InspectCommand {
                selector: Some("#essay".into()),
                target: None,
                include_html: false,
            },
        )
        .await
        .unwrap();
    assert!(matches!(&shown[0], Evidence::Inspection { text, .. } if text == essay));

    worker.close().await.unwrap();
}

/// A worker on `html`, for control actions by accessible name.
async fn text_fixture(
    root: &std::path::Path,
    html: &str,
) -> (std::sync::Arc<dyn worker_pool::BrowserWorker>, PageId) {
    let factory = ChromiumWorkerFactory::new(BrowserConfig {
        executable: Some(chrome_executable()),
        profiles_dir: root.join("profiles"),
        headless: true,
        max_active: 1,
        upload_roots: vec![root.to_path_buf()],
        downloads_dir: root.join("downloads"),
        artifacts_dir: root.join("artifacts"),
        max_artifact_bytes: 8 * 1024 * 1024,
        max_screenshot_dimension: 16_384,
        max_js_result_bytes: 64 * 1024,
        max_js_timeout_ms: 30_000,
    });
    let worker = factory.launch(&SessionId::new()).await.unwrap();
    let page_id = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page_id.clone())
        .await
        .unwrap();
    worker_pool::navigation_or_default(worker.navigation())
        .navigate(
            &page_id,
            &NavigateCommand {
                url: format!("data:text/html,{html}"),
                wait_until: WaitUntil::Interactive,
                timeout_ms: 10_000,
            },
        )
        .await
        .unwrap();
    (worker, page_id)
}

/// Sets `value` on the control named `name`; returns the read-back text.
async fn set_text_by_name(
    worker: &dyn worker_pool::BrowserWorker,
    page_id: &PageId,
    name: &str,
    value: &str,
) -> Result<String, types::CommandError> {
    let snapshot = worker_pool::observation_or_default(worker.observation())
        .form_snapshot(page_id, None)
        .await?;
    let target = snapshot
        .iter()
        .find_map(|item| match item {
            Evidence::FormSnapshot { snapshot } => snapshot
                .forms
                .iter()
                .flat_map(|form| form.controls.iter())
                .chain(snapshot.unowned_controls.iter())
                .find(|control| control.accessible_name.as_deref() == Some(name))
                .and_then(|control| control.target.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("{name} control target"));
    let evidence = worker_pool::input_or_default(worker.input())
        .control_action(
            page_id,
            &ControlActionCommand {
                target,
                action: ControlAction::SetText {
                    value: value.into(),
                    clear_first: true,
                },
            },
        )
        .await?;
    Ok(evidence
        .iter()
        .find_map(|item| match item {
            Evidence::ControlAction { action } => match &action.state {
                types::FormControlState::Text { value } => Some(value.clone()),
                _ => None,
            },
            _ => None,
        })
        .unwrap_or_default())
}

#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn control_action_set_text_retypes_a_value_that_lost_a_keystroke() {
    let root = tempfile::tempdir().unwrap();
    // The page drops the fourth keystroke of the first typing.
    let (worker, page_id) = text_fixture(
        root.path(),
        "<input id=answer aria-label=Answer><script>let lost=false;answer.addEventListener('input',()=>{if(!lost&&answer.value.length===4){lost=true;answer.value=answer.value.slice(0,3)}})</script>",
    )
    .await;
    let typed = set_text_by_name(worker.as_ref(), &page_id, "Answer", "Hello world").await;
    assert_eq!(typed.as_deref(), Ok("Hello world"));
    worker.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn control_action_set_text_retypes_into_a_field_the_page_re_rendered() {
    let root = tempfile::tempdir().unwrap();
    // The page replaces the field with an empty copy when typing starts.
    let (worker, page_id) = text_fixture(
        root.path(),
        "<div id=box><input aria-label=Answer></div><script>let swapped=false;box.addEventListener('input',()=>{if(!swapped){swapped=true;box.innerHTML='<input aria-label=Answer>'}})</script>",
    )
    .await;
    let typed = set_text_by_name(worker.as_ref(), &page_id, "Answer", "Hello world").await;
    assert_eq!(typed.as_deref(), Ok("Hello world"));
    worker.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn control_action_set_text_closes_a_picker_the_previous_field_left_open() {
    let root = tempfile::tempdir().unwrap();
    // The first field's picker opens on focus, takes focus back while it is
    // open, and closes on Escape.
    let (worker, page_id) = text_fixture(
        root.path(),
        "<input id=start aria-label=Start aria-expanded=false><div id=picker hidden>calendar</div><input aria-label=Count><script>const open=()=>start.getAttribute('aria-expanded')==='true';start.addEventListener('focus',()=>{picker.hidden=false;start.setAttribute('aria-expanded','true')});start.addEventListener('keydown',e=>{if(e.key==='Escape'){picker.hidden=true;start.setAttribute('aria-expanded','false')}});start.addEventListener('blur',()=>{if(open())setTimeout(()=>start.focus())})</script>",
    )
    .await;
    let start = set_text_by_name(worker.as_ref(), &page_id, "Start", "soon").await;
    assert_eq!(start.as_deref(), Ok("soon"));
    let count = set_text_by_name(worker.as_ref(), &page_id, "Count", "42").await;
    assert_eq!(count.as_deref(), Ok("42"));
    let start = worker_pool::javascript_or_default(worker.javascript())
        .evaluate_javascript(
            &page_id,
            &EvaluateJavaScriptCommand {
                expression: "start.value".into(),
                timeout_ms: 5_000,
                await_promise: false,
            },
        )
        .await
        .unwrap();
    assert!(
        format!("{start:?}").contains("soon"),
        "the first field kept its value: {start:?}"
    );
    worker.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn control_action_set_text_fails_when_leaving_the_field_clears_it() {
    let root = tempfile::tempdir().unwrap();
    // A suggestion box keeps only a picked suggestion: leaving it clears typed text.
    let (worker, page_id) = text_fixture(
        root.path(),
        "<input id=place aria-label=Location autocomplete=off><div id=results></div><script>let picked='';place.addEventListener('input',()=>{picked='';results.innerHTML='<div>Miami, FL, USA</div>'});place.addEventListener('blur',()=>setTimeout(()=>{if(!picked)place.value=''}))</script>",
    )
    .await;
    let error = set_text_by_name(worker.as_ref(), &page_id, "Location", "Miami, FL, USA")
        .await
        .expect_err("the field dropped the typed text");
    assert_eq!(error.code, ErrorCode::VerificationFailed, "{error:?}");
    assert!(error.message.contains("selectOne"), "{error:?}");
    worker.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn control_action_set_text_fails_when_blur_replaces_the_value() {
    let root = tempfile::tempdir().unwrap();
    let (worker, page_id) = text_fixture(
        root.path(),
        "<input aria-label=Location onblur=\"this.value='Existing city'\">",
    )
    .await;
    let result = set_text_by_name(worker.as_ref(), &page_id, "Location", "New city").await;
    worker.close().await.unwrap();
    assert_eq!(
        result.map_err(|error| error.code),
        Err(ErrorCode::VerificationFailed)
    );
}

/// Text comboboxes with ids that open a menu on focus and show the chosen
/// option in a span beside the input, hidden while the input holds a query.
const COMBO_WIDGET: &str = "<style>.w{position:relative;width:320px;margin-bottom:12px}.m{position:absolute;top:24px;left:0;width:320px;background:white;z-index:5}.m div{height:30px}</style><script>function combo(name,items,chosen){const w=document.createElement('div');w.className='w';const shown=document.createElement('span');shown.textContent=chosen;const input=document.createElement('input');input.id='field-'+name;input.setAttribute('role','combobox');input.setAttribute('aria-label',name);input.setAttribute('aria-expanded','false');input.setAttribute('aria-controls',name+'-menu');input.autocomplete='off';const menu=document.createElement('div');menu.id=name+'-menu';menu.className='m';menu.setAttribute('role','listbox');menu.hidden=true;const close=()=>{menu.hidden=true;input.setAttribute('aria-expanded','false')};const render=()=>{shown.hidden=Boolean(input.value);menu.innerHTML='';for(const item of items.filter(i=>i.toLowerCase().includes(input.value.toLowerCase()))){const o=document.createElement('div');o.setAttribute('role','option');o.textContent=item;o.addEventListener('mousedown',e=>{e.preventDefault();shown.textContent=item;input.value='';shown.hidden=false;close()});menu.append(o)}};const open=()=>{menu.hidden=false;input.setAttribute('aria-expanded','true');render()};input.addEventListener('focus',open);input.addEventListener('input',open);input.addEventListener('blur',close);input.addEventListener('keydown',e=>{if(e.key==='Escape')close()});w.append(shown,input,menu);document.body.append(w)}</script><body>";

const COUNTRIES: &str = "['Canada','Chile','France','Germany','India','Japan','Mexico','Spain','United Kingdom','United States +1']";

/// Chooses `value` in the combobox named `name`; returns the committed text.
async fn select_by_name(
    worker: &dyn worker_pool::BrowserWorker,
    page_id: &PageId,
    name: &str,
    value: &str,
) -> Result<String, types::CommandError> {
    let evidence = worker_pool::input_or_default(worker.input())
        .control_action(
            page_id,
            &ControlActionCommand {
                target: types::FormControlTarget {
                    attributes: Default::default(),
                    role: "combobox".into(),
                    accessible_name: name.into(),
                    ordinal: None,
                    frame_path: Vec::new(),
                    shadow_path: Vec::new(),
                    snapshot_ref: None,
                },
                action: ControlAction::SelectOne {
                    value: value.into(),
                },
            },
        )
        .await?;
    Ok(evidence
        .iter()
        .find_map(|item| match item {
            Evidence::ControlAction { action } => match &action.state {
                types::FormControlState::Selection { values } => values.first().cloned(),
                _ => None,
            },
            _ => None,
        })
        .unwrap_or_default())
}

#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn select_one_closes_a_menu_the_previous_combobox_left_open() {
    let root = tempfile::tempdir().unwrap();
    // The first menu, left open by a failed choice, covers the second combobox.
    let (worker, page_id) = text_fixture(
        root.path(),
        &format!("{COMBO_WIDGET}<script>combo('Country',{COUNTRIES},'');combo('Sponsorship',['Yes','No'],'')</script>"),
    )
    .await;
    let missing = select_by_name(worker.as_ref(), &page_id, "Country", "Atlantis").await;
    assert_eq!(
        missing.map_err(|error| error.code),
        Err(ErrorCode::TargetNotFound)
    );
    let chosen = select_by_name(worker.as_ref(), &page_id, "Sponsorship", "Yes").await;
    assert_eq!(chosen.as_deref(), Ok("Yes"));
    let country = worker_pool::javascript_or_default(worker.javascript())
        .evaluate_javascript(
            &page_id,
            &EvaluateJavaScriptCommand {
                expression: "document.querySelector('[aria-label=Country]').previousElementSibling.textContent || 'nothing chosen'".into(),
                timeout_ms: 5_000,
                await_promise: false,
            },
        )
        .await
        .unwrap();
    assert!(
        format!("{country:?}").contains("nothing chosen"),
        "the open menu took no choice: {country:?}"
    );
    worker.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn select_one_accepts_the_option_an_open_combobox_already_shows() {
    let root = tempfile::tempdir().unwrap();
    // A restored answer is shown and the menu is open, as a failed choice leaves it.
    let (worker, page_id) = text_fixture(
        root.path(),
        &format!("{COMBO_WIDGET}<script>combo('Country',{COUNTRIES},'United States +1')</script>"),
    )
    .await;
    worker_pool::javascript_or_default(worker.javascript())
        .evaluate_javascript(
            &page_id,
            &EvaluateJavaScriptCommand {
                expression: "document.querySelector('[aria-label=Country]').focus() ?? true".into(),
                timeout_ms: 5_000,
                await_promise: false,
            },
        )
        .await
        .unwrap();
    let chosen = select_by_name(worker.as_ref(), &page_id, "Country", "United States +1").await;
    assert_eq!(chosen.as_deref(), Ok("United States +1"));
    worker.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn select_one_rejects_an_unchanged_partial_label() {
    let root = tempfile::tempdir().unwrap();
    let (worker, page_id) = text_fixture(
        root.path(),
        "<div><span>Basic</span><input aria-label=Plan role=combobox aria-expanded=true aria-controls=plans autocomplete=off><div id=plans role=listbox><div role=option>Basic</div><div role=option>Basic Plus</div></div></div>",
    )
    .await;
    let result = select_by_name(worker.as_ref(), &page_id, "Plan", "Basic Plus").await;
    worker.close().await.unwrap();
    assert_eq!(
        result.map_err(|error| error.code),
        Err(ErrorCode::VerificationFailed)
    );
}

#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn a_heading_ordinal_skips_a_heading_only_screen_readers_get() {
    let root = tempfile::tempdir().unwrap();
    let (worker, page_id) = text_fixture(
        root.path(),
        "<h2 style='position:absolute;width:1px;height:1px;overflow:hidden;clip:rect(0,0,0,0)'>0 notifications</h2><main><h1>Profile name</h1></main>",
    )
    .await;
    let target = TargetSpec {
        role: Some("heading".into()),
        ordinal: Some(0),
        ..TargetSpec::default()
    };
    let candidates = worker_pool::observation_or_default(worker.observation())
        .collect_candidates(&page_id, &target)
        .await
        .unwrap();
    let decision = dom_engine::resolve_candidates(
        &target,
        &candidates,
        &dom_engine::ResolutionPolicy::default(),
    )
    .unwrap();
    assert!(
        matches!(&decision, dom_engine::ResolutionDecision::Resolved { candidate, .. }
            if candidate.name.as_deref() == Some("Profile name")),
        "{decision:?}"
    );
    worker.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn control_action_set_text_does_not_resubmit_on_readback_mismatch() {
    let root = tempfile::tempdir().unwrap();
    let (worker, page_id) = text_fixture(
        root.path(),
        r#"<form id=entry><input id=answer aria-label=Answer><button>Submit</button></form>
        <script>
          window.submissions = 0;
          entry.addEventListener('submit', event => {
            event.preventDefault();
            window.submissions++;
            answer.value = '';
          });
        </script>"#,
    )
    .await;
    for value in ["Line\n", "Line\r"] {
        let error = set_text_by_name(worker.as_ref(), &page_id, "Answer", value)
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::VerificationFailed);
    }
    let result = set_text_fixture_read(worker.as_ref(), &page_id, "window.submissions").await;
    worker.close().await.unwrap();
    assert_eq!(result, serde_json::json!(2));
}

#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn control_action_set_text_preserves_an_open_modal() {
    let root = tempfile::tempdir().unwrap();
    let (worker, page_id) = text_fixture(
        root.path(),
        r#"<input id=background aria-label=Background>
        <dialog id=modal><input aria-label=Expanded aria-expanded=true autofocus>
        <input id=details aria-label=Details></dialog>
        <script>modal.showModal()</script>"#,
    )
    .await;
    let background = set_text_by_name(worker.as_ref(), &page_id, "Background", "outside").await;
    let details = set_text_by_name(worker.as_ref(), &page_id, "Details", "inside").await;
    let state = set_text_fixture_read(
        worker.as_ref(),
        &page_id,
        "[modal.open, background.value, details.value]",
    )
    .await;
    worker.close().await.unwrap();
    assert_eq!(state, serde_json::json!([true, "", "inside"]));
    assert_eq!(background.unwrap_err().code, ErrorCode::TargetObscured);
    assert_eq!(details.as_deref(), Ok("inside"));
}

#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn control_action_set_text_preserves_partial_text_when_field_becomes_read_only() {
    let root = tempfile::tempdir().unwrap();
    let (worker, page_id) = text_fixture(
        root.path(),
        r#"<input id=answer aria-label=Answer>
        <script>
          answer.addEventListener('input', () => {
            if (answer.value) answer.readOnly = true;
          });
        </script>"#,
    )
    .await;
    let typed = set_text_by_name(worker.as_ref(), &page_id, "Answer", "Hello").await;
    let state =
        set_text_fixture_read(worker.as_ref(), &page_id, "[answer.readOnly, answer.value]").await;
    worker.close().await.unwrap();
    assert_eq!(state, serde_json::json!([true, "H"]));
    assert_eq!(typed.unwrap_err().code, ErrorCode::IntentActionMismatch);
}

async fn set_text_fixture_read(
    worker: &dyn worker_pool::BrowserWorker,
    page_id: &PageId,
    expression: &str,
) -> serde_json::Value {
    let evidence = worker_pool::javascript_or_default(worker.javascript())
        .evaluate_javascript(
            page_id,
            &EvaluateJavaScriptCommand {
                expression: expression.into(),
                timeout_ms: 5_000,
                await_promise: false,
            },
        )
        .await
        .unwrap();
    match evidence.as_slice() {
        [Evidence::JavaScriptResult {
            value,
            truncated: false,
        }] => value.clone(),
        _ => panic!("expected JavaScript result, got {evidence:?}"),
    }
}

#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn control_action_clear_empties_a_text_input() {
    let profiles = tempfile::tempdir().unwrap();
    let factory = ChromiumWorkerFactory::new(BrowserConfig {
        executable: Some(chrome_executable()),
        profiles_dir: profiles.path().to_path_buf(),
        headless: true,
        max_active: 1,
        upload_roots: vec![profiles.path().to_path_buf()],
        downloads_dir: profiles.path().join("downloads"),
        artifacts_dir: profiles.path().join("artifacts"),
        max_artifact_bytes: 8 * 1024 * 1024,
        max_screenshot_dimension: 16_384,
        max_js_result_bytes: 64 * 1024,
        max_js_timeout_ms: 30_000,
    });
    let worker = factory.launch(&SessionId::new()).await.unwrap();
    let page_id = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page_id.clone())
        .await
        .unwrap();
    worker_pool::navigation_or_default(worker.navigation())
        .navigate(
            &page_id,
            &NavigateCommand {
                url: "data:text/html,<input id=name aria-label=Name value=prefilled>".into(),
                wait_until: WaitUntil::Interactive,
                timeout_ms: 10_000,
            },
        )
        .await
        .unwrap();

    let form_snapshot = worker_pool::observation_or_default(worker.observation())
        .form_snapshot(&page_id, None)
        .await
        .unwrap();
    let snapshot = form_snapshot
        .iter()
        .find_map(|item| match item {
            Evidence::FormSnapshot { snapshot } => Some(snapshot),
            _ => None,
        })
        .expect("form snapshot evidence");
    let name_field = snapshot
        .unowned_controls
        .iter()
        .find(|control| control.accessible_name.as_deref() == Some("Name"))
        .expect("Name control");
    let target = name_field.target.clone().unwrap();

    // Text inputs also expose a prototype `checked` property; clear must reach
    // the value branch, not the checkbox one.
    let evidence = worker_pool::input_or_default(worker.input())
        .control_action(
            &page_id,
            &ControlActionCommand {
                target,
                action: ControlAction::Clear,
            },
        )
        .await
        .unwrap();
    assert!(evidence.iter().any(|item| matches!(
        item,
        Evidence::ControlAction { action }
            if action.state == types::FormControlState::Empty
                || action.state == types::FormControlState::Text { value: String::new() }
    )));

    worker.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn semantic_targets_fail_closed_and_reresolve_after_replacement() {
    let root = tempfile::tempdir().unwrap();
    let factory = ChromiumWorkerFactory::new(BrowserConfig {
        executable: Some(chrome_executable()),
        profiles_dir: root.path().join("profiles"),
        headless: true,
        max_active: 1,
        upload_roots: vec![root.path().to_path_buf()],
        downloads_dir: root.path().join("downloads"),
        artifacts_dir: root.path().join("artifacts"),
        max_artifact_bytes: 8 * 1024 * 1024,
        max_screenshot_dimension: 16_384,
        max_js_result_bytes: 64 * 1024,
        max_js_timeout_ms: 30_000,
    });
    let worker = factory.launch(&SessionId::new()).await.unwrap();
    let page_id = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page_id.clone())
        .await
        .unwrap();
    worker_pool::navigation_or_default(worker.navigation()).navigate(
            &page_id,
            &NavigateCommand {
                url: "data:text/html,<label for='email'>Email address</label><input id='email'><button aria-label='Continue' onclick=\"this.outerHTML='<button aria-label=Continue>Continue</button>'\">old</button><button aria-label='Duplicate'>one</button><button aria-label='Duplicate'>two</button>".into(),
                wait_until: WaitUntil::Interactive,
                timeout_ms: 10_000,
            },
        )
        .await
        .unwrap();

    let typed = worker_pool::input_or_default(worker.input())
        .type_text(
            &page_id,
            &TypeTextCommand {
                expected_url: None,
                selector: String::new(),
                target: Some(TargetSpec {
                    label: Some("Email address".into()),
                    ..TargetSpec::default()
                }),
                value: "ada@example.test".into(),
                clear_first: true,
            },
        )
        .await
        .unwrap();
    assert!(typed
        .iter()
        .any(|item| matches!(item, Evidence::Resolution { .. })));

    let continue_target = TargetSpec {
        role: Some("button".into()),
        accessible_name: Some("Continue".into()),
        ..TargetSpec::default()
    };
    for _ in 0..2 {
        worker_pool::input_or_default(worker.input())
            .click(
                &page_id,
                &ClickCommand {
                    selector: String::new(),
                    target: Some(continue_target.clone()),
                    boundary: false,
                    expected_url: None,
                    modifiers: Vec::new(),
                },
            )
            .await
            .unwrap();
    }

    let error = worker_pool::input_or_default(worker.input())
        .click(
            &page_id,
            &ClickCommand {
                selector: String::new(),
                target: Some(TargetSpec {
                    role: Some("button".into()),
                    accessible_name: Some("Duplicate".into()),
                    ..TargetSpec::default()
                }),
                boundary: false,
                expected_url: None,
                modifiers: Vec::new(),
            },
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::TargetAmbiguous);
    worker.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn form_controls_have_normalized_roles_names_constraints_and_native_selection() {
    let root = tempfile::tempdir().unwrap();
    let factory = ChromiumWorkerFactory::new(BrowserConfig {
        executable: Some(chrome_executable()),
        profiles_dir: root.path().join("profiles"),
        headless: true,
        max_active: 1,
        upload_roots: vec![root.path().to_path_buf()],
        downloads_dir: root.path().join("downloads"),
        artifacts_dir: root.path().join("artifacts"),
        max_artifact_bytes: 8 * 1024 * 1024,
        max_screenshot_dimension: 16_384,
        max_js_result_bytes: 64 * 1024,
        max_js_timeout_ms: 30_000,
    });
    let worker = factory.launch(&SessionId::new()).await.unwrap();
    let page_id = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page_id.clone())
        .await
        .unwrap();
    worker_pool::navigation_or_default(worker.navigation()).navigate(
            &page_id,
            &NavigateCommand {
                url: "data:text/html,<span id=email-label>Email address</span><input id=email aria-labelledby=email-label required pattern='[^@]+@[^@]+' autocomplete=email><label><input id=updates type=checkbox>Product updates</label><label><input id=pro type=radio name=plan value=pro>Professional</label><select id=region aria-label=Region><option value=us>United States</option><optgroup label=Blocked disabled><option value=ca>Canada</option></optgroup></select><label for=phone-home>Phone</label><input id=phone-home><label for=phone-work>Phone</label><input id=phone-work><label for=password>Password</label><input id=password type=password autocomplete=current-password value=vault-secret-92 required><form aria-label=Application><button aria-label=Apply>Apply</button><input type=button aria-label=Preview><input role=combobox aria-label=City value=Boston></form>".into(),
                wait_until: WaitUntil::Interactive,
                timeout_ms: 10_000,
            },
        )
        .await
        .unwrap();

    worker_pool::javascript_or_default(worker.javascript()).evaluate_javascript(
            &page_id,
            &EvaluateJavaScriptCommand {
                expression: "password.setCustomValidity(password.value); const input=document.createElement('input'); input.setAttribute('aria-label','😀'.repeat(700)+'\\n'); document.body.append(input); true".into(),
                await_promise: false,
                timeout_ms: 5_000,
            },
        )
        .await
        .unwrap();

    let form_snapshot = worker_pool::observation_or_default(worker.observation())
        .form_snapshot(&page_id, None)
        .await
        .unwrap();
    let snapshot = form_snapshot
        .iter()
        .find_map(|item| match item {
            Evidence::FormSnapshot { snapshot } => Some(snapshot),
            _ => None,
        })
        .expect("form snapshot evidence");
    assert_eq!(snapshot.page_id, page_id);
    assert_eq!(snapshot.unowned_controls.len(), 8);
    let email = snapshot
        .unowned_controls
        .iter()
        .find(|control| control.accessible_name.as_deref() == Some("Email address"))
        .expect("aria-labelledby control");
    assert!(email.constraints.required);
    let region = snapshot
        .unowned_controls
        .iter()
        .find(|control| control.accessible_name.as_deref() == Some("Region"))
        .expect("select control");
    assert_eq!(region.options.len(), 2);
    assert!(region.options[1].disabled, "disabled optgroup is effective");
    let application = snapshot.forms.first().expect("owned application form");
    assert_eq!(application.submit_control_ids.len(), 1);
    let preview = application
        .controls
        .iter()
        .find(|control| control.accessible_name.as_deref() == Some("Preview"))
        .unwrap();
    assert_eq!(
        preview.supported_operations,
        vec![types::FormControlOperation::Activate]
    );
    let city = application
        .controls
        .iter()
        .find(|control| control.accessible_name.as_deref() == Some("City"))
        .unwrap();
    assert!(matches!(city.state, types::FormControlState::Text { ref value } if value == "Boston"));
    assert!(city
        .supported_operations
        .contains(&types::FormControlOperation::SetText));

    let updates = snapshot
        .unowned_controls
        .iter()
        .find(|control| control.accessible_name.as_deref() == Some("Product updates"))
        .unwrap();
    let action_evidence = worker_pool::input_or_default(worker.input())
        .control_action(
            &page_id,
            &ControlActionCommand {
                target: updates.target.clone().unwrap(),
                action: ControlAction::SetChecked { checked: true },
            },
        )
        .await
        .unwrap();
    assert!(action_evidence.iter().any(|item| matches!(
        item,
        Evidence::ControlAction { action }
            if action.state == types::FormControlState::Checked { checked: true }
    )));
    let encoded = serde_json::to_string(snapshot).unwrap();
    assert!(!encoded.contains("vault-secret-92"));
    assert!(!encoded.contains("cssPath"));
    assert!(!encoded.contains("selector"));

    let candidates = worker_pool::observation_or_default(worker.observation())
        .collect_candidates(&page_id, &TargetSpec::default())
        .await
        .unwrap();
    let email = candidates
        .iter()
        .find(|item| item.css.as_deref() == Some("#email"))
        .unwrap();
    assert_eq!(email.name.as_deref(), Some("Email address"));
    assert_eq!(
        email.attributes.get("required").map(String::as_str),
        Some("true")
    );
    assert_eq!(
        email.attributes.get("autocomplete").map(String::as_str),
        Some("email")
    );
    assert_eq!(
        candidates
            .iter()
            .find(|item| item.css.as_deref() == Some("#updates"))
            .and_then(|item| item.role.as_deref()),
        Some("checkbox")
    );
    assert_eq!(
        candidates
            .iter()
            .find(|item| item.css.as_deref() == Some("#pro"))
            .and_then(|item| item.role.as_deref()),
        Some("radio")
    );

    let invalid = worker_pool::input_or_default(worker.input())
        .type_text(
            &page_id,
            &TypeTextCommand {
                expected_url: None,
                selector: String::new(),
                target: Some(TargetSpec {
                    role: Some("textbox".into()),
                    accessible_name: Some("Email address".into()),
                    ..TargetSpec::default()
                }),
                value: "not-an-email".into(),
                clear_first: true,
            },
        )
        .await
        .unwrap();
    assert!(invalid.iter().any(|item| matches!(
        item,
        Evidence::Configuration { name, value }
            if name == "formControlValid" && value == "false"
    )));
    assert!(invalid.iter().any(|item| matches!(
        item,
        Evidence::Configuration { name, value }
            if name == "formControlValidationMessage" && !value.is_empty()
    )));

    let snapshot = worker_pool::observation_or_default(worker.observation())
        .a11y_snapshot(
            &page_id,
            &AccessibilitySnapshotCommand {
                max_nodes: Some(128),
                target: None,
            },
        )
        .await
        .unwrap();
    let nodes = snapshot
        .iter()
        .find_map(|item| match item {
            Evidence::AccessibilitySnapshot { nodes, .. } => Some(nodes),
            _ => None,
        })
        .expect("accessibility snapshot evidence");
    fn find_form_node<'a>(
        nodes: &'a [AccessibilityNode],
        name: &str,
    ) -> Option<&'a AccessibilityNode> {
        nodes.iter().find_map(|node| {
            (node.name.as_deref() == Some(name) && node.value.is_some())
                .then_some(node)
                .or_else(|| find_form_node(&node.children, name))
        })
    }
    let email = find_form_node(nodes, "Email address").expect("email form node");
    assert_eq!(email.value.as_deref(), Some("not-an-email"));
    assert_eq!(email.required, Some(true));
    assert_eq!(email.invalid, Some(true));
    let password = find_form_node(nodes, "Password").expect("password form node");
    assert_eq!(password.value.as_deref(), Some("[redacted]"));
    assert!(!serde_json::to_string(nodes)
        .unwrap()
        .contains("vault-secret-92"));

    fn collect_named<'a>(
        nodes: &'a [AccessibilityNode],
        name: &str,
        output: &mut Vec<&'a AccessibilityNode>,
    ) {
        for node in nodes {
            if node.name.as_deref() == Some(name) && node.target.is_some() {
                output.push(node);
            }
            collect_named(&node.children, name, output);
        }
    }
    let mut phones = Vec::new();
    collect_named(nodes, "Phone", &mut phones);
    assert_eq!(phones.len(), 2);
    assert_eq!(phones[0].target.as_ref().unwrap().ordinal, Some(0));
    assert_eq!(phones[1].target.as_ref().unwrap().ordinal, Some(1));
    let work_phone = phones[1].target.as_ref().unwrap();
    worker_pool::input_or_default(worker.input())
        .type_text(
            &page_id,
            &TypeTextCommand {
                expected_url: None,
                selector: String::new(),
                target: Some(TargetSpec {
                    role: Some(work_phone.role.clone()),
                    accessible_name: Some(work_phone.accessible_name.clone()),
                    ordinal: work_phone.ordinal,
                    ..TargetSpec::default()
                }),
                value: "555-0102".into(),
                clear_first: true,
            },
        )
        .await
        .unwrap();
    let candidates = worker_pool::observation_or_default(worker.observation())
        .collect_candidates(&page_id, &TargetSpec::default())
        .await
        .unwrap();
    assert_eq!(
        candidates
            .iter()
            .find(|candidate| candidate.css.as_deref() == Some("#phone-home"))
            .map(|candidate| candidate.text.as_str()),
        Some("")
    );
    assert_eq!(
        candidates
            .iter()
            .find(|candidate| candidate.css.as_deref() == Some("#phone-work"))
            .map(|candidate| candidate.text.as_str()),
        Some("555-0102")
    );

    worker_pool::input_or_default(worker.input())
        .type_text(
            &page_id,
            &TypeTextCommand {
                expected_url: None,
                selector: String::new(),
                target: Some(TargetSpec {
                    role: Some("combobox".into()),
                    accessible_name: Some("Region".into()),
                    ..TargetSpec::default()
                }),
                value: "ca".into(),
                clear_first: true,
            },
        )
        .await
        .unwrap();
    let observed = worker_pool::observation_or_default(worker.observation())
        .inspect(
            &page_id,
            &InspectCommand {
                selector: Some("#region".into()),
                target: None,
                include_html: false,
            },
        )
        .await
        .unwrap();
    assert!(observed
        .iter()
        .any(|item| matches!(item, Evidence::Inspection { text, .. } if text == "ca")));
    for (role, name) in [("checkbox", "Product updates"), ("radio", "Professional")] {
        let evidence = worker_pool::input_or_default(worker.input())
            .type_text(
                &page_id,
                &TypeTextCommand {
                    expected_url: None,
                    selector: String::new(),
                    target: Some(TargetSpec {
                        role: Some(role.into()),
                        accessible_name: Some(name.into()),
                        ..TargetSpec::default()
                    }),
                    value: "true".into(),
                    clear_first: true,
                },
            )
            .await
            .unwrap();
        assert!(evidence.iter().any(
            |item| matches!(item, Evidence::Element { text: Some(value), .. } if value == "true")
        ));
    }
    worker.close().await.unwrap();
}

/// An unnamed button inside an item takes the item's text as its
/// description; a named button keeps its own.
#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn form_snapshot_describes_an_unnamed_button_by_its_container_text() {
    let root = tempfile::tempdir().unwrap();
    let factory = ChromiumWorkerFactory::new(BrowserConfig {
        executable: Some(chrome_executable()),
        profiles_dir: root.path().join("profiles"),
        headless: true,
        max_active: 1,
        upload_roots: vec![root.path().to_path_buf()],
        downloads_dir: root.path().join("downloads"),
        artifacts_dir: root.path().join("artifacts"),
        max_artifact_bytes: 8 * 1024 * 1024,
        max_screenshot_dimension: 16_384,
        max_js_result_bytes: 64 * 1024,
        max_js_timeout_ms: 30_000,
    });
    let worker = factory.launch(&SessionId::new()).await.unwrap();
    let page_id = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page_id.clone())
        .await
        .unwrap();
    worker_pool::navigation_or_default(worker.navigation())
        .navigate(
            &page_id,
            &NavigateCommand {
                url: "data:text/html,<form aria-label=Skills><ul><li><span>Rust</span><button type=button><svg width=8 height=8></svg></button></li><li><span>Go</span><button type=button><svg width=8 height=8></svg></button></li><li><span>API key: example-value</span><button type=button><svg width=8 height=8></svg></button></li></ul><button type=button>Add skill</button></form>".into(),
                wait_until: WaitUntil::Interactive,
                timeout_ms: 10_000,
            },
        )
        .await
        .unwrap();
    let evidence = worker_pool::observation_or_default(worker.observation())
        .form_snapshot(&page_id, None)
        .await
        .unwrap();
    worker.close().await.unwrap();
    let snapshot = evidence
        .iter()
        .find_map(|item| match item {
            Evidence::FormSnapshot { snapshot } => Some(snapshot),
            _ => None,
        })
        .expect("form snapshot evidence");
    let described = snapshot.forms[0]
        .controls
        .iter()
        .map(|control| (control.accessible_name.clone(), control.description.clone()))
        .collect::<Vec<_>>();
    assert_eq!(
        described,
        [
            (None, Some("Rust".to_owned())),
            (None, Some("Go".to_owned())),
            (None, Some("[redacted]".to_owned())),
            (Some("Add skill".to_owned()), None),
        ]
    );
}

#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn control_action_activates_a11y_snapshot_button_targets_outside_a_form() {
    let root = tempfile::tempdir().unwrap();
    let factory = ChromiumWorkerFactory::new(BrowserConfig {
        executable: Some(chrome_executable()),
        profiles_dir: root.path().join("profiles"),
        headless: true,
        max_active: 1,
        upload_roots: vec![root.path().to_path_buf()],
        downloads_dir: root.path().join("downloads"),
        artifacts_dir: root.path().join("artifacts"),
        max_artifact_bytes: 8 * 1024 * 1024,
        max_screenshot_dimension: 16_384,
        max_js_result_bytes: 64 * 1024,
        max_js_timeout_ms: 30_000,
    });
    let worker = factory.launch(&SessionId::new()).await.unwrap();
    let page_id = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page_id.clone())
        .await
        .unwrap();
    worker_pool::navigation_or_default(worker.navigation()).navigate(
            &page_id,
            &NavigateCommand {
                url: "data:text/html,<button id=plain>Plain</button><div role=button tabindex=0 id=divbtn>Div</div><a role=button href=%23 id=anchorbtn>Anchor</a><button aria-label=Labelled id=labelled>x</button><button id=padded> Padded </button>".into(),
                wait_until: WaitUntil::Interactive,
                timeout_ms: 10_000,
            },
        )
        .await
        .unwrap();

    let snapshot = worker_pool::observation_or_default(worker.observation())
        .a11y_snapshot(
            &page_id,
            &AccessibilitySnapshotCommand {
                max_nodes: Some(128),
                target: None,
            },
        )
        .await
        .unwrap();
    let nodes = snapshot
        .iter()
        .find_map(|item| match item {
            Evidence::AccessibilitySnapshot { nodes, .. } => Some(nodes),
            _ => None,
        })
        .expect("accessibility snapshot evidence");

    fn find_button_node<'a>(
        nodes: &'a [AccessibilityNode],
        name: &str,
    ) -> Option<&'a AccessibilityNode> {
        nodes.iter().find_map(|node| {
            (node.role.as_deref() == Some("button") && node.name.as_deref() == Some(name))
                .then_some(node)
                .or_else(|| find_button_node(&node.children, name))
        })
    }

    let mut failures = Vec::new();
    for name in ["Plain", "Div", "Anchor", "Labelled", "Padded"] {
        let node = find_button_node(nodes, name)
            .unwrap_or_else(|| panic!("no a11y button node named {name}"));
        let ax_target = node
            .target
            .as_ref()
            .unwrap_or_else(|| panic!("button {name} has no command-ready target"));
        let target = types::FormControlTarget {
            attributes: Default::default(),
            role: ax_target.role.clone(),
            accessible_name: ax_target.accessible_name.clone(),
            ordinal: ax_target.ordinal,
            frame_path: ax_target.frame_path.clone(),
            shadow_path: Vec::new(),
            snapshot_ref: None,
        };
        let result = worker_pool::input_or_default(worker.input())
            .control_action(
                &page_id,
                &ControlActionCommand {
                    target,
                    action: ControlAction::Activate,
                },
            )
            .await;
        if let Err(error) = result {
            failures.push(format!("{name}: {error:?}"));
        }
    }
    worker.close().await.unwrap();
    assert!(failures.is_empty(), "activate failed for: {failures:?}");
}

#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn control_action_select_one_verifies_an_option_past_the_snapshot_option_cap() {
    let root = tempfile::tempdir().unwrap();
    let factory = ChromiumWorkerFactory::new(BrowserConfig {
        executable: Some(chrome_executable()),
        profiles_dir: root.path().join("profiles"),
        headless: true,
        max_active: 1,
        upload_roots: vec![root.path().to_path_buf()],
        downloads_dir: root.path().join("downloads"),
        artifacts_dir: root.path().join("artifacts"),
        max_artifact_bytes: 8 * 1024 * 1024,
        max_screenshot_dimension: 16_384,
        max_js_result_bytes: 64 * 1024,
        max_js_timeout_ms: 30_000,
    });
    let worker = factory.launch(&SessionId::new()).await.unwrap();
    let page_id = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page_id.clone())
        .await
        .unwrap();
    let options: String = (0..2000)
        .map(|index| format!("<option>University {index}</option>"))
        .collect();
    worker_pool::navigation_or_default(worker.navigation())
        .navigate(
            &page_id,
            &NavigateCommand {
                url: format!("data:text/html,<label>School <select>{options}</select></label>"),
                wait_until: WaitUntil::Interactive,
                timeout_ms: 10_000,
            },
        )
        .await
        .unwrap();

    let evidence = worker_pool::input_or_default(worker.input())
        .control_action(
            &page_id,
            &ControlActionCommand {
                target: types::FormControlTarget {
                    attributes: Default::default(),
                    role: "combobox".into(),
                    accessible_name: "School".into(),
                    ordinal: None,
                    frame_path: Vec::new(),
                    shadow_path: Vec::new(),
                    snapshot_ref: None,
                },
                action: ControlAction::SelectOne {
                    value: "University 1500".into(),
                },
            },
        )
        .await
        .unwrap();
    assert!(
        format!("{evidence:?}").contains("University 1500"),
        "{evidence:?}"
    );
    worker.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn combobox_options_leave_out_screen_reader_announcements() {
    let root = tempfile::tempdir().unwrap();
    let factory = ChromiumWorkerFactory::new(BrowserConfig {
        executable: Some(chrome_executable()),
        profiles_dir: root.path().join("profiles"),
        headless: true,
        max_active: 1,
        upload_roots: vec![root.path().to_path_buf()],
        downloads_dir: root.path().join("downloads"),
        artifacts_dir: root.path().join("artifacts"),
        max_artifact_bytes: 8 * 1024 * 1024,
        max_screenshot_dimension: 16_384,
        max_js_result_bytes: 64 * 1024,
        max_js_timeout_ms: 30_000,
    });
    let worker = factory.launch(&SessionId::new()).await.unwrap();
    let page_id = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page_id.clone())
        .await
        .unwrap();
    // Focus announces a menu in a visually hidden live region; typing shows
    // suggestion rows without option roles.
    let page = "<label>City <input role=combobox aria-autocomplete=list id=city></label><script>const city=document.getElementById('city');city.addEventListener('focus',()=>{if(document.getElementById('said'))return;const said=document.createElement('div');said.id='said';said.setAttribute('aria-live','polite');said.style.cssText='position:absolute;width:1px;height:1px;overflow:hidden;clip:rect(0,0,0,0)';said.textContent='Saved logins menu is available. Press down arrow to select.';document.body.appendChild(said)});city.addEventListener('input',()=>{let list=document.getElementById('list');if(!list){list=document.createElement('div');list.id='list';document.body.appendChild(list)}list.innerHTML='<div>Miami, FL, USA</div><div>Miami Beach, FL, USA</div>'});</script>";
    worker_pool::navigation_or_default(worker.navigation())
        .navigate(
            &page_id,
            &NavigateCommand {
                url: format!("data:text/html,{page}"),
                wait_until: WaitUntil::Interactive,
                timeout_ms: 10_000,
            },
        )
        .await
        .unwrap();

    let error = worker_pool::input_or_default(worker.input())
        .control_action(
            &page_id,
            &ControlActionCommand {
                target: types::FormControlTarget {
                    attributes: Default::default(),
                    role: "combobox".into(),
                    accessible_name: "City".into(),
                    ordinal: None,
                    frame_path: Vec::new(),
                    shadow_path: Vec::new(),
                    snapshot_ref: None,
                },
                action: ControlAction::SelectOne {
                    value: "Miami, Florida".into(),
                },
            },
        )
        .await
        .expect_err("no suggestion reads the value");
    assert!(
        error.message.contains("Miami, FL, USA") && !error.message.contains("Saved logins"),
        "{error:?}"
    );
    worker.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn control_action_on_an_element_that_is_not_a_form_control_names_the_reason() {
    let root = tempfile::tempdir().unwrap();
    let factory = ChromiumWorkerFactory::new(BrowserConfig {
        executable: Some(chrome_executable()),
        profiles_dir: root.path().join("profiles"),
        headless: true,
        max_active: 1,
        upload_roots: vec![root.path().to_path_buf()],
        downloads_dir: root.path().join("downloads"),
        artifacts_dir: root.path().join("artifacts"),
        max_artifact_bytes: 8 * 1024 * 1024,
        max_screenshot_dimension: 16_384,
        max_js_result_bytes: 64 * 1024,
        max_js_timeout_ms: 30_000,
    });
    let worker = factory.launch(&SessionId::new()).await.unwrap();
    let page_id = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page_id.clone())
        .await
        .unwrap();
    worker_pool::navigation_or_default(worker.navigation()).navigate(
            &page_id,
            &NavigateCommand {
                url: "data:text/html,<div role=tablist><div role=tab id=overview tabindex=0>Overview</div></div><div role=listbox><div role=option tabindex=0>Florida</div></div>".into(),
                wait_until: WaitUntil::Interactive,
                timeout_ms: 10_000,
            },
        )
        .await
        .unwrap();

    for (role, name) in [("tab", "Overview"), ("option", "Florida")] {
        let error = worker_pool::input_or_default(worker.input())
            .control_action(
                &page_id,
                &ControlActionCommand {
                    target: types::FormControlTarget {
                        attributes: Default::default(),
                        role: role.into(),
                        accessible_name: name.into(),
                        ordinal: None,
                        frame_path: Vec::new(),
                        shadow_path: Vec::new(),
                        snapshot_ref: None,
                    },
                    action: ControlAction::Activate,
                },
            )
            .await
            .expect_err("a tab or option is not a form control");
        assert_eq!(error.code, ErrorCode::TargetNotFound, "{role}: {error:?}");
        assert!(
            error.message.contains("not a form control") && error.message.contains("click"),
            "{role}: {error:?}"
        );
    }
    worker.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn waits_for_dynamic_element_content_url_document_and_network_quiet() {
    let root = tempfile::tempdir().unwrap();
    let factory = ChromiumWorkerFactory::new(BrowserConfig {
        executable: Some(chrome_executable()),
        profiles_dir: root.path().join("profiles"),
        headless: true,
        max_active: 1,
        upload_roots: vec![root.path().to_path_buf()],
        downloads_dir: root.path().join("downloads"),
        artifacts_dir: root.path().join("artifacts"),
        max_artifact_bytes: 8 * 1024 * 1024,
        max_screenshot_dimension: 16_384,
        max_js_result_bytes: 64 * 1024,
        max_js_timeout_ms: 30_000,
    });
    let worker = factory.launch(&SessionId::new()).await.unwrap();
    let page_id = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page_id.clone())
        .await
        .unwrap();
    worker_pool::navigation_or_default(worker.navigation())
        .navigate(
            &page_id,
            &NavigateCommand {
                url: concat!(
                    "data:text/html,",
                    "<div id=ready-flag hidden>booting</div>",
                    "<input aria-label=State value=booting>",
                    "<script>",
                    "setTimeout(function(){",
                    "var el=document.getElementById('ready-flag');",
                    "el.removeAttribute('hidden');",
                    "el.textContent='ready';",
                    "document.querySelector('input').value='ready';",
                    "},100);",
                    "</script>"
                )
                .into(),
                wait_until: WaitUntil::Interactive,
                timeout_ms: 10_000,
            },
        )
        .await
        .unwrap();
    let status = TargetSpec {
        css: Some("#ready-flag".into()),
        ..TargetSpec::default()
    };
    for condition in [
        WaitCondition::Element {
            target: Box::new(status.clone()),
            state: ElementState::Visible,
        },
        WaitCondition::Text {
            target: Box::new(status),
            matcher: TextMatch::Exact("ready".into()),
        },
        WaitCondition::Value {
            target: Box::new(TargetSpec {
                accessible_name: Some("State".into()),
                ..TargetSpec::default()
            }),
            matcher: TextMatch::Contains("ready".into()),
        },
        WaitCondition::Url {
            matcher: TextMatch::Contains("data:text/html".into()),
        },
        WaitCondition::Document {
            ready: WaitUntil::Interactive,
        },
        WaitCondition::NetworkQuiet {
            idle_ms: 50,
            max_in_flight: 0,
            ignore_url_substrings: Vec::new(),
            ignore_resource_types: Vec::new(),
            ignore_long_lived: false,
        },
    ] {
        let evidence = worker_pool::PageBehavior::wait_for(
            worker.wait_provider(),
            &page_id,
            &WaitForCommand {
                condition,
                timeout_ms: 2_000,
            },
        )
        .await
        .unwrap();
        assert!(matches!(&evidence[0], Evidence::Wait { observations, .. } if *observations > 0));
    }
    worker.close().await.unwrap();
}

/// A `Text` wait whose target matches several candidates does not error with
/// `targetAmbiguous`: the text matcher decides which candidate satisfies it.
#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn wait_for_text_resolves_an_ambiguous_target_by_matcher() {
    let root = tempfile::tempdir().unwrap();
    let factory = ChromiumWorkerFactory::new(BrowserConfig {
        executable: Some(chrome_executable()),
        profiles_dir: root.path().join("profiles"),
        headless: true,
        max_active: 1,
        upload_roots: vec![root.path().to_path_buf()],
        downloads_dir: root.path().join("downloads"),
        artifacts_dir: root.path().join("artifacts"),
        max_artifact_bytes: 8 * 1024 * 1024,
        max_screenshot_dimension: 16_384,
        max_js_result_bytes: 64 * 1024,
        max_js_timeout_ms: 30_000,
    });
    let worker = factory.launch(&SessionId::new()).await.unwrap();
    let page_id = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page_id.clone())
        .await
        .unwrap();
    // `#` is a URL fragment delimiter even inside a `data:` URI's body, so an
    // `href="#"` here would truncate the page at the first link. Use a
    // fragment-free placeholder href instead.
    let links = (0..9)
        .map(|index| {
            if index == 4 {
                "<a href=\"javascript:void(0)\">Download report</a>".to_string()
            } else {
                format!("<a href=\"javascript:void(0)\">Link {index}</a>")
            }
        })
        .collect::<String>();
    worker_pool::navigation_or_default(worker.navigation())
        .navigate(
            &page_id,
            &NavigateCommand {
                url: format!(
                    "data:text/html,{}",
                    concat!(
                        "<p>Step 1 of 3</p><p>Step 2 of 3</p><p>Step 3 of 3</p>",
                        "{links}"
                    )
                    .replace("{links}", &links)
                ),
                wait_until: WaitUntil::Interactive,
                timeout_ms: 10_000,
            },
        )
        .await
        .unwrap();

    let paragraph_evidence = worker_pool::PageBehavior::wait_for(
        worker.wait_provider(),
        &page_id,
        &WaitForCommand {
            condition: WaitCondition::Text {
                target: Box::new(TargetSpec {
                    role: Some("paragraph".into()),
                    ..TargetSpec::default()
                }),
                matcher: TextMatch::Contains("Step 2 of 3".into()),
            },
            timeout_ms: 2_000,
        },
    )
    .await
    .unwrap();
    assert!(
        matches!(&paragraph_evidence[0], Evidence::Wait { observations, .. } if *observations > 0)
    );

    let link_evidence = worker_pool::PageBehavior::wait_for(
        worker.wait_provider(),
        &page_id,
        &WaitForCommand {
            condition: WaitCondition::Text {
                target: Box::new(TargetSpec {
                    role: Some("link".into()),
                    ..TargetSpec::default()
                }),
                matcher: TextMatch::Contains("Download".into()),
            },
            timeout_ms: 2_000,
        },
    )
    .await
    .unwrap();
    assert!(matches!(&link_evidence[0], Evidence::Wait { observations, .. } if *observations > 0));

    worker.close().await.unwrap();
}

/// A text wait that times out names the text it last read, so the caller sees
/// the state the page reached instead of only the deadline.
#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn wait_for_text_timeout_reports_the_last_observed_text() {
    let root = tempfile::tempdir().unwrap();
    let factory = ChromiumWorkerFactory::new(BrowserConfig {
        executable: Some(chrome_executable()),
        profiles_dir: root.path().join("profiles"),
        headless: true,
        max_active: 1,
        upload_roots: vec![root.path().to_path_buf()],
        downloads_dir: root.path().join("downloads"),
        artifacts_dir: root.path().join("artifacts"),
        max_artifact_bytes: 8 * 1024 * 1024,
        max_screenshot_dimension: 16_384,
        max_js_result_bytes: 64 * 1024,
        max_js_timeout_ms: 30_000,
    });
    let worker = factory.launch(&SessionId::new()).await.unwrap();
    let page_id = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page_id.clone())
        .await
        .unwrap();
    worker_pool::navigation_or_default(worker.navigation())
        .navigate(
            &page_id,
            &NavigateCommand {
                url: "data:text/html,<p id=\"status\">report.pdf attached</p>".into(),
                wait_until: WaitUntil::Interactive,
                timeout_ms: 10_000,
            },
        )
        .await
        .unwrap();

    let error = worker_pool::PageBehavior::wait_for(
        worker.wait_provider(),
        &page_id,
        &WaitForCommand {
            condition: WaitCondition::Text {
                target: Box::new(TargetSpec {
                    css: Some("#status".into()),
                    ..TargetSpec::default()
                }),
                matcher: TextMatch::Contains("Upload complete".into()),
            },
            timeout_ms: 500,
        },
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, ErrorCode::WaitConditionTimedOut, "{error:?}");
    assert!(
        error.message.contains("report.pdf attached"),
        "timeout must name the last observed text: {}",
        error.message
    );

    worker.close().await.unwrap();
}

// Keep the first collection ambiguous, then remove marked candidates after
// the second collection returns and before their live text is read. Target
// stamps persist across collections, so attribute mutations cannot trigger
// this race. Measuring each candidate's rectangle identifies the collection.
const DETACH_ON_SECOND_COLLECTION: &str = concat!(
    "<script>window.detachedCandidates=[];",
    "const measure=Element.prototype.getBoundingClientRect;",
    "for(const el of document.querySelectorAll('[data-detach]')){",
    "let collections=0;el.getBoundingClientRect=function(){",
    "const rect=measure.call(this);",
    "if(++collections===2)queueMicrotask(()=>{",
    "window.detachedCandidates.push(this.id);this.remove()});",
    "return rect}};</script>"
);

async fn assert_wait_fixture_state(
    worker: &dyn worker_pool::BrowserWorker,
    page_id: &PageId,
    detached: &[&str],
    remaining: &[&str],
) {
    let evidence = worker_pool::javascript_or_default(worker.javascript())
        .evaluate_javascript(
            page_id,
            &EvaluateJavaScriptCommand {
                expression: "({detached:window.detachedCandidates,remaining:Array.from(document.querySelectorAll('p'),el=>el.id)})".into(),
                timeout_ms: 5_000,
                await_promise: false,
            },
        )
        .await
        .unwrap();
    assert!(
        matches!(evidence.as_slice(), [Evidence::JavaScriptResult { value, truncated: false }]
            if value == &serde_json::json!({"detached": detached, "remaining": remaining})),
        "the fixture must exercise candidate detachment: {evidence:?}"
    );
}

/// A candidate that matched at ranking time can detach before its value is
/// read on the same poll (the page re-rendered it away between the two).
/// The second collection removes `#gone` while `#keep` carries the wanted
/// text throughout. The wait must resolve via
/// `#keep` instead of failing the whole call with `target detached`.
#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn wait_for_text_survives_a_candidate_detaching_between_ranking_and_its_read() {
    let root = tempfile::tempdir().unwrap();
    let factory = ChromiumWorkerFactory::new(BrowserConfig {
        executable: Some(chrome_executable()),
        profiles_dir: root.path().join("profiles"),
        headless: true,
        max_active: 1,
        upload_roots: vec![root.path().to_path_buf()],
        downloads_dir: root.path().join("downloads"),
        artifacts_dir: root.path().join("artifacts"),
        max_artifact_bytes: 8 * 1024 * 1024,
        max_screenshot_dimension: 16_384,
        max_js_result_bytes: 64 * 1024,
        max_js_timeout_ms: 30_000,
    });
    let worker = factory.launch(&SessionId::new()).await.unwrap();
    let page_id = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page_id.clone())
        .await
        .unwrap();
    worker_pool::navigation_or_default(worker.navigation())
        .navigate(
            &page_id,
            &NavigateCommand {
                url: format!(
                    "data:text/html,<p id=\"keep\">Step 2 of 3</p><p id=\"gone\" data-detach>Step 2 of 3</p>{DETACH_ON_SECOND_COLLECTION}"
                ),
                wait_until: WaitUntil::Interactive,
                timeout_ms: 10_000,
            },
        )
        .await
        .unwrap();

    let evidence = worker_pool::PageBehavior::wait_for(
        worker.wait_provider(),
        &page_id,
        &WaitForCommand {
            condition: WaitCondition::Text {
                target: Box::new(TargetSpec {
                    role: Some("paragraph".into()),
                    ..TargetSpec::default()
                }),
                matcher: TextMatch::Contains("Step 2 of 3".into()),
            },
            timeout_ms: 2_000,
        },
    )
    .await
    .unwrap();
    match &evidence[0] {
        Evidence::Wait {
            observations,
            observed,
            ..
        } => {
            assert!(*observations > 0);
            assert_eq!(observed.as_deref(), Some("Step 2 of 3"));
        }
        other => panic!("expected Evidence::Wait, got {other:?}"),
    }

    assert_wait_fixture_state(worker.as_ref(), &page_id, &["gone"], &["keep"]).await;
    worker.close().await.unwrap();
}

/// Same race as above, but every ambiguous candidate detaches before its
/// read on the first poll (`#gone1` and `#gone2` both carry the wanted text
/// and both get removed after the second collection). Every candidate
/// failing to read must not fail the wait call itself — it must be
/// observed as "not yet satisfied" so the wait keeps polling to its own
/// deadline and times out normally instead of surfacing the per-candidate
/// `target detached` error.
#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn wait_for_text_keeps_polling_instead_of_failing_when_every_candidate_detaches_mid_read() {
    let root = tempfile::tempdir().unwrap();
    let factory = ChromiumWorkerFactory::new(BrowserConfig {
        executable: Some(chrome_executable()),
        profiles_dir: root.path().join("profiles"),
        headless: true,
        max_active: 1,
        upload_roots: vec![root.path().to_path_buf()],
        downloads_dir: root.path().join("downloads"),
        artifacts_dir: root.path().join("artifacts"),
        max_artifact_bytes: 8 * 1024 * 1024,
        max_screenshot_dimension: 16_384,
        max_js_result_bytes: 64 * 1024,
        max_js_timeout_ms: 30_000,
    });
    let worker = factory.launch(&SessionId::new()).await.unwrap();
    let page_id = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page_id.clone())
        .await
        .unwrap();
    worker_pool::navigation_or_default(worker.navigation())
        .navigate(
            &page_id,
            &NavigateCommand {
                url: format!(
                    "data:text/html,<p id=\"gone1\" data-detach>Step 2 of 3</p><p id=\"gone2\" data-detach>Step 2 of 3</p>{DETACH_ON_SECOND_COLLECTION}"
                ),
                wait_until: WaitUntil::Interactive,
                timeout_ms: 10_000,
            },
        )
        .await
        .unwrap();

    let error = worker_pool::PageBehavior::wait_for(
        worker.wait_provider(),
        &page_id,
        &WaitForCommand {
            condition: WaitCondition::Text {
                target: Box::new(TargetSpec {
                    role: Some("paragraph".into()),
                    ..TargetSpec::default()
                }),
                matcher: TextMatch::Contains("Step 2 of 3".into()),
            },
            timeout_ms: 300,
        },
    )
    .await
    .unwrap_err();
    assert_eq!(
        error.code,
        ErrorCode::WaitConditionTimedOut,
        "every candidate detaching mid-read must time out, not fail with {error:?}"
    );

    assert_wait_fixture_state(worker.as_ref(), &page_id, &["gone1", "gone2"], &[]).await;
    worker.close().await.unwrap();
}

/// A listbox option the page replaces with an identical, unstamped node the
/// instant the candidate collector stamps it with its per-scan
/// `data-bobby-target` id -- the re-render a combobox does when a
/// late suggestion render lands between a click's resolution and its
/// dispatch. The `MutationObserver` runs as soon as the
/// collect pass returns, so the click's first read of the resolved element
/// always finds it detached. Only the first `swap_limit` stamps trigger a
/// replacement. Every option, fresh or original, counts clicks into
/// `#clicks`.
fn re_rendering_option_page(swap_limit: u32) -> String {
    format!(
        concat!(
            "data:text/html,",
            "<ul role=listbox aria-label=Customers>",
            "<li role=option tabindex=0>Atlas Labs</li></ul>",
            "<output id=clicks>0</output>",
            "<script>",
            "const wire=li=>li.addEventListener('click',",
            "()=>{{clicks.textContent=String(Number(clicks.textContent)+1)}});",
            "wire(document.querySelector('li'));let swaps=0;",
            "new MutationObserver(records=>{{for(const r of records){{",
            "if(r.attributeName==='data-bobby-target'&&r.target.isConnected&&",
            "r.target.getAttribute('role')==='option'&&swaps<{swap_limit}){{swaps++;",
            "const fresh=r.target.cloneNode(true);fresh.removeAttribute('data-bobby-target');",
            "wire(fresh);r.target.replaceWith(fresh)}}",
            "}}}}).observe(document.documentElement,",
            "{{attributes:true,attributeFilter:['data-bobby-target'],subtree:true}})",
            "</script>"
        ),
        swap_limit = swap_limit
    )
}

async fn option_click_count(worker: &dyn worker_pool::BrowserWorker, page_id: &PageId) -> String {
    let evidence = worker_pool::observation_or_default(worker.observation())
        .inspect(
            page_id,
            &InspectCommand {
                selector: Some("#clicks".into()),
                target: None,
                include_html: false,
            },
        )
        .await
        .unwrap();
    match &evidence[0] {
        Evidence::Inspection { text, .. } => text.clone(),
        other => panic!("expected Evidence::Inspection, got {other:?}"),
    }
}

fn atlas_option_click() -> ClickCommand {
    ClickCommand {
        selector: String::new(),
        target: Some(TargetSpec {
            role: Some("option".into()),
            accessible_name: Some("Atlas Labs".into()),
            ..TargetSpec::default()
        }),
        boundary: false,
        expected_url: None,
        modifiers: Vec::new(),
    }
}

/// The resolved option detaches before the click dispatches any input. The
/// click must re-resolve it and land exactly once on the fresh node instead
/// of failing with `BrowserCommandFailed`/`target detached`.
#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn click_re_resolves_a_target_detached_between_resolution_and_dispatch() {
    let root = tempfile::tempdir().unwrap();
    let factory = ChromiumWorkerFactory::new(BrowserConfig {
        executable: Some(chrome_executable()),
        profiles_dir: root.path().join("profiles"),
        headless: true,
        max_active: 1,
        upload_roots: vec![root.path().to_path_buf()],
        downloads_dir: root.path().join("downloads"),
        artifacts_dir: root.path().join("artifacts"),
        max_artifact_bytes: 8 * 1024 * 1024,
        max_screenshot_dimension: 16_384,
        max_js_result_bytes: 64 * 1024,
        max_js_timeout_ms: 30_000,
    });
    let worker = factory.launch(&SessionId::new()).await.unwrap();
    let page_id = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page_id.clone())
        .await
        .unwrap();
    worker_pool::navigation_or_default(worker.navigation())
        .navigate(
            &page_id,
            &NavigateCommand {
                url: re_rendering_option_page(1),
                wait_until: WaitUntil::Interactive,
                timeout_ms: 10_000,
            },
        )
        .await
        .unwrap();

    worker_pool::input_or_default(worker.input())
        .click(&page_id, &atlas_option_click())
        .await
        .expect("a target detached before dispatch must be re-resolved");
    assert_eq!(option_click_count(worker.as_ref(), &page_id).await, "1");

    worker.close().await.unwrap();
}

/// The re-resolve is spent once: an option that is re-rendered away again
/// after it fails the click with the detach, and no input is ever
/// dispatched to either node.
#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn click_fails_without_dispatch_when_the_re_resolved_target_detaches_again() {
    let root = tempfile::tempdir().unwrap();
    let factory = ChromiumWorkerFactory::new(BrowserConfig {
        executable: Some(chrome_executable()),
        profiles_dir: root.path().join("profiles"),
        headless: true,
        max_active: 1,
        upload_roots: vec![root.path().to_path_buf()],
        downloads_dir: root.path().join("downloads"),
        artifacts_dir: root.path().join("artifacts"),
        max_artifact_bytes: 8 * 1024 * 1024,
        max_screenshot_dimension: 16_384,
        max_js_result_bytes: 64 * 1024,
        max_js_timeout_ms: 30_000,
    });
    let worker = factory.launch(&SessionId::new()).await.unwrap();
    let page_id = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page_id.clone())
        .await
        .unwrap();
    worker_pool::navigation_or_default(worker.navigation())
        .navigate(
            &page_id,
            &NavigateCommand {
                url: re_rendering_option_page(2),
                wait_until: WaitUntil::Interactive,
                timeout_ms: 10_000,
            },
        )
        .await
        .unwrap();

    let error = worker_pool::input_or_default(worker.input())
        .click(&page_id, &atlas_option_click())
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::BrowserCommandFailed, "{error:?}");
    assert!(error.message.contains("target detached"), "{error:?}");
    assert_eq!(option_click_count(worker.as_ref(), &page_id).await, "0");

    worker.close().await.unwrap();
}

/// A click on a button an open dialog covers fails `TargetObscured`, and the
/// message names the covering dialog by role, name and a short descriptor.
#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn a_covered_click_names_the_covering_element() {
    let root = tempfile::tempdir().unwrap();
    let factory = ChromiumWorkerFactory::new(BrowserConfig {
        executable: Some(chrome_executable()),
        profiles_dir: root.path().join("profiles"),
        headless: true,
        max_active: 1,
        upload_roots: vec![root.path().to_path_buf()],
        downloads_dir: root.path().join("downloads"),
        artifacts_dir: root.path().join("artifacts"),
        max_artifact_bytes: 8 * 1024 * 1024,
        max_screenshot_dimension: 16_384,
        max_js_result_bytes: 64 * 1024,
        max_js_timeout_ms: 30_000,
    });
    let worker = factory.launch(&SessionId::new()).await.unwrap();
    let page_id = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page_id.clone())
        .await
        .unwrap();
    worker_pool::navigation_or_default(worker.navigation())
        .navigate(
            &page_id,
            &NavigateCommand {
                url: concat!(
                    "data:text/html,<title>Covered</title>",
                    "<button id=go style='position:fixed;left:20px;top:20px;width:120px;height:40px'>",
                    "Continue</button>",
                    "<div id=code class='modal wide' role=dialog aria-label='Enter the code' ",
                    "style='position:fixed;left:0;top:0;width:400px;height:200px;background:white'>",
                    "<p>We sent a code.</p></div>"
                )
                .into(),
                wait_until: WaitUntil::Interactive,
                timeout_ms: 10_000,
            },
        )
        .await
        .unwrap();

    let error = worker_pool::input_or_default(worker.input())
        .click(
            &page_id,
            &ClickCommand {
                selector: "#go".into(),
                target: None,
                boundary: false,
                expected_url: None,
                modifiers: Vec::new(),
            },
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::TargetObscured, "{error:?}");
    assert!(
        error
            .message
            .ends_with(r#": dialog "Enter the code" (div#code.modal.wide)"#),
        "{error:?}"
    );

    worker.close().await.unwrap();
}

/// Whole-page text is cut at the bound while complete form values are kept.
#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn page_inspect_cuts_text_past_the_bound_and_flags_it() {
    let root = tempfile::tempdir().unwrap();
    let factory = ChromiumWorkerFactory::new(BrowserConfig {
        executable: Some(chrome_executable()),
        profiles_dir: root.path().join("profiles"),
        headless: true,
        max_active: 1,
        upload_roots: vec![root.path().to_path_buf()],
        downloads_dir: root.path().join("downloads"),
        artifacts_dir: root.path().join("artifacts"),
        max_artifact_bytes: 8 * 1024 * 1024,
        max_screenshot_dimension: 16_384,
        max_js_result_bytes: 64 * 1024,
        max_js_timeout_ms: 30_000,
    });
    let worker = factory.launch(&SessionId::new()).await.unwrap();
    let page_id = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page_id.clone())
        .await
        .unwrap();
    // About 1 MB of rendered text, far over the bound.
    worker_pool::navigation_or_default(worker.navigation())
        .navigate(
            &page_id,
            &NavigateCommand {
                url: concat!(
                    "data:text/html,<main id=feed></main><script>",
                    "document.getElementById('feed').textContent=",
                    "'Row of listing text. '.repeat(50000);</script>",
                    "<label>Email <input type=email value=ada@example.test></label>"
                )
                .into(),
                wait_until: WaitUntil::DomContentLoaded,
                timeout_ms: 10_000,
            },
        )
        .await
        .unwrap();
    let observation = worker_pool::observation_or_default(worker.observation());
    let evidence = observation
        .inspect(&page_id, &InspectCommand::default())
        .await
        .unwrap();
    let Some(Evidence::Inspection {
        text, truncated, ..
    }) = evidence.first()
    else {
        panic!("inspect returned no inspection: {evidence:?}");
    };
    let (body, fields) = text
        .split_once("\n\nForm field values:\n")
        .expect("bounded page text should include its form values");
    assert!(body.starts_with("Row of listing text."));
    assert_eq!(fields, "Email: \"ada@example.test\"");
    assert!(*truncated, "text past the bound must be flagged");
    assert_eq!(body.chars().count(), worker_pool::MAX_INSPECT_TEXT_CHARS);

    let evidence = observation
        .inspect(
            &page_id,
            &InspectCommand {
                selector: Some("body".into()),
                target: None,
                include_html: false,
            },
        )
        .await
        .unwrap();
    assert!(
        matches!(
            evidence.first(),
            Some(Evidence::Inspection {
                truncated: true,
                ..
            })
        ),
        "a body selector is the whole page too"
    );

    worker.close().await.unwrap();
}

/// A read taken while the page marks its content as loading (`aria-busy`)
/// waits for the mark to clear and returns the content that replaced it.
#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn inspect_and_form_snapshot_wait_for_a_busy_step_to_finish() {
    let root = tempfile::tempdir().unwrap();
    let factory = ChromiumWorkerFactory::new(BrowserConfig {
        executable: Some(chrome_executable()),
        profiles_dir: root.path().join("profiles"),
        headless: true,
        max_active: 1,
        upload_roots: vec![root.path().to_path_buf()],
        downloads_dir: root.path().join("downloads"),
        artifacts_dir: root.path().join("artifacts"),
        max_artifact_bytes: 8 * 1024 * 1024,
        max_screenshot_dimension: 16_384,
        max_js_result_bytes: 64 * 1024,
        max_js_timeout_ms: 30_000,
    });
    let worker = factory.launch(&SessionId::new()).await.unwrap();
    let page_id = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page_id.clone())
        .await
        .unwrap();
    // Each read starts while the step is busy; the next step replaces it 800ms later.
    let busy_step = concat!(
        "data:text/html,<main><p>Step 1 of 2</p><label>Name <input name=first></label></main>",
        "<script>window.advance=(step,field)=>{const main=document.querySelector('main');",
        "main.setAttribute('aria-busy','true');setTimeout(()=>{",
        "main.innerHTML='<p>'+step+'</p><label>'+field+' <input name=next></label>';",
        "main.removeAttribute('aria-busy')},800)};advance('Step 2 of 2','City');</script>"
    );
    worker_pool::navigation_or_default(worker.navigation())
        .navigate(
            &page_id,
            &NavigateCommand {
                url: busy_step.into(),
                wait_until: WaitUntil::DomContentLoaded,
                timeout_ms: 10_000,
            },
        )
        .await
        .unwrap();
    let observation = worker_pool::observation_or_default(worker.observation());
    let evidence = observation
        .inspect(
            &page_id,
            &InspectCommand {
                selector: Some("main".into()),
                target: None,
                include_html: false,
            },
        )
        .await
        .unwrap();
    let Some(Evidence::Inspection { text, .. }) = evidence.first() else {
        panic!("inspect returned no inspection: {evidence:?}");
    };
    assert!(text.contains("Step 2 of 2"), "read the busy step: {text}");

    worker_pool::javascript_or_default(worker.javascript())
        .evaluate_javascript(
            &page_id,
            &EvaluateJavaScriptCommand {
                expression: "(() => {advance('Review','Country'); return true})()".into(),
                timeout_ms: 5_000,
                await_promise: false,
            },
        )
        .await
        .unwrap();
    let evidence = observation.form_snapshot(&page_id, None).await.unwrap();
    let Some(Evidence::FormSnapshot { snapshot }) = evidence.first() else {
        panic!("form_snapshot returned no snapshot: {evidence:?}");
    };
    let labels: Vec<_> = snapshot
        .unowned_controls
        .iter()
        .chain(snapshot.forms.iter().flat_map(|form| form.controls.iter()))
        .filter_map(|control| control.accessible_name.clone().or(control.label.clone()))
        .collect();
    assert!(
        labels.iter().any(|label| label.contains("Country")),
        "read the busy step's controls: {labels:?}"
    );

    assert!(serde_json::to_value(snapshot)
        .unwrap()
        .get("pageBusy")
        .is_none());
    worker_pool::javascript_or_default(worker.javascript())
        .evaluate_javascript(
            &page_id,
            &EvaluateJavaScriptCommand {
                expression: "(() => {document.querySelector('main').setAttribute('aria-busy','true'); return true})()".into(),
                timeout_ms: 5_000,
                await_promise: false,
            },
        )
        .await
        .unwrap();
    let evidence = observation.form_snapshot(&page_id, None).await.unwrap();
    worker.close().await.unwrap();
    let Some(Evidence::FormSnapshot { snapshot }) = evidence.first() else {
        panic!("form_snapshot returned no snapshot: {evidence:?}");
    };
    assert_eq!(serde_json::to_value(snapshot).unwrap()["pageBusy"], true);
}

/// Page text lists the values of filled form fields under a marked section,
/// and leaves out passwords, one-time codes, saved-password fields and any
/// field named as a secret.
#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn page_inspect_lists_form_values_without_secrets() {
    let root = tempfile::tempdir().unwrap();
    let factory = ChromiumWorkerFactory::new(BrowserConfig {
        executable: Some(chrome_executable()),
        profiles_dir: root.path().join("profiles"),
        headless: true,
        max_active: 1,
        upload_roots: vec![root.path().to_path_buf()],
        downloads_dir: root.path().join("downloads"),
        artifacts_dir: root.path().join("artifacts"),
        max_artifact_bytes: 8 * 1024 * 1024,
        max_screenshot_dimension: 16_384,
        max_js_result_bytes: 64 * 1024,
        max_js_timeout_ms: 30_000,
    });
    let worker = factory.launch(&SessionId::new()).await.unwrap();
    let page_id = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page_id.clone())
        .await
        .unwrap();
    worker_pool::navigation_or_default(worker.navigation())
        .navigate(
            &page_id,
            &NavigateCommand {
                url: concat!(
                    "data:text/html,<title>Account</title><p>Your account</p>",
                    "<label>Email <input id=email type=email></label>",
                    "<label>Password <input id=pass type=password></label>",
                    "<label>Code <input id=otp autocomplete=one-time-code></label>",
                    "<label>Saved <input id=saved autocomplete=current-password></label>",
                    "<label>API token <input id=key></label>",
                    "<label>Code <input id=first-code name=login_otp></label>",
                    "<label>Code <input id=loginOtpCode></label>"
                )
                .into(),
                wait_until: WaitUntil::Interactive,
                timeout_ms: 10_000,
            },
        )
        .await
        .unwrap();
    worker_pool::javascript_or_default(worker.javascript())
        .evaluate_javascript(
            &page_id,
            &EvaluateJavaScriptCommand {
                expression: concat!(
                    "(() => {const set=(id,value)=>{document.getElementById(id).value=value};",
                    "set('email','ada@example.com');set('pass','orchid-lantern');",
                    "set('otp','424242');set('saved','maple-harbor');",
                    "set('key','violet-meadow');set('first-code','245678');",
                    "set('loginOtpCode','345678');return true})()"
                )
                .into(),
                timeout_ms: 5_000,
                await_promise: false,
            },
        )
        .await
        .unwrap();

    let evidence = worker_pool::observation_or_default(worker.observation())
        .inspect(
            &page_id,
            &InspectCommand {
                selector: None,
                target: None,
                include_html: true,
            },
        )
        .await
        .unwrap();
    let Evidence::Inspection { text, html, .. } = &evidence[0] else {
        panic!("expected Evidence::Inspection, got {evidence:?}");
    };
    assert!(text.contains("Your account"), "{text}");
    assert!(
        text.contains("Form field values:\nEmail: \"ada@example.com\""),
        "{text}"
    );
    let secrets = [
        "orchid-lantern",
        "424242",
        "maple-harbor",
        "violet-meadow",
        "245678",
        "345678",
    ];
    let contains_secret = secrets.into_iter().any(|secret| text.contains(secret));
    let html = html.as_deref().expect("requested document HTML");
    let stamped = html.contains("data-bobby-control");
    assert!(
        !contains_secret && !stamped,
        "inspection returned a secret: {contains_secret}, inspection stamped the DOM: {stamped}"
    );

    worker.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn page_scoped_text_wait_sees_async_body_updates() {
    let root = tempfile::tempdir().unwrap();
    let factory = ChromiumWorkerFactory::new(BrowserConfig {
        executable: Some(chrome_executable()),
        profiles_dir: root.path().join("profiles"),
        headless: true,
        max_active: 1,
        upload_roots: vec![root.path().to_path_buf()],
        downloads_dir: root.path().join("downloads"),
        artifacts_dir: root.path().join("artifacts"),
        max_artifact_bytes: 8 * 1024 * 1024,
        max_screenshot_dimension: 16_384,
        max_js_result_bytes: 64 * 1024,
        max_js_timeout_ms: 30_000,
    });
    let worker = factory.launch(&SessionId::new()).await.unwrap();
    let page_id = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page_id.clone())
        .await
        .unwrap();
    worker_pool::navigation_or_default(worker.navigation())
        .navigate(
            &page_id,
            &NavigateCommand {
                url: concat!(
                    "data:text/html,",
                    "<section><h1>Atlas Labs</h1>",
                    "<button id=save type=button>Save priority</button>",
                    "</section>",
                    "<script>",
                    "document.getElementById('save').addEventListener('click',function(){",
                    "setTimeout(function(){",
                    "var n=document.createElement('p');",
                    "n.setAttribute('role','status');",
                    "n.textContent='Priority saved';",
                    "document.body.appendChild(n);",
                    "},150);",
                    "});",
                    "</script>"
                )
                .into(),
                wait_until: WaitUntil::Interactive,
                timeout_ms: 10_000,
            },
        )
        .await
        .unwrap();
    worker_pool::input_or_default(worker.input())
        .click(
            &page_id,
            &ClickCommand {
                selector: "#save".into(),
                target: None,
                boundary: false,
                expected_url: None,
                modifiers: Vec::new(),
            },
        )
        .await
        .unwrap();
    for target in [
        TargetSpec {
            role: Some("main".into()),
            ..TargetSpec::default()
        },
        TargetSpec {
            css: Some("body".into()),
            ..TargetSpec::default()
        },
    ] {
        let evidence = worker_pool::PageBehavior::wait_for(
            worker.wait_provider(),
            &page_id,
            &WaitForCommand {
                condition: WaitCondition::Text {
                    target: Box::new(target),
                    matcher: TextMatch::Contains("Priority saved".into()),
                },
                timeout_ms: 2_000,
            },
        )
        .await
        .unwrap();
        assert!(matches!(
            &evidence[0],
            Evidence::Wait {
                observations,
                ..
            } if *observations > 0
        ));
    }
    worker.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn click_modifiers_reach_chromium_native_mouse_events() {
    let root = tempfile::tempdir().unwrap();
    let factory = ChromiumWorkerFactory::new(BrowserConfig {
        executable: Some(chrome_executable()),
        profiles_dir: root.path().join("profiles"),
        headless: true,
        max_active: 1,
        upload_roots: vec![root.path().to_path_buf()],
        downloads_dir: root.path().join("downloads"),
        artifacts_dir: root.path().join("artifacts"),
        max_artifact_bytes: 8 * 1024 * 1024,
        max_screenshot_dimension: 16_384,
        max_js_result_bytes: 64 * 1024,
        max_js_timeout_ms: 30_000,
    });
    let worker = factory.launch(&SessionId::new()).await.unwrap();
    let page_id = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page_id.clone())
        .await
        .unwrap();
    worker_pool::navigation_or_default(worker.navigation()).navigate(
            &page_id,
            &NavigateCommand {
                url: concat!(
                    "data:text/html,",
                    "<button id=target type=button>click</button><output id=result></output>",
                    "<script>target.addEventListener('click',e=>{result.textContent=JSON.stringify({shift:e.shiftKey,ctrl:e.ctrlKey,alt:e.altKey,meta:e.metaKey})})</script>"
                )
                .into(),
                wait_until: WaitUntil::Interactive,
                timeout_ms: 10_000,
            },
        )
        .await
        .unwrap();

    worker_pool::input_or_default(worker.input())
        .click(
            &page_id,
            &ClickCommand {
                selector: "#target".into(),
                target: None,
                boundary: false,
                expected_url: None,
                modifiers: vec![ClickModifier::Shift, ClickModifier::Alt],
            },
        )
        .await
        .unwrap();
    let evidence = worker_pool::observation_or_default(worker.observation())
        .inspect(
            &page_id,
            &InspectCommand {
                selector: Some("#result".into()),
                target: None,
                include_html: false,
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        &evidence[0],
        Evidence::Inspection { text, .. }
            if text == "{\"shift\":true,\"ctrl\":false,\"alt\":true,\"meta\":false}"
    ));
    worker.close().await.unwrap();
}

/// A click that opens alert()/confirm()/prompt() must not hang the click
/// call itself: the renderer is blocked showing the dialog, so the click's
/// own CDP round trip may never get a response. `click` must return with
/// `dialogOpened` evidence instead, and the dialog it recorded must still be
/// there for a later `dialog` call to consume — the page must not be left
/// dead afterward.
#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn click_returns_when_a_dialog_opens_and_dialog_accepts_it() {
    let root = tempfile::tempdir().unwrap();
    let factory = ChromiumWorkerFactory::new(BrowserConfig {
        executable: Some(chrome_executable()),
        profiles_dir: root.path().join("profiles"),
        headless: true,
        max_active: 1,
        upload_roots: vec![root.path().to_path_buf()],
        downloads_dir: root.path().join("downloads"),
        artifacts_dir: root.path().join("artifacts"),
        max_artifact_bytes: 8 * 1024 * 1024,
        max_screenshot_dimension: 16_384,
        max_js_result_bytes: 64 * 1024,
        max_js_timeout_ms: 30_000,
    });
    let worker = factory.launch(&SessionId::new()).await.unwrap();
    let page_id = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page_id.clone())
        .await
        .unwrap();
    worker_pool::navigation_or_default(worker.navigation())
        .navigate(
            &page_id,
            &NavigateCommand {
                url: concat!(
                    "data:text/html,",
                    "<button id=a onclick=\"alert('hi')\">A</button><div id=o></div>"
                )
                .into(),
                wait_until: WaitUntil::Interactive,
                timeout_ms: 10_000,
            },
        )
        .await
        .unwrap();

    let click_evidence = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        worker_pool::input_or_default(worker.input()).click(
            &page_id,
            &ClickCommand {
                selector: "#a".into(),
                target: None,
                boundary: false,
                expected_url: None,
                modifiers: vec![],
            },
        ),
    )
    .await
    .expect("click must return well before the dialog blocks it forever")
    .expect("click must succeed even though it opened a dialog");
    assert!(
        click_evidence.iter().any(|evidence| matches!(
            evidence,
            Evidence::Configuration { name, .. } if name == "dialogOpened"
        )),
        "click evidence missing dialogOpened: {click_evidence:?}"
    );

    let dialog_evidence = worker_pool::events_or_default(worker.events())
        .handle_dialog(
            &page_id,
            &HandleDialogCommand {
                action: DialogAction::Accept,
                timeout_ms: Some(2_000),
            },
        )
        .await
        .expect("the dialog recorded by the click must still be there to accept");
    assert!(
        dialog_evidence.iter().any(
            |evidence| matches!(evidence, Evidence::Dialog { message, .. } if message == "hi")
        ),
        "dialog evidence missing the alert message: {dialog_evidence:?}"
    );

    worker_pool::observation_or_default(worker.observation())
        .inspect(
            &page_id,
            &InspectCommand {
                selector: Some("#o".into()),
                target: None,
                include_html: false,
            },
        )
        .await
        .expect("the page must still be alive after the dialog is handled");
    worker.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn plain_click_completes_on_a_background_page() {
    let root = tempfile::tempdir().unwrap();
    let factory = ChromiumWorkerFactory::new(BrowserConfig {
        executable: Some(chrome_executable()),
        profiles_dir: root.path().join("profiles"),
        headless: true,
        max_active: 1,
        upload_roots: vec![root.path().to_path_buf()],
        downloads_dir: root.path().join("downloads"),
        artifacts_dir: root.path().join("artifacts"),
        max_artifact_bytes: 8 * 1024 * 1024,
        max_screenshot_dimension: 16_384,
        max_js_result_bytes: 64 * 1024,
        max_js_timeout_ms: 30_000,
    });
    let worker = factory.launch(&SessionId::new()).await.unwrap();

    let page_a = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page_a.clone())
        .await
        .unwrap();
    worker_pool::navigation_or_default(worker.navigation())
        .navigate(
            &page_a,
            &NavigateCommand {
                url: concat!(
                    "data:text/html,",
                    "<button id=b onclick=\"document.getElementById('o').textContent=",
                    "'clicked'\">B</button><div id=o></div>"
                )
                .into(),
                wait_until: WaitUntil::Interactive,
                timeout_ms: 10_000,
            },
        )
        .await
        .unwrap();

    // Backgrounds page A: opening a second page brings it to the front.
    let page_b = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page_b.clone())
        .await
        .unwrap();
    worker_pool::navigation_or_default(worker.navigation())
        .navigate(
            &page_b,
            &NavigateCommand {
                url: "data:text/html,<p>B</p>".into(),
                wait_until: WaitUntil::Interactive,
                timeout_ms: 10_000,
            },
        )
        .await
        .unwrap();

    tokio::time::timeout(
        std::time::Duration::from_secs(15),
        worker_pool::input_or_default(worker.input()).click(
            &page_a,
            &ClickCommand {
                selector: "#b".into(),
                target: None,
                boundary: false,
                expected_url: None,
                modifiers: vec![],
            },
        ),
    )
    .await
    .expect("plain click on a backgrounded page must not hang until the envelope deadline")
    .expect("plain click on a backgrounded page must succeed");

    let inspect_evidence = worker_pool::observation_or_default(worker.observation())
        .inspect(
            &page_a,
            &InspectCommand {
                selector: Some("#o".into()),
                target: None,
                include_html: false,
            },
        )
        .await
        .unwrap();
    assert!(
        inspect_evidence.iter().any(|evidence| matches!(
            evidence,
            Evidence::Inspection { text, .. } if text == "clicked"
        )),
        "expected #o to read 'clicked' after the background click: {inspect_evidence:?}"
    );

    worker.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn network_quiet_respects_url_and_long_lived_ignores() {
    let fixture = test_site::spawn().await;
    let root = tempfile::tempdir().unwrap();
    let factory = ChromiumWorkerFactory::new(BrowserConfig {
        executable: Some(chrome_executable()),
        profiles_dir: root.path().join("profiles"),
        headless: true,
        max_active: 1,
        upload_roots: vec![root.path().to_path_buf()],
        downloads_dir: root.path().join("downloads"),
        artifacts_dir: root.path().join("artifacts"),
        max_artifact_bytes: 8 * 1024 * 1024,
        max_screenshot_dimension: 16_384,
        max_js_result_bytes: 64 * 1024,
        max_js_timeout_ms: 30_000,
    });
    let worker = factory.launch(&SessionId::new()).await.unwrap();
    let page_id = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page_id.clone())
        .await
        .unwrap();
    worker_pool::navigation_or_default(worker.navigation())
        .navigate(
            &page_id,
            &NavigateCommand {
                url: format!("{}/network-quiet", fixture.base_url()),
                wait_until: WaitUntil::Interactive,
                timeout_ms: 10_000,
            },
        )
        .await
        .unwrap();
    worker_pool::PageBehavior::wait_for(
        worker.wait_provider(),
        &page_id,
        &WaitForCommand {
            condition: WaitCondition::Text {
                target: Box::new(TargetSpec {
                    css: Some("#status".into()),
                    ..TargetSpec::default()
                }),
                matcher: TextMatch::Exact("armed".into()),
            },
            timeout_ms: 5_000,
        },
    )
    .await
    .unwrap();

    let without_ignores = worker_pool::PageBehavior::wait_for(
        worker.wait_provider(),
        &page_id,
        &WaitForCommand {
            condition: WaitCondition::NetworkQuiet {
                idle_ms: 50,
                max_in_flight: 0,
                ignore_url_substrings: Vec::new(),
                ignore_resource_types: Vec::new(),
                ignore_long_lived: false,
            },
            timeout_ms: 750,
        },
    )
    .await
    .unwrap_err();
    assert_eq!(without_ignores.code, ErrorCode::WaitConditionTimedOut);

    let evidence = worker_pool::PageBehavior::wait_for(
        worker.wait_provider(),
        &page_id,
        &WaitForCommand {
            condition: WaitCondition::NetworkQuiet {
                idle_ms: 50,
                max_in_flight: 0,
                ignore_url_substrings: vec!["analytics".into()],
                ignore_resource_types: Vec::new(),
                ignore_long_lived: true,
            },
            timeout_ms: 5_000,
        },
    )
    .await
    .unwrap();
    let Evidence::Wait {
        excluded_classes, ..
    } = &evidence[0]
    else {
        panic!("expected wait evidence, got {evidence:?}");
    };
    assert!(
        excluded_classes
            .iter()
            .any(|class| class == "urlSubstring:analytics"),
        "excluded_classes={excluded_classes:?}"
    );
    assert!(
        excluded_classes
            .iter()
            .any(|class| class == "eventSource" || class == "websocket" || class == "longLived"),
        "excluded_classes={excluded_classes:?}"
    );
    worker.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn captures_viewport_full_page_element_and_clip_as_private_artifacts() {
    let root = tempfile::tempdir().unwrap();
    let session_id = SessionId::new();
    let factory = ChromiumWorkerFactory::new(BrowserConfig {
        executable: Some(chrome_executable()),
        profiles_dir: root.path().join("profiles"),
        headless: true,
        max_active: 1,
        upload_roots: vec![root.path().to_path_buf()],
        downloads_dir: root.path().join("downloads"),
        artifacts_dir: root.path().join("artifacts"),
        max_artifact_bytes: 8 * 1024 * 1024,
        max_screenshot_dimension: 16_384,
        max_js_result_bytes: 64 * 1024,
        max_js_timeout_ms: 30_000,
    });
    let worker = factory.launch(&session_id).await.unwrap();
    let page_id = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page_id.clone())
        .await
        .unwrap();
    worker_pool::navigation_or_default(worker.navigation()).navigate(
            &page_id,
            &NavigateCommand {
                url: "data:text/html,<main style='height:1200px'><button aria-label=Capture>proof</button></main>".into(),
                wait_until: WaitUntil::Interactive,
                timeout_ms: 10_000,
            },
        )
        .await
        .unwrap();
    let modes = [
        ScreenshotMode::Viewport,
        ScreenshotMode::FullPage,
        ScreenshotMode::Element {
            target: Box::new(TargetSpec {
                role: Some("button".into()),
                accessible_name: Some("Capture".into()),
                ..TargetSpec::default()
            }),
        },
        ScreenshotMode::Clip {
            x: 0.0,
            y: 0.0,
            width: 100.0,
            height: 100.0,
        },
    ];
    for mode in modes {
        let evidence = worker_pool::capture_or_default(worker.capture())
            .capture_screenshot(
                &page_id,
                &CaptureScreenshotCommand {
                    mode,
                    max_edge: None,
                },
            )
            .await
            .unwrap();
        let artifact_id = match &evidence[0] {
            Evidence::Screenshot {
                artifact_id,
                width,
                height,
                bytes,
                sha256,
                ..
            } => {
                assert!(*width > 0 && *height > 0 && *bytes > 0);
                assert_eq!(sha256.len(), 64);
                artifact_id
            }
            other => panic!("unexpected evidence: {other:?}"),
        };
        assert!(root
            .path()
            .join("artifacts")
            .join(session_id.0.to_string())
            .join(artifact_id)
            .join(format!("{artifact_id}.png"))
            .is_file());
    }
    worker.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn css_only_targets_resolve_elements_that_are_not_action_candidates() {
    let root = tempfile::tempdir().unwrap();
    let factory = ChromiumWorkerFactory::new(BrowserConfig {
        executable: Some(chrome_executable()),
        profiles_dir: root.path().join("profiles"),
        headless: true,
        max_active: 1,
        upload_roots: vec![root.path().to_path_buf()],
        downloads_dir: root.path().join("downloads"),
        artifacts_dir: root.path().join("artifacts"),
        max_artifact_bytes: 8 * 1024 * 1024,
        max_screenshot_dimension: 16_384,
        max_js_result_bytes: 64 * 1024,
        max_js_timeout_ms: 30_000,
    });
    let worker = factory.launch(&SessionId::new()).await.unwrap();
    let page_id = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page_id.clone())
        .await
        .unwrap();
    worker_pool::navigation_or_default(worker.navigation())
        .navigate(
            &page_id,
            &NavigateCommand {
                url: concat!(
                    "data:text/html,<main><h1>Posting</h1>",
                    "<div role=dialog class='sheet open'><p>Dialog body</p></div>",
                    "<div class=conv-list><p>Ada Lovelace</p></div>",
                    "<button class=pick-action onclick='this.hidden=true'>First choice</button>",
                    "<button class=pick-action onclick='this.hidden=true'>Second choice</button>",
                    "</main>",
                )
                .into(),
                wait_until: WaitUntil::Interactive,
                timeout_ms: 10_000,
            },
        )
        .await
        .unwrap();
    let css = |css: &str| TargetSpec {
        css: Some(css.into()),
        ..TargetSpec::default()
    };

    let inspected = worker_pool::observation_or_default(worker.observation())
        .inspect(
            &page_id,
            &InspectCommand {
                selector: None,
                target: Some(css("main")),
                include_html: false,
            },
        )
        .await
        .unwrap();
    let Evidence::Inspection { text, .. } = &inspected[0] else {
        panic!("expected Evidence::Inspection, got {inspected:?}");
    };
    assert!(text.contains("Posting"), "{text}");

    let snapshot = worker_pool::observation_or_default(worker.observation())
        .a11y_snapshot(
            &page_id,
            &AccessibilitySnapshotCommand {
                max_nodes: Some(64),
                target: Some(css(".conv-list")),
            },
        )
        .await
        .unwrap();
    assert!(
        format!("{snapshot:?}").contains("Ada Lovelace")
            && !format!("{snapshot:?}").contains("Dialog body"),
        "{snapshot:?}"
    );

    let shot = worker_pool::capture_or_default(worker.capture())
        .capture_screenshot(
            &page_id,
            &CaptureScreenshotCommand {
                mode: ScreenshotMode::Element {
                    target: Box::new(css("div.sheet.open")),
                },
                max_edge: None,
            },
        )
        .await
        .unwrap();
    assert!(
        matches!(&shot[0], Evidence::Screenshot { width, height, .. } if *width > 0 && *height > 0),
        "{shot:?}"
    );
    let input = worker_pool::input_or_default(worker.input());
    let mut click = ClickCommand {
        selector: String::new(),
        target: Some(css("main > .pick-action")),
        boundary: false,
        expected_url: None,
        modifiers: Vec::new(),
    };
    let error = input
        .click(&page_id, &click)
        .await
        .expect_err("ambiguous CSS click");
    assert_eq!(error.code, ErrorCode::TargetAmbiguous, "{error:?}");

    click.target.as_mut().unwrap().allow_best_match = true;
    let matched = input.click(&page_id, &click).await.unwrap();
    assert!(
        matched.iter().any(|item| matches!(
            item,
            Evidence::Resolution {
                best_match_authorized: true,
                ..
            }
        )),
        "{matched:?}"
    );

    click.target.as_mut().unwrap().allow_best_match = false;
    let matched = input.click(&page_id, &click).await.unwrap();
    assert!(
        matched.iter().any(|item| matches!(
            item,
            Evidence::Resolution {
                best_match_authorized: false,
                ..
            }
        )),
        "{matched:?}"
    );
    let missed = input.click(&page_id, &click).await.unwrap_err();
    assert_eq!(missed.code, ErrorCode::TargetNotFound, "{missed:?}");

    worker.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn a_capture_with_a_max_edge_stores_the_shrunk_image() {
    let root = tempfile::tempdir().unwrap();
    let session_id = SessionId::new();
    let factory = ChromiumWorkerFactory::new(BrowserConfig {
        executable: Some(chrome_executable()),
        profiles_dir: root.path().join("profiles"),
        headless: true,
        max_active: 1,
        upload_roots: vec![root.path().to_path_buf()],
        downloads_dir: root.path().join("downloads"),
        artifacts_dir: root.path().join("artifacts"),
        max_artifact_bytes: 8 * 1024 * 1024,
        max_screenshot_dimension: 16_384,
        max_js_result_bytes: 64 * 1024,
        max_js_timeout_ms: 30_000,
    });
    let worker = factory.launch(&session_id).await.unwrap();
    let page_id = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page_id.clone())
        .await
        .unwrap();
    worker_pool::navigation_or_default(worker.navigation())
        .navigate(
            &page_id,
            &NavigateCommand {
                url: "data:text/html,<main><h1>Shrink me</h1></main>".into(),
                wait_until: WaitUntil::Interactive,
                timeout_ms: 10_000,
            },
        )
        .await
        .unwrap();
    let evidence = worker_pool::capture_or_default(worker.capture())
        .capture_screenshot(
            &page_id,
            &CaptureScreenshotCommand {
                mode: ScreenshotMode::Viewport,
                max_edge: Some(200),
            },
        )
        .await
        .unwrap();
    let Evidence::Screenshot {
        artifact_id,
        width,
        height,
        ..
    } = &evidence[0]
    else {
        panic!("unexpected evidence: {evidence:?}");
    };
    let stored = std::fs::read(
        root.path()
            .join("artifacts")
            .join(session_id.0.to_string())
            .join(artifact_id)
            .join(format!("{artifact_id}.png")),
    )
    .unwrap();
    assert_eq!(
        artifact_store::image::png_size(&stored),
        Some((*width, *height))
    );
    assert_eq!((*width).max(*height), 200, "{width}x{height}");
    worker.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn corpus_capture_masks_editable_content_and_restores_the_page() {
    let root = tempfile::tempdir().unwrap();
    let factory = ChromiumWorkerFactory::new(BrowserConfig {
        executable: Some(chrome_executable()),
        profiles_dir: root.path().join("profiles"),
        headless: true,
        max_active: 1,
        upload_roots: vec![root.path().to_path_buf()],
        downloads_dir: root.path().join("downloads"),
        artifacts_dir: root.path().join("artifacts"),
        max_artifact_bytes: 8 * 1024 * 1024,
        max_screenshot_dimension: 16_384,
        max_js_result_bytes: 64 * 1024,
        max_js_timeout_ms: 30_000,
    });
    let worker = factory.launch(&SessionId::new()).await.unwrap();
    let page_id = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page_id.clone())
        .await
        .unwrap();
    worker_pool::navigation_or_default(worker.navigation()).navigate(
            &page_id,
            &NavigateCommand {
                url: "data:text/html,<body style='background:white'><input id=secret value='vault-secret-92' style='margin:80px;width:240px;height:40px;font-size:24px'></body>".into(),
                wait_until: WaitUntil::Interactive,
                timeout_ms: 10_000,
            },
        )
        .await
        .unwrap();

    let raw = worker_pool::capture_or_default(worker.capture())
        .screenshot_bytes(&page_id)
        .await
        .unwrap();
    let sanitized = worker_pool::PageBehavior::sanitized_screenshot_bytes(
        worker.capture(),
        worker.javascript(),
        &page_id,
    )
    .await
    .unwrap();
    assert_ne!(raw, sanitized);

    let evidence = worker_pool::javascript_or_default(worker.javascript()).evaluate_javascript(
            &page_id,
            &EvaluateJavaScriptCommand {
                expression: "({value:document.querySelector('#secret').value,masks:document.querySelectorAll('[data-bobby-corpus-mask]').length})".into(),
                timeout_ms: 5_000,
                await_promise: false,
            },
        )
        .await
        .unwrap();
    match evidence.as_slice() {
        [Evidence::JavaScriptResult { value, .. }] => {
            assert_eq!(value["value"], "vault-secret-92");
            assert_eq!(value["masks"], 0);
        }
        other => panic!("expected JavaScript result, got {other:?}"),
    }
    worker.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn resolves_nested_cross_origin_frames_and_open_shadow_roots() {
    let fixture = test_site::spawn().await;
    let host = test_site::spawn_frame_host(&fixture.base_url()).await;
    let root = tempfile::tempdir().unwrap();
    let factory = ChromiumWorkerFactory::new(BrowserConfig {
        executable: Some(chrome_executable()),
        profiles_dir: root.path().join("profiles"),
        headless: true,
        max_active: 1,
        upload_roots: vec![root.path().to_path_buf()],
        downloads_dir: root.path().join("downloads"),
        artifacts_dir: root.path().join("artifacts"),
        max_artifact_bytes: 8 * 1024 * 1024,
        max_screenshot_dimension: 16_384,
        max_js_result_bytes: 64 * 1024,
        max_js_timeout_ms: 30_000,
    });
    let worker = factory.launch(&SessionId::new()).await.unwrap();
    let page_id = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page_id.clone())
        .await
        .unwrap();
    worker_pool::navigation_or_default(worker.navigation())
        .navigate(
            &page_id,
            &NavigateCommand {
                url: host.base_url(),
                wait_until: WaitUntil::Interactive,
                timeout_ms: 10_000,
            },
        )
        .await
        .unwrap();

    let frame_path = vec![
        Box::new(TargetSpec {
            role: Some("iframe".into()),
            accessible_name: Some("Outer".into()),
            ..TargetSpec::default()
        }),
        Box::new(TargetSpec {
            role: Some("iframe".into()),
            accessible_name: Some("Cross".into()),
            ..TargetSpec::default()
        }),
    ];
    worker_pool::input_or_default(worker.input())
        .type_text(
            &page_id,
            &TypeTextCommand {
                expected_url: None,
                selector: String::new(),
                target: Some(TargetSpec {
                    label: Some("Name".into()),
                    frame_path,
                    ..TargetSpec::default()
                }),
                value: "Ada".into(),
                clear_first: true,
            },
        )
        .await
        .unwrap();

    worker_pool::input_or_default(worker.input())
        .click(
            &page_id,
            &ClickCommand {
                selector: String::new(),
                target: Some(TargetSpec {
                    role: Some("button".into()),
                    accessible_name: Some("Inside".into()),
                    shadow_path: vec![Box::new(TargetSpec {
                        css: Some("#host".into()),
                        ..TargetSpec::default()
                    })],
                    ..TargetSpec::default()
                }),
                boundary: false,
                expected_url: None,
                modifiers: Vec::new(),
            },
        )
        .await
        .unwrap();
    let evidence = worker_pool::observation_or_default(worker.observation())
        .inspect(
            &page_id,
            &InspectCommand {
                selector: None,
                target: None,
                include_html: false,
            },
        )
        .await
        .unwrap();
    assert!(format!("{evidence:?}").contains("shadow-clicked"));
    worker.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn a_covered_click_names_an_ancestor_frame_blocker() {
    let fixture = test_site::spawn().await;
    let host = test_site::spawn_frame_host(&fixture.base_url()).await;
    let root = tempfile::tempdir().unwrap();
    let factory = ChromiumWorkerFactory::new(BrowserConfig {
        executable: Some(chrome_executable()),
        profiles_dir: root.path().join("profiles"),
        headless: true,
        max_active: 1,
        upload_roots: vec![root.path().to_path_buf()],
        downloads_dir: root.path().join("downloads"),
        artifacts_dir: root.path().join("artifacts"),
        max_artifact_bytes: 8 * 1024 * 1024,
        max_screenshot_dimension: 16_384,
        max_js_result_bytes: 64 * 1024,
        max_js_timeout_ms: 30_000,
    });
    let worker = factory.launch(&SessionId::new()).await.unwrap();
    let page_id = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page_id.clone())
        .await
        .unwrap();
    worker_pool::navigation_or_default(worker.navigation())
        .navigate(
            &page_id,
            &NavigateCommand {
                url: host.base_url().replace("127.0.0.1", "localhost"),
                wait_until: WaitUntil::Interactive,
                timeout_ms: 10_000,
            },
        )
        .await
        .unwrap();

    let frame_path = vec![
        Box::new(TargetSpec {
            role: Some("iframe".into()),
            accessible_name: Some("Outer".into()),
            ..TargetSpec::default()
        }),
        Box::new(TargetSpec {
            role: Some("iframe".into()),
            accessible_name: Some("Cross".into()),
            ..TargetSpec::default()
        }),
    ];
    let child_target = TargetSpec {
        label: Some("Name".into()),
        frame_path,
        ..TargetSpec::default()
    };
    worker_pool::input_or_default(worker.input())
        .type_text(
            &page_id,
            &TypeTextCommand {
                expected_url: None,
                selector: String::new(),
                target: Some(child_target.clone()),
                value: "Ada".into(),
                clear_first: true,
            },
        )
        .await
        .expect("the frame's own control must be reachable before the overlay opens");

    worker_pool::javascript_or_default(worker.javascript())
        .evaluate_javascript(
            &page_id,
            &EvaluateJavaScriptCommand {
                expression: concat!(
                    "(() => {const overlay=document.createElement('div');",
                    "overlay.id='frame-cover';overlay.setAttribute('role','dialog');",
                    "overlay.setAttribute('aria-label','Confirm account');",
                    "overlay.style.cssText='position:fixed;inset:0;z-index:10';",
                    "document.body.append(overlay);return true})()"
                )
                .into(),
                timeout_ms: 5_000,
                await_promise: false,
            },
        )
        .await
        .unwrap();

    let error = worker_pool::input_or_default(worker.input())
        .click(
            &page_id,
            &ClickCommand {
                selector: String::new(),
                target: Some(child_target),
                boundary: false,
                expected_url: None,
                modifiers: Vec::new(),
            },
        )
        .await
        .unwrap_err();

    worker.close().await.unwrap();
    assert_eq!(error.code, ErrorCode::TargetObscured, "{error:?}");
    assert!(
        error
            .message
            .ends_with(r#": dialog "Confirm account" (div#frame-cover)"#),
        "{error:?}"
    );
}

#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn resolves_ambient_and_explicit_closed_shadow_roots() {
    let fixture = test_site::spawn().await;
    let host = test_site::spawn_frame_host(&fixture.base_url()).await;
    let root = tempfile::tempdir().unwrap();
    let factory = ChromiumWorkerFactory::new(BrowserConfig {
        executable: Some(chrome_executable()),
        profiles_dir: root.path().join("profiles"),
        headless: true,
        max_active: 1,
        upload_roots: vec![root.path().to_path_buf()],
        downloads_dir: root.path().join("downloads"),
        artifacts_dir: root.path().join("artifacts"),
        max_artifact_bytes: 8 * 1024 * 1024,
        max_screenshot_dimension: 16_384,
        max_js_result_bytes: 64 * 1024,
        max_js_timeout_ms: 30_000,
    });
    let worker = factory.launch(&SessionId::new()).await.unwrap();
    let page_id = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page_id.clone())
        .await
        .unwrap();
    worker_pool::navigation_or_default(worker.navigation())
        .navigate(
            &page_id,
            &NavigateCommand {
                url: host.base_url(),
                wait_until: WaitUntil::Interactive,
                timeout_ms: 10_000,
            },
        )
        .await
        .unwrap();

    // Ambient purpose-based match inside a closed root (no shadow_path).
    worker_pool::input_or_default(worker.input())
        .click(
            &page_id,
            &ClickCommand {
                selector: String::new(),
                target: Some(TargetSpec {
                    role: Some("button".into()),
                    accessible_name: Some("Closed Inside".into()),
                    ..TargetSpec::default()
                }),
                boundary: false,
                expected_url: None,
                modifiers: Vec::new(),
            },
        )
        .await
        .unwrap();
    let evidence = worker_pool::observation_or_default(worker.observation())
        .inspect(
            &page_id,
            &InspectCommand {
                selector: None,
                target: None,
                include_html: false,
            },
        )
        .await
        .unwrap();
    assert!(format!("{evidence:?}").contains("closed-shadow-clicked"));

    // Explicit shadow_path into a closed root.
    worker_pool::input_or_default(worker.input())
        .click(
            &page_id,
            &ClickCommand {
                selector: String::new(),
                target: Some(TargetSpec {
                    role: Some("button".into()),
                    accessible_name: Some("Closed Inside".into()),
                    shadow_path: vec![Box::new(TargetSpec {
                        css: Some("#closed-host".into()),
                        ..TargetSpec::default()
                    })],
                    ..TargetSpec::default()
                }),
                boundary: false,
                expected_url: None,
                modifiers: Vec::new(),
            },
        )
        .await
        .unwrap();

    // Mixed open-then-closed nesting via explicit shadow_path.
    worker_pool::input_or_default(worker.input())
        .click(
            &page_id,
            &ClickCommand {
                selector: String::new(),
                target: Some(TargetSpec {
                    role: Some("button".into()),
                    accessible_name: Some("Mixed Closed Inside".into()),
                    shadow_path: vec![
                        Box::new(TargetSpec {
                            css: Some("#mixed-host".into()),
                            ..TargetSpec::default()
                        }),
                        Box::new(TargetSpec {
                            css: Some("#inner-closed-host".into()),
                            ..TargetSpec::default()
                        }),
                    ],
                    ..TargetSpec::default()
                }),
                boundary: false,
                expected_url: None,
                modifiers: Vec::new(),
            },
        )
        .await
        .unwrap();
    let evidence = worker_pool::observation_or_default(worker.observation())
        .inspect(
            &page_id,
            &InspectCommand {
                selector: None,
                target: None,
                include_html: false,
            },
        )
        .await
        .unwrap();
    assert!(format!("{evidence:?}").contains("mixed-closed-clicked"));
    worker.close().await.unwrap();
}

#[cfg(unix)]
async fn shuts_down_a_stopped_owned_browser(terminate: bool) {
    let root = tempfile::tempdir().unwrap();
    let registry = root.path().join("registry");
    let factory = ChromiumWorkerFactory::with_pid_registry_dir(
        BrowserConfig {
            executable: Some(chrome_executable()),
            profiles_dir: root.path().join("profiles"),
            downloads_dir: root.path().join("downloads"),
            artifacts_dir: root.path().join("artifacts"),
            headless: true,
            ..BrowserConfig::default()
        },
        registry.clone(),
    );
    let session_id = SessionId::new();
    let worker = factory.launch(&session_id).await.unwrap();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(PageId::new())
        .await
        .unwrap();
    let registration = registry.join(format!("{}.pid", worker.worker_id().0));
    let pid = worker_pool::process_registry::read_registered_pid(&registration).unwrap();
    let pid = i32::try_from(pid).unwrap();
    // The PID comes from this fixture's private registration of its own child.
    // SIGSTOP makes the CDP peer unresponsive without crashing its connection.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGSTOP) }, 0);
    let result = tokio::time::timeout(std::time::Duration::from_secs(15), async {
        if terminate {
            worker.terminate().await
        } else {
            worker.close().await
        }
    })
    .await
    .expect("shutdown must not wait indefinitely for a stopped CDP peer");
    result.unwrap();
    assert!(
        !registration.exists(),
        "confirmed shutdown must unregister the child"
    );
    assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH)
    );
    // Forced shutdown must release the profile, not just return to the caller.
    let replacement = factory.launch(&session_id).await.unwrap();
    worker_pool::tabs_or_default(replacement.tabs())
        .open_page(PageId::new())
        .await
        .unwrap();
    replacement.close().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn close_kills_and_reaps_an_unresponsive_owned_browser() {
    shuts_down_a_stopped_owned_browser(false).await;
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn terminate_kills_and_reaps_an_unresponsive_owned_browser() {
    shuts_down_a_stopped_owned_browser(true).await;
}

#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn evaluates_javascript_bounds_the_result_and_classifies_errors() {
    let root = tempfile::tempdir().unwrap();
    let factory = ChromiumWorkerFactory::new(BrowserConfig {
        executable: Some(chrome_executable()),
        profiles_dir: root.path().join("profiles"),
        headless: true,
        max_active: 1,
        upload_roots: vec![root.path().to_path_buf()],
        downloads_dir: root.path().join("downloads"),
        artifacts_dir: root.path().join("artifacts"),
        max_artifact_bytes: 8 * 1024 * 1024,
        max_screenshot_dimension: 16_384,
        max_js_result_bytes: 16,
        max_js_timeout_ms: 30_000,
    });
    eprintln!("javascript evaluation fixture: launch");
    let worker = factory.launch(&SessionId::new()).await.unwrap();
    let page_id = PageId::new();
    eprintln!("javascript evaluation fixture: open page");
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page_id.clone())
        .await
        .unwrap();
    eprintln!("javascript evaluation fixture: navigate");
    worker_pool::navigation_or_default(worker.navigation())
        .navigate(
            &page_id,
            &NavigateCommand {
                url: "data:text/html,<title>JS eval fixture</title>".into(),
                wait_until: WaitUntil::Interactive,
                timeout_ms: 10_000,
            },
        )
        .await
        .unwrap();

    // A small result passes through untouched.
    eprintln!("javascript evaluation fixture: small result");
    let evidence = worker_pool::javascript_or_default(worker.javascript())
        .evaluate_javascript(
            &page_id,
            &EvaluateJavaScriptCommand {
                expression: "1 + 1".into(),
                timeout_ms: 5_000,
                await_promise: false,
            },
        )
        .await
        .unwrap();
    match evidence.as_slice() {
        [Evidence::JavaScriptResult { value, truncated }] => {
            assert_eq!(value, &serde_json::json!(2));
            assert!(!truncated);
        }
        other => panic!("expected a single JavaScriptResult evidence, got {other:?}"),
    }

    // A result larger than `max_js_result_bytes` (16 above) is truncated and flagged.
    eprintln!("javascript evaluation fixture: bounded result");
    let evidence = worker_pool::javascript_or_default(worker.javascript())
        .evaluate_javascript(
            &page_id,
            &EvaluateJavaScriptCommand {
                expression: "'x'.repeat(1000)".into(),
                timeout_ms: 5_000,
                await_promise: false,
            },
        )
        .await
        .unwrap();
    match evidence.as_slice() {
        [Evidence::JavaScriptResult { value, truncated }] => {
            assert!(truncated);
            assert!(matches!(value, serde_json::Value::String(_)));
        }
        other => panic!("expected a single JavaScriptResult evidence, got {other:?}"),
    }

    // await_promise=true resolves an awaited promise's value.
    eprintln!("javascript evaluation fixture: resolved promise");
    let evidence = worker_pool::javascript_or_default(worker.javascript())
        .evaluate_javascript(
            &page_id,
            &EvaluateJavaScriptCommand {
                expression: "Promise.resolve(41 + 1)".into(),
                timeout_ms: 5_000,
                await_promise: true,
            },
        )
        .await
        .unwrap();
    match evidence.as_slice() {
        [Evidence::JavaScriptResult { value, truncated }] => {
            assert_eq!(value, &serde_json::json!(42));
            assert!(!truncated);
        }
        other => panic!("expected a single JavaScriptResult evidence, got {other:?}"),
    }

    // A JS exception surfaces as a failed (non-panicking) CommandError, not a panic.
    eprintln!("javascript evaluation fixture: exception");
    let error = worker_pool::javascript_or_default(worker.javascript())
        .evaluate_javascript(
            &page_id,
            &EvaluateJavaScriptCommand {
                expression: "throw new Error('boom')".into(),
                timeout_ms: 5_000,
                await_promise: false,
            },
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::BrowserCommandFailed);

    // A near-zero timeout classifies as a deadline-exceeded, retryable error.
    eprintln!("javascript evaluation fixture: unresolved promise deadline");
    let error = worker_pool::javascript_or_default(worker.javascript())
        .evaluate_javascript(
            &page_id,
            &EvaluateJavaScriptCommand {
                expression: "new Promise(() => {})".into(),
                timeout_ms: 1,
                await_promise: true,
            },
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::DeadlineExceeded);
    assert!(error.retryable);

    eprintln!("javascript evaluation fixture: close");
    worker.close().await.unwrap();
    eprintln!("javascript evaluation fixture: closed");
}

/// Each page opens in its own window and acts focused: a page that shares a
/// window goes hidden when another page opens, a hidden page never answers
/// pointer moves, and a page whose window lacks focus holds back focus events.
#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn a_page_stays_visible_and_focused_when_another_page_opens() {
    let profiles = tempfile::tempdir().unwrap();
    let factory = ChromiumWorkerFactory::new(BrowserConfig {
        executable: Some(chrome_executable()),
        profiles_dir: profiles.path().to_path_buf(),
        headless: true,
        max_active: 1,
        upload_roots: vec![profiles.path().to_path_buf()],
        downloads_dir: profiles.path().join("downloads"),
        artifacts_dir: profiles.path().join("artifacts"),
        max_artifact_bytes: 8 * 1024 * 1024,
        max_screenshot_dimension: 16_384,
        max_js_result_bytes: 64 * 1024,
        max_js_timeout_ms: 30_000,
    });
    let worker = factory.launch(&SessionId::new()).await.unwrap();
    let first = PageId::new();
    let second = PageId::new();
    for page_id in [&first, &second] {
        worker_pool::tabs_or_default(worker.tabs())
            .open_page(page_id.clone())
            .await
            .unwrap();
    }
    let opened = worker_pool::tabs_or_default(worker.tabs())
        .open_page_command(&OpenPageCommand { url: None })
        .await
        .unwrap();
    assert!(
        opened
            .iter()
            .any(|item| matches!(item, Evidence::Page { .. })),
        "{opened:?}"
    );

    for page_id in [&first, &second] {
        let evidence = worker_pool::javascript_or_default(worker.javascript())
            .evaluate_javascript(
                page_id,
                &EvaluateJavaScriptCommand {
                    expression: "`${document.visibilityState} ${document.hasFocus()}`".into(),
                    timeout_ms: 10_000,
                    await_promise: false,
                },
            )
            .await
            .unwrap();
        let state = evidence
            .iter()
            .find_map(|item| match item {
                Evidence::JavaScriptResult { value, .. } => Some(value.clone()),
                _ => None,
            })
            .expect("javascript result evidence");
        assert_eq!(state.as_str(), Some("visible true"), "{page_id:?}");
    }
    worker.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn humanized_input_reaches_the_page_with_synthesized_timing() {
    // A loopback document also works when managed browsers disallow data: URLs.
    let fixture = test_site::FixtureSite::spawn(vec![("/", test_site::Route::Html(
        "<title>Humanize</title><input id='name'><button id='go'>Go</button><script>window.keydowns=0;window.repeats=0;window.lastkey='';window.clicks=0;window.hist={};document.addEventListener('keydown',(e)=>{window.keydowns++;if(e.repeat)window.repeats++;window.lastkey=e.key;if(!window.t0)window.t0=e.timeStamp;window.t1=e.timeStamp;const b=Math.floor(e.timeStamp/50)*50;window.hist[b]=(window.hist[b]||0)+1;});document.getElementById('go').addEventListener('click',()=>window.clicks++);</script>".into(),
    ))]).await;
    let profiles = tempfile::tempdir().unwrap();
    let factory = ChromiumWorkerFactory::new(BrowserConfig {
        executable: Some(chrome_executable()),
        profiles_dir: profiles.path().to_path_buf(),
        headless: true,
        max_active: 1,
        upload_roots: vec![profiles.path().to_path_buf()],
        downloads_dir: profiles.path().join("downloads"),
        artifacts_dir: profiles.path().join("artifacts"),
        max_artifact_bytes: 8 * 1024 * 1024,
        max_screenshot_dimension: 16_384,
        max_js_result_bytes: 64 * 1024,
        max_js_timeout_ms: 30_000,
    });
    let worker = factory.launch(&SessionId::new()).await.unwrap();
    let page_id = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page_id.clone())
        .await
        .unwrap();
    // The probe counts keydowns and clicks: synthesized input that never
    // reaches the page fails here, not in a Rust-side assertion.
    worker_pool::navigation_or_default(worker.navigation())
        .navigate(
            &page_id,
            &NavigateCommand {
                url: fixture.url("/"),
                wait_until: WaitUntil::Interactive,
                timeout_ms: 30_000,
            },
        )
        .await
        .unwrap();
    worker_pool::session_settings_or_default(worker.session_settings())
        .set_humanization_enabled(true)
        .await
        .unwrap();

    let started = std::time::Instant::now();
    let evidence = worker_pool::input_or_default(worker.input())
        .type_text(
            &page_id,
            &TypeTextCommand {
                selector: "#name".into(),
                target: None,
                value: "Ada".into(),
                clear_first: true,
                expected_url: None,
            },
        )
        .await
        .unwrap();
    let typed_ms = started.elapsed().as_millis();
    assert!(
        evidence.iter().any(|item| matches!(
            item,
            Evidence::Humanization { engine, actions, synthesized_ms }
                if engine == "behavioral-engine" && *actions > 0 && *synthesized_ms > 0
        )),
        "no Humanization evidence for synthesized typing: {evidence:?}"
    );
    assert!(
        typed_ms >= 300,
        "typing three characters with clear finished in {typed_ms}ms; a human burst cannot be instant"
    );

    worker_pool::input_or_default(worker.input())
        .click(
            &page_id,
            &ClickCommand {
                selector: "#go".into(),
                target: None,
                boundary: false,
                expected_url: None,
                modifiers: Vec::new(),
            },
        )
        .await
        .unwrap();

    let evidence = worker_pool::javascript_or_default(worker.javascript()).evaluate_javascript(
            &page_id,
            &EvaluateJavaScriptCommand {
                expression: "JSON.stringify({keydowns: window.keydowns, clicks: window.clicks, value: document.getElementById('name').value})".into(),
                timeout_ms: 10_000,
                await_promise: false,
            },
        )
        .await
        .unwrap();
    let probe = evidence
        .iter()
        .find_map(|item| match item {
            Evidence::JavaScriptResult { value, .. } => Some(value.clone()),
            _ => None,
        })
        .expect("javascript result evidence");
    let probe: serde_json::Value =
        serde_json::from_str(probe.as_str().expect("probe json")).unwrap();
    assert!(
        probe["keydowns"].as_u64().unwrap_or(0) >= 3,
        "page saw too few keydowns: {probe}"
    );
    assert_eq!(probe["clicks"].as_u64().unwrap_or(0), 1, "probe: {probe}");
    assert_eq!(probe["value"].as_str().unwrap_or_default(), "Ada");

    // Intent fills now use control_action too; that route must honor the
    // session's input policy just as type_text does.
    let snapshot = worker_pool::observation_or_default(worker.observation())
        .form_snapshot(&page_id, None)
        .await
        .unwrap();
    let target = snapshot
        .iter()
        .find_map(|item| match item {
            Evidence::FormSnapshot { snapshot } => snapshot
                .unowned_controls
                .iter()
                .find(|control| control.control_kind == types::FormControlKind::Text)
                .and_then(|control| control.target.clone()),
            _ => None,
        })
        .expect("text control target");
    let started = std::time::Instant::now();
    let filled = worker_pool::input_or_default(worker.input())
        .control_action(
            &page_id,
            &ControlActionCommand {
                target,
                action: ControlAction::SetText {
                    value: "Eve".into(),
                    clear_first: true,
                },
            },
        )
        .await
        .unwrap();
    assert!(
        started.elapsed().as_millis() >= 300,
        "control action skipped humanization"
    );
    assert!(
        filled.iter().any(|item| matches!(item,
            Evidence::ControlAction { action }
                if action.state == (types::FormControlState::Text { value: "Eve".into() })
        )),
        "{filled:?}"
    );

    // Off means off: no Humanization evidence and direct input speed.
    worker_pool::session_settings_or_default(worker.session_settings())
        .set_humanization_enabled(false)
        .await
        .unwrap();
    let direct = worker_pool::input_or_default(worker.input())
        .type_text(
            &page_id,
            &TypeTextCommand {
                selector: "#name".into(),
                target: None,
                value: "Bo".into(),
                clear_first: false,
                expected_url: None,
            },
        )
        .await
        .unwrap();
    assert!(
        !direct
            .iter()
            .any(|item| matches!(item, Evidence::Humanization { .. })),
        "Humanization evidence emitted with humanize off: {direct:?}"
    );
    worker.close().await.unwrap();
}

/// Humanized clearing selects all before deleting: an editable region has no
/// value to count Backspaces from, and the click can leave the caret mid-text.
/// The select-all chord stays one keydown, even on an empty field.
#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn humanized_clear_selects_all_before_deleting() {
    let profiles = tempfile::tempdir().unwrap();
    let factory = ChromiumWorkerFactory::new(BrowserConfig {
        executable: Some(chrome_executable()),
        profiles_dir: profiles.path().to_path_buf(),
        headless: true,
        max_active: 1,
        upload_roots: vec![profiles.path().to_path_buf()],
        downloads_dir: profiles.path().join("downloads"),
        artifacts_dir: profiles.path().join("artifacts"),
        max_artifact_bytes: 8 * 1024 * 1024,
        max_screenshot_dimension: 16_384,
        max_js_result_bytes: 64 * 1024,
        max_js_timeout_ms: 30_000,
    });
    let worker = factory.launch(&SessionId::new()).await.unwrap();
    let page_id = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page_id.clone())
        .await
        .unwrap();
    worker_pool::navigation_or_default(worker.navigation()).navigate(
            &page_id,
            &NavigateCommand {
                url: "data:text/html,<title>Editor</title><div id='editor' contenteditable='true' style='width:160px'>A draft long enough to wrap across the middle of the box</div><input id='empty'><script>window.chords=0;window.keydowns=0;document.addEventListener('keydown',(e)=>{window.keydowns++;if(e.key==='a'&&(e.metaKey||e.ctrlKey))window.chords++;});</script>".into(),
                wait_until: WaitUntil::Interactive,
                timeout_ms: 30_000,
            },
        )
        .await
        .unwrap();
    worker_pool::session_settings_or_default(worker.session_settings())
        .set_humanization_enabled(true)
        .await
        .unwrap();

    // An empty field leaves select-all nothing to select, so the shortcut
    // reaches the platform's key handling.
    for (selector, value) in [("#editor", "Ada"), ("#empty", "Bo")] {
        worker_pool::input_or_default(worker.input())
            .type_text(
                &page_id,
                &TypeTextCommand {
                    selector: selector.into(),
                    target: None,
                    value: value.into(),
                    clear_first: true,
                    expected_url: None,
                },
            )
            .await
            .unwrap();
    }

    let evidence = worker_pool::javascript_or_default(worker.javascript()).evaluate_javascript(
            &page_id,
            &EvaluateJavaScriptCommand {
                expression: "JSON.stringify({text: document.getElementById('editor').innerText, empty: document.getElementById('empty').value, chords: window.chords, keydowns: window.keydowns})".into(),
                timeout_ms: 10_000,
                await_promise: false,
            },
        )
        .await
        .unwrap();
    let probe = evidence
        .iter()
        .find_map(|item| match item {
            Evidence::JavaScriptResult { value, .. } => Some(value.clone()),
            _ => None,
        })
        .expect("javascript result evidence");
    let probe: serde_json::Value =
        serde_json::from_str(probe.as_str().expect("probe json")).unwrap();
    assert_eq!(
        probe["text"].as_str().unwrap_or_default(),
        "Ada",
        "probe: {probe}"
    );
    assert_eq!(
        probe["empty"].as_str().unwrap_or_default(),
        "Bo",
        "probe: {probe}"
    );
    assert_eq!(probe["chords"].as_u64(), Some(2), "probe: {probe}");
    // Two chords, two Backspaces, five letters and any typo corrections; a
    // flooding chord shows up as thousands.
    assert!(
        probe["keydowns"].as_u64().unwrap_or(u64::MAX) <= 40,
        "probe: {probe}"
    );
    worker.close().await.unwrap();
}

/// The Chromium humanized stream, read as a detector would: inter-key
/// intervals must vary like a human's (no machine-uniform cadence, no
/// zero-ms chords), and the mouse path must not be a straight line.
#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn dogfood_humanized_stream_biometrics() {
    let profiles = tempfile::tempdir().unwrap();
    let factory = ChromiumWorkerFactory::new(BrowserConfig {
        executable: Some(chrome_executable()),
        profiles_dir: profiles.path().to_path_buf(),
        headless: true,
        max_active: 1,
        upload_roots: vec![profiles.path().to_path_buf()],
        downloads_dir: profiles.path().join("downloads"),
        artifacts_dir: profiles.path().join("artifacts"),
        max_artifact_bytes: 8 * 1024 * 1024,
        max_screenshot_dimension: 16_384,
        max_js_result_bytes: 64 * 1024,
        max_js_timeout_ms: 30_000,
    });
    let worker = factory.launch(&SessionId::new()).await.unwrap();
    let page_id = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page_id.clone())
        .await
        .unwrap();
    worker_pool::navigation_or_default(worker.navigation()).navigate(
            &page_id,
            &NavigateCommand {
                url: "data:text/html,<title>Dogfood</title><input id='f' style='position:absolute;left:400px;top:300px;width:200px'><script>window.keys=[];window.moves=[];document.addEventListener('keydown',e=>window.keys.push({k:e.key,t:e.timeStamp}));document.addEventListener('mousemove',e=>window.moves.push({x:e.clientX,y:e.clientY,t:e.timeStamp}));</script>".into(),
                wait_until: WaitUntil::Interactive,
                timeout_ms: 30_000,
            },
        )
        .await
        .unwrap();
    worker_pool::session_settings_or_default(worker.session_settings())
        .set_humanization_enabled(true)
        .await
        .unwrap();
    // Pool several rounds: per-round statistics are small-sample flaky, a
    // detector's cadence check is only meaningful on a pooled stream.
    for value in ["stream", "behavior", "input", "human"] {
        worker_pool::input_or_default(worker.input())
            .type_text(
                &page_id,
                &TypeTextCommand {
                    selector: "#f".into(),
                    target: None,
                    value: value.into(),
                    clear_first: true,
                    expected_url: None,
                },
            )
            .await
            .unwrap();
    }
    worker_pool::input_or_default(worker.input())
        .click(
            &page_id,
            &ClickCommand {
                selector: "#f".into(),
                target: None,
                boundary: false,
                expected_url: None,
                modifiers: Vec::new(),
            },
        )
        .await
        .unwrap();
    let evidence = worker_pool::javascript_or_default(worker.javascript())
        .evaluate_javascript(
            &page_id,
            &EvaluateJavaScriptCommand {
                expression: "JSON.stringify({keys: window.keys, moves: window.moves})".into(),
                timeout_ms: 10_000,
                await_promise: false,
            },
        )
        .await
        .unwrap();
    let probe = evidence
        .iter()
        .find_map(|item| match item {
            Evidence::JavaScriptResult { value, .. } => Some(value.clone()),
            _ => None,
        })
        .expect("probe");
    let probe: serde_json::Value = serde_json::from_str(probe.as_str().unwrap()).unwrap();

    let keys = probe["keys"].as_array().expect("keys");
    // Rounds may legitimately produce bursts (a paste has no keydowns) or
    // typo corrections (extra keydowns); the detector-relevant floor is a
    // pooled stream big enough to measure cadence on.
    assert!(keys.len() >= 12, "too few key events: {keys:?}");
    let intervals: Vec<f64> = keys
        .windows(2)
        .map(|pair| pair[1]["t"].as_f64().unwrap() - pair[0]["t"].as_f64().unwrap())
        .collect();
    eprintln!("inter-key intervals (ms): {intervals:?}");
    assert!(
        intervals.iter().all(|interval| *interval > 10.0),
        "zero/burst intervals look synthetic: {intervals:?}"
    );
    let mean = intervals.iter().sum::<f64>() / intervals.len() as f64;
    let variance = intervals
        .iter()
        .map(|interval| (interval - mean).powi(2))
        .sum::<f64>()
        / intervals.len() as f64;
    assert!(
        variance.sqrt() > mean * 0.15,
        "uniform cadence (mean={mean:.1} sd={:.1}) fails a detector's variance check",
        variance.sqrt()
    );

    let moves = probe["moves"].as_array().expect("moves");
    eprintln!("mouse path: {} points", moves.len());
    assert!(
        moves.len() >= 4,
        "a real approach has curved intermediate points, got {moves:?}"
    );
    // Collinearity over the approach segment: walk back from the final move
    // to the last point away from the target; a straight-line approach has
    // every intermediate point on that segment, a bezier does not.
    let last = &moves[moves.len() - 1];
    let (tx, ty) = (last["x"].as_f64().unwrap(), last["y"].as_f64().unwrap());
    // Landings are clicks ending on the target; the approach is the widest
    // run of off-target moves between two of them (focus clicks have no
    // intermediates, the bezier approach does).
    let landings: Vec<usize> = moves
        .iter()
        .enumerate()
        .filter(|(_, point)| {
            (point["x"].as_f64().unwrap() - tx).abs() <= 1.0
                && (point["y"].as_f64().unwrap() - ty).abs() <= 1.0
        })
        .map(|(index, _)| index)
        .collect();
    let (start, end) = landings
        .windows(2)
        .max_by_key(|pair| pair[1] - pair[0])
        .map(|pair| (pair[0] + 1, pair[1]))
        .filter(|(start, end)| end - start >= 2)
        .expect("an approach segment with intermediates");
    let first = &moves[start];
    let (x1, y1) = (first["x"].as_f64().unwrap(), first["y"].as_f64().unwrap());
    let last = &moves[end];
    let (x2, y2) = (last["x"].as_f64().unwrap(), last["y"].as_f64().unwrap());
    let dx = x2 - x1;
    let dy = y2 - y1;
    let off_line = moves[start + 1..end].iter().any(|point| {
        let px = point["x"].as_f64().unwrap() - x1;
        let py = point["y"].as_f64().unwrap() - y1;
        (dx * py - dy * px).abs() > 1.0
    });
    assert!(off_line, "mouse path is a straight line: {moves:?}");
    worker.close().await.unwrap();
}

fn find_by_role<'a>(
    nodes: &'a [AccessibilityNode],
    roles: &[&str],
) -> Option<&'a AccessibilityNode> {
    for node in nodes {
        if node
            .role
            .as_deref()
            .is_some_and(|role| roles.contains(&role))
        {
            return Some(node);
        }
        if let Some(found) = find_by_role(&node.children, roles) {
            return Some(found);
        }
    }
    None
}

#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn implicit_roles_from_the_dom_collector_match_the_a11y_snapshot() {
    let profiles = tempfile::tempdir().unwrap();
    let factory = ChromiumWorkerFactory::new(BrowserConfig {
        executable: Some(chrome_executable()),
        profiles_dir: profiles.path().to_path_buf(),
        headless: true,
        max_active: 8,
        upload_roots: vec![profiles.path().to_path_buf()],
        downloads_dir: profiles.path().join("downloads"),
        artifacts_dir: profiles.path().join("artifacts"),
        max_artifact_bytes: 8 * 1024 * 1024,
        max_screenshot_dimension: 16_384,
        max_js_result_bytes: 64 * 1024,
        max_js_timeout_ms: 30_000,
    });
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        let worker = factory.launch(&SessionId::new()).await.unwrap();
        let page_id = PageId::new();
        worker_pool::tabs_or_default(worker.tabs())
            .open_page(page_id.clone())
            .await
            .unwrap();
        worker_pool::navigation_or_default(worker.navigation())
            .navigate(
                &page_id,
                &NavigateCommand {
                    url: "data:text/html,<h1>Title</h1><ul><li>One</li></ul>\
                          <img alt='Logo' src='data:,'>\
                          <table><tr><th>H</th><td>C</td></tr></table>"
                        .into(),
                    wait_until: WaitUntil::Interactive,
                    timeout_ms: 10_000,
                },
            )
            .await
            .unwrap();
        let snapshot = worker_pool::observation_or_default(worker.observation())
            .a11y_snapshot(
                &page_id,
                &AccessibilitySnapshotCommand {
                    max_nodes: Some(256),
                    target: None,
                },
            )
            .await
            .unwrap();
        let nodes = snapshot
            .iter()
            .find_map(|item| match item {
                Evidence::AccessibilitySnapshot { nodes, .. } => Some(nodes),
                _ => None,
            })
            .expect("accessibility snapshot evidence");
        for roles in [
            vec!["heading"],
            vec!["listitem"],
            vec!["img", "image"],
            vec!["cell"],
        ] {
            let node = find_by_role(nodes, &roles)
                .unwrap_or_else(|| panic!("no node with role in {roles:?} in {nodes:#?}"));
            let target = TargetSpec {
                role: node.role.clone(),
                accessible_name: node.name.clone(),
                ..TargetSpec::default()
            };
            worker_pool::observation_or_default(worker.observation())
                .inspect(
                    &page_id,
                    &InspectCommand {
                        selector: None,
                        target: Some(target),
                        include_html: false,
                    },
                )
                .await
                .unwrap_or_else(|error| {
                    panic!(
                        "role {roles:?} (emitted {:?}) failed to resolve: {error:?}",
                        node.role
                    )
                });
        }
        worker.close().await.unwrap();
    })
    .await
    .expect("test timed out");
}

#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn a_css_selector_matching_nothing_is_reported_as_no_matching_element() {
    let profiles = tempfile::tempdir().unwrap();
    let factory = ChromiumWorkerFactory::new(BrowserConfig {
        executable: Some(chrome_executable()),
        profiles_dir: profiles.path().to_path_buf(),
        headless: true,
        max_active: 8,
        upload_roots: vec![profiles.path().to_path_buf()],
        downloads_dir: profiles.path().join("downloads"),
        artifacts_dir: profiles.path().join("artifacts"),
        max_artifact_bytes: 8 * 1024 * 1024,
        max_screenshot_dimension: 16_384,
        max_js_result_bytes: 64 * 1024,
        max_js_timeout_ms: 30_000,
    });
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        let worker = factory.launch(&SessionId::new()).await.unwrap();
        let page_id = PageId::new();
        worker_pool::tabs_or_default(worker.tabs())
            .open_page(page_id.clone())
            .await
            .unwrap();
        worker_pool::navigation_or_default(worker.navigation())
            .navigate(
                &page_id,
                &NavigateCommand {
                    url: "data:text/html,<p>fresh page</p>".into(),
                    wait_until: WaitUntil::Interactive,
                    timeout_ms: 10_000,
                },
            )
            .await
            .unwrap();
        let error = worker_pool::observation_or_default(worker.observation())
            .inspect(
                &page_id,
                &InspectCommand {
                    selector: Some("#nope".into()),
                    target: None,
                    include_html: false,
                },
            )
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::TargetNotFound);
        assert!(error.message.contains("no element matches selector"));
        assert!(!error.message.contains("stale"));
        worker.close().await.unwrap();
    })
    .await
    .expect("test timed out");
}

#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn descends_unnamed_srcdoc_iframes_and_resolves_the_stamped_ordinal_hop() {
    let root = tempfile::tempdir().unwrap();
    let factory = ChromiumWorkerFactory::new(BrowserConfig {
        executable: Some(chrome_executable()),
        profiles_dir: root.path().join("profiles"),
        headless: true,
        max_active: 1,
        upload_roots: vec![root.path().to_path_buf()],
        downloads_dir: root.path().join("downloads"),
        artifacts_dir: root.path().join("artifacts"),
        max_artifact_bytes: 8 * 1024 * 1024,
        max_screenshot_dimension: 16_384,
        max_js_result_bytes: 64 * 1024,
        max_js_timeout_ms: 30_000,
    });
    let worker = factory.launch(&SessionId::new()).await.unwrap();
    let page_id = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page_id.clone())
        .await
        .unwrap();
    worker_pool::navigation_or_default(worker.navigation()).navigate(
            &page_id,
            &NavigateCommand {
                url: "data:text/html,<iframe srcdoc='<button>One</button>'></iframe><iframe srcdoc='<button>Two</button>'></iframe>".into(),
                wait_until: WaitUntil::Interactive,
                timeout_ms: 10_000,
            },
        )
        .await
        .unwrap();

    let snapshot = worker_pool::observation_or_default(worker.observation())
        .a11y_snapshot(
            &page_id,
            &AccessibilitySnapshotCommand {
                max_nodes: Some(128),
                target: None,
            },
        )
        .await
        .unwrap();
    let nodes = snapshot
        .iter()
        .find_map(|item| match item {
            Evidence::AccessibilitySnapshot { nodes, .. } => Some(nodes),
            _ => None,
        })
        .expect("accessibility snapshot evidence");

    fn find_iframe_nodes<'a>(nodes: &'a [AccessibilityNode], out: &mut Vec<&'a AccessibilityNode>) {
        for node in nodes {
            if node.role.as_deref() == Some("Iframe") {
                out.push(node);
            }
            find_iframe_nodes(&node.children, out);
        }
    }
    let mut iframe_nodes = Vec::new();
    find_iframe_nodes(nodes, &mut iframe_nodes);
    assert_eq!(iframe_nodes.len(), 2, "both iframes must appear: {nodes:?}");
    for iframe in &iframe_nodes {
        assert!(
            !iframe.children.is_empty(),
            "unnamed iframe must still be descended into: {iframe:?}"
        );
    }

    fn find_button_node<'a>(
        nodes: &'a [AccessibilityNode],
        name: &str,
    ) -> Option<&'a AccessibilityNode> {
        nodes.iter().find_map(|node| {
            (node.role.as_deref() == Some("button") && node.name.as_deref() == Some(name))
                .then_some(node)
                .or_else(|| find_button_node(&node.children, name))
        })
    }

    let two = find_button_node(nodes, "Two").expect("button Two inside the descended iframe");
    let ax_target = two
        .target
        .as_ref()
        .expect("button Two has a command-ready target");
    assert_eq!(ax_target.frame_path.len(), 1);
    assert_eq!(ax_target.frame_path[0].accessible_name, "");
    assert_eq!(ax_target.frame_path[0].ordinal, Some(1));

    // The snapshot's own stamped target, passed back exactly as an agent
    // would (a JSON round trip through `AccessibilityTarget`'s wire shape),
    // must validate and resolve even though the frame hop carries an empty
    // accessibleName.
    let value = serde_json::to_value(ax_target).expect("serialize accessibility target");
    let verbatim_target: TargetSpec =
        serde_json::from_value(value).expect("deserialize accessibility target as TargetSpec");
    worker_pool::input_or_default(worker.input())
        .click(
            &page_id,
            &ClickCommand {
                selector: String::new(),
                target: Some(verbatim_target),
                boundary: false,
                expected_url: None,
                modifiers: Vec::new(),
            },
        )
        .await
        .unwrap();

    // A hand-built target using only role + ordinal (no accessibleName at
    // all) must resolve the same unnamed iframe by identity, not by the
    // name/src heuristic (both iframes have neither).
    let hand_built = TargetSpec {
        role: Some("button".into()),
        accessible_name: Some("Two".into()),
        frame_path: vec![Box::new(TargetSpec {
            role: Some("iframe".into()),
            ordinal: Some(1),
            ..TargetSpec::default()
        })],
        ..TargetSpec::default()
    };
    worker_pool::observation_or_default(worker.observation())
        .inspect(
            &page_id,
            &InspectCommand {
                selector: None,
                target: Some(hand_built),
                include_html: false,
            },
        )
        .await
        .unwrap();

    worker.close().await.unwrap();
}

/// A hung `click_and_wait_for_popup` on one page must not block another
/// page's commands: the worker-wide browser mutex is not held across the
/// click-plus-wait.
#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn a_hung_click_and_wait_for_popup_does_not_block_other_pages() {
    let root = tempfile::tempdir().unwrap();
    let factory = ChromiumWorkerFactory::new(BrowserConfig {
        executable: Some(chrome_executable()),
        profiles_dir: root.path().join("profiles"),
        headless: true,
        max_active: 8,
        upload_roots: vec![root.path().to_path_buf()],
        downloads_dir: root.path().join("downloads"),
        artifacts_dir: root.path().join("artifacts"),
        max_artifact_bytes: 8 * 1024 * 1024,
        max_screenshot_dimension: 16_384,
        max_js_result_bytes: 64 * 1024,
        max_js_timeout_ms: 30_000,
    });
    let worker = factory.launch(&SessionId::new()).await.unwrap();

    let page_a = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page_a.clone())
        .await
        .unwrap();
    worker_pool::navigation_or_default(worker.navigation())
        .navigate(
            &page_a,
            &NavigateCommand {
                url: "data:text/html,<button id='continue' type='button'>Continue</button>".into(),
                wait_until: WaitUntil::Interactive,
                timeout_ms: 10_000,
            },
        )
        .await
        .unwrap();

    let opened = worker_pool::tabs_or_default(worker.tabs())
        .open_page_command(&OpenPageCommand {
            url: Some("data:text/html,<title>Page B</title><button id='b'>B</button>".into()),
        })
        .await
        .unwrap();
    let page_b = match &opened[0] {
        types::Evidence::Page { page_id, .. } => page_id.clone(),
        other => panic!("unexpected evidence: {other:?}"),
    };

    // `#continue` never opens a popup, so this waits out the full timeout.
    let popup_worker = worker.clone();
    let popup_page = page_a.clone();
    let popup_task = tokio::spawn(async move {
        worker_pool::events_or_default(popup_worker.events())
            .click_and_wait_for_popup(
                &popup_page,
                &ClickAndWaitForPopupCommand {
                    selector: "#continue".into(),
                    target: None,
                    timeout_ms: 6_000,
                },
            )
            .await
    });

    // Give the click a head start so it is inside its wait loop, then prove
    // page B is not blocked behind page A's still-pending popup wait. The
    // probe resolves a target, the path that takes the worker-wide browser
    // mutex; a whole-page inspect never does and would pass either way.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let started = std::time::Instant::now();
    worker_pool::observation_or_default(worker.observation())
        .inspect(
            &page_b,
            &InspectCommand {
                selector: None,
                target: Some(TargetSpec {
                    css: Some("#b".into()),
                    ..Default::default()
                }),
                include_html: false,
            },
        )
        .await
        .unwrap();
    let elapsed = started.elapsed();
    assert!(
        elapsed < std::time::Duration::from_secs(1),
        "inspect on page B took {elapsed:?} while page A's click_and_wait_for_popup was in \
         flight; the worker-wide browser mutex is still blocking other pages"
    );

    let popup_result = popup_task.await.unwrap();
    let error = popup_result.expect_err("no popup ever opens for #continue");
    assert_eq!(error.code, types::ErrorCode::DeadlineExceeded);

    worker.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn open_page_and_popup_settle_before_returning_evidence() {
    let server = test_site::FixtureSite::spawn(vec![
        (
            "/opener",
            test_site::Route::Html(
                r#"<!doctype html><title>Opener</title>
                <button id="open-redirect" type="button">Open Redirect</button>
                <button id="open-self-close" type="button">Open Self Close</button>
                <script>
                  document.getElementById("open-redirect").addEventListener("click", () => {
                    window.open("/popup-start", "_blank");
                  });
                  document.getElementById("open-self-close").addEventListener("click", () => {
                    window.open("/popup-close", "_blank");
                  });
                </script>"#
                    .into(),
            ),
        ),
        (
            "/popup-start",
            test_site::Route::Html(
                r#"<!doctype html><title>Redirecting</title>
                <script>setTimeout(() => location.replace("/popup-final"), 120);</script>"#
                    .into(),
            ),
        ),
        (
            "/popup-final",
            test_site::Route::Html(
                r#"<!doctype html><title>Popup Final</title><main>Ready</main>"#.into(),
            ),
        ),
        (
            "/popup-close",
            test_site::Route::Html(
                r#"<!doctype html><title>Closing</title><script>setTimeout(() => window.close(), 150);</script>"#.into(),
            ),
        ),
    ])
    .await;

    let root = tempfile::tempdir().unwrap();
    let factory = ChromiumWorkerFactory::new(BrowserConfig {
        executable: Some(chrome_executable()),
        profiles_dir: root.path().join("profiles"),
        headless: true,
        max_active: 1,
        upload_roots: vec![root.path().to_path_buf()],
        downloads_dir: root.path().join("downloads"),
        artifacts_dir: root.path().join("artifacts"),
        max_artifact_bytes: 8 * 1024 * 1024,
        max_screenshot_dimension: 16_384,
        max_js_result_bytes: 64 * 1024,
        max_js_timeout_ms: 30_000,
    });
    let worker = factory.launch(&SessionId::new()).await.unwrap();
    worker_pool::session_settings_or_default(worker.session_settings())
        .set_fingerprint_enabled(false)
        .await
        .unwrap();

    // open_page_command with URL settles redirects before returning.
    let opened = worker_pool::tabs_or_default(worker.tabs())
        .open_page_command(&OpenPageCommand {
            url: Some(server.url("/popup-start")),
        })
        .await
        .unwrap();
    match &opened[0] {
        Evidence::Page { url, title, .. } => {
            assert!(
                url.ends_with("/popup-final"),
                "open_page_command did not settle redirect: {url}"
            );
            assert_eq!(title, "Popup Final");
        }
        other => panic!("unexpected evidence: {other:?}"),
    }

    // click_and_wait_for_popup settles a redirecting popup.
    let opener = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(opener.clone())
        .await
        .unwrap();
    worker_pool::navigation_or_default(worker.navigation())
        .navigate(
            &opener,
            &NavigateCommand {
                url: server.url("/opener"),
                wait_until: WaitUntil::Interactive,
                timeout_ms: 10_000,
            },
        )
        .await
        .unwrap();

    let popup = worker_pool::events_or_default(worker.events())
        .click_and_wait_for_popup(
            &opener,
            &ClickAndWaitForPopupCommand {
                selector: "#open-redirect".into(),
                target: None,
                timeout_ms: 10_000,
            },
        )
        .await
        .unwrap();
    match &popup[0] {
        Evidence::Popup { url, title, .. } => {
            assert!(
                url.ends_with("/popup-final"),
                "click_and_wait_for_popup did not settle redirect: {url}"
            );
            assert_eq!(title, "Popup Final");
        }
        other => panic!("unexpected evidence: {other:?}"),
    }

    // A self-closing popup finishes promptly without hanging until the 5s settle cap.
    let started = std::time::Instant::now();
    let self_close = worker_pool::events_or_default(worker.events())
        .click_and_wait_for_popup(
            &opener,
            &ClickAndWaitForPopupCommand {
                selector: "#open-self-close".into(),
                target: None,
                timeout_ms: 10_000,
            },
        )
        .await
        .unwrap();
    assert!(matches!(self_close[0], Evidence::PopupClosed { .. }));
    assert!(
        started.elapsed() < std::time::Duration::from_secs(3),
        "self-closing popup stalled settle: {:?}",
        started.elapsed()
    );

    worker.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn navigation_settle_ignores_repeated_text_content_churn() {
    let root = tempfile::tempdir().unwrap();
    let factory = ChromiumWorkerFactory::new(BrowserConfig {
        executable: Some(chrome_executable()),
        profiles_dir: root.path().join("profiles"),
        headless: true,
        max_active: 1,
        upload_roots: vec![root.path().to_path_buf()],
        downloads_dir: root.path().join("downloads"),
        artifacts_dir: root.path().join("artifacts"),
        max_artifact_bytes: 8 * 1024 * 1024,
        max_screenshot_dimension: 16_384,
        max_js_result_bytes: 64 * 1024,
        max_js_timeout_ms: 30_000,
    });
    let worker = factory.launch(&SessionId::new()).await.unwrap();
    let page = PageId::new();
    worker_pool::tabs_or_default(worker.tabs())
        .open_page(page.clone())
        .await
        .unwrap();

    // Updating el.textContent every 30ms replaces the child Text node via childList
    // on every tick. Because repeated text-only mutations are deduplicated during
    // navigation settle, this must settle well under the 5s NAVIGATION_SETTLE_CAP.
    let server = test_site::FixtureSite::spawn(vec![(
        "/clock",
        test_site::Route::Html(
            r#"<!doctype html><title>Clock</title><span id="clock">0</span>
            <script>
              let n = 0;
              const el = document.getElementById("clock");
              setInterval(() => { el.textContent = String(++n); }, 30);
            </script>"#
                .into(),
        ),
    )])
    .await;
    let started = std::time::Instant::now();
    let evidence = worker_pool::navigation_or_default(worker.navigation())
        .navigate(
            &page,
            &NavigateCommand {
                url: server.url("/clock"),
                wait_until: WaitUntil::Interactive,
                timeout_ms: 10_000,
            },
        )
        .await
        .unwrap();
    let elapsed = started.elapsed();
    assert!(matches!(evidence[0], Evidence::Navigation { .. }));
    assert!(
        elapsed < std::time::Duration::from_secs(2),
        "repeated textContent churn prevented settle (took {elapsed:?})"
    );

    worker.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn navigation_settle_preserves_title_and_late_content_updates() {
    let root = tempfile::tempdir().unwrap();
    let (worker, page) = text_fixture(root.path(), "").await;
    let settle = worker_pool::navigation_settle::navigation_settle_expression(
        2_000,
        "data:text/html,",
        false,
    );
    // Start each sequence and its probe in the same browser task so delays
    // are relative to the quiet window, independent of navigation latency.
    for (script, expected_title) in [
        (
            r#"document.title = '100';
            setTimeout(() => { document.title = '101'; }, 50);
            setTimeout(() => { document.title = '102'; }, 200);
            setTimeout(() => { document.title = '103'; }, 425);"#,
            "103",
        ),
        (
            r#"document.title = 'Starting';
            const status = document.createElement('span');
            status.textContent = '0';
            document.body.append(status);
            setTimeout(() => { status.textContent = '1'; }, 50);
            setTimeout(() => { document.body.append(document.createElement('h1')); }, 100);
            setTimeout(() => { status.textContent = 'Loading results'; }, 350);
            setTimeout(() => { document.title = 'Results'; }, 500);"#,
            "Results",
        ),
    ] {
        let evidence = worker_pool::javascript_or_default(worker.javascript())
            .evaluate_javascript(
                &page,
                &EvaluateJavaScriptCommand {
                    expression: format!("(() => {{ {script}\nreturn {settle}; }})()"),
                    timeout_ms: 5_000,
                    await_promise: true,
                },
            )
            .await
            .unwrap();
        let [Evidence::JavaScriptResult { value, .. }] = evidence.as_slice() else {
            panic!("expected the settle result, got {evidence:?}");
        };
        let result =
            worker_pool::navigation_settle::parse_settled(value.as_str().unwrap()).unwrap();
        assert!(result.quiet);
        assert_eq!(result.page.1, expected_title);
    }
    worker.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn disposable_profile_removed_on_close_and_preserved_on_terminate() {
    let root = tempfile::tempdir().unwrap();
    let profiles_dir = root.path().join("profiles");
    let factory = ChromiumWorkerFactory::new(BrowserConfig {
        executable: Some(chrome_executable()),
        profiles_dir: profiles_dir.clone(),
        headless: true,
        max_active: 2,
        upload_roots: vec![root.path().to_path_buf()],
        downloads_dir: root.path().join("downloads"),
        artifacts_dir: root.path().join("artifacts"),
        max_artifact_bytes: 8 * 1024 * 1024,
        max_screenshot_dimension: 16_384,
        max_js_result_bytes: 64 * 1024,
        max_js_timeout_ms: 30_000,
    });

    // terminate() preserves the disposable profile directory for crash recovery.
    let term_session = SessionId::new();
    let term_worker = factory.launch(&term_session).await.unwrap();
    let term_profile = profiles_dir.join(term_session.0.to_string());
    assert!(term_profile.exists());
    term_worker.terminate().await.unwrap();
    assert!(
        term_profile.exists(),
        "terminate() must preserve disposable profile dir"
    );
    factory.finalize_session(&term_session).await.unwrap();
    assert!(
        !term_profile.exists(),
        "final session disposal must reclaim the retained profile"
    );

    // close() reclaims the disposable profile directory.
    let close_session = SessionId::new();
    let close_worker = factory.launch(&close_session).await.unwrap();
    let close_profile = profiles_dir.join(close_session.0.to_string());
    assert!(close_profile.exists());
    close_worker.close().await.unwrap();
    assert!(
        !close_profile.exists(),
        "close() must reclaim disposable profile dir"
    );
}

#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn cancelled_open_during_navigation_closes_target() {
    let root = tempfile::tempdir().unwrap();
    let factory = ChromiumWorkerFactory::new(BrowserConfig {
        executable: Some(chrome_executable()),
        profiles_dir: root.path().join("profiles"),
        downloads_dir: root.path().join("downloads"),
        artifacts_dir: root.path().join("artifacts"),
        headless: true,
        ..Default::default()
    });
    let worker = factory.launch(&SessionId::new()).await.unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let opening = {
        let worker = worker.clone();
        tokio::spawn(async move {
            worker_pool::tabs_or_default(worker.tabs())
                .open_page_command(&OpenPageCommand {
                    url: Some(format!("http://{address}/")),
                })
                .await
        })
    };
    let (_connection, _) =
        tokio::time::timeout(std::time::Duration::from_secs(10), listener.accept())
            .await
            .unwrap()
            .unwrap();
    opening.abort();
    let _ = opening.await;
    let tabs = worker_pool::tabs_or_default(worker.tabs());
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let listed = tabs.list_pages(&ListPagesCommand).await.unwrap();
            if matches!(&listed[0], Evidence::Pages { pages } if pages.is_empty()) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("cancelled page should be closed");
    worker.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn concurrent_discovery_and_close_do_not_duplicate_or_readopt_target() {
    let root = tempfile::tempdir().unwrap();
    let factory = ChromiumWorkerFactory::new(BrowserConfig {
        executable: Some(chrome_executable()),
        profiles_dir: root.path().join("profiles"),
        downloads_dir: root.path().join("downloads"),
        artifacts_dir: root.path().join("artifacts"),
        headless: true,
        ..Default::default()
    });
    let worker = factory.launch(&SessionId::new()).await.unwrap();
    let tabs = worker_pool::tabs_or_default(worker.tabs());
    let opened = tabs
        .open_page_command(&OpenPageCommand { url: None })
        .await
        .unwrap();
    let id = match &opened[0] {
        Evidence::Page { page_id, .. } => page_id.clone(),
        other => panic!("unexpected: {other:?}"),
    };
    let (a, b) = tokio::join!(
        tabs.list_pages(&ListPagesCommand),
        tabs.list_pages(&ListPagesCommand)
    );
    for listed in [a.unwrap(), b.unwrap()] {
        assert!(
            matches!(&listed[0], Evidence::Pages { pages } if pages.len() == 1 && pages[0].page_id == id)
        );
    }
    let close = ClosePageCommand {
        page_id: id.clone(),
    };
    let (closed, listed) = tokio::join!(
        tabs.close_page_command(&close),
        tabs.list_pages(&ListPagesCommand)
    );
    closed.unwrap();
    let listed = listed.unwrap();
    assert!(
        matches!(&listed[0], Evidence::Pages { pages } if pages.len() <= 1 && pages.iter().all(|p| p.page_id == id))
    );
    for _ in 0..3 {
        let listed = tabs.list_pages(&ListPagesCommand).await.unwrap();
        assert!(matches!(&listed[0], Evidence::Pages { pages } if pages.is_empty()));
    }
    worker.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn concurrent_popup_discovery_shares_one_page_identity() {
    let root = tempfile::tempdir().unwrap();
    let factory = ChromiumWorkerFactory::new(BrowserConfig {
        executable: Some(chrome_executable()),
        profiles_dir: root.path().join("profiles"),
        downloads_dir: root.path().join("downloads"),
        artifacts_dir: root.path().join("artifacts"),
        headless: true,
        ..Default::default()
    })
    .with_fingerprint(fingerprinting::FingerprintConfig::default().with_locale("de_DE"));
    let worker = factory.launch(&SessionId::new()).await.unwrap();
    let tabs = worker_pool::tabs_or_default(worker.tabs());
    let opened = tabs
        .open_page_command(&OpenPageCommand { url: None })
        .await
        .unwrap();
    let opener = match &opened[0] {
        Evidence::Page { page_id, .. } => page_id.clone(),
        other => panic!("unexpected: {other:?}"),
    };
    let locale_before = worker_pool::javascript_or_default(worker.javascript())
        .evaluate_javascript(
            &opener,
            &EvaluateJavaScriptCommand {
                expression: "(() => { const child = window.open('about:blank#discovery', '_blank'); return [Intl.NumberFormat().resolvedOptions().locale, child.Intl.NumberFormat().resolvedOptions().locale]; })()".into(),
                timeout_ms: 5_000,
                await_promise: false,
            },
        )
        .await
        .unwrap();
    assert!(
        matches!(&locale_before[0], Evidence::JavaScriptResult { value, .. } if value == &serde_json::json!(["de-DE", "de-DE"])),
        "unexpected locales: {locale_before:?}"
    );
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let (a, b) = tokio::join!(
        tabs.list_pages(&ListPagesCommand),
        tabs.list_pages(&ListPagesCommand)
    );
    let popup = |listed: Vec<Evidence>| match &listed[0] {
        Evidence::Pages { pages } => {
            let ids = pages
                .iter()
                .filter(|p| p.url.contains("#discovery"))
                .map(|p| p.page_id.clone())
                .collect::<Vec<_>>();
            assert_eq!(ids.len(), 1);
            ids[0].clone()
        }
        other => panic!("unexpected: {other:?}"),
    };
    let popup_id = popup(a.unwrap());
    assert_eq!(popup_id, popup(b.unwrap()));
    let read_locale = |page: PageId| {
        let worker = worker.clone();
        async move {
            worker_pool::javascript_or_default(worker.javascript())
                .evaluate_javascript(
                    &page,
                    &EvaluateJavaScriptCommand {
                        expression: "Intl.NumberFormat().resolvedOptions().locale".into(),
                        timeout_ms: 5_000,
                        await_promise: false,
                    },
                )
                .await
                .unwrap()
        }
    };
    let popup_locale = read_locale(popup_id.clone()).await;
    assert!(
        matches!(&popup_locale[0], Evidence::JavaScriptResult { value, .. } if value == "de-DE"),
        "unexpected popup locale: {popup_locale:?}"
    );
    tabs.close_page_command(&ClosePageCommand { page_id: opener })
        .await
        .unwrap();
    let after_close = read_locale(popup_id).await;
    assert!(
        matches!(&after_close[0], Evidence::JavaScriptResult { value, .. } if value == "de-DE"),
        "unexpected popup locale after opener close: {after_close:?}"
    );
    worker.close().await.unwrap();
}

fn headed_config(root: &std::path::Path) -> BrowserConfig {
    BrowserConfig {
        executable: Some(chrome_executable()),
        profiles_dir: root.join("profiles"),
        headless: false,
        max_active: 1,
        upload_roots: vec![root.to_path_buf()],
        downloads_dir: root.join("downloads"),
        artifacts_dir: root.join("artifacts"),
        max_artifact_bytes: 8 * 1024 * 1024,
        max_screenshot_dimension: 16_384,
        max_js_result_bytes: 64 * 1024,
        max_js_timeout_ms: 30_000,
    }
}

#[tokio::test]
#[ignore = "requires installed Chrome or Chromium"]
async fn headless_session_launches_windowless_on_a_headed_runtime() {
    let root = tempfile::tempdir().unwrap();
    let factory = ChromiumWorkerFactory::new(headed_config(root.path()));
    let session = SessionId::new();
    factory.require_headless(&session).await.unwrap();
    let worker = factory.launch(&session).await.unwrap();
    let needle = format!(
        "--user-data-dir={}",
        root.path()
            .join("profiles")
            .join(session.0.to_string())
            .display()
    );
    let listed = std::process::Command::new("ps")
        .args(["-A", "-ww", "-o", "command="])
        .output()
        .unwrap();
    let main: Vec<String> = String::from_utf8_lossy(&listed.stdout)
        .lines()
        .filter(|line| line.contains(&needle) && !line.contains("--type="))
        .map(str::to_owned)
        .collect();
    worker.terminate().await.unwrap();
    factory.finalize_session(&session).await.unwrap();
    assert_eq!(
        main.len(),
        1,
        "one browser process for the session: {main:?}"
    );
    assert!(
        main[0].contains("--headless"),
        "the session's browser runs windowless: {}",
        main[0]
    );
}

#[tokio::test]
async fn headless_session_is_refused_on_a_visible_durable_profile() {
    let root = tempfile::tempdir().unwrap();
    let factory = ChromiumWorkerFactory::new(headed_config(root.path()))
        .with_durable_profile_dir(root.path().join("signed-in"));
    let error = factory
        .require_headless(&SessionId::new())
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::PolicyDenied, "{}", error.message);
}
