//! Vision escalation and challenge solve. IntentEngine stays the execute seam.

use super::*;

/// Vision-primary challenge solving. There is no DOM resolution phase: the
/// loop is screenshot → propose → act → reassess until the model reports
/// `challengeSolved` or the deadline passes. Small local models emit a dud
/// (unparseable, low-confidence) every few rounds, so a transient provider
/// error or a below-floor proposal costs one attempt and the loop
/// reassesses; only the deadline is terminal for those. Fails closed on the
/// paths that would act on an unverifiable proposal: a disallowed action or
/// a failed act ends the intent immediately.
pub(super) async fn execute_solve_challenge(
    page_id: &PageId,
    browser: &dyn IntentBrowser,
    vision: &VisionContext,
    purpose: String,
    timeout_ms: u64,
) -> IntentOutcome {
    let plan_summary = format!("solveChallenge timeout_ms={timeout_ms}");
    // Site-level prior: which challenge kind has been attempted most for
    // this site. Read-only hint; the loop still detects from the frame.
    let challenge_prior = match (&vision.context_store, &vision.prompt_context) {
        (Some(store), Some(ctx)) => match ctx.url.as_deref().and_then(context_store::site_key) {
            Some(key) => store.challenge_prior(&key).await.map(|(kind, _stats)| kind),
            None => None,
        },
        _ => None,
    };
    // Purpose handed to the provider: the caller's purpose plus the site
    // prior when the graph has seen this site before. Evidence keeps the
    // original purpose so journals stay caller-shaped.
    let propose_purpose = match challenge_prior.as_deref() {
        Some(kind) => {
            format!("{purpose} Known challenge type for this site from prior runs: {kind}.")
        }
        None => purpose.clone(),
    };
    let gates_open = vision.session_ok && vision.capability_ok;
    let Some(assist) = vision.assist.as_ref().filter(|_| gates_open) else {
        let reason = if !vision.session_ok {
            "vision assist is off for this session (executionPolicy.visionAssist)"
        } else if !vision.capability_ok {
            "the principal lacks the vision:assist capability"
        } else {
            "no vision provider is configured"
        };
        return IntentOutcome::Failed {
            error: CommandError {
                code: ErrorCode::VisionAssistDenied,
                message: format!("solveChallenge requires vision assist; {reason}"),
                layer: ErrorLayer::Page,
                retryable: false,
            },
            evidence: vec![intent_evidence(execution_record(
                "solveChallenge",
                Some(purpose),
                plan_summary,
                Vec::new(),
                None,
                "visionDenied",
            ))],
        };
    };

    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
    // Executed actions accumulate across iterations; only the latest
    // screenshot's evidence is reported, so a long grid solve does not
    // flood the journal with stale frames.
    let mut act_evidence: Vec<Evidence> = Vec::new();
    let mut attempts = 0_u32;
    // The most recent transient dud (provider error or below-floor
    // proposal), reported when the deadline is what finally ends the loop.
    let mut last_transient: Option<String> = None;
    loop {
        if std::time::Instant::now() >= deadline {
            let transient = last_transient
                .as_deref()
                .map(|message| format!("; last transient failure: {message}"))
                .unwrap_or_default();
            return IntentOutcome::Failed {
                error: CommandError {
                    code: ErrorCode::DeadlineExceeded,
                    message: format!(
                        "challenge not solved within {timeout_ms}ms ({attempts} attempts){transient}"
                    ),
                    layer: ErrorLayer::Page,
                    retryable: false,
                },
                evidence: {
                    let mut evidence = std::mem::take(&mut act_evidence);
                    evidence.push(intent_evidence(execution_record(
                        "solveChallenge",
                        Some(purpose),
                        plan_summary,
                        Vec::new(),
                        None,
                        format!("solveTimeout attempts={attempts}"),
                    )));
                    evidence
                },
            };
        }
        attempts += 1;

        let (png, mut screenshot_evidence) = match browser
            .capture_screenshot(
                page_id,
                &CaptureScreenshotCommand {
                    mode: ScreenshotMode::Viewport,
                    max_edge: None,
                },
            )
            .await
        {
            Ok(result) => result,
            Err(error) => {
                // Transient like any other dud: a renderer crash-and-recover
                // makes one capture fail while the page lives on. A truly
                // dead page keeps failing and the deadline reports it.
                last_transient = Some(format!("vision screenshot failed: {}", error.message));
                tokio::time::sleep(std::time::Duration::from_millis(SOLVE_POLL_INTERVAL_MS)).await;
                continue;
            }
        };

        let frame_width = frame_width(Some(&png));
        let propose_started = std::time::Instant::now();
        let metric_context = assist.operational_metrics();
        let proposal = match assist
            .propose(VisionProposeRequest {
                purpose: propose_purpose.clone(),
                intent_kind: "solveChallenge".into(),
                screenshot_png: Some(png),
                corpus_screenshot_png: None,
                stuck: StuckKind::ChallengePresent,
                context: vision.prompt_context.clone(),
            })
            .await
        {
            Ok(proposal) => proposal,
            Err(error) => {
                // Transient: small local models emit an unparseable or
                // off-schema reply every few rounds. Cost one attempt and
                // reassess rather than killing the whole budget.
                record_vision_metric(
                    metric_context.as_ref(),
                    propose_started.elapsed().as_millis() as u64,
                    None,
                    VisionProposalOutcome::Failed,
                    None,
                );
                last_transient = Some(format!("vision propose failed: {}", error.message));
                tokio::time::sleep(std::time::Duration::from_millis(SOLVE_POLL_INTERVAL_MS)).await;
                continue;
            }
        };
        let provider_latency_ms = propose_started.elapsed().as_millis() as u64;
        let proposal_hash = proposal_sha256(&proposal);

        if proposal.confidence < VISION_CONFIDENCE_FLOOR {
            // Below-floor is the model saying "not sure" — the correct next
            // step in a solve loop is a reassess, not a terminal failure.
            record_vision_metric(
                metric_context.as_ref(),
                provider_latency_ms,
                Some(proposal.confidence),
                VisionProposalOutcome::Rejected,
                Some(VerificationMetricResult::OtherRejected),
            );
            last_transient = Some(format!(
                "vision proposal confidence {:.2} below floor {VISION_CONFIDENCE_FLOOR}",
                proposal.confidence
            ));
            tokio::time::sleep(std::time::Duration::from_millis(SOLVE_POLL_INTERVAL_MS)).await;
            continue;
        }

        match &proposal.action {
            VisionAction::ChallengeSolved => {
                record_vision_metric(
                    metric_context.as_ref(),
                    provider_latency_ms,
                    Some(proposal.confidence),
                    VisionProposalOutcome::Accepted,
                    Some(VerificationMetricResult::Accepted),
                );
                let mut evidence = std::mem::take(&mut act_evidence);
                evidence.append(&mut screenshot_evidence);
                let artifact_ids = artifact_ids_from(&evidence);
                evidence.push(intent_evidence(execution_record_with_path(
                    "solveChallenge",
                    Some(purpose),
                    plan_summary,
                    Vec::new(),
                    None,
                    format!("challengeSolved attempts={attempts}"),
                    ResolutionDetails {
                        path: IntentResolutionPath::VisionFallback,
                        vision_proposal_sha256: Some(proposal_hash),
                        artifact_ids,
                    },
                )));
                return IntentOutcome::Completed { evidence };
            }
            action @ VisionAction::Click { .. } => {
                record_vision_metric(
                    metric_context.as_ref(),
                    provider_latency_ms,
                    Some(proposal.confidence),
                    VisionProposalOutcome::Accepted,
                    Some(VerificationMetricResult::Accepted),
                );
                let action =
                    vision_click::scale_action(page_id, browser, frame_width, action).await;
                match execute_vision_action(
                    page_id,
                    browser,
                    "solveChallenge",
                    &action,
                    &[],
                    &[],
                    &ActionContext::default(),
                )
                .await
                {
                    Ok(mut step_evidence) => {
                        act_evidence.append(&mut step_evidence);
                    }
                    Err(error) => {
                        let mut evidence = std::mem::take(&mut act_evidence);
                        evidence.append(&mut screenshot_evidence);
                        evidence.push(intent_evidence(execution_record_with_path(
                            "solveChallenge",
                            Some(purpose),
                            plan_summary.clone(),
                            Vec::new(),
                            None,
                            format!("visionActFailed attempts={attempts}"),
                            ResolutionDetails {
                                path: IntentResolutionPath::VisionFallback,
                                vision_proposal_sha256: Some(proposal_hash),
                                artifact_ids: artifact_ids_from(&screenshot_evidence),
                            },
                        )));
                        return IntentOutcome::Failed {
                            error: CommandError {
                                code: ErrorCode::VisionAssistFailed,
                                message: format!("vision act failed: {}", error.message),
                                layer: ErrorLayer::Page,
                                retryable: false,
                            },
                            evidence,
                        };
                    }
                }
            }
            other => {
                let mut evidence = std::mem::take(&mut act_evidence);
                evidence.append(&mut screenshot_evidence);
                return IntentOutcome::Failed {
                    error: CommandError {
                        code: ErrorCode::VisionAssistFailed,
                        message: format!(
                            "vision action {other:?} is not allowed for solveChallenge"
                        ),
                        layer: ErrorLayer::Page,
                        retryable: false,
                    },
                    evidence,
                };
            }
        }

        tokio::time::sleep(std::time::Duration::from_millis(SOLVE_POLL_INTERVAL_MS)).await;
    }
}

