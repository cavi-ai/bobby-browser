use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use dom_engine::{Candidate, CandidateState};
use intent_engine::{
    IntentBrowser, IntentEngine, IntentOutcome, VisionAction, VisionAssist, VisionContext,
    VisionPromptCandidate, VisionProposal, VisionProposeRequest,
};
use types::{
    CaptureScreenshotCommand, ClickCommand, CommandError, ErrorCode, Evidence, FollowIntent,
    IntentCommand, IntentHints, IntentResolutionPath, PageId, TargetSpec, TextMatch,
    TypeTextCommand, UploadFilesCommand, WaitCondition, WaitForCommand,
};

#[derive(Default)]
struct CallLog {
    clicks: Vec<ClickCommand>,
    waits: Vec<WaitForCommand>,
    /// The page's candidates once a click has landed, when it changes.
    candidates_after_click: Option<Vec<Candidate>>,
}

struct FakeBrowser {
    candidates: Arc<Vec<Candidate>>,
    calls: Arc<Mutex<CallLog>>,
    click_evidence: Vec<Evidence>,
    wait_evidence: Vec<Evidence>,
    wait_error: Option<CommandError>,
}

#[async_trait]
impl IntentBrowser for FakeBrowser {
    async fn collect_candidates(
        &self,
        _page_id: &PageId,
        _target: &TargetSpec,
    ) -> Result<Vec<Candidate>, CommandError> {
        let log = self.calls.lock().expect("call log");
        match &log.candidates_after_click {
            Some(after) if !log.clicks.is_empty() => Ok(after.clone()),
            _ => Ok((*self.candidates).clone()),
        }
    }

    async fn click(
        &self,
        _page_id: &PageId,
        command: &ClickCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        self.calls
            .lock()
            .expect("call log")
            .clicks
            .push(command.clone());
        Ok(self.click_evidence.clone())
    }

    async fn click_xy(
        &self,
        _page_id: &PageId,
        _x: f64,
        _y: f64,
    ) -> Result<Vec<Evidence>, CommandError> {
        Err(unsupported("click_xy"))
    }

    async fn type_text(
        &self,
        _page_id: &PageId,
        _command: &TypeTextCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        Err(unsupported("type_text"))
    }

    async fn upload_files(
        &self,
        _page_id: &PageId,
        _command: &UploadFilesCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        Err(unsupported("upload_files"))
    }

    async fn wait_for(
        &self,
        _page_id: &PageId,
        command: &WaitForCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        self.calls
            .lock()
            .expect("call log")
            .waits
            .push(command.clone());
        if let Some(error) = &self.wait_error {
            return Err(error.clone());
        }
        Ok(self.wait_evidence.clone())
    }

    async fn capture_screenshot(
        &self,
        _page_id: &PageId,
        _command: &CaptureScreenshotCommand,
    ) -> Result<(Vec<u8>, Vec<Evidence>), CommandError> {
        Err(unsupported("capture_screenshot"))
    }
}

fn unsupported(op: &str) -> CommandError {
    CommandError {
        code: ErrorCode::Internal,
        message: format!("{op} not supported by fake browser"),
        layer: types::ErrorLayer::Page,
        retryable: false,
    }
}

fn link(name: &str) -> Candidate {
    Candidate {
        id: name.into(),
        css: Some(format!("#{name}")),
        tag: None,
        test_id: None,
        role: Some("link".into()),
        name: Some(name.into()),
        label: None,
        text: name.into(),
        attributes: BTreeMap::new(),
        state: CandidateState {
            attached: true,
            visible: true,
            enabled: true,
        },
        frame_path: Vec::new(),
    }
}

fn follow(
    purpose: &str,
    role: Option<&str>,
    expected_destination: WaitForCommand,
    boundary: bool,
) -> IntentCommand {
    IntentCommand::Follow(FollowIntent {
        target_wait_ms: None,
        purpose: purpose.into(),
        hints: IntentHints {
            role: role.map(str::to_owned),
            ..IntentHints::default()
        },
        expected_destination,
        boundary,
    })
}

fn details_wait() -> WaitForCommand {
    WaitForCommand {
        condition: WaitCondition::Url {
            matcher: TextMatch::Contains("/details".into()),
        },
        timeout_ms: 5_000,
    }
}

