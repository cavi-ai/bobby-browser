use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use dom_engine::{Candidate, CandidateState};
use intent_engine::{IntentBrowser, IntentEngine, IntentOutcome, VisionContext};
use types::{
    CaptureScreenshotCommand, ClickCommand, CommandError, ErrorCode, Evidence, IntentCommand,
    IntentHints, IntentResolutionPath, PageId, SubmitAndVerifyIntent, TargetSpec, TextMatch,
    TypeTextCommand, UploadFilesCommand, WaitCondition, WaitForCommand,
};

#[derive(Default)]
struct CallLog {
    clicks: Vec<ClickCommand>,
    waits: Vec<WaitForCommand>,
    inspections: u32,
    inspection_evidence: Vec<Evidence>,
    form_snapshot: Option<types::FormSnapshot>,
    post_settlement_calls: Vec<&'static str>,
    /// The page's candidates once a click has landed, when it changes.
    candidates_after_click: Option<Vec<Candidate>>,
    /// A response replaces the rejected form while the network settles.
    clear_form_on_network_quiet: bool,
    observe_submit_disappearance: bool,
    observe_rejection: bool,
    redirect_on_network_quiet: bool,
    redirected: bool,
}

struct FakeBrowser {
    candidates: Arc<Vec<Candidate>>,
    calls: Arc<Mutex<CallLog>>,
    click_evidence: Vec<Evidence>,
    click_error: Option<CommandError>,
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
        if let Some(error) = &self.click_error {
            return Err(error.clone());
        }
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
        let (clear_form, observe_disappearance, observe_rejection, clicked) = {
            let mut log = self.calls.lock().expect("call log");
            log.waits.push(command.clone());
            (
                log.clear_form_on_network_quiet,
                log.observe_submit_disappearance,
                log.observe_rejection,
                !log.clicks.is_empty(),
            )
        };
        if observe_disappearance {
            if let WaitCondition::Element { state, .. } = command.condition {
                return match (clicked, state) {
                    (false, types::ElementState::Attached)
                    | (true, types::ElementState::Detached) => Ok(vec![Evidence::Wait {
                        condition: command.condition.clone(),
                        elapsed_ms: 0,
                        observations: 1,
                        excluded_classes: Vec::new(),
                        observed: None,
                    }]),
                    _ => {
                        tokio::time::sleep(std::time::Duration::from_millis(command.timeout_ms))
                            .await;
                        Err(unsupported("submit control did not change"))
                    }
                };
            }
        }
        if clear_form || observe_rejection {
            match &command.condition {
                WaitCondition::Url { .. } if observe_rejection => {
                    let redirected = self.calls.lock().expect("call log").redirected;
                    return Ok(vec![Evidence::Wait {
                        condition: command.condition.clone(),
                        elapsed_ms: 0,
                        observations: 1,
                        excluded_classes: Vec::new(),
                        observed: Some(if redirected {
                            "https://example.test/thanks".into()
                        } else {
                            "https://example.test/form".into()
                        }),
                    }]);
                }
                WaitCondition::Element { .. } => {
                    tokio::time::sleep(std::time::Duration::from_millis(command.timeout_ms)).await;
                    return Err(unsupported("submit control still visible"));
                }
                WaitCondition::NetworkQuiet { idle_ms, .. } => {
                    tokio::time::sleep(std::time::Duration::from_millis(*idle_ms)).await;
                    let mut log = self.calls.lock().expect("call log");
                    log.redirected = log.redirect_on_network_quiet;
                    if clear_form {
                        log.form_snapshot = Some(types::FormSnapshot {
                            schema_version: types::FORM_SNAPSHOT_SCHEMA_VERSION,
                            page_id: PageId::new(),
                            forms: Vec::new(),
                            unowned_controls: Vec::new(),
                            truncated: false,
                            page_busy: false,
                        });
                    }
                    return Ok(Vec::new());
                }
                _ => {}
            }
        }
        if let Some(error) = &self.wait_error {
            return Err(error.clone());
        }
        Ok(self.wait_evidence.clone())
    }

    async fn inspect_settled_page(&self, _page_id: &PageId) -> Result<Vec<Evidence>, CommandError> {
        let mut calls = self.calls.lock().expect("call log");
        calls.post_settlement_calls.push("inspect");
        calls.inspections += 1;
        Ok(calls.inspection_evidence.clone())
    }

    async fn form_snapshot(
        &self,
        _page_id: &PageId,
    ) -> Result<Option<types::FormSnapshot>, CommandError> {
        let mut calls = self.calls.lock().expect("call log");
        calls.post_settlement_calls.push("form_snapshot");
        Ok(calls.form_snapshot.clone())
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

fn button(name: &str) -> Candidate {
    Candidate {
        id: name.into(),
        css: Some(format!("#{name}")),
        tag: None,
        test_id: None,
        role: Some("button".into()),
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

fn typed_button(name: &str, button_type: &str) -> Candidate {
    let mut candidate = button(name);
    candidate
        .attributes
        .insert("type".into(), button_type.into());
    candidate
}

fn submit(purpose: &str, role: Option<&str>, expected_state: WaitForCommand) -> IntentCommand {
    submit_with_hints(
        purpose,
        IntentHints {
            role: role.map(str::to_owned),
            ..IntentHints::default()
        },
        expected_state,
    )
}

fn submit_with_hints(
    purpose: &str,
    hints: IntentHints,
    expected_state: WaitForCommand,
) -> IntentCommand {
    IntentCommand::SubmitAndVerify(SubmitAndVerifyIntent {
        purpose: purpose.into(),
        hints,
        expected_state: Some(expected_state),
    })
}

fn thanks_wait() -> WaitForCommand {
    WaitForCommand {
        condition: WaitCondition::Url {
            matcher: TextMatch::Contains("/thanks".into()),
        },
        timeout_ms: 5_000,
    }
}

#[tokio::test]
async fn submit_and_verify_clicks_boundary_then_waits() {
    let calls = Arc::new(Mutex::new(CallLog::default()));
    let expected_state = thanks_wait();
    let browser = FakeBrowser {
        candidates: Arc::new(vec![button("Submit application")]),
        calls: Arc::clone(&calls),
        click_evidence: vec![Evidence::Element {
            selector: "#Submit application".into(),
            text: None,
        }],
        click_error: None,
        wait_evidence: vec![Evidence::Wait {
            condition: expected_state.condition.clone(),
            elapsed_ms: 12,
            observations: 1,
            excluded_classes: Vec::new(),
            observed: None,
        }],
        wait_error: None,
    };
    let page_id = PageId::new();
    let outcome = IntentEngine::execute(
        &submit("Submit application", Some("button"), expected_state.clone()),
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
        assert!(log.clicks[0].boundary);
        assert_eq!(log.clicks[0].expected_url, None);
        assert_eq!(log.waits.len(), 1);
        assert_eq!(log.waits[0], expected_state);
    }
    let record = evidence.iter().find_map(|item| match item {
        Evidence::IntentExecution { record } => Some(record),
        _ => None,
    });
    let record = record.expect("IntentExecution evidence");
    assert_eq!(record.intent_kind, "submitAndVerify");
    assert_eq!(record.purpose.as_deref(), Some("Submit application"));
    assert_eq!(record.resolution_path, IntentResolutionPath::Deterministic);
    assert_eq!(record.verification, "submitted");
    assert_eq!(record.wait_elapsed_ms, Some(12));
    assert!(evidence
        .iter()
        .any(|item| matches!(item, Evidence::Resolution { .. })));
}

#[tokio::test]
async fn submit_and_verify_uses_unique_submit_button_for_descriptive_purpose() {
    let calls = Arc::new(Mutex::new(CallLog::default()));
    let expected_state = thanks_wait();
    let browser = FakeBrowser {
        candidates: Arc::new(vec![
            typed_button("Create customer", "submit"),
            typed_button("Cancel", "button"),
        ]),
        calls: Arc::clone(&calls),
        click_evidence: vec![Evidence::Element {
            selector: "#Create customer".into(),
            text: None,
        }],
        click_error: None,
        wait_evidence: vec![Evidence::Wait {
            condition: expected_state.condition.clone(),
            elapsed_ms: 12,
            observations: 1,
            excluded_classes: Vec::new(),
            observed: None,
        }],
        wait_error: None,
    };

    let outcome = IntentEngine::execute(
        &submit(
            "Submit onboarding form and verify success",
            None,
            expected_state,
        ),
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
    assert_eq!(log.clicks.len(), 1);
    assert_eq!(
        log.clicks[0]
            .target
            .as_ref()
            .and_then(|target| target.accessible_name.as_deref()),
        Some("Create customer")
    );
}

#[tokio::test]
async fn descriptive_submit_purpose_never_clicks_a_sole_unrelated_button() {
    let calls = Arc::new(Mutex::new(CallLog::default()));
    let browser = FakeBrowser {
        candidates: Arc::new(vec![typed_button("Cancel", "button")]),
        calls: Arc::clone(&calls),
        click_evidence: Vec::new(),
        click_error: None,
        wait_evidence: Vec::new(),
        wait_error: None,
    };

    let outcome = IntentEngine::execute(
        &submit(
            "Submit onboarding form and verify success",
            None,
            thanks_wait(),
        ),
        &PageId::new(),
        &browser,
        &VisionContext::default(),
    )
    .await;

    assert!(
        matches!(outcome, IntentOutcome::Failed { .. }),
        "{outcome:?}"
    );
    let log = calls.lock().expect("call log");
    assert!(log.clicks.is_empty(), "unrelated button was clicked");
    assert!(log.waits.is_empty(), "verification ran without a submit");
}

#[tokio::test]
async fn descriptive_submit_purpose_ignores_a_disabled_semantic_match() {
    let calls = Arc::new(Mutex::new(CallLog::default()));
    let mut disabled = typed_button("Submit onboarding form", "button");
    disabled.state.enabled = false;
    let browser = FakeBrowser {
        candidates: Arc::new(vec![disabled, typed_button("Create customer", "submit")]),
        calls: Arc::clone(&calls),
        click_evidence: vec![Evidence::Element {
            selector: "#Create customer".into(),
            text: None,
        }],
        click_error: None,
        wait_evidence: vec![Evidence::Wait {
            condition: thanks_wait().condition,
            elapsed_ms: 12,
            observations: 1,
            excluded_classes: Vec::new(),
            observed: None,
        }],
        wait_error: None,
    };

    let outcome = IntentEngine::execute(
        &submit("Submit onboarding form", None, thanks_wait()),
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
    assert_eq!(log.clicks.len(), 1);
    assert_eq!(
        log.clicks[0]
            .target
            .as_ref()
            .and_then(|target| target.accessible_name.as_deref()),
        Some("Create customer")
    );
}

#[tokio::test]
async fn descriptive_submit_purpose_fails_closed_for_multiple_submit_controls() {
    let calls = Arc::new(Mutex::new(CallLog::default()));
    let browser = FakeBrowser {
        candidates: Arc::new(vec![
            typed_button("Create customer", "submit"),
            typed_button("Save draft", "submit"),
        ]),
        calls: Arc::clone(&calls),
        click_evidence: Vec::new(),
        click_error: None,
        wait_evidence: Vec::new(),
        wait_error: None,
    };

    let outcome = IntentEngine::execute(
        &submit("Submit onboarding form", None, thanks_wait()),
        &PageId::new(),
        &browser,
        &VisionContext::default(),
    )
    .await;

    assert!(
        matches!(outcome, IntentOutcome::Failed { .. }),
        "{outcome:?}"
    );
    let log = calls.lock().expect("call log");
    assert!(log.clicks.is_empty(), "ambiguous submit was clicked");
}

#[tokio::test]
async fn explicit_submit_accessible_name_remains_authoritative() {
    let calls = Arc::new(Mutex::new(CallLog::default()));
    let browser = FakeBrowser {
        candidates: Arc::new(vec![
            typed_button("Cancel", "button"),
            typed_button("Create customer", "submit"),
        ]),
        calls: Arc::clone(&calls),
        click_evidence: vec![Evidence::Element {
            selector: "#Cancel".into(),
            text: None,
        }],
        click_error: None,
        wait_evidence: vec![Evidence::Wait {
            condition: thanks_wait().condition,
            elapsed_ms: 12,
            observations: 1,
            excluded_classes: Vec::new(),
            observed: None,
        }],
        wait_error: None,
    };

    let outcome = IntentEngine::execute(
        &submit_with_hints(
            "Use the caller-selected action",
            IntentHints {
                role: Some("button".into()),
                accessible_name: Some("Cancel".into()),
                ..IntentHints::default()
            },
            thanks_wait(),
        ),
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
    assert_eq!(log.clicks.len(), 1);
    assert_eq!(
        log.clicks[0]
            .target
            .as_ref()
            .and_then(|target| target.accessible_name.as_deref()),
        Some("Cancel")
    );
}

fn email_snapshot(valid: bool) -> types::FormSnapshot {
    let control = types::FormControl {
        id: "email".into(),
        form_id: Some("apply".into()),
        group_id: None,
        target: Some(types::FormControlTarget {
            attributes: Default::default(),
            role: "textbox".into(),
            accessible_name: "Email".into(),
            ordinal: None,
            frame_path: Vec::new(),
            shadow_path: Vec::new(),
            snapshot_ref: None,
        }),
        control_kind: types::FormControlKind::Email,
        accessible_name: Some("Email".into()),
        label: None,
        description: None,
        placeholder: None,
        autocomplete: None,
        state: types::FormControlState::Empty,
        constraints: types::FormControlConstraints {
            required: !valid,
            read_only: false,
            disabled: false,
            pattern: None,
            min_length: None,
            max_length: None,
            min: None,
            max: None,
            step: None,
            multiple: false,
            accept: Vec::new(),
        },
        validity: types::FormControlValidity {
            will_validate: true,
            valid,
            flags: if valid {
                Vec::new()
            } else {
                vec![types::FormValidityFlag::ValueMissing]
            },
            message: (!valid).then(|| "Email is required".to_owned()),
            described_by: Vec::new(),
        },
        options: Vec::new(),
        supported_operations: vec![types::FormControlOperation::SetText],
    };
    types::FormSnapshot {
        schema_version: types::FORM_SNAPSHOT_SCHEMA_VERSION,
        page_id: PageId::new(),
        forms: vec![types::FormDescriptor {
            id: "apply".into(),
            target: None,
            accessible_name: Some("Apply".into()),
            description: None,
            groups: Vec::new(),
            controls: vec![control],
            submit_control_ids: Vec::new(),
            reset_control_ids: Vec::new(),
            validity: types::FormValidity {
                valid,
                invalid_control_ids: if valid {
                    Vec::new()
                } else {
                    vec!["email".into()]
                },
            },
        }],
        unowned_controls: Vec::new(),
        truncated: false,
        page_busy: false,
    }
}

#[tokio::test(start_paused = true)]
async fn implicit_submit_reads_validation_after_the_response_settles() {
    let calls = Arc::new(Mutex::new(CallLog {
        form_snapshot: Some(email_snapshot(false)),
        clear_form_on_network_quiet: true,
        ..CallLog::default()
    }));
    let browser = FakeBrowser {
        candidates: Arc::new(vec![button("Submit")]),
        calls: Arc::clone(&calls),
        click_evidence: Vec::new(),
        click_error: None,
        wait_evidence: Vec::new(),
        wait_error: None,
    };
    let outcome = IntentEngine::execute(
        &IntentCommand::SubmitAndVerify(SubmitAndVerifyIntent {
            purpose: "Submit".into(),
            hints: IntentHints {
                role: Some("button".into()),
                ..IntentHints::default()
            },
            expected_state: None,
        }),
        &PageId::new(),
        &browser,
        &VisionContext::default(),
    )
    .await;
    let IntentOutcome::Completed { evidence } = outcome else {
        panic!("the response replaced the invalid form: {outcome:?}");
    };
    assert!(
        evidence.iter().any(|item| matches!(
            item,
            Evidence::IntentExecution { record } if record.verification == "formChanged"
        )),
        "the pre-response invalid form must not reject the submit: {evidence:?}"
    );
    assert_eq!(calls.lock().expect("call log").clicks.len(), 1);
}

#[tokio::test(start_paused = true)]
async fn implicit_rejection_can_settle_before_the_rejection_floor() {
    let calls = Arc::new(Mutex::new(CallLog {
        form_snapshot: Some(email_snapshot(false)),
        observe_rejection: true,
        ..CallLog::default()
    }));
    let browser = FakeBrowser {
        candidates: Arc::new(vec![button("Submit")]),
        calls: Arc::clone(&calls),
        click_evidence: Vec::new(),
        click_error: None,
        wait_evidence: Vec::new(),
        wait_error: None,
    };
    let started = tokio::time::Instant::now();
    let outcome = IntentEngine::execute(
        &IntentCommand::SubmitAndVerify(SubmitAndVerifyIntent {
            purpose: "Submit".into(),
            hints: IntentHints {
                role: Some("button".into()),
                ..IntentHints::default()
            },
            expected_state: None,
        }),
        &PageId::new(),
        &browser,
        &VisionContext::default(),
    )
    .await;
    let IntentOutcome::Failed { error, evidence } = outcome else {
        panic!("expected validation rejection: {outcome:?}");
    };
    assert_eq!(error.code, ErrorCode::VerificationFailed);
    assert_eq!(
        settlement_outcomes(&evidence),
        [types::SubmitSettlementOutcome::ValidationRejected]
    );
    let elapsed = started.elapsed().as_millis();
    assert!((1_000..1_200).contains(&elapsed), "rejected in {elapsed}ms");
    assert_eq!(calls.lock().expect("call log").clicks.len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_redirect_during_settling_precedes_form_rejection() {
    let calls = Arc::new(Mutex::new(CallLog {
        form_snapshot: Some(email_snapshot(false)),
        observe_rejection: true,
        redirect_on_network_quiet: true,
        ..CallLog::default()
    }));
    let browser = FakeBrowser {
        candidates: Arc::new(vec![button("Submit")]),
        calls: Arc::clone(&calls),
        click_evidence: Vec::new(),
        click_error: None,
        wait_evidence: Vec::new(),
        wait_error: None,
    };
    let outcome = IntentEngine::execute(
        &IntentCommand::SubmitAndVerify(SubmitAndVerifyIntent {
            purpose: "Submit".into(),
            hints: IntentHints {
                role: Some("button".into()),
                ..IntentHints::default()
            },
            expected_state: None,
        }),
        &PageId::new(),
        &browser,
        &VisionContext::default(),
    )
    .await;
    let IntentOutcome::Completed { evidence } = outcome else {
        panic!("the page redirected while settling: {outcome:?}");
    };
    assert!(evidence.iter().any(|item| matches!(
        item,
        Evidence::IntentExecution { record } if record.verification == "urlChanged"
    )));
    assert_eq!(calls.lock().expect("call log").clicks.len(), 1);
}

async fn settle_network_quiet(snapshot: Option<types::FormSnapshot>) -> IntentOutcome {
    let calls = Arc::new(Mutex::new(CallLog {
        inspection_evidence: vec![Evidence::Inspection {
            selector: None,
            url: "https://example.test/apply".into(),
            title: "Apply".into(),
            text: "Email is required".into(),
            html: None,
            truncated: false,
        }],
        form_snapshot: snapshot,
        ..CallLog::default()
    }));
    let expected_state = WaitForCommand {
        condition: WaitCondition::NetworkQuiet {
            idle_ms: 250,
            max_in_flight: 0,
            ignore_url_substrings: Vec::new(),
            ignore_resource_types: Vec::new(),
            ignore_long_lived: true,
        },
        timeout_ms: 5_000,
    };
    let browser = FakeBrowser {
        candidates: Arc::new(vec![button("Submit")]),
        calls: Arc::clone(&calls),
        click_evidence: vec![Evidence::Element {
            selector: "#Submit".into(),
            text: None,
        }],
        click_error: None,
        wait_evidence: vec![Evidence::Wait {
            condition: expected_state.condition.clone(),
            elapsed_ms: 300,
            observations: 2,
            excluded_classes: Vec::new(),
            observed: None,
        }],
        wait_error: None,
    };
    let outcome = IntentEngine::execute(
        &submit("Submit", Some("button"), expected_state),
        &PageId::new(),
        &browser,
        &VisionContext::default(),
    )
    .await;
    let log = calls.lock().expect("call log");
    assert_eq!(
        log.clicks.len(),
        1,
        "boundary click must remain exactly once"
    );
    assert_eq!(log.waits.len(), 1);
    assert_eq!(log.inspections, 1);
    assert_eq!(
        log.post_settlement_calls,
        ["inspect", "form_snapshot"],
        "the inspection must let the settled UI render before the form is read"
    );
    outcome
}

fn settlement_outcomes(evidence: &[Evidence]) -> Vec<types::SubmitSettlementOutcome> {
    evidence
        .iter()
        .filter_map(|item| match item {
            Evidence::SubmitSettlement { outcome } => Some(*outcome),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn network_quiet_submit_returns_settled_inspection_without_failing_validation() {
    let outcome = settle_network_quiet(Some(email_snapshot(false))).await;
    let IntentOutcome::Completed { evidence } = outcome else {
        panic!("expected settled Completed outcome, got {outcome:?}");
    };
    assert_eq!(
        settlement_outcomes(&evidence),
        vec![types::SubmitSettlementOutcome::ValidationRejected]
    );
    assert!(evidence.iter().any(|item| matches!(
        item,
        Evidence::FormValidation { issues }
            if issues.len() == 1
                && issues[0].accessible_name.as_deref() == Some("Email")
                && issues[0].validity.message.as_deref() == Some("Email is required")
    )));
    assert!(evidence.iter().any(
        |item| matches!(item, Evidence::Inspection { text, .. } if text == "Email is required")
    ));
    let record = evidence.iter().find_map(|item| match item {
        Evidence::IntentExecution { record } => Some(record),
        _ => None,
    });
    assert_eq!(
        record.expect("IntentExecution evidence").verification,
        "validationRejected"
    );
}

#[tokio::test]
async fn network_quiet_submit_with_a_valid_form_settles() {
    let outcome = settle_network_quiet(Some(email_snapshot(true))).await;
    let IntentOutcome::Completed { evidence } = outcome else {
        panic!("expected Completed, got {outcome:?}");
    };
    assert_eq!(
        settlement_outcomes(&evidence),
        vec![types::SubmitSettlementOutcome::Settled]
    );
    assert!(!evidence
        .iter()
        .any(|item| matches!(item, Evidence::FormValidation { .. })));
}

#[tokio::test]
async fn network_quiet_submit_without_a_form_snapshot_is_not_settled() {
    let outcome = settle_network_quiet(None).await;
    let IntentOutcome::Completed { evidence } = outcome else {
        panic!("the expected state held, got {outcome:?}");
    };
    assert!(
        settlement_outcomes(&evidence).is_empty(),
        "an unread form is not a valid settled form: {evidence:?}"
    );
    assert!(!evidence
        .iter()
        .any(|item| matches!(item, Evidence::FormValidation { .. })));
}

#[tokio::test]
async fn submit_and_verify_sets_expected_url_from_exact_wait() {
    let calls = Arc::new(Mutex::new(CallLog::default()));
    let expected_state = WaitForCommand {
        condition: WaitCondition::Url {
            matcher: TextMatch::Exact("https://example.test/thanks".into()),
        },
        timeout_ms: 1_000,
    };
    let browser = FakeBrowser {
        candidates: Arc::new(vec![button("Submit")]),
        calls: Arc::clone(&calls),
        click_evidence: vec![Evidence::Element {
            selector: "#Submit".into(),
            text: None,
        }],
        click_error: None,
        wait_evidence: vec![Evidence::Wait {
            condition: expected_state.condition.clone(),
            elapsed_ms: 3,
            observations: 1,
            excluded_classes: Vec::new(),
            observed: None,
        }],
        wait_error: None,
    };
    let page_id = PageId::new();
    let outcome = IntentEngine::execute(
        &submit("Submit", Some("button"), expected_state),
        &page_id,
        &browser,
        &VisionContext::default(),
    )
    .await;

    assert!(matches!(outcome, IntentOutcome::Completed { .. }));
    let log = calls.lock().expect("call log");
    assert_eq!(
        log.clicks[0].expected_url.as_deref(),
        Some("https://example.test/thanks")
    );
    assert!(log.clicks[0].boundary);
}

#[tokio::test]
async fn submit_and_verify_missing_target_is_stuck() {
    let calls = Arc::new(Mutex::new(CallLog::default()));
    let browser = FakeBrowser {
        candidates: Arc::new(Vec::new()),
        calls: Arc::clone(&calls),
        click_evidence: Vec::new(),
        click_error: None,
        wait_evidence: Vec::new(),
        wait_error: None,
    };
    let page_id = PageId::new();
    let outcome = IntentEngine::execute(
        &submit("Submit application", Some("button"), thanks_wait()),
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
    assert_eq!(record.intent_kind, "submitAndVerify");
}

#[tokio::test]
async fn submit_and_verify_checks_post_state_after_navigation_destroys_click_context() {
    let calls = Arc::new(Mutex::new(CallLog::default()));
    let expected_state = thanks_wait();
    let browser = FakeBrowser {
        candidates: Arc::new(vec![button("Submit")]),
        calls: Arc::clone(&calls),
        click_evidence: Vec::new(),
        click_error: Some(CommandError {
            code: ErrorCode::BrowserCommandFailed,
            message: "Error -32000: Cannot find context with specified id".into(),
            layer: types::ErrorLayer::Driver,
            retryable: false,
        }),
        wait_evidence: vec![Evidence::Wait {
            condition: expected_state.condition.clone(),
            elapsed_ms: 4,
            observations: 1,
            excluded_classes: Vec::new(),
            observed: Some("https://example.test/thanks".into()),
        }],
        wait_error: None,
    };

    let outcome = IntentEngine::execute(
        &submit("Submit", Some("button"), expected_state),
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
    assert_eq!(log.clicks.len(), 1);
    assert_eq!(log.waits.len(), 1);
}

#[tokio::test]
async fn submit_and_verify_wait_timeout_after_landed_click_is_not_a_resubmit_invitation() {
    let calls = Arc::new(Mutex::new(CallLog::default()));
    let expected_state = WaitForCommand {
        condition: WaitCondition::Element {
            target: Box::new(TargetSpec {
                role: Some("alert".into()),
                ..TargetSpec::default()
            }),
            state: types::ElementState::Visible,
        },
        timeout_ms: 1_000,
    };
    let browser = FakeBrowser {
        candidates: Arc::new(vec![button("Submit")]),
        calls: Arc::clone(&calls),
        click_evidence: vec![Evidence::Element {
            selector: "#Submit".into(),
            text: None,
        }],
        click_error: None,
        wait_evidence: Vec::new(),
        wait_error: Some(CommandError {
            code: ErrorCode::WaitConditionTimedOut,
            message: "condition did not hold within 1000ms".into(),
            layer: types::ErrorLayer::Page,
            retryable: true,
        }),
    };

    let outcome = IntentEngine::execute(
        &submit("Submit", Some("button"), expected_state),
        &PageId::new(),
        &browser,
        &VisionContext::default(),
    )
    .await;

    let IntentOutcome::Failed { error, evidence } = outcome else {
        panic!("expected Failed, got {outcome:?}");
    };
    // The click landed; the failure is verification, and a blind retry would
    // duplicate the POST.
    assert_eq!(error.code, ErrorCode::VerificationFailed);
    assert!(!error.retryable);
    assert!(error.message.contains("submit click landed"), "{error:?}");
    assert!(
        error.message.contains("Do not resubmit blindly"),
        "{error:?}"
    );
    assert!(error.message.contains("element"), "{error:?}");
    let record = evidence.iter().find_map(|item| match item {
        Evidence::IntentExecution { record } => Some(record),
        _ => None,
    });
    assert_eq!(
        record.expect("IntentExecution").verification,
        "verifyFailed"
    );
    let log = calls.lock().expect("call log");
    assert_eq!(log.clicks.len(), 1);
    // Element conditions get a pre-check wait plus the post-act wait.
    assert_eq!(log.waits.len(), 2);
}

/// A submit that lands on a page asking to confirm an email address through a
/// link is the next step, named with where the link went.
#[tokio::test]
async fn submit_and_verify_names_an_email_link_step_instead_of_failing_verification() {
    let calls = Arc::new(Mutex::new(CallLog {
        inspection_evidence: vec![Evidence::Inspection {
            selector: None,
            url: "https://example.test/verify".into(),
            title: "Verify".into(),
            text: "Check your email\nWe sent a verification link to j***@example.test. \
                   Click the link to activate your account."
                .into(),
            html: None,
            truncated: false,
        }],
        ..CallLog::default()
    }));
    let browser = FakeBrowser {
        candidates: Arc::new(vec![button("Submit")]),
        calls: Arc::clone(&calls),
        click_evidence: Vec::new(),
        click_error: None,
        wait_evidence: Vec::new(),
        wait_error: Some(CommandError {
            code: ErrorCode::WaitConditionTimedOut,
            message: "url did not match within 1000ms".into(),
            layer: types::ErrorLayer::Page,
            retryable: true,
        }),
    };

    let outcome = IntentEngine::execute(
        &submit("Submit", Some("button"), thanks_wait()),
        &PageId::new(),
        &browser,
        &VisionContext::default(),
    )
    .await;

    let IntentOutcome::Failed { error, .. } = outcome else {
        panic!("expected Failed, got {outcome:?}");
    };
    assert_eq!(error.code, ErrorCode::VerificationLinkRequired);
    assert!(!error.retryable);
    assert!(
        error
            .message
            .contains("We sent a verification link to j***@example.test"),
        "{error:?}"
    );
}

/// A dialog that opens instead of the expected state is named in the
/// verification failure, which still never invites a resubmit.
#[tokio::test]
async fn submit_and_verify_names_a_dialog_that_opened_instead_of_the_expected_state() {
    let calls = Arc::new(Mutex::new(CallLog {
        candidates_after_click: Some(vec![
            button("Submit"),
            Candidate {
                role: Some("dialog".into()),
                css: None,
                ..button("Confirm")
            },
        ]),
        ..CallLog::default()
    }));
    let browser = FakeBrowser {
        candidates: Arc::new(vec![button("Submit")]),
        calls: Arc::clone(&calls),
        click_evidence: Vec::new(),
        click_error: None,
        wait_evidence: Vec::new(),
        wait_error: Some(CommandError {
            code: ErrorCode::WaitConditionTimedOut,
            message: "condition did not hold within 1000ms".into(),
            layer: types::ErrorLayer::Page,
            retryable: true,
        }),
    };

    let outcome = IntentEngine::execute(
        &submit("Submit", Some("button"), thanks_wait()),
        &PageId::new(),
        &browser,
        &VisionContext::default(),
    )
    .await;

    let IntentOutcome::Failed { error, evidence } = outcome else {
        panic!("expected Failed, got {outcome:?}");
    };
    assert_eq!(error.code, ErrorCode::VerificationFailed);
    assert!(error.message.contains("a dialog opened"), "{error:?}");
    assert!(
        error.message.contains("Do not resubmit blindly"),
        "{error:?}"
    );
    let record = evidence
        .iter()
        .find_map(|item| match item {
            Evidence::IntentExecution { record } => Some(record),
            _ => None,
        })
        .expect("IntentExecution");
    assert_eq!(record.verification, "dialogOpened");
    assert!(
        record
            .candidates
            .iter()
            .any(|candidate| candidate.role.as_deref() == Some("dialog")),
        "{:?}",
        record.candidates
    );
    assert_eq!(calls.lock().expect("call log").clicks.len(), 1);
}

/// An ambiguous post-act wait target after the click landed is
/// `VerificationFailed`, not a retryable `TargetAmbiguous`.
#[tokio::test]
async fn submit_and_verify_recodes_ambiguous_postclick_wait_as_verification_failed() {
    let calls = Arc::new(Mutex::new(CallLog::default()));
    let expected_state = WaitForCommand {
        condition: WaitCondition::Element {
            target: Box::new(TargetSpec {
                role: Some("alert".into()),
                ..TargetSpec::default()
            }),
            state: types::ElementState::Visible,
        },
        timeout_ms: 1_000,
    };
    let browser = FakeBrowser {
        candidates: Arc::new(vec![button("Submit")]),
        calls: Arc::clone(&calls),
        click_evidence: vec![Evidence::Element {
            selector: "#Submit".into(),
            text: None,
        }],
        click_error: None,
        wait_evidence: Vec::new(),
        wait_error: Some(CommandError {
            code: ErrorCode::TargetAmbiguous,
            message: "target is ambiguous: alert \"\" score=10".into(),
            layer: types::ErrorLayer::Page,
            retryable: true,
        }),
    };

    let outcome = IntentEngine::execute(
        &submit("Submit", Some("button"), expected_state),
        &PageId::new(),
        &browser,
        &VisionContext::default(),
    )
    .await;

    let IntentOutcome::Failed { error, .. } = outcome else {
        panic!("expected Failed, got {outcome:?}");
    };
    assert_eq!(error.code, ErrorCode::VerificationFailed);
    assert!(!error.retryable);
    assert!(error.message.contains("submit click landed"), "{error:?}");
    assert!(
        error.message.contains("Do not resubmit blindly"),
        "{error:?}"
    );
    let log = calls.lock().expect("call log");
    assert_eq!(log.clicks.len(), 1, "the click ran exactly once");
}

#[tokio::test]
async fn submit_and_verify_refuses_a_pre_satisfied_expected_state_without_clicking() {
    let calls = Arc::new(Mutex::new(CallLog::default()));
    let expected_state = WaitForCommand {
        condition: WaitCondition::Text {
            target: Box::new(TargetSpec {
                role: Some("main".into()),
                ..TargetSpec::default()
            }),
            matcher: TextMatch::Contains("verify it in the embedded preview".into()),
        },
        timeout_ms: 5_000,
    };
    let browser = FakeBrowser {
        candidates: Arc::new(vec![button("Confirm")]),
        calls: Arc::clone(&calls),
        click_evidence: Vec::new(),
        click_error: None,
        wait_evidence: vec![Evidence::Wait {
            condition: expected_state.condition.clone(),
            elapsed_ms: 0,
            observations: 1,
            excluded_classes: Vec::new(),
            observed: None,
        }],
        wait_error: None,
    };

    let outcome = IntentEngine::execute(
        &submit("Confirm", Some("button"), expected_state),
        &PageId::new(),
        &browser,
        &VisionContext::default(),
    )
    .await;

    let IntentOutcome::Failed { error, evidence } = outcome else {
        panic!("expected Failed, got {outcome:?}");
    };
    assert_eq!(error.code, ErrorCode::ExpectedStatePreSatisfied);
    assert!(!error.retryable);
    assert!(error.message.contains("already held"), "{error:?}");
    let record = evidence.iter().find_map(|item| match item {
        Evidence::IntentExecution { record } => Some(record),
        _ => None,
    });
    assert_eq!(
        record.expect("IntentExecution").verification,
        "verifyPreSatisfied"
    );
    let log = calls.lock().expect("call log");
    assert!(log.clicks.is_empty(), "no click may fire: {:?}", log.clicks);
    assert_eq!(log.waits.len(), 1, "only the pre-check wait");
    assert!(
        log.waits[0].timeout_ms >= 2_000,
        "pre-check must allow late-rendered static content, got {}ms",
        log.waits[0].timeout_ms
    );
}

#[tokio::test]
async fn submit_and_verify_skips_the_pre_check_for_url_conditions() {
    let calls = Arc::new(Mutex::new(CallLog::default()));
    let expected_state = thanks_wait();
    let browser = FakeBrowser {
        candidates: Arc::new(vec![button("Submit")]),
        calls: Arc::clone(&calls),
        click_evidence: vec![Evidence::Element {
            selector: "#Submit".into(),
            text: None,
        }],
        click_error: None,
        wait_evidence: vec![Evidence::Wait {
            condition: expected_state.condition.clone(),
            elapsed_ms: 2,
            observations: 1,
            excluded_classes: Vec::new(),
            observed: None,
        }],
        wait_error: None,
    };

    let outcome = IntentEngine::execute(
        &submit("Submit", Some("button"), expected_state),
        &PageId::new(),
        &browser,
        &VisionContext::default(),
    )
    .await;

    assert!(
        matches!(outcome, IntentOutcome::Completed { .. }),
        "url conditions legitimately pre-hold: {outcome:?}"
    );
    let log = calls.lock().expect("call log");
    assert_eq!(log.clicks.len(), 1);
    assert_eq!(log.waits.len(), 1, "no pre-check wait for url conditions");
}

#[tokio::test(start_paused = true)]
async fn submit_disappearance_checks_the_live_control_without_waiting_for_a_timeout() {
    let calls = Arc::new(Mutex::new(CallLog {
        observe_submit_disappearance: true,
        ..CallLog::default()
    }));
    let browser = FakeBrowser {
        candidates: Arc::new(vec![button("Submit")]),
        calls: Arc::clone(&calls),
        click_evidence: Vec::new(),
        click_error: None,
        wait_evidence: Vec::new(),
        wait_error: None,
    };
    let expected_state = WaitForCommand {
        condition: WaitCondition::Element {
            target: Box::new(TargetSpec {
                css: Some("#Submit".into()),
                ..TargetSpec::default()
            }),
            state: types::ElementState::Detached,
        },
        timeout_ms: 5_000,
    };
    let started = tokio::time::Instant::now();
    let outcome = IntentEngine::execute(
        &submit("Submit", Some("button"), expected_state.clone()),
        &PageId::new(),
        &browser,
        &VisionContext::default(),
    )
    .await;
    assert!(
        matches!(outcome, IntentOutcome::Completed { .. }),
        "{outcome:?}"
    );
    let elapsed = started.elapsed().as_millis();
    assert!(elapsed < 200, "submit took {elapsed}ms");
    let log = calls.lock().expect("call log");
    assert_eq!(log.clicks.len(), 1);
    assert_eq!(log.waits.len(), 2);
    assert_eq!(log.waits[1], expected_state);
}