pub(super) async fn escalate_with_vision(
    report: StuckReport<'_>,
    stuck_evidence: Evidence,
    prior_evidence: Vec<Evidence>,
    page_id: &PageId,
    browser: &dyn IntentBrowser,
    assist: &dyn VisionAssist,
    vision: &VisionContext,
) -> IntentOutcome {
    let prompt_context = vision.prompt_context.clone();
    let corpus = vision.corpus.clone();
    let StuckReport {
        intent_kind,
        kind,
        purpose,
        plan_summary,
        candidates,
        verification,
        action_context,
        ..
    } = report;
    let ranking_started = std::time::Instant::now();
    let (candidates, context_ranking) =
        rank_candidates_from_context(vision, intent_kind, candidates).await;
    if let (Some(ranking), Some((metrics, _))) = (context_ranking, assist.operational_metrics()) {
        metrics.record_context_lookup(ranking.outcome);
        metrics.record_context_candidate_ranking(ContextCandidateRankingMetric {
            source: ranking.source,
            outcome: ranking.outcome,
            latency_ms: ranking_started.elapsed().as_millis() as u64,
        });
    }
    let context_ranked = context_ranking.is_some();
    tracing::info!(intent = intent_kind, trigger = "stuck", "vision.escalation");
    // `stuck_evidence` is prefixed onto failure evidence only, never onto a Completed one.
    let mut base_evidence = prior_evidence.clone();
    base_evidence.push(stuck_evidence);

    // The window is the top 5 window-eligible candidates, less the slots
    // taken by on-screen controls the purpose names that no candidate does;
    // those follow the candidates, so an index past them clicks a screen control.
    let screen = if clicks_candidates(intent_kind) && !action_context.requires_follow_candidate() {
        screen_window(
            browser.screen_controls(page_id).await,
            purpose.as_deref(),
            &candidates,
        )
    } else {
        Vec::new()
    };
    let prompt_candidates: Vec<types::CandidateEvidence> = candidates
        .iter()
        .filter(|candidate| {
            vision_window_eligible(candidate.role.as_deref(), candidate.name.as_deref())
        })
        .take(5 - screen.len())
        .cloned()
        .collect();
    let mut context = prompt_context;
    if !candidates.is_empty() || !screen.is_empty() {
        let block = context.get_or_insert_with(crate::VisionPromptContext::default);
        block.candidates = prompt_candidates
            .iter()
            .map(|candidate| crate::VisionPromptCandidate {
                role: candidate.role.clone().expect("gated role"),
                name: candidate.name.clone().expect("gated name"),
                ordinal: None,
            })
            .chain(screen.iter().map(|control| crate::VisionPromptCandidate {
                role: "button".into(),
                name: control.name.clone(),
                ordinal: None,
            }))
            .collect();
    }
    let window = context
        .as_ref()
        .map_or(&[][..], |context| &context.candidates[..]);
    let (png, mut screenshot_evidence) = if assist.needs_image(intent_kind, window).await {
        match browser
            .capture_screenshot(
                page_id,
                &CaptureScreenshotCommand {
                    mode: ScreenshotMode::Viewport,
                    max_edge: None,
                },
            )
            .await
        {
            Ok((png, evidence)) => (Some(png), evidence),
            Err(error) => {
                return IntentOutcome::Failed {
                    error: CommandError {
                        code: ErrorCode::VisionAssistFailed,
                        message: format!("vision screenshot failed: {}", error.message),
                        layer: ErrorLayer::Page,
                        retryable: false,
                    },
                    evidence: base_evidence,
                };
            }
        }
    } else {
        (None, Vec::new())
    };
    let (event, corpus_screenshot_png) = CorpusEvent::prepare(
        corpus.as_ref(),
        browser,
        page_id,
        assist.collects_training_data(),
        context.as_ref(),
        candidates.iter().filter_map(|candidate| {
            Some((
                candidate.role.as_deref()?,
                candidate.name.as_deref()?,
                candidate.ordinal.is_some(),
            ))
        }),
    )
    .await;
    let frame_width = frame_width(png.as_deref());
    let propose_started = std::time::Instant::now();
    let metric_context = assist.operational_metrics();
    let proposal = match assist
        .propose(VisionProposeRequest {
            purpose: purpose.clone().unwrap_or_default(),
            intent_kind: intent_kind.to_owned(),
            screenshot_png: png,
            corpus_screenshot_png,
            stuck: kind,
            context,
        })
        .await
    {
        Ok(proposal) => proposal,
        Err(error) => {
            record_context_ranked_vision_metric(
                metric_context.as_ref(),
                context_ranked,
                propose_started.elapsed().as_millis() as u64,
                None,
                VisionProposalOutcome::Failed,
                None,
            );
            let mut evidence = base_evidence;
            evidence.append(&mut screenshot_evidence);
            return IntentOutcome::Failed {
                error: CommandError {
                    code: ErrorCode::VisionAssistFailed,
                    message: format!("vision propose failed: {}", error.message),
                    layer: ErrorLayer::Page,
                    retryable: false,
                },
                evidence,
            };
        }
    };

    let provider_latency_ms = propose_started.elapsed().as_millis() as u64;
    tracing::info!(
        intent = intent_kind,
        latency_ms = provider_latency_ms,
        "vision.provider_round_trip"
    );
    let proposal_hash = proposal_sha256(&proposal);
    if proposal.confidence < VISION_CONFIDENCE_FLOOR {
        record_context_ranked_vision_metric(
            metric_context.as_ref(),
            context_ranked,
            provider_latency_ms,
            Some(proposal.confidence),
            VisionProposalOutcome::Rejected,
            Some(VerificationMetricResult::OtherRejected),
        );
        tracing::info!(
            intent = intent_kind,
            confidence = proposal.confidence,
            "vision.rejection_floor"
        );
        event
            .record(
                purpose.as_deref().unwrap_or_default(),
                intent_kind,
                kind,
                &proposal,
                DecisionOutcome::Rejected,
            )
            .await;
        let mut evidence = base_evidence;
        evidence.append(&mut screenshot_evidence);
        evidence.push(intent_evidence(execution_record_with_path(
            intent_kind,
            purpose,
            plan_summary,
            candidates,
            None,
            format!(
                "visionConfidenceBelowFloor:{:.2}<{VISION_CONFIDENCE_FLOOR}",
                proposal.confidence
            ),
            ResolutionDetails {
                path: IntentResolutionPath::VisionFallback,
                vision_proposal_sha256: Some(proposal_hash),
                artifact_ids: artifact_ids_from(&screenshot_evidence),
            },
        )));
        return IntentOutcome::Failed {
            error: CommandError {
                code: ErrorCode::VisionAssistFailed,
                message: format!(
                    "vision proposal confidence {:.2} below floor {VISION_CONFIDENCE_FLOOR}",
                    proposal.confidence
                ),
                layer: ErrorLayer::Page,
                retryable: false,
            },
            evidence,
        };
    }

    // The model indexes into the exact list the prompt carried; resolve
    // against that same view.
    let mut action = proposal.action.clone();
    let mut resolved = None;
    match vision_click::place_click(
        page_id,
        browser,
        frame_width,
        &proposal.action,
        vision_click::PlacePolicy::Snap,
    )
    .await
    {
        vision_click::PlacedClick::Click {
            x,
            y,
            resolved: hit,
        } => {
            action = VisionAction::Click { x, y };
            // Activation may navigate or replace the control immediately.
            resolved = hit;
        }
        vision_click::PlacedClick::Other(scaled) => action = scaled,
        vision_click::PlacedClick::Ambiguous => {
            let message = "vision pointed between controls".to_string();
            record_context_ranked_vision_metric(
                metric_context.as_ref(),
                context_ranked,
                provider_latency_ms,
                Some(proposal.confidence),
                VisionProposalOutcome::Rejected,
                Some(VerificationMetricResult::OtherRejected),
            );
            event
                .record(
                    purpose.as_deref().unwrap_or_default(),
                    intent_kind,
                    kind,
                    &proposal,
                    DecisionOutcome::Ambiguous,
                )
                .await;
            let mut evidence = base_evidence;
            evidence.append(&mut screenshot_evidence);
            evidence.push(intent_evidence(execution_record_with_path(
                intent_kind,
                purpose,
                plan_summary,
                candidates,
                None,
                format!("visionPointAmbiguous:{verification}"),
                ResolutionDetails {
                    path: IntentResolutionPath::VisionFallback,
                    vision_proposal_sha256: Some(proposal_hash),
                    artifact_ids: artifact_ids_from(&screenshot_evidence),
                },
            )));
            return IntentOutcome::Failed {
                error: CommandError {
                    code: ErrorCode::VisionAssistFailed,
                    message,
                    layer: ErrorLayer::Page,
                    retryable: false,
                },
                evidence,
            };
        }
        vision_click::PlacedClick::OnPageControl { .. }
        | vision_click::PlacedClick::Unchecked { .. } => {}
    }
    let mut act_evidence = match execute_vision_action(
        page_id,
        browser,
        intent_kind,
        &action,
        &prompt_candidates,
        &screen,
        &action_context,
    )
    .await
    {
        Ok(evidence) => evidence,
        Err(error) => {
            record_context_ranked_vision_metric(
                metric_context.as_ref(),
                context_ranked,
                provider_latency_ms,
                Some(proposal.confidence),
                VisionProposalOutcome::Rejected,
                Some(VerificationMetricResult::OtherRejected),
            );
            event
                .record(
                    purpose.as_deref().unwrap_or_default(),
                    intent_kind,
                    kind,
                    &proposal,
                    DecisionOutcome::Failed,
                )
                .await;
            let mut evidence = base_evidence;
            evidence.append(&mut screenshot_evidence);
            evidence.push(intent_evidence(execution_record_with_path(
                intent_kind,
                purpose,
                plan_summary,
                candidates,
                None,
                format!("visionActFailed:{verification}"),
                ResolutionDetails {
                    path: IntentResolutionPath::VisionFallback,
                    vision_proposal_sha256: Some(proposal_hash),
                    artifact_ids: artifact_ids_from(&screenshot_evidence),
                },
            )));
            return IntentOutcome::Failed {
                error: CommandError {
                    code: ErrorCode::VisionAssistFailed,
                    message: format!("vision act failed: {}", error.message),
                    layer: ErrorLayer::Page,
                    retryable: false,
                },
                evidence,
            };
        }
    };

    let mut evidence = prior_evidence;
    evidence.append(&mut screenshot_evidence);
    evidence.append(&mut act_evidence);
    let artifact_ids = artifact_ids_from(&evidence);
    let record = execution_record_with_path(
        intent_kind,
        purpose.clone(),
        plan_summary,
        candidates,
        None,
        "visionFallback",
        ResolutionDetails {
            path: IntentResolutionPath::VisionFallback,
            vision_proposal_sha256: Some(proposal_hash),
            artifact_ids,
        },
    );
    let outcome = action_context
        .finish(page_id, browser, evidence, record)
        .await;
    let (decision, proposal_outcome) = match &outcome {
        IntentOutcome::Completed { .. } => (
            DecisionOutcome::Completed(resolved),
            VisionProposalOutcome::Accepted,
        ),
        IntentOutcome::Failed { .. } => {
            (DecisionOutcome::Unverified, VisionProposalOutcome::Rejected)
        }
    };
    event
        .record(
            purpose.as_deref().unwrap_or_default(),
            intent_kind,
            kind,
            &proposal,
            decision,
        )
        .await;
    record_context_ranked_vision_metric(
        metric_context.as_ref(),
        context_ranked,
        provider_latency_ms,
        Some(proposal.confidence),
        proposal_outcome,
        Some(verification_metric(&outcome)),
    );
    outcome
}