#[tokio::test]
async fn follow_clicks_target_then_waits_for_destination_without_boundary() {
    let calls = Arc::new(Mutex::new(CallLog::default()));
    let expected_destination = details_wait();
    let browser = FakeBrowser {
        candidates: Arc::new(vec![link("Details")]),
        calls: Arc::clone(&calls),
        click_evidence: vec![Evidence::Element {
            selector: "#Details".into(),
            text: None,
        }],
        wait_evidence: vec![Evidence::Wait {
            condition: expected_destination.condition.clone(),
            elapsed_ms: 8,
            observations: 1,
            excluded_classes: Vec::new(),
            observed: None,
        }],
        wait_error: None,
    };
    let page_id = PageId::new();
    let outcome = IntentEngine::execute(
        &follow("Details", Some("link"), expected_destination.clone(), false),
        &page_id,
        &browser,
        &VisionContext::default(),
    )
    .await;

    let IntentOutcome::Completed { evidence } = outcome else {
        panic!("expected Completed, got {outcome:?}");
    };
    {
        let log = calls.lock().expect("call log");
        assert_eq!(log.clicks.len(), 1);
        assert!(
            !log.clicks[0].boundary,
            "boundary:false must not be escalated to a boundary click"
        );
        assert_eq!(log.clicks[0].expected_url, None);
        assert_eq!(log.waits.len(), 1);
        assert_eq!(log.waits[0], expected_destination);
    }
    let record = evidence.iter().find_map(|item| match item {
        Evidence::IntentExecution { record } => Some(record),
        _ => None,
    });
    let record = record.expect("IntentExecution evidence");
    assert_eq!(record.intent_kind, "follow");
    assert_eq!(record.purpose.as_deref(), Some("Details"));
    assert_eq!(record.resolution_path, IntentResolutionPath::Deterministic);
    assert_eq!(record.verification, "followed");
    assert_eq!(record.wait_elapsed_ms, Some(8));
    assert!(evidence
        .iter()
        .any(|item| matches!(item, Evidence::Resolution { .. })));
}

#[tokio::test]
async fn follow_numbers_only_unfiltered_exact_duplicates_without_clicking() {
    for (other, filtered, enabled, expected) in [
        ("Details", false, true, [Some(0), Some(1)]),
        ("Details", true, true, [None, None]),
        ("Details", false, false, [None, None]),
        ("Details ", false, true, [None, None]),
    ] {
        let mut candidates = vec![link("Details"), link(other)];
        candidates[1].id = "second".into();
        candidates[1].state.enabled = enabled;
        let mut command = follow("Details", Some("link"), details_wait(), false);
        if filtered {
            let IntentCommand::Follow(intent) = &mut command else {
                unreachable!()
            };
            intent.hints.accessible_name = Some("Details".into());
            intent
                .hints
                .attributes
                .insert("title".into(), "Item".into());
            for candidate in &mut candidates {
                candidate.attributes = intent.hints.attributes.clone();
            }
        }
        let browser = FakeBrowser {
            candidates: Arc::new(candidates),
            calls: Arc::default(),
            click_evidence: vec![],
            wait_evidence: vec![],
            wait_error: None,
        };
        let outcome = IntentEngine::execute(
            &command,
            &PageId::new(),
            &browser,
            &VisionContext::default(),
        )
        .await;
        let IntentOutcome::Failed { error, evidence } = outcome else {
            panic!("expected ambiguity, got {outcome:?}");
        };
        assert_eq!(error.code, ErrorCode::TargetAmbiguous);
        let Some(Evidence::IntentExecution { record }) = evidence.last() else {
            panic!("missing resolution evidence {evidence:?}");
        };
        let ordinals: Vec<_> = record.candidates.iter().map(|row| row.ordinal).collect();
        assert_eq!(ordinals, expected);
        assert!(browser.calls.lock().unwrap().clicks.is_empty());
    }
}

#[tokio::test]
async fn follow_keeps_the_ordinal_for_a_candidate_without_a_css_identity() {
    let calls = Arc::new(Mutex::new(CallLog::default()));
    let expected_destination = details_wait();
    let semantic = |id: &str| Candidate {
        css: None,
        id: id.into(),
        ..link("Widget Pro")
    };
    let browser = FakeBrowser {
        candidates: Arc::new(vec![semantic("a"), semantic("b")]),
        calls: Arc::clone(&calls),
        click_evidence: Vec::new(),
        wait_evidence: Vec::new(),
        wait_error: None,
    };
    let command = IntentCommand::Follow(FollowIntent {
        target_wait_ms: None,
        purpose: "Open the second Widget Pro".into(),
        hints: IntentHints {
            role: Some("link".into()),
            accessible_name: Some("Widget Pro".into()),
            ordinal: Some(1),
            ..IntentHints::default()
        },
        expected_destination,
        boundary: false,
    });
    let outcome = IntentEngine::execute(
        &command,
        &PageId::new(),
        &browser,
        &VisionContext::default(),
    )
    .await;

    assert!(
        matches!(outcome, IntentOutcome::Completed { .. }),
        "{outcome:?}"
    );
    let log = calls.lock().expect("call log");
    assert_eq!(log.clicks[0].target.as_ref().unwrap().ordinal, Some(1));
}

