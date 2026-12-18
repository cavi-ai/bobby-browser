use network_engine::{EligibilityDecision, EligibilityPolicy, NetworkPolicy};
use types::{
    CaptureScreenshotCommand, ClickAndWaitForDownloadCommand, DownloadUrlCommand, ExecutionReason,
    InspectCommand, PrimitiveCommand, ScreenshotMode, TargetSpec,
};

fn policy() -> EligibilityPolicy {
    EligibilityPolicy::new(NetworkPolicy {
        max_download_bytes: 2 * 1_048_576,
        ..NetworkPolicy::default()
    })
}

fn download(url: &str, max_bytes: u64) -> PrimitiveCommand {
    PrimitiveCommand::DownloadUrl(DownloadUrlCommand {
        url: url.into(),
        expected_content_type: Some("application/octet-stream".into()),
        max_bytes,
        save_as: None,
    })
}

fn assert_direct(command: PrimitiveCommand) {
    assert!(matches!(
        policy().classify(&command),
        EligibilityDecision::DirectHttp(_)
    ));
}

fn assert_browser(command: PrimitiveCommand, expected: ExecutionReason) {
    assert!(matches!(
        policy().classify(&command),
        EligibilityDecision::Browser(reason) if reason == expected
    ));
}

fn assert_denied(command: PrimitiveCommand) {
    assert!(matches!(
        policy().classify(&command),
        EligibilityDecision::Denied(_)
    ));
}

#[test]
fn classifies_the_required_command_matrix() {
    for inspect in [
        InspectCommand::default(),
        InspectCommand {
            selector: Some("#report".into()),
            target: None,
            include_html: true,
        },
        InspectCommand {
            target: Some(TargetSpec {
                role: Some("heading".into()),
                ..TargetSpec::default()
            }),
            ..InspectCommand::default()
        },
    ] {
        assert_browser(
            PrimitiveCommand::Inspect(inspect),
            ExecutionReason::IneligibleCommand,
        );
    }
    assert_browser(
        PrimitiveCommand::CaptureScreenshot(CaptureScreenshotCommand {
            mode: ScreenshotMode::Viewport,
            max_edge: None,
        }),
        ExecutionReason::IneligibleCommand,
    );
    assert_direct(download("https://example.test/report.bin", 1_048_576));
    assert_browser(
        PrimitiveCommand::ClickAndWaitForDownload(ClickAndWaitForDownloadCommand {
            selector: "#download".into(),
            target: None,
            timeout_ms: 5_000,
        }),
        ExecutionReason::IneligibleCommand,
    );
}

#[test]
fn rejects_unsafe_urls_and_download_limits() {
    for url in [
        "file:///etc/passwd",
        "data:text/plain,secret",
        "https://user:pass@example.test/",
    ] {
        assert_denied(download(url, 1_048_576));
    }
    for max_bytes in [0, 2 * 1_048_576 + 1] {
        assert_denied(download("https://example.test/report.bin", max_bytes));
    }
}

#[test]
fn download_limit_rejection_names_the_configured_maximum_as_invalid_input() {
    let command = download("https://example.test/report.bin", 2 * 1_048_576 + 1);

    let EligibilityDecision::Denied(error) = policy().classify(&command) else {
        panic!("oversized download limit must be denied")
    };

    assert_eq!(error.code, types::ErrorCode::InvalidRequest);
    assert_eq!(
        error.message,
        "maxBytes must be between 1 and 2097152 for this runtime"
    );
}
