use super::*;

pub(super) struct PrefillField<'a> {
    pub(super) plan: &'a CompleteFormFieldPlan,
    pub(super) scoped_key: Option<String>,
}

impl PrefillField<'_> {
    fn key(&self) -> &str {
        self.scoped_key.as_deref().unwrap_or(&self.plan.purpose)
    }
}

pub(super) fn form_fields(fields: &[CompleteFormFieldPlan]) -> Vec<PrefillField<'_>> {
    let purposes: Vec<_> = fields
        .iter()
        .map(|field| field.purpose.trim().to_lowercase())
        .collect();
    let mut seen = BTreeSet::new();
    let repeated: BTreeSet<_> = purposes
        .iter()
        .filter(|purpose| !seen.insert(*purpose))
        .collect();
    let scope = (!repeated.is_empty()).then(types::CommandId::new);
    fields
        .iter()
        .zip(&purposes)
        .enumerate()
        .map(|(index, (plan, purpose))| PrefillField {
            plan,
            scoped_key: scope
                .as_ref()
                .filter(|_| repeated.contains(purpose))
                .map(|scope| format!("complete-form:{}:{index}", scope.0)),
        })
        .collect()
}

struct PrefillRequest {
    key: String,
    purpose: String,
    stuck: StuckKind,
    context: Option<crate::VisionPromptContext>,
    context_ranked: bool,
}

const PREFILL_CONCURRENCY_LIMIT: usize = 4;

/// Only a started, unfinished provider request counts as cancelled. Kept
/// inside each buffered future so queued requests are never counted.
struct PrefillRequestCancellation {
    metrics: Option<OperationalMetrics>,
}

impl PrefillRequestCancellation {
    fn complete(mut self) {
        self.metrics = None;
    }
}

impl Drop for PrefillRequestCancellation {
    fn drop(&mut self) {
        if let Some(metrics) = &self.metrics {
            metrics.record_prefill(observability::PrefillOutcome::RequestCancelled);
        }
    }
}