#[tokio::test]
async fn follow_never_treats_state_attributes_as_identity() {
    let calls = Arc::new(Mutex::new(CallLog::default()));
    let mut candidate = link("Details");
    candidate.css = None;
    candidate.attributes = BTreeMap::from([
        ("aria-invalid".to_owned(), "true".to_owned()),
        ("aria-expanded".to_owned(), "false".to_owned()),
        ("checked".to_owned(), "true".to_owned()),
        ("disabled".to_owned(), "true".to_owned()),
        ("value".to_owned(), "typed".to_owned()),
        ("name".to_owned(), "details".to_owned()),
    ]);
    let browser = FakeBrowser {
        candidates: Arc::new(vec![candidate]),
        calls: Arc::clone(&calls),
        click_evidence: Vec::new(),
        wait_evidence: Vec::new(),
        wait_error: None,
    };
    let outcome = IntentEngine::execute(
        &follow("Details", Some("link"), details_wait(), false),
        &PageId::new(),
        &browser,
        &VisionContext::default(),
    )
    .await;

    let IntentOutcome::Completed { evidence } = outcome else {
        panic!("expected Completed, got {outcome:?}");
    };
    let expected = BTreeMap::from([("name".to_owned(), "details".to_owned())]);
    let log = calls.lock().expect("call log");
    assert_eq!(log.clicks[0].target.as_ref().unwrap().attributes, expected);
    let fingerprint = evidence
        .iter()
        .find_map(|item| match item {
            Evidence::Resolution { fingerprint, .. } => Some(fingerprint),
            _ => None,
        })
        .expect("resolution evidence");
    assert_eq!(fingerprint.stable_attributes, expected);
}

#[tokio::test]
async fn follow_forwards_boundary_true_verbatim_to_the_click_command() {
    let calls = Arc::new(Mutex::new(CallLog::default()));
    let expected_destination = WaitForCommand {
        condition: WaitCondition::Url {
            matcher: TextMatch::Contains("/signed-out".into()),
        },
        timeout_ms: 5_000,
    };
    let browser = FakeBrowser {
        candidates: Arc::new(vec![link("Sign out")]),
        calls: Arc::clone(&calls),
        click_evidence: vec![Evidence::Element {
            selector: "#Sign out".into(),
            text: None,
        }],
        wait_evidence: vec![Evidence::Wait {
            condition: expected_destination.condition.clone(),
            elapsed_ms: 4,
            observations: 1,
            excluded_classes: Vec::new(),
            observed: None,
        }],
        wait_error: None,
    };
    let page_id = PageId::new();
    let outcome = IntentEngine::execute(
        &follow("Sign out", Some("link"), expected_destination, true),
        &page_id,
        &browser,
        &VisionContext::default(),
    )
    .await;

    assert!(matches!(outcome, IntentOutcome::Completed { .. }));
    let log = calls.lock().expect("call log");
    assert!(
        log.clicks[0].boundary,
        "boundary:true must be forwarded to the click primitive"
    );
}

#[tokio::test]
async fn follow_sets_expected_url_from_exact_wait() {
    let calls = Arc::new(Mutex::new(CallLog::default()));
    let expected_destination = WaitForCommand {
        condition: WaitCondition::Url {
            matcher: TextMatch::Exact("https://example.test/details".into()),
        },
        timeout_ms: 1_000,
    };
    let browser = FakeBrowser {
        candidates: Arc::new(vec![link("Details")]),
        calls: Arc::clone(&calls),
        click_evidence: vec![Evidence::Element {
            selector: "#Details".into(),
            text: None,
        }],
        wait_evidence: vec![Evidence::Wait {
            condition: expected_destination.condition.clone(),
            elapsed_ms: 3,
            observations: 1,
            excluded_classes: Vec::new(),
            observed: None,
        }],
        wait_error: None,
    };
    let page_id = PageId::new();
    let outcome = IntentEngine::execute(
        &follow("Details", Some("link"), expected_destination, false),
        &page_id,
        &browser,
        &VisionContext::default(),
    )
    .await;

    assert!(matches!(outcome, IntentOutcome::Completed { .. }));
    let log = calls.lock().expect("call log");
    assert_eq!(
        log.clicks[0].expected_url.as_deref(),
        Some("https://example.test/details")
    );
}

