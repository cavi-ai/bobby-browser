use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use network_engine::state::{HttpCookie, HttpCookiePartitionKey, HttpStateSnapshot};
use network_engine::{
    DirectHttpExecutor, HttpDownload, HttpMeta, NetworkPolicy, ResponseStateDelta,
};
use test_site::spawn;
use types::DownloadUrlCommand;

fn snapshot(url: String) -> HttpStateSnapshot {
    HttpStateSnapshot {
        version: 7,
        current_url: url,
        cookies: Vec::new(),
        cache_validators: BTreeMap::new(),
        user_agent: "fixture-agent secret-token".into(),
        language: "en-US".into(),
    }
}

fn policy() -> NetworkPolicy {
    NetworkPolicy {
        allow_loopback: true,
        max_download_bytes: 64,
        ..NetworkPolicy::default()
    }
}

/// Policy and limit for fetching fixture pages through the download transfer.
fn wide() -> NetworkPolicy {
    NetworkPolicy {
        max_download_bytes: 1024,
        ..policy()
    }
}

fn get(url: String) -> DownloadUrlCommand {
    DownloadUrlCommand {
        url,
        expected_content_type: None,
        max_bytes: 1024,
        save_as: None,
    }
}

fn downloaded(download: HttpDownload) -> (String, ResponseStateDelta, HttpMeta) {
    (
        String::from_utf8(download.bytes).expect("utf-8 body"),
        download.state,
        download.meta,
    )
}

fn expect_error(result: Result<HttpDownload, types::CommandError>) -> types::CommandError {
    match result {
        Ok(_) => panic!("expected error"),
        Err(error) => error,
    }
}

#[tokio::test]
async fn download_limit_rejection_names_the_configured_maximum_as_invalid_input() {
    let command = DownloadUrlCommand {
        url: "https://example.test/report.bin".into(),
        expected_content_type: None,
        max_bytes: 65,
        save_as: None,
    };

    let error = expect_error(
        DirectHttpExecutor::new(policy())
            .download(&snapshot("https://example.test/".into()), &command)
            .await,
    );

    assert_eq!(error.code, types::ErrorCode::InvalidRequest);
    assert_eq!(
        error.message,
        "maxBytes must be between 1 and 64 for this runtime"
    );
}

#[tokio::test]
async fn download_reports_response_cookie_state() {
    let site = spawn().await;
    let (body, state, meta) = downloaded(
        DirectHttpExecutor::new(wide())
            .download(
                &snapshot(site.base_url()),
                &get(format!("{}/static", site.base_url())),
            )
            .await
            .expect("download"),
    );
    assert!(body.contains("café fixture"));
    assert_eq!(meta.redirect_chain.len(), 1);
    assert!(!state.cookies.is_empty());
    assert_eq!(state.cookies[0].source_scheme.as_deref(), Some("NonSecure"));
}

#[tokio::test]
async fn follows_redirects_and_decodes_compression() {
    let site = spawn().await;
    for route in ["redirect-static", "gzip", "brotli"] {
        let (body, state, meta) = downloaded(
            DirectHttpExecutor::new(wide())
                .download(
                    &snapshot(site.base_url()),
                    &get(format!("{}/{route}", site.base_url())),
                )
                .await
                .expect("download"),
        );
        let expected = if route == "redirect-static" {
            "café fixture"
        } else {
            "compressed fixture"
        };
        assert!(body.contains(expected), "{route}: {body}");
        if route == "redirect-static" {
            assert_eq!(meta.redirect_chain.len(), 2);
            assert_eq!(meta.final_url, format!("{}/static", site.base_url()));
            assert_eq!(
                state
                    .cache_validators
                    .get(&meta.final_url)
                    .map(String::as_str),
                Some("\"fixture-v1\"")
            );
        }
    }
}

#[tokio::test]
async fn downloads_with_metadata_hash_and_exact_bound() {
    let site = spawn().await;
    let command = DownloadUrlCommand {
        url: format!("{}/download", site.base_url()),
        expected_content_type: Some("application/octet-stream".into()),
        max_bytes: 20,
        save_as: None,
    };
    let candidate = DirectHttpExecutor::new(policy())
        .download(&snapshot(site.base_url()), &command)
        .await
        .expect("download");
    assert_eq!(candidate.bytes, b"workflow-download-v1");
    assert_eq!(candidate.filename, "workflow-fixture.bin");
    assert_eq!(candidate.media_type, "application/octet-stream");
    assert_eq!(candidate.meta.bytes, 20);
    assert_eq!(
        candidate.meta.sha256,
        "c0613f7c18f7f41e5720bb3d95b6f6411e8a8b2f3b08d1ad011760069f3949ed"
    );
}