/// Preflights fields without mutating the page, then asks vision only for
/// fields the deterministic resolver cannot settle, up to the cache capacity.
/// Candidate identities are cached; typed values remain in the runtime and
/// are applied only when the field executes.
pub(super) async fn proactive_prefill(
    page_id: &PageId,
    browser: &dyn IntentBrowser,
    vision: &VisionContext,
    fields: &[PrefillField<'_>],
    prefill_deadline: Option<tokio::time::Instant>,
) {
    let (Some(proposals), Some(assist)) = (&vision.proposals, &vision.assist) else {
        return;
    };
    if !vision.session_ok || !vision.capability_ok {
        return;
    }
    let Some(generation) = proposals.proposal_generation(page_id) else {
        return;
    };
    let metric_context = assist.operational_metrics();
    let record = |outcome| {
        if let Some((metrics, _)) = &metric_context {
            metrics.record_prefill(outcome);
        }
    };
    // Tokio timeouts may poll a ready future even after their deadline.
    // An exhausted budget must not start speculative browser/provider work.
    if prefill_deadline.is_some_and(|deadline| deadline <= tokio::time::Instant::now()) {
        record(observability::PrefillOutcome::BudgetExhausted);
        tracing::info!(completed = 0, "vision.prefill_budget_exhausted");
        return;
    }

    // Reserve capacity for usable current-form entries before any await, even
    // when their fields occur after the fields that need new proposals.
    let mut retained = Vec::new();
    let mut retained_keys = BTreeSet::new();
    for field in fields {
        if retained.len() == MAX_CACHED_PROPOSALS {
            break;
        }
        let key = field.key().trim().to_lowercase();
        if let Some(proposal) = proposals.proposal_for(page_id, field.key()) {
            retained_keys.insert(key);
            retained.push((field.key().to_owned(), proposal));
        }
    }

    let mut batch = Vec::new();
    let work = collect_prefill_batch(page_id, browser, vision, fields, &retained_keys, &mut batch);
    let exhausted = if let Some(deadline) = prefill_deadline {
        tokio::time::timeout_at(deadline, work).await.is_err()
    } else {
        work.await;
        false
    };
    if exhausted {
        record(observability::PrefillOutcome::BudgetExhausted);
        tracing::info!(completed = batch.len(), "vision.prefill_budget_exhausted");
    }
    if !batch.is_empty() {
        let count = batch.len();
        retained.extend(batch);
        if proposals.record_proposals_if_current(page_id, &generation, retained) {
            if exhausted {
                record(observability::PrefillOutcome::PartialBatchRetained);
            }
            tracing::info!(recorded = count, "vision.prefill_batch");
        } else {
            record(observability::PrefillOutcome::StaleBatchDiscarded);
            tracing::info!(discarded = count, "vision.prefill_batch_stale");
        }
    } else {
        tracing::info!("vision.prefill_batch_empty");
    }
}

async fn collect_prefill_batch(
    page_id: &PageId,
    browser: &dyn IntentBrowser,
    vision: &VisionContext,
    fields: &[PrefillField<'_>],
    retained_keys: &BTreeSet<String>,
    batch: &mut Vec<(String, crate::CachedProposal)>,
) {
    let Some(assist) = &vision.assist else {
        return;
    };

    let mut requests = Vec::new();
    for entry in fields {
        let field = entry.plan;
        if requests.len() == MAX_CACHED_PROPOSALS - retained_keys.len() {
            break;
        }
        if field.revealed_by.is_some() {
            // Not yet in the DOM; nothing to preflight until its reveal
            // control is clicked in `execute_complete_form`.
            continue;
        }
        if retained_keys.contains(&entry.key().trim().to_lowercase()) {
            continue;
        }
        // A remembered label answers this field when it executes.
        if entry.scoped_key.is_none()
            && remembered_label(vision, Some(&field.purpose))
                .await
                .is_some()
        {
            continue;
        }
        let Some((stuck, candidates)) = prefill_candidates(page_id, browser, field).await else {
            continue;
        };
        let ranking_started = std::time::Instant::now();
        let (candidates, context_ranking) =
            rank_candidates_from_context(vision, "fill", candidates).await;
        if let (Some(ranking), Some((metrics, _))) = (context_ranking, assist.operational_metrics())
        {
            metrics.record_context_lookup(ranking.outcome);
            metrics.record_context_candidate_ranking(ContextCandidateRankingMetric {
                source: ranking.source,
                outcome: ranking.outcome,
                latency_ms: ranking_started.elapsed().as_millis() as u64,
            });
        }
        let prompt_candidates = candidates
            .iter()
            .filter(|candidate| {
                vision_window_eligible(candidate.role.as_deref(), candidate.name.as_deref())
            })
            .take(CONTEXT_RANK_CANDIDATE_LIMIT)
            .map(|candidate| crate::VisionPromptCandidate {
                role: candidate.role.clone().expect("gated role"),
                name: candidate.name.clone().expect("gated name"),
                ordinal: None,
            })
            .collect::<Vec<_>>();
        if prompt_candidates.is_empty() {
            continue;
        }
        let mut context = vision.prompt_context.clone().unwrap_or_default();
        context.candidates = prompt_candidates;
        requests.push(PrefillRequest {
            key: entry.key().to_owned(),
            purpose: field.purpose.clone(),
            stuck,
            context: Some(context),
            context_ranked: context_ranking.is_some(),
        });
    }
    if requests.is_empty() {
        return;
    }

    let mut needs_image = false;
    for request in &requests {
        let window = request
            .context
            .as_ref()
            .map_or(&[][..], |context| &context.candidates[..]);
        if assist.needs_image("fill", window).await {
            needs_image = true;
            break;
        }
    }
    let png = if needs_image {
        let Ok((png, _)) = browser
            .capture_screenshot(
                page_id,
                &CaptureScreenshotCommand {
                    mode: ScreenshotMode::Viewport,
                    max_edge: None,
                },
            )
            .await
        else {
            return;
        };
        Some(png)
    } else {
        None
    };
    let corpus_screenshot_png = if assist.collects_training_data() {
        capture_sanitized_corpus_screenshot(browser, page_id).await
    } else {
        None
    };
    let metric_context = assist.operational_metrics();
    let mut responses = stream::iter(requests)
        .map(|request| {
            let assist = Arc::clone(assist);
            let png = png.clone();
            let corpus_screenshot_png = corpus_screenshot_png.clone();
            let metric_context = metric_context.clone();
            async move {
                let propose_started = std::time::Instant::now();
                let cancellation = PrefillRequestCancellation {
                    metrics: metric_context.as_ref().map(|(metrics, _)| metrics.clone()),
                };
                let response = assist
                    .propose(VisionProposeRequest {
                        purpose: request.purpose.clone(),
                        intent_kind: "fill".to_owned(),
                        screenshot_png: png,
                        corpus_screenshot_png,
                        stuck: request.stuck,
                        context: request.context.clone(),
                    })
                    .await;
                cancellation.complete();
                let proposal = match response {
                    Ok(proposal) => proposal,
                    Err(_) => {
                        record_context_ranked_vision_metric(
                            metric_context.as_ref(),
                            request.context_ranked,
                            propose_started.elapsed().as_millis() as u64,
                            None,
                            VisionProposalOutcome::Failed,
                            None,
                        );
                        return None;
                    }
                };
                let latency_ms = propose_started.elapsed().as_millis() as u64;
                if proposal.confidence < VISION_CONFIDENCE_FLOOR {
                    record_context_ranked_vision_metric(
                        metric_context.as_ref(),
                        request.context_ranked,
                        latency_ms,
                        Some(proposal.confidence),
                        VisionProposalOutcome::Rejected,
                        Some(VerificationMetricResult::OtherRejected),
                    );
                    return None;
                }
                let context = request.context.as_ref()?;
                let VisionAction::TypeIntoCandidate { index } = proposal.action else {
                    record_context_ranked_vision_metric(
                        metric_context.as_ref(),
                        request.context_ranked,
                        latency_ms,
                        Some(proposal.confidence),
                        VisionProposalOutcome::Rejected,
                        Some(VerificationMetricResult::OtherRejected),
                    );
                    return None;
                };
                if index as usize >= context.candidates.len() {
                    record_context_ranked_vision_metric(
                        metric_context.as_ref(),
                        request.context_ranked,
                        latency_ms,
                        Some(proposal.confidence),
                        VisionProposalOutcome::Rejected,
                        Some(VerificationMetricResult::OtherRejected),
                    );
                    return None;
                }
                record_context_ranked_vision_metric(
                    metric_context.as_ref(),
                    request.context_ranked,
                    latency_ms,
                    Some(proposal.confidence),
                    VisionProposalOutcome::Accepted,
                    None,
                );
                Some((
                    request.key,
                    crate::CachedProposal {
                        action: crate::CachedProposalAction::TypeIntoCandidate {
                            candidates: context.candidates.clone(),
                            index,
                        },
                        confidence: proposal.confidence,
                    },
                ))
            }
        })
        .buffer_unordered(PREFILL_CONCURRENCY_LIMIT);
    while let Some(proposal) = responses.next().await {
        if let Some(proposal) = proposal {
            batch.push(proposal);
        }
    }
}

async fn prefill_candidates(
    page_id: &PageId,
    browser: &dyn IntentBrowser,
    field: &CompleteFormFieldPlan,
) -> Option<(StuckKind, Vec<types::CandidateEvidence>)> {
    let decision = locate::decide(page_id, browser, &field.target, Some(&field.value))
        .await
        .ok()?;
    let window_candidates = decision.census;
    match decision.resolution.ok()? {
        ResolutionDecision::Resolved { .. } => None,
        ResolutionDecision::NotFound => {
            if !matches!(field.value, ControlAction::SetFiles { .. })
                && targets_file_control(&field.target, &window_candidates)
            {
                return None;
            }
            Some((
                StuckKind::TargetMissing,
                ranked_near_miss_window(
                    &window_candidates,
                    Some(&field.value),
                    Some(&field.purpose),
                )
                .into_iter()
                .map(|(_, evidence)| evidence)
                .collect(),
            ))
        }
        ResolutionDecision::Ambiguous { candidates } => {
            Some((StuckKind::TargetAmbiguous, candidates))
        }
    }
}