struct Selector(observability::OperationalMetrics);

#[async_trait]
impl VisionAssist for Selector {
    async fn needs_image(&self, _: &str, _: &[VisionPromptCandidate]) -> bool {
        false
    }

    async fn propose(&self, request: VisionProposeRequest) -> Result<VisionProposal, CommandError> {
        assert_eq!(request.intent_kind, "follow");
        assert!(request.screenshot_png.is_none());
        assert_eq!(request.context.unwrap().candidates[0].name, "Details");
        Ok(VisionProposal {
            confidence: 0.96,
            action: VisionAction::ClickCandidate { index: 0 },
        })
    }

    fn operational_metrics(
        &self,
    ) -> Option<(
        observability::OperationalMetrics,
        observability::ProviderMode,
    )> {
        Some((self.0.clone(), observability::ProviderMode::DirectLocal))
    }
}

#[tokio::test]
async fn assisted_follow_keeps_boundary_and_verifies_before_accepting_the_proposal() {
    let url = "https://example.test/details";
    let destination = WaitForCommand {
        condition: WaitCondition::Url {
            matcher: TextMatch::Exact(url.into()),
        },
        timeout_ms: 1_000,
    };
    for blocked in [false, true] {
        let calls = Arc::new(Mutex::new(CallLog {
            candidates_after_click: blocked.then(|| vec![dialog("Existing"), dialog("Sign in")]),
            ..CallLog::default()
        }));
        let mut details = link("Details");
        details.attributes.insert("href".into(), "/details".into());
        details
            .attributes
            .insert("aria-expanded".into(), "true".into());
        let browser = FakeBrowser {
            candidates: Arc::new(vec![details, dialog("Existing")]),
            calls: calls.clone(),
            click_evidence: Vec::new(),
            wait_evidence: vec![Evidence::Wait {
                condition: destination.condition.clone(),
                elapsed_ms: 84,
                observations: 3,
                excluded_classes: Vec::new(),
                observed: None,
            }],
            wait_error: blocked.then(timed_out),
        };
        let metrics = observability::OperationalMetrics::default();
        // A boundary follow keeps its role constraint. A stale name triggers assistance.
        let outcome = IntentEngine::execute(
            &follow("Open details", Some("link"), destination.clone(), true),
            &PageId::new(),
            &browser,
            &VisionContext {
                session_ok: true,
                capability_ok: true,
                assist: Some(Arc::new(Selector(metrics.clone()))),
                ..VisionContext::default()
            },
        )
        .await;
        let log = calls.lock().unwrap();
        assert_eq!(log.clicks.len(), 1);
        assert!(log.clicks[0].boundary);
        assert_eq!(log.clicks[0].expected_url.as_deref(), Some(url));
        let selected = log.clicks[0].target.as_ref().unwrap();
        assert_eq!(selected.role.as_deref(), Some("link"));
        assert_eq!(selected.ordinal, None);
        assert_eq!(
            selected.attributes,
            BTreeMap::from([("href".into(), "/details".into())])
        );
        let mut changed = link("Details");
        changed.attributes.insert("href".into(), "/other".into());
        assert!(matches!(
            dom_engine::resolve_candidates(selected, &[changed], &Default::default()).unwrap(),
            dom_engine::ResolutionDecision::NotFound
        ));
        assert_eq!(log.waits, std::slice::from_ref(&destination));
        let snapshot = metrics.snapshot();
        assert_eq!(snapshot.vision.accepted, u64::from(!blocked));
        assert_eq!(snapshot.vision.rejected, u64::from(blocked));
        assert_eq!(snapshot.verification.accepted, u64::from(!blocked));
        let evidence = match outcome {
            IntentOutcome::Failed { error, evidence } if blocked => {
                assert_eq!(error.code, ErrorCode::ObstructionSuspected);
                assert!(!error.retryable);
                evidence
            }
            IntentOutcome::Completed { evidence } if !blocked => evidence,
            other => panic!("unexpected result {other:?}"),
        };
        let Some(Evidence::IntentExecution { record }) = evidence.last() else {
            panic!("missing follow evidence {evidence:?}");
        };
        assert_eq!(record.resolution_path, IntentResolutionPath::VisionFallback);
        assert!(record.vision_proposal_sha256.is_some());
        if blocked {
            assert_eq!(record.verification, "dialogOpened");
            assert_eq!(
                record.candidates.last().unwrap().name.as_deref(),
                Some("Sign in")
            );
            assert!(!record
                .candidates
                .iter()
                .any(|c| c.name.as_deref() == Some("Existing")));
        } else {
            assert_eq!(record.wait_elapsed_ms, Some(84));
        }
    }
}