#[tokio::test]
async fn download_without_content_disposition_uses_the_final_url_for_its_filename() {
    let site = spawn().await;
    let candidate = DirectHttpExecutor::new(NetworkPolicy {
        max_download_bytes: 1024,
        ..policy()
    })
    .download(
        &snapshot(site.base_url()),
        &DownloadUrlCommand {
            url: format!("{}/redirect-static", site.base_url()),
            expected_content_type: Some("text/html".into()),
            max_bytes: 1024,
            save_as: None,
        },
    )
    .await
    .expect("redirect download");
    let HttpDownload { filename, meta, .. } = candidate;
    assert_eq!(filename, "static");
    assert_eq!(meta.final_url, format!("{}/static", site.base_url()));
}

#[tokio::test]
async fn enforces_shared_peak_concurrency() {
    let site = spawn().await;
    let executor = Arc::new(DirectHttpExecutor::new(NetworkPolicy {
        max_concurrent_requests: 1,
        allow_loopback: true,
        request_timeout_ms: 1_000,
        ..wide()
    }));
    let started = Instant::now();
    let fetch = |executor: Arc<DirectHttpExecutor>| {
        let state = snapshot(site.base_url());
        let command = get(format!("{}/slow", site.base_url()));
        tokio::spawn(async move { executor.download(&state, &command).await })
    };
    let a = fetch(executor.clone());
    let b = fetch(executor.clone());
    a.await.unwrap().unwrap();
    b.await.unwrap().unwrap();
    assert_eq!(site.peak_requests(), 1);
    assert!(started.elapsed() >= Duration::from_millis(180));
}

#[tokio::test]
async fn uses_one_end_to_end_redirect_deadline() {
    let site = spawn().await;
    let error = DirectHttpExecutor::new(NetworkPolicy {
        allow_loopback: true,
        request_timeout_ms: 70,
        ..wide()
    })
    .download(
        &snapshot(site.base_url()),
        &get(format!("{}/slow-redirect", site.base_url())),
    )
    .await;
    let error = expect_error(error);
    assert_eq!(error.code, types::ErrorCode::DeadlineExceeded);
}

#[tokio::test]
async fn sanitizes_download_filenames_and_parses_filename_star() {
    let site = spawn().await;
    for (route, expected) in [
        ("download-traversal", "download.bin"),
        ("download-control", "download.bin"),
        ("download-star", "café.txt"),
    ] {
        let command = DownloadUrlCommand {
            url: format!("{}/{route}", site.base_url()),
            expected_content_type: None,
            max_bytes: 64,
            save_as: None,
        };
        let candidate = DirectHttpExecutor::new(policy())
            .download(&snapshot(site.base_url()), &command)
            .await
            .unwrap();
        let HttpDownload { filename, .. } = candidate;
        assert_eq!(filename, expected, "{route}");
    }
}

#[tokio::test]
async fn rejects_exact_download_header_redirect_and_compressed_limits() {
    let site = spawn().await;
    let command = DownloadUrlCommand {
        url: format!("{}/download", site.base_url()),
        expected_content_type: None,
        max_bytes: 19,
        save_as: None,
    };
    assert_eq!(
        expect_error(
            DirectHttpExecutor::new(policy())
                .download(&snapshot(site.base_url()), &command)
                .await
        )
        .code,
        types::ErrorCode::HttpResponseTooLarge
    );
    let header_error = expect_error(
        DirectHttpExecutor::new(NetworkPolicy {
            allow_loopback: true,
            max_header_bytes: 8,
            ..wide()
        })
        .download(
            &snapshot(site.base_url()),
            &get(format!("{}/static", site.base_url())),
        )
        .await,
    );
    assert_eq!(header_error.code, types::ErrorCode::HttpResponseTooLarge);
    let redirect_error = expect_error(
        DirectHttpExecutor::new(NetworkPolicy {
            allow_loopback: true,
            max_redirects: 0,
            ..wide()
        })
        .download(
            &snapshot(site.base_url()),
            &get(format!("{}/redirect-static", site.base_url())),
        )
        .await,
    );
    assert_eq!(redirect_error.code, types::ErrorCode::HttpTransferFailed);
    let bomb_error = expect_error(
        DirectHttpExecutor::new(wide())
            .download(
                &snapshot(site.base_url()),
                &DownloadUrlCommand {
                    max_bytes: 100,
                    ..get(format!("{}/gzip-bomb", site.base_url()))
                },
            )
            .await,
    );
    assert_eq!(bomb_error.code, types::ErrorCode::HttpResponseTooLarge);
}

#[tokio::test]
async fn applies_cookie_replacement_and_filters_unsafe_scope() {
    let site = spawn().await;
    let (body, state, _) = downloaded(
        DirectHttpExecutor::new(wide())
            .download(
                &snapshot(site.base_url()),
                &get(format!("{}/cookie-start", site.base_url())),
            )
            .await
            .unwrap(),
    );
    assert!(body.contains(">session=new<"), "{body}");
    assert_eq!(state.cookies.len(), 1);
    assert_eq!(state.cookies[0].value, "new");

    let mut scoped = snapshot(site.base_url());
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    scoped.cookies = vec![
        test_cookie("host", "secret", "localhost", true, false, None),
        test_cookie("secure", "secret", "127.0.0.1", true, true, None),
        test_cookie(
            "expired",
            "secret",
            "127.0.0.1",
            true,
            false,
            Some(now - 1.0),
        ),
        HttpCookie {
            partition_key: Some(HttpCookiePartitionKey {
                top_level_site: "https://elsewhere.example".into(),
                has_cross_site_ancestor: false,
            }),
            ..test_cookie("partitioned", "secret", "127.0.0.1", true, false, None)
        },
    ];
    let (body, _, _) = downloaded(
        DirectHttpExecutor::new(wide())
            .download(&scoped, &get(format!("{}/cookie-echo", site.base_url())))
            .await
            .unwrap(),
    );
    assert!(body.contains(">none<"), "{body}");
}

