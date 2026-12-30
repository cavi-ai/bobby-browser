//! Submit-and-verify: locate the control, click once, then wait for the expected state.

use super::*;

pub(super) async fn submit_pre_satisfied(
    page_id: &PageId,
    browser: &dyn IntentBrowser,
    expected: Option<&WaitForCommand>,
    control: &TargetSpec,
) -> bool {
    let Some(expected) = expected else {
        return false;
    };
    match &expected.condition {
        WaitCondition::Text { .. } | WaitCondition::Value { .. } => {}
        WaitCondition::Element { target, state } => {
            let present = match state {
                types::ElementState::Detached => Some(types::ElementState::Attached),
                types::ElementState::Hidden => Some(types::ElementState::Visible),
                _ => None,
            };
            if let Some(state) = present {
                let same_id = control.css.as_ref().is_some_and(|css| {
                    css.strip_prefix('#').is_some_and(|id| {
                        !id.is_empty()
                            && id
                                .bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                    }) && **target
                        == (TargetSpec {
                            css: Some(css.clone()),
                            frame_path: control.frame_path.clone(),
                            shadow_path: control.shadow_path.clone(),
                            ..TargetSpec::default()
                        })
                });
                if (target.as_ref() == control || same_id)
                    && browser
                        .wait_for(
                            page_id,
                            &WaitForCommand {
                                condition: WaitCondition::Element {
                                    target: target.clone(),
                                    state,
                                },
                                timeout_ms: 100,
                            },
                        )
                        .await
                        .is_ok()
                {
                    return false;
                }
            }
        }
        _ => return false,
    }
    // Give late-rendered static content time to appear before the click.
    browser
        .wait_for(
            page_id,
            &WaitForCommand {
                condition: expected.condition.clone(),
                timeout_ms: 2_000,
            },
        )
        .await
        .is_ok()
}