#[tokio::test]
async fn stale_follow_constraints_do_not_fall_back_to_the_remaining_link() {
    let browser = FakeBrowser {
        candidates: Arc::new(vec![link("Details")]),
        calls: Default::default(),
        click_evidence: Vec::new(),
        wait_evidence: Vec::new(),
        wait_error: None,
    };
    let vision = VisionContext {
        session_ok: true,
        capability_ok: true,
        assist: Some(Arc::new(Selector(Default::default()))),
        ..VisionContext::default()
    };
    for ordinal in [None, Some(1)] {
        let mut hints = IntentHints {
            role: Some("link".into()),
            accessible_name: Some("Details".into()),
            ordinal,
            ..Default::default()
        };
        if ordinal.is_none() {
            hints.attributes.insert("href".into(), "/gone".into());
        }
        let command = IntentCommand::Follow(FollowIntent {
            target_wait_ms: Some(0),
            purpose: "Details".into(),
            hints,
            expected_destination: details_wait(),
            boundary: false,
        });
        let result = IntentEngine::execute(&command, &PageId::new(), &browser, &vision).await;
        let IntentOutcome::Failed { error, .. } = result else {
            panic!("unexpected activation: {result:?}");
        };
        assert_eq!(error.code, ErrorCode::TargetNotFound);
    }
    assert!(browser.calls.lock().unwrap().clicks.is_empty());
}

#[tokio::test]
async fn follow_missing_target_is_stuck() {
    let calls = Arc::new(Mutex::new(CallLog::default()));
    let browser = FakeBrowser {
        candidates: Arc::new(Vec::new()),
        calls: Arc::clone(&calls),
        click_evidence: Vec::new(),
        wait_evidence: Vec::new(),
        wait_error: None,
    };
    let page_id = PageId::new();
    let outcome = IntentEngine::execute(
        &follow("Details", Some("link"), details_wait(), false),
        &page_id,
        &browser,
        &VisionContext::default(),
    )
    .await;

    let IntentOutcome::Failed { error, evidence } = outcome else {
        panic!("expected Failed, got {outcome:?}");
    };
    assert_eq!(error.code, ErrorCode::TargetNotFound);
    {
        let log = calls.lock().expect("call log");
        assert!(log.clicks.is_empty());
        assert!(log.waits.is_empty());
    }
    let record = evidence.iter().find_map(|item| match item {
        Evidence::IntentExecution { record } => Some(record),
        _ => None,
    });
    let record = record.expect("IntentExecution on stuck");
    assert_eq!(record.verification, "targetNotFound");
    assert_eq!(record.intent_kind, "follow");
}

/// The click landed; the post-click wait to verify the destination found
/// more than one matching candidate. That is not a retryable ambiguity —
/// the activation already happened — so the outcome must be `Failed` with
/// `VerificationFailed`, not the raw `TargetAmbiguous`, and the click
/// evidence must still be present so a reader can see the click ran.
#[tokio::test]
async fn follow_recodes_ambiguous_postclick_wait_as_verification_failed() {
    let calls = Arc::new(Mutex::new(CallLog::default()));
    let expected_destination = details_wait();
    let browser = FakeBrowser {
        candidates: Arc::new(vec![link("Details")]),
        calls: Arc::clone(&calls),
        click_evidence: vec![Evidence::Element {
            selector: "#Details".into(),
            text: None,
        }],
        wait_evidence: Vec::new(),
        wait_error: Some(CommandError {
            code: ErrorCode::TargetAmbiguous,
            message: "target is ambiguous: paragraph \"Step 2 of 3\" score=30".into(),
            layer: types::ErrorLayer::Page,
            retryable: true,
        }),
    };
    let page_id = PageId::new();
    let outcome = IntentEngine::execute(
        &follow("Details", Some("link"), expected_destination, false),
        &page_id,
        &browser,
        &VisionContext::default(),
    )
    .await;

    let IntentOutcome::Failed { error, evidence } = outcome else {
        panic!("expected Failed, got {outcome:?}");
    };
    assert_eq!(error.code, ErrorCode::VerificationFailed);
    assert!(
        error.message.contains("landed"),
        "message should say the click landed: {}",
        error.message
    );
    assert!(!error.retryable);
    assert!(
        evidence
            .iter()
            .any(|item| matches!(item, Evidence::Element { .. })),
        "click evidence must be present: {evidence:?}"
    );
    let log = calls.lock().expect("call log");
    assert_eq!(log.clicks.len(), 1, "the click ran exactly once");
}