fn test_cookie(
    name: &str,
    value: &str,
    domain: &str,
    host_only: bool,
    secure: bool,
    expires_unix: Option<f64>,
) -> HttpCookie {
    HttpCookie {
        name: name.into(),
        value: value.into(),
        domain: domain.into(),
        host_only,
        path: "/".into(),
        secure,
        http_only: false,
        same_site: None,
        expires_unix,
        priority: None,
        source_scheme: None,
        source_port: None,
        partition_key: None,
    }
}

#[tokio::test]
async fn rejects_decoded_body_over_exact_limit() {
    let site = spawn().await;
    let error = match DirectHttpExecutor::new(wide())
        .download(
            &snapshot(site.base_url()),
            &DownloadUrlCommand {
                max_bytes: 15,
                ..get(format!("{}/oversized", site.base_url()))
            },
        )
        .await
    {
        Ok(_) => panic!("oversized response was accepted"),
        Err(error) => error,
    };
    assert_eq!(error.code, types::ErrorCode::HttpResponseTooLarge);
    assert!(!error.message.contains("secret-token"));
}

#[tokio::test]
async fn denies_private_redirect_destination_before_following_it() {
    let site = spawn().await;
    let error = match DirectHttpExecutor::new(wide())
        .download(
            &snapshot(site.base_url()),
            &get(format!("{}/redirect-private", site.base_url())),
        )
        .await
    {
        Ok(_) => panic!("private redirect was accepted"),
        Err(error) => error,
    };
    assert_eq!(error.code, types::ErrorCode::NetworkPolicyDenied);
}

#[tokio::test]
async fn unexpected_content_type_is_unproven() {
    let site = spawn().await;
    let result = DirectHttpExecutor::new(wide())
        .download(
            &snapshot(site.base_url()),
            &DownloadUrlCommand {
                expected_content_type: Some("application/pdf".into()),
                ..get(format!("{}/misleading", site.base_url()))
            },
        )
        .await;
    assert_eq!(
        expect_error(result).code,
        types::ErrorCode::HttpEquivalenceUnproven
    );
}

#[tokio::test]
async fn interrupted_transfer_is_rejected_without_leaking_request_headers() {
    let site = spawn().await;
    let error = match DirectHttpExecutor::new(wide())
        .download(
            &snapshot(site.base_url()),
            &get(format!("{}/interrupted", site.base_url())),
        )
        .await
    {
        Ok(_) => panic!("interrupted transfer was accepted"),
        Err(error) => error,
    };
    assert_eq!(error.code, types::ErrorCode::HttpTransferFailed);
    assert!(!error.message.contains("secret-token"));
}

#[tokio::test]
async fn rejects_all_response_domain_cookies_before_redirect_forwarding() {
    let site = spawn().await;
    for route in ["cookie-domain-public", "cookie-domain-super"] {
        let result = DirectHttpExecutor::new(wide())
            .download(
                &snapshot(site.base_url()),
                &get(format!("{}/{route}", site.base_url())),
            )
            .await;
        assert_eq!(
            expect_error(result).code,
            types::ErrorCode::HttpEquivalenceUnproven,
            "{route}"
        );
    }
}

#[tokio::test]
async fn canonical_cookie_identity_replaces_across_host_only_transition() {
    let site = spawn().await;
    let mut state = snapshot(site.base_url());
    state.cookies = vec![
        test_cookie("identity", "old", "127.0.0.1", true, false, None),
        test_cookie("identity", "new", "127.0.0.1", false, false, None),
    ];
    let (body, _, _) = downloaded(
        DirectHttpExecutor::new(wide())
            .download(&state, &get(format!("{}/cookie-echo", site.base_url())))
            .await
            .unwrap(),
    );
    assert!(body.contains(">identity=new<"), "{body}");
}

#[tokio::test]
async fn rejects_nonportable_download_device_and_drive_names() {
    let site = spawn().await;
    for route in [
        "download-colon",
        "download-con",
        "download-lpt",
        "download-trailing",
    ] {
        let command = DownloadUrlCommand {
            url: format!("{}/{route}", site.base_url()),
            expected_content_type: None,
            max_bytes: 64,
            save_as: None,
        };
        let candidate = DirectHttpExecutor::new(policy())
            .download(&snapshot(site.base_url()), &command)
            .await
            .unwrap();
        let HttpDownload { filename, .. } = candidate;
        assert_eq!(filename, "download.bin", "{route}");
    }
}