pub(super) async fn execute_submit_and_verify(
    intent: &IntentCommand,
    page_id: &PageId,
    browser: &dyn IntentBrowser,
    vision: &VisionContext,
    target: TargetSpec,
    expected_state: Option<WaitForCommand>,
    command_deadline: Option<tokio::time::Instant>,
) -> IntentOutcome {
    if expected_state
        .as_ref()
        .is_some_and(|expected| matches!(expected.condition, WaitCondition::Delay { .. }))
    {
        return IntentOutcome::Failed {
            error: CommandError {
                code: ErrorCode::InvalidRequest,
                message: "submit verification requires a page state".into(),
                layer: ErrorLayer::Page,
                retryable: false,
            },
            evidence: Vec::new(),
        };
    }
    let (purpose, purpose_is_implicit_match) = match intent {
        IntentCommand::SubmitAndVerify(submit) => (
            Some(submit.purpose.clone()),
            submit.hints.accessible_name.is_none()
                && submit.hints.near_text.is_none()
                && submit.hints.ordinal.is_none(),
        ),
        _ => (None, false),
    };
    let verify_kind = expected_state.as_ref().map_or("pageChange", |expected| {
        wait_condition_kind(&expected.condition)
    });
    let plan_summary = format!("{} expected_state={verify_kind}", summarize_target(&target));
    let LocatedTarget {
        candidate,
        evidence: candidate_evidence,
        best_match_authorized,
        open_dialogs,
    } = match locate(
        page_id,
        browser,
        vision,
        LocateRequest {
            intent_kind: "submitAndVerify",
            purpose: purpose.as_deref(),
            plan_summary: &plan_summary,
            target: &target,
            mode: if purpose_is_implicit_match {
                LocateMode::SubmitPurpose
            } else {
                LocateMode::Standard
            },
        },
    )
    .await
    {
        Ok(located) => located,
        Err(outcome) => return outcome,
    };

    let fingerprint = fingerprint(page_id, &candidate);
    let resolution = Evidence::Resolution {
        target: Box::new(target.clone()),
        fingerprint: Box::new(fingerprint),
        candidates: vec![candidate_evidence.clone()],
        best_match_authorized,
    };

    let (selector, action_target) = action_target(&candidate, &target);
    let submit_control = action_target.clone();
    let click = ClickCommand {
        selector,
        target: Some(action_target),
        boundary: true,
        expected_url: expected_state.as_ref().and_then(expected_url_from_wait),
        modifiers: Vec::new(),
    };
    if submit_pre_satisfied(page_id, browser, expected_state.as_ref(), &submit_control).await {
        return IntentOutcome::Failed {
            error: CommandError {
                code: ErrorCode::ExpectedStatePreSatisfied,
                message: format!(
                    "the expected post-state ({verify_kind}) already held before the submit ran; \
                     the matcher likely hits static page copy. Strengthen expectedState \
                     to content that only appears after the submit"
                ),
                layer: ErrorLayer::Page,
                retryable: false,
            },
            evidence: vec![
                resolution,
                intent_evidence(execution_record(
                    "submitAndVerify",
                    purpose,
                    plan_summary,
                    vec![candidate_evidence],
                    None,
                    "verifyPreSatisfied",
                )),
            ],
        };
    }
    let baseline = match expected_state {
        Some(_) => page_change::Baseline::default(),
        None => page_change::baseline(page_id, browser).await,
    };
    browser.watch_network_activity(page_id).await;
    let submit_started = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
        * 1_000.0;
    let mut click_evidence = match browser.click(page_id, &click).await {
        Ok(evidence) => evidence,
        Err(error) if post_navigation_context_loss(&error) => {
            // The browser destroyed the frame execution context while the
            // click was returning. The side effect may already have landed;
            // only the post-state verification can decide. Continue to it
            // instead of reporting an unverified act failure.
            vec![Evidence::Configuration {
                name: "clickDispatch".into(),
                value: "execution context replaced; verifying expected post-state".into(),
            }]
        }
        Err(error) => {
            let candidates = act_failure_candidates(&error, candidate_evidence, open_dialogs);
            return IntentOutcome::Failed {
                error,
                evidence: vec![
                    resolution,
                    intent_evidence(execution_record(
                        "submitAndVerify",
                        purpose,
                        plan_summary,
                        candidates,
                        None,
                        "actFailed",
                    )),
                ],
            };
        }
    };

    let mut settlement_verification = "submitted";
    let waited = match &expected_state {
        Some(expected_state) => browser.wait_for(page_id, expected_state).await.and_then(|evidence| {
            if evidence.iter().any(|item| matches!(item, Evidence::Wait { condition, .. } if condition == &expected_state.condition)) {
                Ok(evidence)
            } else {
                Err(CommandError {
                    code: ErrorCode::VerificationFailed,
                    message: "the expected state produced no wait observation".into(),
                    layer: ErrorLayer::Page,
                    retryable: false,
                })
            }
        }),
        None => match page_change::await_change(
            page_id,
            browser,
            &submit_control,
            &baseline,
            command_deadline,
        )
        .await
        {
            Ok(page_change::PageChange::Changed {
                evidence,
                verification,
            }) => {
                settlement_verification = verification;
                Ok(evidence)
            }
            Ok(page_change::PageChange::Rejected { issues }) => {
                return IntentOutcome::Failed {
                    error: CommandError {
                        code: ErrorCode::VerificationFailed,
                        message: format!(
                            "the page stayed and marks fields invalid: {}. Nothing was \
                             accepted; correct these fields, then submit again",
                            page_change::describe_rejection(&issues)
                        ),
                        layer: ErrorLayer::Page,
                        retryable: false,
                    },
                    evidence: {
                        let mut evidence = vec![resolution];
                        evidence.append(&mut click_evidence);
                        evidence.push(Evidence::SubmitSettlement {
                            outcome: types::SubmitSettlementOutcome::ValidationRejected,
                        });
                        evidence.push(Evidence::FormValidation { issues });
                        evidence.push(intent_evidence(execution_record(
                            "submitAndVerify",
                            purpose,
                            plan_summary,
                            vec![candidate_evidence],
                            None,
                            "validationRejected",
                        )));
                        evidence
                    },
                };
            }
            Err(error) => Err(error),
        },
    };
    if waited.is_err() {
        click_evidence.extend(browser.network_activity(page_id, submit_started).await);
    }
    // A submit that lands on a one-time-code step is the next step of the
    // sign-in, not a failure to repair: say so, with where the code goes.
    // An expected state that held is trusted as is.
    if expected_state.is_none() || waited.is_err() {
        if let Some(step) = enter_code::read_code_step(page_id, browser, None)
            .await
            .ok()
            .flatten()
        {
            return IntentOutcome::Failed {
                error: CommandError {
                    code: ErrorCode::VerificationCodeRequired,
                    message: "the submit landed and the page now asks for a one-time code; get \
                              the code from the inbox or phone the page names, then call \
                              intent_enter_code"
                        .into(),
                    layer: ErrorLayer::Page,
                    retryable: false,
                },
                evidence: {
                    let mut evidence = vec![resolution];
                    evidence.append(&mut click_evidence);
                    evidence.push(step.evidence());
                    evidence.push(intent_evidence(execution_record(
                        "submitAndVerify",
                        purpose,
                        plan_summary,
                        vec![candidate_evidence],
                        None,
                        "codeRequired",
                    )));
                    evidence
                },
            };
        }
        let page_text = browser
            .inspect_settled_page(page_id)
            .await
            .unwrap_or_default()
            .into_iter()
            .find_map(|item| match item {
                Evidence::Inspection { text, .. } => Some(text),
                _ => None,
            })
            .unwrap_or_default();
        if let Some(hint) = crate::code_entry::link_step_hint(&page_text) {
            return IntentOutcome::Failed {
                error: CommandError {
                    code: ErrorCode::VerificationLinkRequired,
                    message: format!(
                        "the submit landed and the page asks to confirm the email address \
                         through a link it sent ({hint:?}); open that link from your own mail \
                         tool, then continue. Do not resubmit"
                    ),
                    layer: ErrorLayer::Page,
                    retryable: false,
                },
                evidence: {
                    let mut evidence = vec![resolution];
                    evidence.append(&mut click_evidence);
                    evidence.push(intent_evidence(execution_record(
                        "submitAndVerify",
                        purpose,
                        plan_summary,
                        vec![candidate_evidence],
                        None,
                        "linkRequired",
                    )));
                    evidence
                },
            };
        }
    }
    let mut wait_evidence = match waited {
        Ok(evidence) => evidence,
        Err(error) => {
            // The boundary click already landed; only the post-state
            // verification failed. Reporting the raw wait error would read as
            // "the submit failed" and invite a blind resubmit that duplicates
            // the POST. Rewrap so the effect and the safe next step are
            // explicit.
            let opened = dialogs_opened(page_id, browser, &target, &open_dialogs).await;
            let reading = read_outcome(
                page_id,
                browser,
                vision,
                purpose.as_deref(),
                command_deadline,
            )
            .await;
            let confirmed = matches!(
                reading,
                Some(Evidence::OutcomeReading {
                    outcome: types::PageOutcome::Confirmed,
                    ..
                })
            );
            let error = CommandError {
                code: if confirmed {
                    ErrorCode::ConfirmedOutsideExpectedState
                } else {
                    ErrorCode::VerificationFailed
                },
                message: format!(
                    "submit click landed but the expected post-state did not hold ({}): {}{}{}. \
                     Do not resubmit blindly — inspect the page for a server rejection or \
                     confirmation, then re-verify with intent_wait_for_state or correct the \
                     rejected fields",
                    verify_kind,
                    error.message,
                    if opened.is_empty() {
                        ""
                    } else {
                        "; a dialog opened over the page"
                    },
                    reading
                        .as_ref()
                        .map(|reading| format!("; {}", describe_outcome_reading(reading)))
                        .unwrap_or_default()
                ),
                layer: error.layer,
                retryable: false,
            };
            if reading.is_some() {
                click_evidence.extend(viewport_screenshot(page_id, browser).await);
            }
            click_evidence.extend(reading);
            let verification = if opened.is_empty() {
                "verifyFailed"
            } else {
                "dialogOpened"
            };
            let mut candidates = vec![candidate_evidence];
            candidates.extend(opened);
            return IntentOutcome::Failed {
                error,
                evidence: {
                    let mut evidence = vec![resolution];
                    evidence.append(&mut click_evidence);
                    evidence.push(intent_evidence(execution_record(
                        "submitAndVerify",
                        purpose,
                        plan_summary,
                        candidates,
                        None,
                        verification,
                    )));
                    evidence
                },
            };
        }
    };

    // A network-quiet postcondition is deliberately copy-independent. Once it
    // settles, return the bounded post-submit inspection and classify visible
    // client-side validation as a recoverable outcome. The boundary click has
    // already happened exactly once, so a validation rejection is data for the
    // caller to repair, not a tool error that could invite a blind resubmit.
    if matches!(
        expected_state.as_ref().map(|expected| &expected.condition),
        Some(WaitCondition::NetworkQuiet { .. })
    ) {
        // Inspect first. Network-idle can become true just before the browser
        // commits the response-driven DOM update; the bounded inspection is a
        // page round trip that observes that render before validation is
        // classified. Checking aria-invalid first can read the rejected form
        // that is about to be replaced by a success state.
        let mut inspection_evidence = match browser.inspect_settled_page(page_id).await {
            Ok(evidence) => evidence,
            Err(error) => {
                return IntentOutcome::Failed {
                    error,
                    evidence: {
                        let mut evidence = vec![resolution];
                        evidence.append(&mut click_evidence);
                        evidence.append(&mut wait_evidence);
                        evidence.push(intent_evidence(execution_record(
                            "submitAndVerify",
                            purpose,
                            plan_summary,
                            vec![candidate_evidence],
                            None,
                            "inspectFailed",
                        )));
                        evidence
                    },
                };
            }
        };
        let settlement = match submit_settlement::observe(page_id, browser, None).await {
            Ok(settlement) => settlement,
            Err(error) => {
                return IntentOutcome::Failed {
                    error,
                    evidence: {
                        let mut evidence = vec![resolution];
                        evidence.append(&mut click_evidence);
                        evidence.append(&mut wait_evidence);
                        evidence.append(&mut inspection_evidence);
                        evidence.push(intent_evidence(execution_record(
                            "submitAndVerify",
                            purpose,
                            plan_summary,
                            vec![candidate_evidence],
                            None,
                            "verifyFailed",
                        )));
                        evidence
                    },
                };
            }
        };
        // DidNotLook is not an empty issue list: the expected state held, and
        // the form was not read, so this does not claim the submit settled.
        if let submit_settlement::Observation::Looked(issues) = settlement.issues {
            let outcome = if issues.is_empty() {
                types::SubmitSettlementOutcome::Settled
            } else {
                settlement_verification = "validationRejected";
                types::SubmitSettlementOutcome::ValidationRejected
            };
            wait_evidence.push(Evidence::SubmitSettlement { outcome });
            if !issues.is_empty() {
                wait_evidence.push(Evidence::FormValidation { issues });
            }
        }
        wait_evidence.append(&mut inspection_evidence);
    }

    let wait_elapsed_ms = wait_evidence.iter().find_map(|item| match item {
        Evidence::Wait { elapsed_ms, .. } => Some(*elapsed_ms),
        _ => None,
    });

    let mut evidence = vec![resolution];
    evidence.append(&mut click_evidence);
    evidence.append(&mut wait_evidence);
    evidence.extend(
        read_outcome(
            page_id,
            browser,
            vision,
            purpose.as_deref(),
            command_deadline,
        )
        .await,
    );
    evidence.push(intent_evidence(execution_record(
        "submitAndVerify",
        purpose,
        plan_summary,
        vec![candidate_evidence],
        wait_elapsed_ms,
        settlement_verification,
    )));
    IntentOutcome::Completed { evidence }
}