fn dialog(name: &str) -> Candidate {
    Candidate {
        role: Some("dialog".into()),
        css: None,
        ..link(name)
    }
}

fn timed_out() -> CommandError {
    CommandError {
        code: ErrorCode::WaitConditionTimedOut,
        message: "wait condition was not satisfied within 5000ms".into(),
        layer: types::ErrorLayer::Driver,
        retryable: false,
    }
}

async fn follow_with_dialogs(
    before: Vec<Candidate>,
    after: Vec<Candidate>,
) -> (CommandError, types::ExecutionRecord) {
    let calls = Arc::new(Mutex::new(CallLog {
        candidates_after_click: Some(after),
        ..CallLog::default()
    }));
    let browser = FakeBrowser {
        candidates: Arc::new(before),
        calls,
        click_evidence: Vec::new(),
        wait_evidence: Vec::new(),
        wait_error: Some(timed_out()),
    };
    let outcome = IntentEngine::execute(
        &follow("Details", Some("link"), details_wait(), false),
        &PageId::new(),
        &browser,
        &VisionContext::default(),
    )
    .await;
    let IntentOutcome::Failed { error, evidence } = outcome else {
        panic!("expected Failed, got {outcome:?}");
    };
    let record = evidence
        .into_iter()
        .find_map(|item| match item {
            Evidence::IntentExecution { record } => Some(record),
            _ => None,
        })
        .expect("IntentExecution evidence");
    (error, record)
}

#[tokio::test]
async fn follow_reports_a_dialog_that_opened_instead_of_the_destination() {
    let (error, record) = follow_with_dialogs(
        vec![link("Details")],
        vec![link("Details"), dialog("Sign in")],
    )
    .await;
    assert_eq!(error.code, ErrorCode::ObstructionSuspected);
    assert!(!error.message.contains("Sign in"), "{}", error.message);
    assert_eq!(record.verification, "dialogOpened");
    assert!(
        record.candidates.iter().any(|candidate| {
            candidate.role.as_deref() == Some("dialog")
                && candidate.name.as_deref() == Some("Sign in")
        }),
        "the evidence names the dialog: {:?}",
        record.candidates
    );
}

#[tokio::test]
async fn follow_timeout_after_activation_is_a_non_retryable_verification_failure() {
    let (error, record) = follow_with_dialogs(
        vec![link("Details"), dialog("Notice")],
        vec![link("Details"), dialog("Notice")],
    )
    .await;
    assert_eq!(error.code, ErrorCode::VerificationFailed);
    assert!(!error.retryable);
    assert!(error.message.contains("activation landed"), "{error:?}");
    assert!(error.message.contains("Do not activate again"), "{error:?}");
    assert!(error.message.contains("5000ms"), "{error:?}");
    assert_eq!(record.verification, "verifyFailed");
}

#[tokio::test]
async fn follow_keeps_a_closed_page_error_for_handle_recovery() {
    let calls = Arc::new(Mutex::new(CallLog::default()));
    let browser = FakeBrowser {
        candidates: Arc::new(vec![link("Details")]),
        calls: Arc::clone(&calls),
        click_evidence: Vec::new(),
        wait_evidence: Vec::new(),
        wait_error: Some(CommandError {
            code: ErrorCode::NotFound,
            message: "browser page is not open".into(),
            layer: types::ErrorLayer::Driver,
            retryable: false,
        }),
    };
    let outcome = IntentEngine::execute(
        &follow("Details", Some("link"), details_wait(), false),
        &PageId::new(),
        &browser,
        &VisionContext::default(),
    )
    .await;
    let IntentOutcome::Failed { error, .. } = outcome else {
        panic!("expected failed wait, got {outcome:?}");
    };
    assert_eq!(error.code, ErrorCode::NotFound);
    assert_eq!(error.message, "browser page is not open");
    assert_eq!(calls.lock().expect("calls").clicks.len(), 1);
}
