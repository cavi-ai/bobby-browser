mod enter_code;
mod locate;
mod page_change;
pub mod submit_settlement;
mod vision_click;
use locate::{locate, LocateMode, LocateRequest, LocatedTarget};

use std::{collections::BTreeSet, sync::Arc};

use async_trait::async_trait;
use dom_engine::{resolve_candidates, Candidate, ResolutionDecision, ResolutionPolicy};
use futures_util::{stream, StreamExt};
use observability::{
    ContextCandidateRankingMetric, ContextLookupOutcome, ContextRankedVisionMetric,
    OperationalMetrics, ProviderMode, StructuralContextSource, VerificationMetricResult,
    VisionProposalMetric, VisionProposalOutcome,
};
use types::{
    CaptureScreenshotCommand, ClickCommand, CommandError, ControlAction, ControlActionCommand,
    ErrorCode, ErrorLayer, Evidence, ExecutionRecord, ExtractValueKind, FormControlTarget,
    IntentCommand, IntentResolutionPath, PageId, ScreenshotMode, SemanticTargetSegment,
    TargetFingerprint, TargetSpec, TypeTextCommand, UploadFilesCommand, WaitCondition,
    WaitForCommand,
};

use crate::compiler::{compile_intent, CompleteFormFieldPlan, ExtractFieldPlan, IntentPlan};
use crate::stuck::{never_escalates, StuckKind};
use crate::verify::{
    compatible, compatible_role, execution_record, execution_record_with_path, is_file_input,
    summarize_target, verify_fill, ResolutionDetails,
};
use crate::vision::{
    proposal_sha256, VisionAction, VisionAssist, VisionProposeRequest, MAX_CACHED_PROPOSALS,
    VISION_CONFIDENCE_FLOOR,
};

#[derive(Clone, Default)]
pub struct VisionContext {
    pub session_ok: bool,
    pub capability_ok: bool,
    pub assist: Option<Arc<dyn VisionAssist>>,
    /// Prefill proposal cache. `None` when `[vision].prefill` is disabled or
    /// either vision gate is closed.
    pub proposals: Option<Arc<dyn crate::ProposalLookup>>,
    /// When set, return the deterministic stuck result without live vision
    /// escalation.
    pub defer_escalation: bool,
    /// Base prompt context (page url, recent command kinds) supplied by the
    /// runtime; the engine merges per-stuck candidates into it. `None`
    /// keeps every request byte-identical to before.
    pub prompt_context: Option<crate::VisionPromptContext>,
    /// Escalation corpus sink (`[vision].corpus_dir`). `None` writes nothing;
    /// the default path is byte-identical to before.
    pub corpus: Option<crate::VisionCorpus>,
    /// Durable context graph for challenge priors. `None` keeps the byte-identical
    /// default path; when present, `solveChallenge` reads the most-attempted
    /// challenge kind for the site and records the outcome after solving.
    pub context_store: Option<Arc<context_store::ContextStore>>,
}

#[derive(Debug, Clone)]
pub enum IntentOutcome {
    Completed {
        evidence: Vec<Evidence>,
    },
    Failed {
        error: CommandError,
        evidence: Vec<Evidence>,
    },
}

#[async_trait]
pub trait IntentBrowser: Send + Sync {
    async fn collect_candidates(
        &self,
        page_id: &PageId,
        target: &TargetSpec,
    ) -> Result<Vec<Candidate>, CommandError>;

    async fn wait_and_collect_candidates(
        &self,
        page_id: &PageId,
        target: &TargetSpec,
    ) -> Result<Vec<Candidate>, CommandError> {
        self.await_target(page_id, target).await;
        self.collect_candidates(page_id, target).await
    }

    async fn click(
        &self,
        page_id: &PageId,
        command: &ClickCommand,
    ) -> Result<Vec<Evidence>, CommandError>;

    async fn click_xy(
        &self,
        page_id: &PageId,
        x: f64,
        y: f64,
    ) -> Result<Vec<Evidence>, CommandError>;

    /// Accessible identity (role, name) of the interactive element at a
    /// viewport point, used by the vision corpus collector to ground a
    /// verified click back onto the candidate list. Default: unsupported
    /// (`browserCommandFailed`), not `Ok(None)`.
    async fn element_at_point(
        &self,
        _page_id: &PageId,
        _x: f64,
        _y: f64,
    ) -> Result<Option<(String, String)>, CommandError> {
        Err(CommandError {
            code: ErrorCode::BrowserCommandFailed,
            message: "browser primitive is not supported by this worker".into(),
            layer: ErrorLayer::Driver,
            retryable: false,
        })
    }

    /// Controls visible in the viewport with the text drawn inside each and
    /// its center in viewport coordinates, including controls the
    /// accessibility tree does not name. Defaults to none.
    async fn screen_controls(&self, _page_id: &PageId) -> Vec<crate::ScreenControl> {
        Vec::new()
    }

    /// Viewport point of the password manager's own sign-in control when the
    /// worker can find it in the manager's extension frame. Defaults to none,
    /// which leaves the prompt to vision.
    async fn password_manager_prompt(&self, _page_id: &PageId) -> Option<(f64, f64)> {
        None
    }

    /// Closes a frame from another origin that holds focus or covers the
    /// page's controls, such as an inline menu. `Ok(false)` when there is
    /// none, an error when it stays open. Defaults to none.
    async fn close_frame_overlay(&self, _page_id: &PageId) -> Result<bool, CommandError> {
        Ok(false)
    }

    /// The viewport's width and height in CSS pixels, the units clicks take.
    /// Defaults to none, which leaves screenshot points unscaled.
    async fn viewport_size(&self, _page_id: &PageId) -> Option<(f64, f64)> {
        None
    }

    async fn type_text(
        &self,
        page_id: &PageId,
        command: &TypeTextCommand,
    ) -> Result<Vec<Evidence>, CommandError>;

    async fn upload_files(
        &self,
        page_id: &PageId,
        command: &UploadFilesCommand,
    ) -> Result<Vec<Evidence>, CommandError>;

    async fn control_action(
        &self,
        _page_id: &PageId,
        _command: &ControlActionCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        Err(CommandError {
            code: ErrorCode::IntentActionMismatch,
            message: "typed control actions are unavailable".into(),
            layer: ErrorLayer::Page,
            retryable: false,
        })
    }

    async fn wait_for(
        &self,
        page_id: &PageId,
        command: &WaitForCommand,
    ) -> Result<Vec<Evidence>, CommandError>;

    /// Inspect the page after a soft submit postcondition settles. The full
    /// runtime implements this with its bounded page inspection; fakes and
    /// alternate runtimes may omit it without changing older intent behavior.
    async fn inspect_settled_page(&self, _page_id: &PageId) -> Result<Vec<Evidence>, CommandError> {
        Ok(Vec::new())
    }

    /// Waits for an absent `target` to appear before an action resolves it.
    /// The full runtime bounds the wait by the command deadline; fakes and
    /// alternate runtimes return at once.
    async fn await_target(&self, _page_id: &PageId, _target: &TargetSpec) {}

    /// A target naming only the element `target` resolves to now, so a later
    /// poll follows that element. Defaults to `target` itself.
    async fn pin_target(&self, _page_id: &PageId, target: &TargetSpec) -> TargetSpec {
        target.clone()
    }

    /// A target that pins the dialog associated with a dismissal control.
    async fn enclosing_dialog(
        &self,
        _page_id: &PageId,
        _target: &TargetSpec,
    ) -> Result<Option<TargetSpec>, CommandError> {
        Ok(None)
    }

    /// The value of `attribute` on the element `target` resolves to. Defaults
    /// to `None`, for runtimes that cannot read the live element.
    async fn read_attribute(
        &self,
        _page_id: &PageId,
        _target: &TargetSpec,
        _attribute: &str,
    ) -> Result<Option<String>, CommandError> {
        Ok(None)
    }

    /// Waits until the document has stopped changing after a navigation the
    /// intent caused, with the probe `navigate` settles with. Fakes and
    /// alternate runtimes return at once.
    async fn settle_page(&self, _page_id: &PageId, _requested_url: Option<&str>) {}

    async fn capture_screenshot(
        &self,
        page_id: &PageId,
        command: &CaptureScreenshotCommand,
    ) -> Result<(Vec<u8>, Vec<Evidence>), CommandError>;

    async fn capture_sanitized_screenshot(
        &self,
        _page_id: &PageId,
    ) -> Result<Vec<u8>, CommandError> {
        Err(CommandError {
            code: ErrorCode::ScreenshotCaptureFailed,
            message: "sanitized screenshot capture is not supported by this worker".into(),
            layer: ErrorLayer::Driver,
            retryable: false,
        })
    }

    /// Bounded snapshot of the page's form controls, for recognizing a
    /// one-time-code step. Runtimes that cannot read one report `None`.
    async fn form_snapshot(
        &self,
        _page_id: &PageId,
    ) -> Result<Option<types::FormSnapshot>, CommandError> {
        Ok(None)
    }
}

pub struct IntentEngine;

impl IntentEngine {
    pub async fn execute(
        intent: &IntentCommand,
        page_id: &PageId,
        browser: &dyn IntentBrowser,
        vision: &VisionContext,
    ) -> IntentOutcome {
        Self::execute_inner(intent, page_id, browser, vision, None, None).await
    }

    /// Limits speculative prefill to `prefill_deadline`, retaining completed
    /// proposals and dropping unfinished work before normal field execution,
    /// and ends optional post-action reads before `command_deadline`. The
    /// caller still enforces the overall command deadline. `execute`
    /// preserves legacy behavior for callers without a deadline.
    pub async fn execute_with_deadlines(
        intent: &IntentCommand,
        page_id: &PageId,
        browser: &dyn IntentBrowser,
        vision: &VisionContext,
        prefill_deadline: tokio::time::Instant,
        command_deadline: tokio::time::Instant,
    ) -> IntentOutcome {
        Self::execute_inner(
            intent,
            page_id,
            browser,
            vision,
            Some(prefill_deadline),
            Some(command_deadline),
        )
        .await
    }

    async fn execute_inner(
        intent: &IntentCommand,
        page_id: &PageId,
        browser: &dyn IntentBrowser,
        vision: &VisionContext,
        prefill_deadline: Option<tokio::time::Instant>,
        command_deadline: Option<tokio::time::Instant>,
    ) -> IntentOutcome {
        let plan = match compile_intent(intent) {
            Ok(plan) => plan,
            Err(error) => {
                return IntentOutcome::Failed {
                    error: CommandError {
                        code: ErrorCode::IntentCompileFailed,
                        message: error.to_string(),
                        layer: ErrorLayer::Page,
                        retryable: false,
                    },
                    evidence: Vec::new(),
                };
            }
        };

        match plan {
            IntentPlan::Locate { target } => {
                execute_locate(intent, page_id, browser, vision, target).await
            }
            IntentPlan::WaitForState {
                condition,
                timeout_ms,
            } => execute_wait_for_state(page_id, browser, condition, timeout_ms).await,
            IntentPlan::Fill { target, value } => {
                execute_fill(intent, page_id, browser, vision, target, value).await
            }
            IntentPlan::CompleteForm { fields } => {
                execute_complete_form(
                    page_id,
                    browser,
                    vision,
                    fields,
                    prefill_deadline,
                    command_deadline,
                )
                .await
            }
            IntentPlan::SubmitAndVerify {
                target,
                expected_state,
            } => {
                execute_submit_and_verify(
                    intent,
                    page_id,
                    browser,
                    vision,
                    target,
                    expected_state,
                    command_deadline,
                )
                .await
            }
            IntentPlan::Follow {
                target,
                expected_destination,
                boundary,
            } => {
                execute_follow(
                    intent,
                    page_id,
                    browser,
                    vision,
                    target,
                    expected_destination,
                    boundary,
                    command_deadline,
                )
                .await
            }
            IntentPlan::DismissObstruction { target, timeout_ms } => {
                execute_dismiss_obstruction(intent, page_id, browser, vision, target, timeout_ms)
                    .await
            }
            IntentPlan::Extract { fields } => {
                execute_extract(intent, page_id, browser, vision, fields).await
            }
            IntentPlan::SolveChallenge {
                purpose,
                timeout_ms,
            } => execute_solve_challenge(page_id, browser, vision, purpose, timeout_ms).await,
            IntentPlan::DetectChallenge {
                purpose,
                timeout_ms,
            } => execute_detect_challenge(page_id, browser, vision, purpose, timeout_ms).await,
            IntentPlan::EnterCode {
                code,
                hints,
                submit,
                expected_state,
            } => {
                enter_code::execute_enter_code(
                    page_id,
                    browser,
                    enter_code::EnterCodeRequest {
                        code: &code,
                        hints: &hints,
                        submit,
                        expected_state,
                    },
                )
                .await
            }
        }
    }
}

/// How long to wait for a field revealed by `CompleteFormField::revealed_by`
/// to become visible after its reveal control is clicked.
const REVEAL_WAIT_TIMEOUT_MS: u64 = 10_000;

/// The maximum time a form keeps back so its partial result
/// returns before the command deadline.
const COMPLETE_FORM_RETURN_RESERVE: std::time::Duration = std::time::Duration::from_secs(2);

async fn until_complete_form_stop<T>(
    stop_at: Option<tokio::time::Instant>,
    step: impl std::future::Future<Output = T>,
) -> Result<T, CommandError> {
    let result = match stop_at {
        // Do not start a new step when the budget has already expired.
        Some(stop_at) if tokio::time::Instant::now() < stop_at => {
            tokio::time::timeout_at(stop_at, step).await.ok()
        }
        Some(_) => None,
        None => return Ok(step.await),
    };
    result.ok_or_else(|| CommandError {
        code: ErrorCode::DeadlineExceeded,
        message: "completeForm reached its deadline".into(),
        layer: ErrorLayer::Workflow,
        retryable: true,
    })
}

async fn execute_complete_form(
    page_id: &PageId,
    browser: &dyn IntentBrowser,
    vision: &VisionContext,
    fields: Vec<CompleteFormFieldPlan>,
    prefill_deadline: Option<tokio::time::Instant>,
    command_deadline: Option<tokio::time::Instant>,
) -> IntentOutcome {
    // A field still running at the stop time ends the form with the fields
    // filled so far, instead of the command deadline dropping them all.
    let stop_at = command_deadline.map(|deadline| {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        deadline - COMPLETE_FORM_RETURN_RESERVE.min(remaining / 10)
    });
    let mut evidence = Vec::new();
    proactive_prefill(page_id, browser, vision, &fields, prefill_deadline).await;
    for (index, field) in fields.iter().enumerate() {
        // Suffixed, so repairs keyed on the message prefix still apply.
        let failed = |mut error: CommandError| {
            error.message = format!(
                "{} (completeForm field {:?}, {} of {}; the fields before it are filled)",
                error.message,
                field.name,
                index + 1,
                fields.len()
            );
            error
        };
        if let Some(reveal_target) = &field.revealed_by {
            match reveal_field(page_id, browser, vision, field, reveal_target, stop_at).await {
                IntentOutcome::Completed {
                    evidence: mut reveal_evidence,
                } => evidence.append(&mut reveal_evidence),
                IntentOutcome::Failed {
                    error,
                    evidence: mut fail_evidence,
                } => {
                    evidence.append(&mut fail_evidence);
                    return IntentOutcome::Failed {
                        error: failed(error),
                        evidence,
                    };
                }
            }
        }
        evidence.push(Evidence::Configuration {
            name: "completeFormField".into(),
            value: field.name.clone(),
        });
        let intent = IntentCommand::Fill(types::FillIntent {
            purpose: field.purpose.clone(),
            hints: types::IntentHints::default(),
            value: field.value.clone(),
        });
        let fill = execute_fill(
            &intent,
            page_id,
            browser,
            vision,
            field.target.clone(),
            field.value.clone(),
        );
        let outcome = match until_complete_form_stop(stop_at, fill).await {
            Ok(outcome) => outcome,
            Err(error) => {
                return IntentOutcome::Failed {
                    error: failed(error),
                    evidence,
                };
            }
        };
        match outcome {
            IntentOutcome::Completed {
                evidence: mut field_evidence,
            } => evidence.append(&mut field_evidence),
            IntentOutcome::Failed {
                error,
                evidence: mut field_evidence,
            } => {
                evidence.append(&mut field_evidence);
                return IntentOutcome::Failed {
                    error: failed(error),
                    evidence,
                };
            }
        }
    }
    IntentOutcome::Completed { evidence }
}

/// Click the control that reveals a `CompleteForm` field which does not
/// exist in the DOM until the fields filled so far are submitted (for
/// example an MFA code field shown only after email and password are
/// submitted). Resolves `reveal_target` and clicks it the same way
/// `SubmitAndVerify` resolves and clicks its button, then waits for
/// the field to become visible so the caller can fill it
/// deterministically instead of racing the page.
async fn reveal_field(
    page_id: &PageId,
    browser: &dyn IntentBrowser,
    vision: &VisionContext,
    field: &CompleteFormFieldPlan,
    reveal_target: &TargetSpec,
    stop_at: Option<tokio::time::Instant>,
) -> IntentOutcome {
    let purpose = field.purpose.as_str();
    let plan_summary = format!("reveal {}", summarize_target(reveal_target));
    let locate_reveal = locate(
        page_id,
        browser,
        vision,
        LocateRequest {
            intent_kind: "completeForm",
            purpose: Some(purpose),
            plan_summary: &plan_summary,
            target: reveal_target,
            mode: LocateMode::Reveal,
        },
    );
    let LocatedTarget {
        candidate,
        evidence: candidate_evidence,
        best_match_authorized,
        ..
    } = match until_complete_form_stop(stop_at, locate_reveal).await {
        Ok(Ok(located)) => located,
        Ok(Err(outcome)) => return outcome,
        Err(error) => {
            return IntentOutcome::Failed {
                error,
                evidence: Vec::new(),
            };
        }
    };
    // A reveal click can submit the form. A timeout during or after that
    // click leaves a possible effect the caller should inspect before retrying.
    let reveal_timed_out = |mut error: CommandError| {
        error.message.push_str(
            " during the reveal step; inspect the current state before activating the reveal control again",
        );
        error.retryable = false;
        Err(error)
    };
    let mut click_evidence = {
        let resolution = Evidence::Resolution {
            target: Box::new(reveal_target.clone()),
            fingerprint: Box::new(fingerprint(page_id, &candidate)),
            candidates: vec![candidate_evidence.clone()],
            best_match_authorized,
        };
        let (selector, action_target) = action_target(&candidate, reveal_target);
        let click = ClickCommand {
            selector,
            target: Some(action_target),
            boundary: true,
            expected_url: None,
            modifiers: Vec::new(),
        };
        let outcome = until_complete_form_stop(stop_at, browser.click(page_id, &click))
            .await
            .unwrap_or_else(reveal_timed_out);
        match outcome {
            Ok(mut evidence) => {
                let mut all = vec![resolution];
                all.append(&mut evidence);
                all
            }
            Err(error) => {
                return IntentOutcome::Failed {
                    error,
                    evidence: vec![
                        resolution,
                        intent_evidence(execution_record(
                            "completeForm",
                            Some(purpose.to_owned()),
                            plan_summary,
                            vec![candidate_evidence],
                            None,
                            "revealActFailed",
                        )),
                    ],
                };
            }
        }
    };

    let wait = wait_for_revealed_field(page_id, browser, &field.target, &field.value);
    let outcome = until_complete_form_stop(stop_at, wait)
        .await
        .unwrap_or_else(reveal_timed_out);
    match outcome {
        Ok(mut wait_evidence) => {
            click_evidence.append(&mut wait_evidence);
            click_evidence.push(intent_evidence(execution_record(
                "completeForm",
                Some(purpose.to_owned()),
                format!("revealed field visible timeout_ms={REVEAL_WAIT_TIMEOUT_MS}"),
                Vec::new(),
                None,
                "revealed",
            )));
            IntentOutcome::Completed {
                evidence: click_evidence,
            }
        }
        Err(error) => {
            let error = recode_postclick_verification_error(
                error,
                "reveal control clicked; revealed field did not become visible",
            );
            click_evidence.push(intent_evidence(execution_record(
                "completeForm",
                Some(purpose.to_owned()),
                "revealed field visibility wait",
                Vec::new(),
                None,
                "revealVerifyFailed",
            )));
            IntentOutcome::Failed {
                error,
                evidence: click_evidence,
            }
        }
    }
}

/// Waits until the revealed field resolves to exactly one rendered form
/// control through the same candidate collection the fill step uses. The
/// generic element wait matches a wrapping `<label>` with the same name as
/// the control and reports the pair as ambiguous; a label is never the
/// target of a fill, so the wait must not see it either.
async fn wait_for_revealed_field(
    page_id: &PageId,
    browser: &dyn IntentBrowser,
    field_target: &TargetSpec,
    field_value: &ControlAction,
) -> Result<Vec<Evidence>, CommandError> {
    let deadline =
        tokio::time::Instant::now() + std::time::Duration::from_millis(REVEAL_WAIT_TIMEOUT_MS);
    loop {
        let decision = locate::decide(page_id, browser, field_target, Some(field_value)).await?;
        if let Ok(ResolutionDecision::Resolved { .. }) = decision.resolution {
            return Ok(Vec::new());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(CommandError {
                code: ErrorCode::WaitConditionTimedOut,
                message: format!(
                    "wait condition was not satisfied within {REVEAL_WAIT_TIMEOUT_MS}ms"
                ),
                layer: ErrorLayer::Driver,
                retryable: false,
            });
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

struct PrefillRequest {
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
async fn proactive_prefill(
    page_id: &PageId,
    browser: &dyn IntentBrowser,
    vision: &VisionContext,
    fields: &[CompleteFormFieldPlan],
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
        let key = field.purpose.trim().to_lowercase();
        if retained_keys.contains(&key) {
            continue;
        }
        if let Some(proposal) = proposals.proposal_for(page_id, &field.purpose) {
            retained_keys.insert(key);
            retained.push((field.purpose.clone(), proposal));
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
    fields: &[CompleteFormFieldPlan],
    retained_keys: &BTreeSet<String>,
    batch: &mut Vec<(String, crate::CachedProposal)>,
) {
    let Some(assist) = &vision.assist else {
        return;
    };

    let mut requests = Vec::new();
    for field in fields {
        if requests.len() == MAX_CACHED_PROPOSALS - retained_keys.len() {
            break;
        }
        if field.revealed_by.is_some() {
            // Not yet in the DOM; nothing to preflight until its reveal
            // control is clicked in `execute_complete_form`.
            continue;
        }
        if retained_keys.contains(&field.purpose.trim().to_lowercase()) {
            continue;
        }
        // A remembered label answers this field when it executes.
        if remembered_label(vision, Some(&field.purpose))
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
                    request.purpose,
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

async fn execute_locate(
    intent: &IntentCommand,
    page_id: &PageId,
    browser: &dyn IntentBrowser,
    vision: &VisionContext,
    target: TargetSpec,
) -> IntentOutcome {
    let (purpose, purpose_is_implicit_match) = match intent {
        IntentCommand::Locate(locate) => (
            Some(locate.purpose.clone()),
            locate.hints.accessible_name.is_none() && locate.hints.near_text.is_none(),
        ),
        _ => (None, false),
    };
    let plan_summary = summarize_target(&target);
    let LocatedTarget {
        candidate,
        evidence: candidate_evidence,
        best_match_authorized,
        ..
    } = match locate(
        page_id,
        browser,
        vision,
        LocateRequest {
            intent_kind: "locate",
            purpose: purpose.as_deref(),
            plan_summary: &plan_summary,
            target: &target,
            mode: if purpose_is_implicit_match {
                LocateMode::Purpose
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
        target: Box::new(target),
        fingerprint: Box::new(fingerprint),
        candidates: vec![candidate_evidence.clone()],
        best_match_authorized,
    };
    let record = execution_record(
        "locate",
        purpose,
        plan_summary,
        vec![candidate_evidence],
        None,
        "resolved",
    );
    IntentOutcome::Completed {
        evidence: vec![resolution, intent_evidence(record)],
    }
}

/// Roles the vision prompt window may carry — the actionable set the
/// training corpus is built from. Landmark/structural rows (main,
/// navigation, region, heading, …) are never valid selections, eat the
/// top-5 window budget, and shift the prompt off the adapter's training
/// distribution (measured: one `main` row flips the adapter to abstain
/// on an otherwise-clean window).
const VISION_WINDOW_ROLES: [&str; 12] = [
    "button",
    "link",
    "textbox",
    "spinbutton",
    "combobox",
    "listbox",
    "checkbox",
    "radio",
    "tab",
    "menuitem",
    "searchbox",
    "switch",
];

const CONTEXT_RANK_CANDIDATE_LIMIT: usize = 10;

fn vision_window_eligible(role: Option<&str>, name: Option<&str>) -> bool {
    name.is_some() && role.is_some_and(|role| VISION_WINDOW_ROLES.contains(&role))
}

/// Purpose-token overlap ranking for the near-miss window, as indices into
/// `rows` of `(role, name)`. The runtime does not know the target on a stuck
/// step; ranking by lexical plausibility floats rows that share a token with
/// the purpose (role text included, so "…the button…" lifts button rows)
/// above unrelated chrome, and keeps DOM order on ties. Rows outside the
/// window's roles are dropped. The training corpus's windows always contain
/// the target; this approximates that distribution without pretending to
/// know it.
pub fn near_miss_order(purpose: Option<&str>, rows: &[(Option<&str>, Option<&str>)]) -> Vec<usize> {
    let tokens = near_miss_tokens(purpose);
    let mut scored = rows
        .iter()
        .enumerate()
        .filter(|(_, (role, name))| vision_window_eligible(*role, *name))
        .map(|(index, (role, name))| {
            let haystack =
                format!("{} {}", role.unwrap_or_default(), name.unwrap_or_default()).to_lowercase();
            let score = tokens
                .iter()
                .filter(|token| haystack.contains(token.as_str()))
                .count();
            (score, index)
        })
        .collect::<Vec<_>>();
    // Stable sort: equal scores keep DOM order.
    scored.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
    scored.into_iter().map(|(_, index)| index).collect()
}

/// Purpose words the near-miss rankings match, lowercased.
fn near_miss_tokens(purpose: Option<&str>) -> Vec<String> {
    const STOPWORDS: [&str; 12] = [
        "the", "and", "for", "with", "that", "this", "into", "your", "now", "off", "out", "put",
    ];
    purpose
        .map(|purpose| {
            purpose
                .split(|c: char| !c.is_alphanumeric())
                .map(str::to_lowercase)
                .filter(|token| token.len() > 2 && !STOPWORDS.contains(&token.as_str()))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default()
}

/// Rank the stuck-step window by role, name and label, with DOM order on ties.
/// Candidate text can contain a live value and must not influence the score.
fn ranked_near_miss_window<'a>(
    candidates: &'a [Candidate],
    action: Option<&ControlAction>,
    purpose: Option<&str>,
) -> Vec<(&'a Candidate, types::CandidateEvidence)> {
    let tokens = near_miss_tokens(purpose);
    let mut scored = candidates
        .iter()
        .enumerate()
        .filter(|(_, candidate)| {
            vision_window_eligible(candidate.role.as_deref(), candidate.name.as_deref())
                && action.is_none_or(|action| compatible(action, candidate))
        })
        .map(|(index, candidate)| {
            let haystack = format!(
                "{} {} {}",
                candidate.role.as_deref().unwrap_or_default(),
                candidate.name.as_deref().unwrap_or_default(),
                candidate.label.as_deref().unwrap_or_default(),
            )
            .to_lowercase();
            let overlap = tokens
                .iter()
                .filter(|token| haystack.contains(token.as_str()))
                .count();
            (overlap, index)
        })
        .collect::<Vec<_>>();
    scored.sort_by_key(|(overlap, _)| std::cmp::Reverse(*overlap));
    let best = scored.first().map_or(0, |(overlap, _)| *overlap);
    let floor = scored
        .iter()
        .map(|(overlap, _)| *overlap)
        .min()
        .unwrap_or(0);
    scored
        .into_iter()
        .take(CONTEXT_RANK_CANDIDATE_LIMIT)
        .map(|(overlap, index)| {
            let candidate = &candidates[index];
            // Purpose words every row shares do not single any row out.
            let distinct = overlap > floor && best > floor;
            (
                candidate,
                types::CandidateEvidence {
                    role: candidate.role.clone(),
                    name: candidate.name.clone(),
                    ordinal: None,
                    score: if distinct { overlap as i32 * 10 } else { 0 },
                    // A control that exists but is not visible cannot match; say so.
                    reasons: vec![if !candidate.state.visible {
                        "hidden".into()
                    } else if distinct {
                        "purposeOverlap".into()
                    } else {
                        "noMatch".into()
                    }],
                },
            )
        })
        .collect()
}

fn disambiguate_by_purpose(
    target: &TargetSpec,
    candidates: &[Candidate],
    purpose: &str,
) -> Option<ResolutionDecision> {
    if target.css.is_some()
        || target.test_id.is_some()
        || target.accessible_name.is_some()
        || target.label.is_some()
        || !target.attributes.is_empty()
        || target.ordinal.is_some()
    {
        return None;
    }

    let wanted_role = target.role.as_deref();
    let eligible = candidates
        .iter()
        .enumerate()
        .filter(|(_, candidate)| {
            candidate.state.attached
                && candidate.state.visible
                && wanted_role.is_none_or(|wanted| {
                    candidate
                        .role
                        .as_deref()
                        .is_some_and(|role| role.eq_ignore_ascii_case(wanted))
                })
        })
        .collect::<Vec<_>>();
    let exact_matches = eligible
        .iter()
        .filter_map(|(_, candidate)| {
            let purpose = purpose.trim();
            (candidate
                .name
                .as_deref()
                .is_some_and(|name| name.trim().eq_ignore_ascii_case(purpose))
                || candidate
                    .label
                    .as_deref()
                    .is_some_and(|label| label.trim().eq_ignore_ascii_case(purpose))
                || candidate.text.trim().eq_ignore_ascii_case(purpose))
            .then_some(*candidate)
        })
        .collect::<Vec<_>>();
    if let [candidate] = exact_matches.as_slice() {
        let mut reasons = Vec::new();
        let mut score = 100;
        if wanted_role.is_some() {
            reasons.push("exactRole".into());
            score += 30;
        }
        reasons.push("exactPurposeName".into());
        return Some(ResolutionDecision::Resolved {
            candidate: Box::new((*candidate).clone()),
            evidence: types::CandidateEvidence {
                role: candidate.role.clone(),
                name: candidate.name.clone(),
                ordinal: None,
                score,
                reasons,
            },
            best_match_authorized: false,
        });
    }

    let purpose_tokens = semantic_tokens(purpose);
    if purpose_tokens.len() < 2 {
        return None;
    }
    let mut ranked = eligible
        .into_iter()
        .map(|(index, candidate)| {
            let candidate_tokens = semantic_tokens(&format!(
                "{} {} {}",
                candidate.name.as_deref().unwrap_or_default(),
                candidate.label.as_deref().unwrap_or_default(),
                candidate.text
            ));
            let overlap = purpose_tokens.intersection(&candidate_tokens).count();
            (index, candidate, overlap)
        })
        .filter(|(_, _, overlap)| *overlap > 0)
        .collect::<Vec<_>>();
    ranked.sort_by(|left, right| right.2.cmp(&left.2).then_with(|| left.0.cmp(&right.0)));
    let (_, candidate, overlap) = ranked.first()?;
    let runner_up = ranked.get(1).map(|item| item.2).unwrap_or_default();
    if *overlap < 2 || *overlap <= runner_up {
        return None;
    }
    let mut reasons = Vec::new();
    let mut score = *overlap as i32 * 10;
    if wanted_role.is_some() {
        reasons.push("exactRole".into());
        score += 30;
    }
    reasons.push(format!("purposeTokenOverlap:{overlap}"));
    Some(ResolutionDecision::Resolved {
        candidate: Box::new((*candidate).clone()),
        evidence: types::CandidateEvidence {
            role: candidate.role.clone(),
            name: candidate.name.clone(),
            ordinal: None,
            score,
            reasons,
        },
        best_match_authorized: false,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct PersistedCandidateRank {
    net_successes: u64,
    successes: u64,
    last_verified_day: u32,
    observed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ContextCandidateRankingResult {
    outcome: ContextLookupOutcome,
    source: Option<StructuralContextSource>,
}

impl ContextCandidateRankingResult {
    fn without_source(outcome: ContextLookupOutcome) -> Self {
        Self {
            outcome,
            source: None,
        }
    }
}

async fn rank_candidates_from_context(
    vision: &VisionContext,
    intent_kind: &str,
    mut candidates: Vec<types::CandidateEvidence>,
) -> (
    Vec<types::CandidateEvidence>,
    Option<ContextCandidateRankingResult>,
) {
    let Some(store) = &vision.context_store else {
        return (candidates, None);
    };
    let Some(url) = vision
        .prompt_context
        .as_ref()
        .and_then(|context| context.url.as_deref())
    else {
        return (
            candidates,
            Some(ContextCandidateRankingResult::without_source(
                ContextLookupOutcome::Miss,
            )),
        );
    };
    let (Some(site_key), Some(page_pattern)) = (
        context_store::site_key(url),
        context_store::page_pattern(url),
    ) else {
        return (
            candidates,
            Some(ContextCandidateRankingResult::without_source(
                ContextLookupOutcome::Error,
            )),
        );
    };
    let Some(site) = store.site(&site_key).await else {
        return (
            candidates,
            Some(ContextCandidateRankingResult::without_source(
                ContextLookupOutcome::Miss,
            )),
        );
    };
    let Some(page) = site.pages.get(&page_pattern) else {
        return (
            candidates,
            Some(ContextCandidateRankingResult::without_source(
                ContextLookupOutcome::Miss,
            )),
        );
    };

    let outcome = rank_candidates_for_page(page, intent_kind, &mut candidates);
    (candidates, Some(outcome))
}

fn rank_candidates_for_page(
    page: &context_store::PageContext,
    intent_kind: &str,
    candidates: &mut Vec<types::CandidateEvidence>,
) -> ContextCandidateRankingResult {
    let controls = page
        .forms
        .values()
        .flat_map(|form| form.controls.iter())
        .filter_map(|control| {
            let stats = control.intents.get(intent_kind)?;
            if stats.success_count == 0 || stats.success_count <= stats.failure_count {
                return None;
            }
            Some((
                control,
                stats.last_verified_day,
                PersistedCandidateRank {
                    net_successes: stats.success_count - stats.failure_count,
                    successes: stats.success_count,
                    last_verified_day: stats.last_verified_day.unwrap_or_default(),
                    observed: stats.source == Some(context_store::RecordSource::Observed),
                },
                structural_context_source(stats.source),
            ))
        })
        .collect::<Vec<_>>();
    if controls.is_empty() {
        return ContextCandidateRankingResult::without_source(ContextLookupOutcome::Miss);
    }

    let stale_match = controls
        .iter()
        .filter(|(_, last_verified_day, _, _)| last_verified_day.is_none())
        .find(|(control, _, _, _)| {
            candidates
                .iter()
                .any(|candidate| same_identity(control, candidate))
        })
        .map(|(_, _, _, source)| *source);
    let controls = controls
        .into_iter()
        .filter(|(_, last_verified_day, _, _)| last_verified_day.is_some())
        .collect::<Vec<_>>();

    let ranks = candidates
        .iter()
        .map(|candidate| {
            let (Some(role), Some(name)) = (candidate.role.as_deref(), candidate.name.as_deref())
            else {
                return None;
            };
            controls
                .iter()
                .filter(|(control, _, _, _)| {
                    control.role.trim().eq_ignore_ascii_case(role.trim())
                        && control
                            .accessible_name
                            .trim()
                            .eq_ignore_ascii_case(name.trim())
                })
                .map(|(_, _, rank, source)| (*rank, *source))
                .max_by_key(|(rank, _)| *rank)
        })
        .collect::<Vec<_>>();
    let Some(best_rank) = ranks.iter().flatten().map(|(rank, _)| *rank).max() else {
        return if let Some(source) = stale_match {
            ContextCandidateRankingResult {
                outcome: ContextLookupOutcome::StaleRejection,
                source,
            }
        } else {
            ContextCandidateRankingResult::without_source(ContextLookupOutcome::Miss)
        };
    };
    let best = ranks
        .iter()
        .enumerate()
        .filter_map(|(index, rank)| {
            rank.is_some_and(|(rank, _)| rank == best_rank)
                .then_some(index)
        })
        .collect::<Vec<_>>();
    let [best_index] = best.as_slice() else {
        return ContextCandidateRankingResult {
            outcome: ContextLookupOutcome::AmbiguousRefusal,
            source: best
                .first()
                .and_then(|index| ranks[*index].and_then(|(_, source)| source)),
        };
    };
    let source = ranks[*best_index].and_then(|(_, source)| source);
    let best = candidates.remove(*best_index);
    candidates.insert(0, best);
    ContextCandidateRankingResult {
        outcome: ContextLookupOutcome::Hit,
        source,
    }
}

fn same_identity(
    control: &context_store::ControlContext,
    candidate: &types::CandidateEvidence,
) -> bool {
    let (Some(role), Some(name)) = (candidate.role.as_deref(), candidate.name.as_deref()) else {
        return false;
    };
    control.role.trim().eq_ignore_ascii_case(role.trim())
        && control
            .accessible_name
            .trim()
            .eq_ignore_ascii_case(name.trim())
}

fn structural_context_source(
    source: Option<context_store::RecordSource>,
) -> Option<StructuralContextSource> {
    match source {
        Some(context_store::RecordSource::Observed) => Some(StructuralContextSource::Observed),
        Some(context_store::RecordSource::VisionPromoted) => {
            Some(StructuralContextSource::VisionPromoted)
        }
        None => None,
    }
}

#[cfg(test)]
mod context_candidate_ranking_tests {
    use super::*;
    use context_store::{ControlContext, FormContext, IntentStats, RecordSource};
    use std::collections::BTreeMap;

    fn page(control_name: &str) -> context_store::PageContext {
        context_store::PageContext {
            forms: BTreeMap::from([(
                "page".into(),
                FormContext {
                    controls: vec![ControlContext {
                        role: "button".into(),
                        accessible_name: control_name.into(),
                        ordinal: None,
                        form_membership: "page".into(),
                        intents: BTreeMap::from([(
                            "locate".into(),
                            IntentStats {
                                success_count: 2,
                                failure_count: 0,
                                last_verified_day: Some(20_000),
                                source: Some(RecordSource::Observed),
                            },
                        )]),
                    }],
                },
            )]),
            ..Default::default()
        }
    }

    fn candidate(name: &str) -> types::CandidateEvidence {
        types::CandidateEvidence {
            role: Some("button".into()),
            name: Some(name.into()),
            ordinal: None,
            score: 0,
            reasons: vec!["noMatch".into()],
        }
    }

    #[test]
    fn duplicate_semantic_identity_refuses_context_ranking() {
        let mut candidates = vec![candidate("Continue"), candidate("Continue")];
        assert_eq!(
            rank_candidates_for_page(&page("Continue"), "locate", &mut candidates).outcome,
            ContextLookupOutcome::AmbiguousRefusal
        );
    }

    #[test]
    fn missing_live_identity_does_not_rank() {
        let mut candidates = vec![candidate("Cancel")];
        assert_eq!(
            rank_candidates_for_page(&page("Continue"), "locate", &mut candidates).outcome,
            ContextLookupOutcome::Miss
        );
    }

    #[test]
    fn matching_context_without_a_freshness_stamp_is_rejected_as_stale() {
        let mut stale = page("Continue");
        let stats = stale
            .forms
            .get_mut("page")
            .unwrap()
            .controls
            .first_mut()
            .unwrap()
            .intents
            .get_mut("locate")
            .unwrap();
        stats.last_verified_day = None;
        stats.source = Some(RecordSource::VisionPromoted);
        let mut candidates = vec![candidate("Cancel"), candidate("Continue")];

        let result = rank_candidates_for_page(&stale, "locate", &mut candidates);

        assert_eq!(result.outcome, ContextLookupOutcome::StaleRejection);
        assert_eq!(
            result.source,
            Some(observability::StructuralContextSource::VisionPromoted)
        );
        assert_eq!(candidates[0].name.as_deref(), Some("Cancel"));
    }
}

fn semantic_tokens(value: &str) -> BTreeSet<String> {
    const STOP_WORDS: &[&str] = &[
        "a", "an", "the", "in", "inside", "within", "on", "of", "for", "to", "button", "control",
        "element", "field", "iframe", "frame", "link",
    ];
    value
        .split(|character: char| !character.is_alphanumeric())
        .map(str::to_ascii_lowercase)
        .filter(|token| token.len() > 1 && !STOP_WORDS.contains(&token.as_str()))
        .collect()
}

/// The rule and the repair for a fill/select intent that names a file
/// control: static text, since `intent-engine` errors are not subject to the
/// MCP-boundary redaction rule but there is nothing instance-specific worth
/// adding -- the control id space here (`dom_engine::Candidate::id`) is not
/// the `controlId` `upload_files`/`control_action` resolve against (that one
/// comes from `worker-pool`'s form snapshot), so naming a lookup is the
/// correct repair, not echoing an id that would not resolve there.
const FILE_CONTROL_UPLOAD_MESSAGE: &str = "target resolves to a file input; file inputs accept \
    values only through upload_files, never a fill or select intent. Read the control's \
    controlId from workflow_observe (includeForms:true) or form_snapshot, then call \
    upload_files with that controlId.";

/// The typed, deterministic failure for a fill/select intent that resolved
/// to a file control: `IntentActionMismatch` already covers "the action
/// does not match the resolved control's kind" (see the compat check
/// below), is already listed in `never_escalates`, and already carries a
/// generic wire-level repair -- no new `ErrorCode` earns its keep here.
fn file_control_failure(
    purpose: Option<String>,
    plan_summary: String,
    candidates: Vec<types::CandidateEvidence>,
) -> IntentOutcome {
    IntentOutcome::Failed {
        error: CommandError {
            code: ErrorCode::IntentActionMismatch,
            message: FILE_CONTROL_UPLOAD_MESSAGE.to_owned(),
            layer: ErrorLayer::Page,
            retryable: false,
        },
        evidence: vec![intent_evidence(execution_record(
            "fill",
            purpose,
            plan_summary,
            candidates,
            None,
            "fileControlRequiresUpload",
        ))],
    }
}

/// Whether `target` names a file input among `candidates`, resolved with
/// visibility relaxed. A native `<input type="file">` is routinely hidden
/// behind a styled "choose file" button, so the visible-only policy the
/// normal fill path uses can legitimately find nothing for it; that must
/// read as "this is a file control" rather than "target not found" so the
/// caller gets sent to `upload_files`.
fn targets_file_control(target: &TargetSpec, candidates: &[Candidate]) -> bool {
    let file_candidates: Vec<Candidate> = candidates
        .iter()
        .filter(|candidate| is_file_input(candidate))
        .cloned()
        .collect();
    if file_candidates.is_empty() {
        return false;
    }
    matches!(
        locate::decide_file_candidates(target, &file_candidates),
        Ok(ResolutionDecision::Resolved { .. })
    )
}

async fn execute_fill(
    intent: &IntentCommand,
    page_id: &PageId,
    browser: &dyn IntentBrowser,
    vision: &VisionContext,
    target: TargetSpec,
    value: ControlAction,
) -> IntentOutcome {
    let purpose = match intent {
        IntentCommand::Fill(fill) => Some(fill.purpose.clone()),
        _ => None,
    };
    let plan_summary = format!("{} value={}", summarize_target(&target), fill_kind(&value));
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
            intent_kind: "fill",
            purpose: purpose.as_deref(),
            plan_summary: &plan_summary,
            target: &target,
            mode: LocateMode::Fill(&value),
        },
    )
    .await
    {
        Ok(located) => located,
        Err(outcome) => return outcome,
    };

    if !compatible(&value, &candidate) {
        // Resolution found the real control and it is a file input: the
        // generic action-mismatch message below ("wrong role/type") would
        // send an agent hunting for a different role, when the actual fix is
        // a different tool. `is_file_input` implies `value` was not already
        // `SetFiles` -- `compatible` would have accepted that combination.
        if is_file_input(&candidate) {
            return file_control_failure(purpose, plan_summary, vec![candidate_evidence]);
        }
        return IntentOutcome::Failed {
            error: CommandError {
                code: ErrorCode::IntentActionMismatch,
                message: format!(
                    "fill {} is incompatible with resolved control role={:?} type={:?}",
                    fill_kind(&value),
                    candidate.role,
                    candidate.attributes.get("type")
                ),
                layer: ErrorLayer::Page,
                retryable: false,
            },
            evidence: vec![intent_evidence(execution_record(
                "fill",
                purpose,
                plan_summary,
                vec![candidate_evidence],
                None,
                "actionMismatch",
            ))],
        };
    }

    let candidate = if matches!(value, ControlAction::SetText { .. }) {
        candidate
    } else {
        Box::new(with_control_stamp(page_id, browser, *candidate, &target).await)
    };
    let fingerprint = fingerprint(page_id, &candidate);
    let resolution = Evidence::Resolution {
        target: Box::new(target.clone()),
        fingerprint: Box::new(fingerprint),
        candidates: vec![candidate_evidence.clone()],
        best_match_authorized,
    };

    if matches!(value, ControlAction::PasswordManagerFill) {
        return fill_with_password_manager(
            page_id,
            browser,
            vision,
            PasswordManagerFill {
                candidate: &candidate,
                target: &target,
                purpose,
                plan_summary,
                resolution,
                candidate_evidence,
                open_dialogs,
            },
        )
        .await;
    }

    let mut act_evidence = match act_fill(page_id, browser, &candidate, &target, &value).await {
        Ok(evidence) => evidence,
        Err(error) => {
            let candidates = act_failure_candidates(&error, candidate_evidence, open_dialogs);
            return IntentOutcome::Failed {
                error,
                evidence: vec![
                    resolution,
                    intent_evidence(execution_record(
                        "fill",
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

    if let Err(message) = verify_fill(&value, &act_evidence) {
        return IntentOutcome::Failed {
            error: CommandError {
                code: ErrorCode::VerificationFailed,
                message,
                layer: ErrorLayer::Page,
                retryable: false,
            },
            evidence: {
                let mut evidence = vec![resolution];
                evidence.append(&mut act_evidence);
                evidence.push(intent_evidence(execution_record(
                    "fill",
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

    let mut evidence = vec![resolution];
    evidence.append(&mut act_evidence);
    evidence.push(intent_evidence(execution_record(
        "fill",
        purpose,
        plan_summary,
        vec![candidate_evidence],
        None,
        "filled",
    )));
    IntentOutcome::Completed { evidence }
}

/// What vision is asked to find for `passwordManagerFill`.
const PASSWORD_MANAGER_PROMPT: &str = "the browser password manager's own prompt that signs in \
    with or fills the saved login; never a field or button of the page";

/// Lower than [`VISION_CONFIDENCE_FLOOR`]: a password-manager click is refused
/// on any page control and verified by the field's fill or the page moving on,
/// so a modest self-reported confidence cannot press the wrong control.
const PASSWORD_MANAGER_CONFIDENCE_FLOOR: f32 = 0.5;

struct PasswordManagerFill<'a> {
    candidate: &'a Candidate,
    target: &'a TargetSpec,
    purpose: Option<String>,
    plan_summary: String,
    resolution: Evidence,
    candidate_evidence: types::CandidateEvidence,
    /// Dialogs open when the field resolved.
    open_dialogs: Vec<types::CandidateEvidence>,
}

/// Signs in through the browser's password manager without touching the
/// credential field, whose focus raises the browser's own credential dialogs.
/// Vision finds the manager's prompt, one trusted click accepts it, and the
/// field is watched until it holds a value or the manager's submit replaces it.
/// A filled field that stays is still a submit when the page then moves on:
/// a new URL, other form fields, or a dialog that was not open before. A
/// prompt that cannot be pressed fails only when the field is also empty.
async fn fill_with_password_manager(
    page_id: &PageId,
    browser: &dyn IntentBrowser,
    vision: &VisionContext,
    fill: PasswordManagerFill<'_>,
) -> IntentOutcome {
    let PasswordManagerFill {
        candidate,
        target,
        purpose,
        plan_summary,
        resolution,
        candidate_evidence,
        open_dialogs,
    } = fill;
    let record_with = |verification: String,
                       details: Option<ResolutionDetails>,
                       opened: Vec<types::CandidateEvidence>| {
        let mut candidates = vec![candidate_evidence.clone()];
        candidates.extend(opened);
        intent_evidence(match details {
            Some(details) => execution_record_with_path(
                "fill",
                purpose.clone(),
                plan_summary.clone(),
                candidates,
                None,
                verification,
                details,
            ),
            None => execution_record(
                "fill",
                purpose.clone(),
                plan_summary.clone(),
                candidates,
                None,
                verification,
            ),
        })
    };
    let record = |verification: String, details: Option<ResolutionDetails>| {
        record_with(verification, details, Vec::new())
    };
    let failed =
        |code: ErrorCode, message: String, mut evidence: Vec<Evidence>, record: Evidence| {
            evidence.push(record);
            IntentOutcome::Failed {
                error: CommandError {
                    code,
                    message,
                    layer: ErrorLayer::Page,
                    retryable: false,
                },
                evidence,
            }
        };
    let mut evidence = vec![resolution];
    let before = page_change::baseline(page_id, browser).await;
    let watch = ControlActionCommand {
        target: match form_control_target(candidate, target) {
            Ok(target) => target,
            Err(error) => {
                return failed(
                    error.code,
                    error.message,
                    evidence,
                    record("passwordManagerFieldUntargetable".into(), None),
                );
            }
        },
        action: ControlAction::PasswordManagerFill,
    };

    let details = match press_password_manager_prompt(page_id, browser, vision, &mut evidence).await
    {
        Ok(details) => details,
        // The manager may have filled the field without its prompt, on load or
        // on an earlier step: the field is read back before the miss is reported.
        Err(miss) => {
            return match browser.control_action(page_id, &watch).await {
                Ok(mut watched)
                    if verify_fill(&ControlAction::PasswordManagerFill, &watched).is_ok() =>
                {
                    evidence.append(&mut watched);
                    evidence.push(record("passwordManagerFilled".into(), miss.details));
                    IntentOutcome::Completed { evidence }
                }
                _ => failed(
                    miss.code,
                    miss.message,
                    evidence,
                    record(miss.verification.into(), miss.details),
                ),
            };
        }
    };

    let watched = browser.control_action(page_id, &watch).await;
    match watched {
        Ok(mut watched) => {
            if let Err(message) = verify_fill(&ControlAction::PasswordManagerFill, &watched) {
                return failed(
                    ErrorCode::VerificationFailed,
                    message,
                    evidence,
                    record("verifyFailed".into(), details),
                );
            }
            evidence.append(&mut watched);
            let Some((mut moved, opened)) = page_change::submitted_after_fill(
                page_id,
                browser,
                target,
                &before,
                &open_dialogs,
                true,
            )
            .await
            else {
                evidence.push(record("passwordManagerFilled".into(), details));
                return IntentOutcome::Completed { evidence };
            };
            evidence.append(&mut moved);
            if let Ok(mut settled) = browser.inspect_settled_page(page_id).await {
                evidence.append(&mut settled);
            }
            evidence.push(record_with(
                "passwordManagerSubmitted".into(),
                details,
                opened,
            ));
            IntentOutcome::Completed { evidence }
        }
        // The manager submitted the form and the field left with the page.
        Err(error)
            if matches!(
                error.code,
                ErrorCode::TargetDetached | ErrorCode::TargetNotFound | ErrorCode::NotFound
            ) =>
        {
            browser.settle_page(page_id, None).await;
            if let Ok(mut settled) = browser.inspect_settled_page(page_id).await {
                evidence.append(&mut settled);
            }
            evidence.push(record("passwordManagerSubmitted".into(), details));
            IntentOutcome::Completed { evidence }
        }
        // A submit can interrupt the browser's read. Recover only when there
        // is independent evidence of progress, and preserve validation errors.
        Err(error) => {
            let submitted = if error.code == ErrorCode::BrowserCommandFailed {
                page_change::submitted_after_fill(
                    page_id,
                    browser,
                    target,
                    &before,
                    &open_dialogs,
                    false,
                )
                .await
            } else {
                None
            };
            if let Some((mut moved, opened)) = submitted {
                evidence.append(&mut moved);
                if let Ok(mut settled) = browser.inspect_settled_page(page_id).await {
                    evidence.append(&mut settled);
                }
                evidence.push(record_with(
                    "passwordManagerSubmitted".into(),
                    details,
                    opened,
                ));
                return IntentOutcome::Completed { evidence };
            }
            failed(
                error.code,
                error.message,
                evidence,
                record("passwordManagerUnfilled".into(), details),
            )
        }
    }
}

/// Why the manager's prompt was not pressed, reported when the field also
/// stays empty.
struct PromptMiss {
    code: ErrorCode,
    message: String,
    verification: &'static str,
    details: Option<ResolutionDetails>,
}

fn prompt_miss(
    code: ErrorCode,
    message: String,
    verification: &'static str,
    details: Option<ResolutionDetails>,
) -> PromptMiss {
    PromptMiss {
        code,
        message,
        verification,
        details,
    }
}

/// Presses the password manager's prompt: the frame the worker located
/// directly, otherwise the point vision finds clear of page controls.
async fn press_password_manager_prompt(
    page_id: &PageId,
    browser: &dyn IntentBrowser,
    vision: &VisionContext,
    evidence: &mut Vec<Evidence>,
) -> Result<Option<ResolutionDetails>, PromptMiss> {
    if let Some((x, y)) = browser.password_manager_prompt(page_id).await {
        let mut clicked = browser.click_xy(page_id, x, y).await.map_err(|error| {
            prompt_miss(
                error.code,
                error.message,
                "passwordManagerPromptClickFailed",
                None,
            )
        })?;
        evidence.append(&mut clicked);
        return Ok(None);
    }
    let assist = match vision.assist.as_ref() {
        Some(assist) if vision.session_ok && vision.capability_ok => assist,
        _ => {
            return Err(prompt_miss(
                ErrorCode::VisionAssistDenied,
                "passwordManagerFill finds the password manager's prompt with vision; start the \
                 session with executionPolicy.visionAssist and a vision node"
                    .into(),
                "visionUnavailable",
                None,
            ));
        }
    };
    let (png, mut screenshot_evidence) = browser
        .capture_screenshot(
            page_id,
            &CaptureScreenshotCommand {
                mode: ScreenshotMode::Viewport,
                max_edge: None,
            },
        )
        .await
        .map_err(|error| {
            prompt_miss(
                ErrorCode::VisionAssistFailed,
                format!("vision screenshot failed: {}", error.message),
                "visionScreenshotFailed",
                None,
            )
        })?;
    evidence.append(&mut screenshot_evidence);
    let artifact_ids = artifact_ids_from(&*evidence);
    let frame_width = frame_width(Some(&png));
    let proposal = assist
        .propose(VisionProposeRequest {
            purpose: PASSWORD_MANAGER_PROMPT.into(),
            intent_kind: "fill".into(),
            screenshot_png: Some(png),
            corpus_screenshot_png: None,
            stuck: StuckKind::TargetMissing,
            context: None,
        })
        .await
        .map_err(|error| {
            prompt_miss(
                ErrorCode::VisionAssistFailed,
                format!("vision propose failed: {}", error.message),
                "visionProposeFailed",
                None,
            )
        })?;
    let details = ResolutionDetails {
        path: IntentResolutionPath::VisionFallback,
        vision_proposal_sha256: Some(proposal_sha256(&proposal)),
        artifact_ids,
    };
    if proposal.confidence < PASSWORD_MANAGER_CONFIDENCE_FLOOR {
        return Err(prompt_miss(
            ErrorCode::VisionAssistFailed,
            format!(
                "vision proposal confidence {:.2} below floor {PASSWORD_MANAGER_CONFIDENCE_FLOOR}",
                proposal.confidence
            ),
            "visionConfidenceBelowFloor",
            Some(details),
        ));
    }
    let (message, verification) = match vision_click::place_click(
        page_id,
        browser,
        frame_width,
        &proposal.action,
        vision_click::PlacePolicy::ClearOfPageControls,
    )
    .await
    {
        vision_click::PlacedClick::Click { x, y } => {
            return match browser.click_xy(page_id, x, y).await {
                Ok(mut clicked) => {
                    evidence.append(&mut clicked);
                    Ok(Some(details))
                }
                Err(error) => Err(prompt_miss(
                    error.code,
                    error.message,
                    "passwordManagerPromptClickFailed",
                    Some(details),
                )),
            };
        }
        vision_click::PlacedClick::Other(_) => (
            "vision did not point at the password manager's prompt".to_owned(),
            "visionNotAClick",
        ),
        vision_click::PlacedClick::OnPageControl { role } => (
            format!("vision pointed at a page {role}, not the password manager's prompt"),
            "visionPointedAtPageControl",
        ),
        vision_click::PlacedClick::Unchecked { message } => (message, "visionPointUnchecked"),
        vision_click::PlacedClick::Ambiguous => (
            "vision pointed between controls".to_owned(),
            "visionPointedAtPageControl",
        ),
    };
    Err(prompt_miss(
        ErrorCode::VisionAssistFailed,
        message,
        verification,
        Some(details),
    ))
}

async fn act_fill(
    page_id: &PageId,
    browser: &dyn IntentBrowser,
    candidate: &Candidate,
    intent_target: &TargetSpec,
    value: &ControlAction,
) -> Result<Vec<Evidence>, CommandError> {
    if matches!(value, ControlAction::Activate) {
        return Err(CommandError {
            code: ErrorCode::InvalidRequest,
            message: "activate is not valid for fill; use control_action instead".into(),
            layer: ErrorLayer::Page,
            retryable: false,
        });
    }
    // One route. The control-action module picks the page primitive and
    // returns one evidence record for verification.
    browser
        .control_action(
            page_id,
            &ControlActionCommand {
                target: form_control_target(candidate, intent_target)?,
                action: value.clone(),
            },
        )
        .await
}

fn form_control_target(
    candidate: &Candidate,
    intent_target: &TargetSpec,
) -> Result<FormControlTarget, CommandError> {
    let segment = |target: &TargetSpec| -> Result<SemanticTargetSegment, CommandError> {
        let role = target.role.clone().ok_or_else(|| CommandError {
            code: ErrorCode::InvalidRequest,
            message: "form control path segment requires a semantic role".into(),
            layer: ErrorLayer::Page,
            retryable: false,
        })?;
        // An unnamed frame or host hops by an empty name, which matches any.
        Ok(SemanticTargetSegment {
            role,
            accessible_name: target.accessible_name.clone().unwrap_or_default(),
            ordinal: target.ordinal,
        })
    };
    let name = candidate.name.clone().filter(|name| !name.is_empty());
    let stamp = candidate
        .attributes
        .get(dom_engine::CONTROL_STAMP_ATTRIBUTE)
        .cloned();
    // The intent's ordinal counts controls with the intent's own name, so it
    // carries over only to a target with that name; otherwise the stamp
    // identifies the control.
    let (accessible_name, attributes, ordinal) = match (name, stamp) {
        // A control the intent addressed by its stamp stays on it.
        (name, Some(stamp)) if dom_engine::is_stamped_control_target(intent_target) => (
            name.unwrap_or_default(),
            [(dom_engine::CONTROL_STAMP_ATTRIBUTE.to_owned(), stamp)]
                .into_iter()
                .collect(),
            None,
        ),
        (Some(name), _) if names_by_intent(candidate, intent_target) => {
            (name, Default::default(), intent_target.ordinal)
        }
        (_, Some(stamp)) => (
            String::new(),
            [(dom_engine::CONTROL_STAMP_ATTRIBUTE.to_owned(), stamp)]
                .into_iter()
                .collect(),
            None,
        ),
        (Some(name), None) if intent_target.ordinal.is_none() => (name, Default::default(), None),
        _ => {
            return Err(CommandError {
                code: ErrorCode::IntentActionMismatch,
                message: "resolved form control has no accessible name".into(),
                layer: ErrorLayer::Page,
                retryable: false,
            })
        }
    };
    Ok(FormControlTarget {
        attributes: Box::new(attributes),
        role: candidate.role.clone().ok_or_else(|| CommandError {
            code: ErrorCode::IntentActionMismatch,
            message: "resolved form control has no semantic role".into(),
            layer: ErrorLayer::Page,
            retryable: false,
        })?,
        accessible_name,
        ordinal,
        // An explicit frame path on the intent wins; otherwise the one the
        // gather stamped when it found the control inside a frame.
        frame_path: if intent_target.frame_path.is_empty() {
            &candidate.frame_path
        } else {
            &intent_target.frame_path
        }
        .iter()
        .map(|target| segment(target))
        .collect::<Result<Vec<_>, _>>()?,
        shadow_path: intent_target
            .shadow_path
            .iter()
            .map(|target| segment(target))
            .collect::<Result<Vec<_>, _>>()?,
    })
}

/// The intent asked for the control by the name it has.
fn names_by_intent(candidate: &Candidate, intent_target: &TargetSpec) -> bool {
    intent_target
        .accessible_name
        .as_deref()
        .is_some_and(|name| !name.is_empty())
        && candidate
            .name
            .as_deref()
            .is_some_and(|name| !name.is_empty())
}

/// A control the intent did not pick by its name is acted on by the stamp a
/// form snapshot puts on it. One snapshot stamps a control that has none,
/// then the same element is read back from a fresh gather.
async fn with_control_stamp(
    page_id: &PageId,
    browser: &dyn IntentBrowser,
    mut candidate: Candidate,
    intent_target: &TargetSpec,
) -> Candidate {
    if candidate
        .attributes
        .contains_key(dom_engine::CONTROL_STAMP_ATTRIBUTE)
        || names_by_intent(&candidate, intent_target)
        || !matches!(browser.form_snapshot(page_id).await, Ok(Some(_)))
    {
        return candidate;
    }
    if let Some(gathered) = browser
        .collect_candidates(page_id, intent_target)
        .await
        .ok()
        .and_then(|gathered| gathered.into_iter().find(|item| item.id == candidate.id))
    {
        candidate.attributes = gathered.attributes;
    }
    candidate
}

fn action_target(candidate: &Candidate, intent_target: &TargetSpec) -> (String, TargetSpec) {
    // An ordinal picked a candidate whose CSS names no single element (a bare
    // tag or a shared label): resolve it again the way it was picked.
    if intent_target.ordinal.is_some()
        && candidate.test_id.is_none()
        && candidate.css.as_deref().is_some_and(css_names_many)
    {
        let mut target = intent_target.clone();
        if target.frame_path.is_empty() {
            target.frame_path = candidate.frame_path.clone();
        }
        return (String::new(), target);
    }
    let selector = candidate.css.clone().unwrap_or_default();
    // Keep frame/shadow hops from the intent so iframe/shadow fills still land.
    // Do not copy ordinal: the candidate is already chosen; re-resolving with
    // ordinal against a narrowed (often length-1) set fails duplicate-name fills.
    // A candidate with no CSS or test-ID identity is re-resolved by role and
    // name over the whole page, so it keeps the ordinal that picked it.
    let ordinal = if candidate.css.is_none() && candidate.test_id.is_none() {
        intent_target.ordinal
    } else {
        None
    };
    let target = TargetSpec {
        ordinal,
        css: candidate.css.clone(),
        test_id: candidate.test_id.clone(),
        role: candidate.role.clone(),
        accessible_name: candidate.name.clone(),
        label: candidate.label.clone(),
        attributes: identity_attributes(candidate),
        // An explicit frame path on the intent wins; otherwise use the one
        // the gather stamped when it found this candidate inside an iframe.
        frame_path: if intent_target.frame_path.is_empty() {
            candidate.frame_path.clone()
        } else {
            intent_target.frame_path.clone()
        },
        shadow_path: intent_target.shadow_path.clone(),
        ..TargetSpec::default()
    };
    (selector, target)
}

/// Whether a gathered candidate's CSS is a bare tag or an `aria-label`
/// selector, which several elements can share; an id or a path names one.
fn css_names_many(css: &str) -> bool {
    css.starts_with("[aria-label=")
        || (!css.is_empty()
            && css
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'))
}

/// Attributes that change as the user or page acts on a control. They are
/// state, never identity: a target carrying one stops matching once it flips.
const STATE_ATTRIBUTES: &[&str] = &[
    "aria-invalid",
    "aria-expanded",
    "aria-checked",
    "aria-selected",
    "aria-pressed",
    "aria-disabled",
    "checked",
    "selected",
    "disabled",
    "value",
];

fn identity_attributes(candidate: &Candidate) -> std::collections::BTreeMap<String, String> {
    candidate
        .attributes
        .iter()
        .filter(|(name, _)| !STATE_ATTRIBUTES.contains(&name.as_str()))
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}

fn fingerprint(page_id: &PageId, candidate: &Candidate) -> TargetFingerprint {
    TargetFingerprint {
        page_id: page_id.clone(),
        frame: None,
        role: candidate.role.clone(),
        name: candidate.name.clone(),
        stable_attributes: identity_attributes(candidate),
    }
}

fn fill_kind(value: &ControlAction) -> &'static str {
    match value {
        ControlAction::SetText { .. } => "setText",
        ControlAction::SelectOne { .. } => "selectOne",
        ControlAction::SetChecked { .. } => "setChecked",
        ControlAction::SetFiles { .. } => "setFiles",
        ControlAction::SelectMany { .. } => "selectMany",
        ControlAction::Clear => "clear",
        ControlAction::Activate => "activate",
        ControlAction::PasswordManagerFill => "passwordManagerFill",
        ControlAction::Credential { .. } => "credential",
    }
}

async fn submit_pre_satisfied(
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

async fn execute_submit_and_verify(
    intent: &IntentCommand,
    page_id: &PageId,
    browser: &dyn IntentBrowser,
    vision: &VisionContext,
    target: TargetSpec,
    expected_state: Option<WaitForCommand>,
    command_deadline: Option<tokio::time::Instant>,
) -> IntentOutcome {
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
        Some(expected_state) => browser.wait_for(page_id, expected_state).await,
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

/// Longest a post-submit reading may take; a slower provider leaves none.
const OUTCOME_READING_CAP: std::time::Duration = std::time::Duration::from_secs(10);
/// A reading starts only with at least this much command time left, and
/// leaves a second of it for the result.
const OUTCOME_READING_MIN: std::time::Duration = std::time::Duration::from_secs(2);
/// Longest quoted message a reading keeps.
const OUTCOME_MESSAGE_CHARS: usize = 300;

/// The vision model's reading of what the page shows after a landed submit
/// or follow, from a frame with typed values masked. `None` when a vision
/// gate is closed, too little command time is left, or the provider fails,
/// answers off-task or answers under the confidence floor. A reading never
/// changes whether the intent verified.
async fn read_outcome(
    page_id: &PageId,
    browser: &dyn IntentBrowser,
    vision: &VisionContext,
    purpose: Option<&str>,
    command_deadline: Option<tokio::time::Instant>,
) -> Option<Evidence> {
    let assist = vision
        .assist
        .as_ref()
        .filter(|_| vision.session_ok && vision.capability_ok)?;
    let budget = match command_deadline {
        Some(deadline) => deadline
            .checked_duration_since(tokio::time::Instant::now())?
            .saturating_sub(std::time::Duration::from_secs(1))
            .min(OUTCOME_READING_CAP),
        None => OUTCOME_READING_CAP,
    };
    if budget < OUTCOME_READING_MIN {
        return None;
    }
    let reading = async {
        let png = browser.capture_sanitized_screenshot(page_id).await.ok()?;
        let metric_context = assist.operational_metrics();
        let started = std::time::Instant::now();
        let proposal = assist
            .propose(VisionProposeRequest {
                purpose: purpose.unwrap_or("submit").to_owned(),
                intent_kind: "readOutcome".into(),
                screenshot_png: Some(png),
                corpus_screenshot_png: None,
                stuck: StuckKind::VerifyNoDomSignal,
                context: vision.prompt_context.clone(),
            })
            .await;
        let latency_ms = started.elapsed().as_millis() as u64;
        let Ok(proposal) = proposal else {
            record_vision_metric(
                metric_context.as_ref(),
                latency_ms,
                None,
                VisionProposalOutcome::Failed,
                None,
            );
            return None;
        };
        let VisionAction::OutcomeRead { outcome, message } = proposal.action else {
            record_vision_metric(
                metric_context.as_ref(),
                latency_ms,
                Some(proposal.confidence),
                VisionProposalOutcome::Rejected,
                Some(VerificationMetricResult::OtherRejected),
            );
            return None;
        };
        if proposal.confidence < VISION_CONFIDENCE_FLOOR {
            record_vision_metric(
                metric_context.as_ref(),
                latency_ms,
                Some(proposal.confidence),
                VisionProposalOutcome::Rejected,
                Some(VerificationMetricResult::OtherRejected),
            );
            return None;
        }
        record_vision_metric(
            metric_context.as_ref(),
            latency_ms,
            Some(proposal.confidence),
            VisionProposalOutcome::Accepted,
            Some(VerificationMetricResult::Accepted),
        );
        let message = message
            .map(|text| {
                text.trim()
                    .chars()
                    .take(OUTCOME_MESSAGE_CHARS)
                    .collect::<String>()
            })
            .filter(|text| !text.is_empty());
        Some(Evidence::OutcomeReading {
            outcome,
            message,
            confidence: proposal.confidence,
        })
    };
    tokio::time::timeout(budget, reading).await.ok().flatten()
}

/// Screenshot evidence of the viewport as the agent would see it; empty when
/// the capture fails.
async fn viewport_screenshot(page_id: &PageId, browser: &dyn IntentBrowser) -> Vec<Evidence> {
    browser
        .capture_screenshot(
            page_id,
            &CaptureScreenshotCommand {
                mode: ScreenshotMode::Viewport,
                max_edge: None,
            },
        )
        .await
        .map(|(_, evidence)| evidence)
        .unwrap_or_default()
}

fn describe_outcome_reading(reading: &Evidence) -> String {
    let Evidence::OutcomeReading {
        outcome, message, ..
    } = reading
    else {
        return String::new();
    };
    let shown = match outcome {
        types::PageOutcome::Confirmed => "a confirmation",
        types::PageOutcome::Rejected => "a rejection",
        types::PageOutcome::NoMessage => return "the page shows no confirmation or error".into(),
    };
    match message {
        Some(message) => format!("the page shows {shown}: {message:?}"),
        None => format!("the page shows {shown}"),
    }
}

fn post_navigation_context_loss(error: &CommandError) -> bool {
    if error.code != ErrorCode::BrowserCommandFailed {
        return false;
    }
    let message = error.message.to_ascii_lowercase();
    message.contains("cannot find context with specified id")
        || message.contains("execution context was destroyed")
}

fn disambiguate_submit_by_purpose(
    target: &TargetSpec,
    candidates: &[Candidate],
    purpose: &str,
) -> Option<ResolutionDecision> {
    let actionable_candidates = candidates
        .iter()
        .filter(|candidate| {
            candidate.state.attached && candidate.state.visible && candidate.state.enabled
        })
        .cloned()
        .collect::<Vec<_>>();

    if let Some(decision) = disambiguate_by_purpose(target, &actionable_candidates, purpose) {
        return Some(decision);
    }

    let wanted_role = target.role.as_deref();
    let submit_candidates = actionable_candidates
        .iter()
        .filter(|candidate| {
            wanted_role.is_none_or(|wanted| {
                candidate
                    .role
                    .as_deref()
                    .is_some_and(|role| role.eq_ignore_ascii_case(wanted))
            }) && candidate
                .attributes
                .get("type")
                .is_some_and(|value| value.eq_ignore_ascii_case("submit"))
        })
        .collect::<Vec<_>>();
    let [candidate] = submit_candidates.as_slice() else {
        return None;
    };

    let mut reasons = Vec::new();
    let mut score = 40;
    if wanted_role.is_some() {
        reasons.push("exactRole".into());
        score += 30;
    }
    reasons.push("uniqueSubmitControl".into());
    Some(ResolutionDecision::Resolved {
        candidate: Box::new((*candidate).clone()),
        evidence: types::CandidateEvidence {
            role: candidate.role.clone(),
            name: candidate.name.clone(),
            ordinal: None,
            score,
            reasons,
        },
        best_match_authorized: false,
    })
}

/// A post-click wait error whose code only reflects targeting trouble
/// (`TargetAmbiguous`, `TargetNotFound`, `InvalidRequest`) means the effect
/// already happened and only verification could not confirm it — not a fresh,
/// retryable failure. Re-codes it `VerificationFailed` with `prefix` ahead of
/// the original message, so a repair reader sees "landed, unverified" instead
/// of "ambiguous, retry". Any other code (e.g. a real command failure) passes
/// through unchanged.
/// The candidates an act failure reports: the target, and the dialogs open
/// when it resolved if something covered it.
fn act_failure_candidates(
    error: &CommandError,
    target: types::CandidateEvidence,
    open_dialogs: Vec<types::CandidateEvidence>,
) -> Vec<types::CandidateEvidence> {
    let mut candidates = vec![target];
    if error.code == ErrorCode::TargetObscured {
        candidates.extend(open_dialogs);
    }
    candidates
}

/// Dialogs open now that were not open when the target resolved.
async fn dialogs_opened(
    page_id: &PageId,
    browser: &dyn IntentBrowser,
    target: &TargetSpec,
    before: &[types::CandidateEvidence],
) -> Vec<types::CandidateEvidence> {
    match open_dialogs_now(page_id, browser, target).await {
        Some(now) => dialogs_not_in(&now, before),
        None => Vec::new(),
    }
}

async fn open_dialogs_now(
    page_id: &PageId,
    browser: &dyn IntentBrowser,
    target: &TargetSpec,
) -> Option<Vec<types::CandidateEvidence>> {
    let census = browser.collect_candidates(page_id, target).await.ok()?;
    Some(locate::open_dialogs(&census))
}

/// The dialogs in `dialogs` that `other` does not hold, by role and name.
fn dialogs_not_in(
    dialogs: &[types::CandidateEvidence],
    other: &[types::CandidateEvidence],
) -> Vec<types::CandidateEvidence> {
    let mut unmatched: Vec<&types::CandidateEvidence> = other.iter().collect();
    dialogs
        .iter()
        .filter(|dialog| {
            let seen = unmatched
                .iter()
                .position(|open| open.role == dialog.role && open.name == dialog.name);
            seen.map(|index| unmatched.swap_remove(index)).is_none()
        })
        .cloned()
        .collect()
}

fn recode_postclick_verification_error(error: CommandError, prefix: &str) -> CommandError {
    match error.code {
        ErrorCode::TargetAmbiguous
        | ErrorCode::TargetNotFound
        | ErrorCode::InvalidRequest
        | ErrorCode::WaitConditionTimedOut => CommandError {
            code: ErrorCode::VerificationFailed,
            message: format!(
                "{prefix}: {}. Do not activate again to repair this wait; \
                     inspect the current state or use intent_wait_for_state",
                error.message
            ),
            layer: error.layer,
            retryable: false,
        },
        _ => error,
    }
}

#[allow(clippy::too_many_arguments)]
async fn execute_follow(
    intent: &IntentCommand,
    page_id: &PageId,
    browser: &dyn IntentBrowser,
    vision: &VisionContext,
    target: TargetSpec,
    expected_destination: WaitForCommand,
    boundary: bool,
    command_deadline: Option<tokio::time::Instant>,
) -> IntentOutcome {
    let purpose = match intent {
        IntentCommand::Follow(follow) => Some(follow.purpose.clone()),
        _ => None,
    };
    let plan_summary = format!(
        "{} expected_destination={}",
        summarize_target(&target),
        wait_condition_kind(&expected_destination.condition)
    );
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
            intent_kind: "follow",
            purpose: purpose.as_deref(),
            plan_summary: &plan_summary,
            target: &target,
            mode: LocateMode::Standard,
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
    let click = ClickCommand {
        selector,
        target: Some(action_target),
        boundary,
        expected_url: expected_url_from_wait(&expected_destination),
        modifiers: Vec::new(),
    };
    let mut click_evidence = match browser.click(page_id, &click).await {
        Ok(evidence) => evidence,
        Err(error) => {
            let candidates = act_failure_candidates(&error, candidate_evidence, open_dialogs);
            return IntentOutcome::Failed {
                error,
                evidence: vec![
                    resolution,
                    intent_evidence(execution_record(
                        "follow",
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

    let mut wait_evidence = match browser.wait_for(page_id, &expected_destination).await {
        Ok(evidence) => evidence,
        Err(error) => {
            // The click already landed; a wait error that only reflects the
            // matcher's own targeting trouble or timeout is not a fresh
            // failure to retry — it means the
            // post-state could not be verified. Reporting it verbatim reads
            // as a retryable ambiguity and invites re-clicking a control that
            // already fired.
            let opened = dialogs_opened(page_id, browser, &target, &open_dialogs).await;
            let reading = read_outcome(
                page_id,
                browser,
                vision,
                purpose.as_deref(),
                command_deadline,
            )
            .await;
            let shown = reading
                .as_ref()
                .map(|reading| format!("; {}", describe_outcome_reading(reading)))
                .unwrap_or_default();
            let (error, verification) = if opened.is_empty() {
                (
                    recode_postclick_verification_error(
                        CommandError {
                            message: format!("{}{shown}", error.message),
                            ..error
                        },
                        "activation landed; expectedState could not be verified",
                    ),
                    "verifyFailed",
                )
            } else {
                (
                    CommandError {
                        code: ErrorCode::ObstructionSuspected,
                        message: format!(
                            "activation landed; a dialog opened over the page instead of the \
                             expectedState{shown}"
                        ),
                        layer: ErrorLayer::Page,
                        retryable: false,
                    },
                    "dialogOpened",
                )
            };
            if reading.is_some() {
                click_evidence.extend(viewport_screenshot(page_id, browser).await);
            }
            click_evidence.extend(reading);
            let mut candidates = vec![candidate_evidence];
            candidates.extend(opened);
            return IntentOutcome::Failed {
                error,
                evidence: {
                    let mut evidence = vec![resolution];
                    evidence.append(&mut click_evidence);
                    evidence.push(intent_evidence(execution_record(
                        "follow",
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

    let wait_elapsed_ms = wait_evidence.iter().find_map(|item| match item {
        Evidence::Wait { elapsed_ms, .. } => Some(*elapsed_ms),
        _ => None,
    });
    // The destination can match (a pushed URL) long before the page behind
    // it is built; the follow is done once the document stops changing.
    browser
        .settle_page(page_id, click.expected_url.as_deref())
        .await;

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
        "follow",
        purpose,
        plan_summary,
        vec![candidate_evidence],
        wait_elapsed_ms,
        "followed",
    )));
    IntentOutcome::Completed { evidence }
}

/// Re-resolution poll interval while waiting for a dismissed obstruction to leave the DOM
/// or become hidden. Matches `worker-pool`'s `wait_for` cadence.
const DISMISS_POLL_INTERVAL_MS: u64 = 25;

/// Most dismissal controls an unhinted dismissal tries after the purpose
/// named none.
const MAX_DISMISS_CONTROLS: usize = 8;

#[derive(Clone, Copy, PartialEq, Eq)]
enum DismissalMode {
    Hinted,
    Unhinted,
    NamedFallback,
}

async fn execute_dismiss_obstruction(
    intent: &IntentCommand,
    page_id: &PageId,
    browser: &dyn IntentBrowser,
    vision: &VisionContext,
    target: TargetSpec,
    timeout_ms: u64,
) -> IntentOutcome {
    let hinted = match intent {
        IntentCommand::DismissObstruction(dismiss) => {
            dismiss.hints.role.is_some()
                || dismiss.hints.accessible_name.is_some()
                || dismiss.hints.near_text.is_some()
        }
        _ => true,
    };
    let record_frame_overlay = |verification: &str| {
        intent_evidence(execution_record(
            "dismissObstruction",
            match intent {
                IntentCommand::DismissObstruction(dismiss) => Some(dismiss.purpose.clone()),
                _ => None,
            },
            "frameOverlay",
            Vec::new(),
            None,
            verification,
        ))
    };
    // Without hints, try Escape first. Some frame overlays have a Close
    // control and ignore Escape, so let semantic dismissal try them too.
    let frame_error = if hinted {
        None
    } else {
        match browser.close_frame_overlay(page_id).await {
            Ok(true) => {
                return IntentOutcome::Completed {
                    evidence: vec![record_frame_overlay("frameOverlayClosed")],
                };
            }
            Ok(false) => None,
            Err(error) => Some(error),
        }
    };
    let mode = if hinted {
        DismissalMode::Hinted
    } else {
        DismissalMode::Unhinted
    };
    let outcome = dismiss_target(intent, page_id, browser, vision, target, timeout_ms, mode).await;
    match (outcome, frame_error) {
        (IntentOutcome::Failed { mut evidence, .. }, Some(error)) => {
            evidence.push(record_frame_overlay("obstructionPersisted"));
            IntentOutcome::Failed { error, evidence }
        }
        (outcome, _) => outcome,
    }
}

/// Whether an accessible name reads as a control that closes what it sits
/// on: a bare close or decline word, or "close" with the thing it closes.
fn names_a_dismissal(name: &str) -> bool {
    let name = name
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    let name = name.trim_end_matches(['.', '!']);
    matches!(
        name,
        "close" | "dismiss" | "x" | "×" | "✕" | "✖" | "no thanks" | "no, thanks" | "not now"
    ) || name.strip_prefix("close ").is_some_and(|rest| {
        matches!(
            rest,
            "ad" | "advertisement"
                | "dialog"
                | "popup"
                | "pop-up"
                | "banner"
                | "modal"
                | "overlay"
                | "notice"
                | "message"
        )
    })
}

/// Visible buttons and links named as dismissals, frames included, as
/// targets in page order; repeated names carry their ordinal.
async fn dismissal_controls(page_id: &PageId, browser: &dyn IntentBrowser) -> Vec<TargetSpec> {
    let mut controls: Vec<TargetSpec> = Vec::new();
    for role in ["button", "link"] {
        let probe = TargetSpec {
            role: Some(role.into()),
            ..TargetSpec::default()
        };
        let Ok(census) = browser.collect_candidates(page_id, &probe).await else {
            continue;
        };
        for candidate in census {
            let named = candidate.name.as_deref().is_some_and(names_a_dismissal);
            if !named || !candidate.state.visible || candidate.role.as_deref() != Some(role) {
                continue;
            }
            controls.push(TargetSpec {
                role: candidate.role,
                accessible_name: candidate.name,
                frame_path: candidate.frame_path,
                ..TargetSpec::default()
            });
        }
    }
    let same = |a: &TargetSpec, b: &TargetSpec| {
        a.role == b.role && a.accessible_name == b.accessible_name && a.frame_path == b.frame_path
    };
    let repeated: Vec<bool> = controls
        .iter()
        .map(|control| controls.iter().filter(|other| same(control, other)).count() > 1)
        .collect();
    for index in 0..controls.len() {
        if repeated[index] {
            let ordinal = controls[..index]
                .iter()
                .filter(|other| same(other, &controls[index]))
                .count();
            controls[index].ordinal = Some(ordinal);
        }
    }
    controls.truncate(MAX_DISMISS_CONTROLS);
    controls
}

/// Dismisses through the first dismissal control the obstruction does not
/// cover; a covered control refuses the click before any input reaches it.
async fn dismiss_by_control_name(
    intent: &IntentCommand,
    page_id: &PageId,
    browser: &dyn IntentBrowser,
    vision: &VisionContext,
    timeout_ms: u64,
) -> Option<IntentOutcome> {
    for control in dismissal_controls(page_id, browser).await {
        let outcome = Box::pin(dismiss_target(
            intent,
            page_id,
            browser,
            vision,
            control,
            timeout_ms,
            DismissalMode::NamedFallback,
        ))
        .await;
        if !matches!(&outcome, IntentOutcome::Failed { error, .. } if error.code == ErrorCode::TargetObscured)
        {
            return Some(outcome);
        }
    }
    None
}

async fn dismiss_target(
    intent: &IntentCommand,
    page_id: &PageId,
    browser: &dyn IntentBrowser,
    vision: &VisionContext,
    target: TargetSpec,
    timeout_ms: u64,
    mode: DismissalMode,
) -> IntentOutcome {
    let purpose = match intent {
        IntentCommand::DismissObstruction(dismiss) => Some(dismiss.purpose.clone()),
        _ => None,
    };
    let plan_summary = format!("{} timeout_ms={timeout_ms}", summarize_target(&target));
    // Without hints the purpose names the control, and the dialogs open now
    // are the obstruction a fallback or a failure is judged against.
    let dialogs_before = if mode != DismissalMode::Unhinted {
        Vec::new()
    } else {
        open_dialogs_now(page_id, browser, &target)
            .await
            .unwrap_or_default()
    };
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
            intent_kind: "dismissObstruction",
            purpose: purpose.as_deref(),
            plan_summary: &plan_summary,
            target: &target,
            mode: LocateMode::Standard,
        },
    )
    .await
    {
        Ok(located) => located,
        Err(outcome) => {
            // If the purpose and vision cannot place the dismissal, try
            // named controls and verify the obstruction each belongs to.
            let missed = matches!(&outcome, IntentOutcome::Failed { error, .. } if matches!(error.code, ErrorCode::TargetNotFound | ErrorCode::VisionAssistFailed));
            if mode == DismissalMode::Unhinted && missed {
                if let Some(dismissed) =
                    dismiss_by_control_name(intent, page_id, browser, vision, timeout_ms).await
                {
                    return dismissed;
                }
            }
            if dialogs_before.is_empty() {
                return outcome;
            }
            let judged = judge_against_open_dialogs(
                outcome,
                page_id,
                browser,
                &target,
                &dialogs_before,
                timeout_ms,
            )
            .await;
            return match judged {
                Ok(outcome) => outcome,
                Err((error, mut evidence, verification)) => {
                    evidence.push(intent_evidence(execution_record(
                        "dismissObstruction",
                        purpose,
                        plan_summary,
                        dialogs_before,
                        None,
                        verification,
                    )));
                    IntentOutcome::Failed { error, evidence }
                }
            };
        }
    };

    let fingerprint = fingerprint(page_id, &candidate);
    let resolution = Evidence::Resolution {
        target: Box::new(target.clone()),
        fingerprint: Box::new(fingerprint),
        candidates: vec![candidate_evidence.clone()],
        best_match_authorized,
    };

    let (selector, clicked) = action_target(&candidate, &target);
    let associated_dialog = if mode == DismissalMode::NamedFallback {
        match browser.enclosing_dialog(page_id, &clicked).await {
            Ok(dialog) => dialog,
            Err(error) => {
                return IntentOutcome::Failed {
                    error,
                    evidence: vec![
                        resolution,
                        intent_evidence(execution_record(
                            "dismissObstruction",
                            purpose,
                            plan_summary,
                            vec![candidate_evidence],
                            None,
                            "dialogProbeFailed",
                        )),
                    ],
                };
            }
        }
    } else {
        None
    };
    // Poll the associated dialog or pin the control itself, which can be
    // replaced by a different control with the same role and name.
    let verifying_dialog = associated_dialog.is_some();
    let pinned = match associated_dialog {
        Some(dialog) => dialog,
        None => browser.pin_target(page_id, &clicked).await,
    };
    let click = ClickCommand {
        selector,
        target: Some(clicked),
        // DismissObstructionIntent is always CommandClass::Reconciliable, so the act needs
        // no pre-established checkpoint and takes no caller-supplied boundary flag.
        boundary: false,
        expected_url: None,
        modifiers: Vec::new(),
    };
    let mut click_evidence = match browser.click(page_id, &click).await {
        Ok(evidence) => evidence,
        Err(error) => {
            let candidates = act_failure_candidates(&error, candidate_evidence, open_dialogs);
            return IntentOutcome::Failed {
                error,
                evidence: vec![
                    resolution,
                    intent_evidence(execution_record(
                        "dismissObstruction",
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

    let gone = wait_until_gone(page_id, browser, &pinned, timeout_ms).await;
    if !gone {
        let mut prior_evidence = vec![resolution];
        prior_evidence.append(&mut click_evidence);
        if verifying_dialog {
            let mut candidates = vec![candidate_evidence];
            if let Ok(locate::Decision {
                resolution: Ok(ResolutionDecision::Resolved { candidate, .. }),
                ..
            }) = locate::decide(page_id, browser, &pinned, None).await
            {
                candidates.extend(locate::open_dialogs(std::slice::from_ref(&*candidate)));
            }
            prior_evidence.push(intent_evidence(execution_record(
                "dismissObstruction",
                purpose,
                plan_summary,
                candidates,
                None,
                "obstructionPersisted",
            )));
            return IntentOutcome::Failed {
                error: CommandError {
                    code: ErrorCode::ObstructionSuspected,
                    message: "obstructionPersisted; the dismissal control's dialog was not verified closed"
                        .into(),
                    layer: ErrorLayer::Page,
                    retryable: false,
                },
                evidence: prior_evidence,
            };
        }
        let outcome = stuck_outcome_with_prior_evidence(
            StuckReport {
                intent_kind: "dismissObstruction",
                kind: StuckKind::ObstructionSuspected,
                purpose,
                plan_summary,
                candidates: vec![candidate_evidence],
                verification: "obstructionPersisted",
                fill_payload: None,
            },
            page_id,
            browser,
            vision,
            prior_evidence,
        )
        .await;
        // A vision fallback completes only once the clicked control is gone.
        return match outcome {
            IntentOutcome::Completed { evidence }
                if !wait_until_gone(page_id, browser, &pinned, timeout_ms).await =>
            {
                IntentOutcome::Failed {
                    error: CommandError {
                        code: ErrorCode::ObstructionSuspected,
                        message: "obstructionPersisted; the vision fallback acted and the control is still present".into(),
                        layer: ErrorLayer::Page,
                        retryable: false,
                    },
                    evidence,
                }
            }
            other => other,
        };
    }

    let mut evidence = vec![resolution];
    evidence.append(&mut click_evidence);
    evidence.push(intent_evidence(execution_record(
        "dismissObstruction",
        purpose,
        plan_summary,
        vec![candidate_evidence],
        None,
        "dismissed",
    )));
    IntentOutcome::Completed { evidence }
}

/// The failure an unhinted dismissal ends in while dialogs are open, with its
/// verification label: a fallback stands only once one of those dialogs
/// closes, and a plain miss becomes `obstructionSuspected`.
type DialogFailure = (CommandError, Vec<Evidence>, &'static str);

async fn judge_against_open_dialogs(
    outcome: IntentOutcome,
    page_id: &PageId,
    browser: &dyn IntentBrowser,
    target: &TargetSpec,
    dialogs_before: &[types::CandidateEvidence],
    timeout_ms: u64,
) -> Result<IntentOutcome, DialogFailure> {
    match outcome {
        IntentOutcome::Completed { evidence } => {
            let deadline = std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
            loop {
                if open_dialogs_now(page_id, browser, target)
                    .await
                    .is_some_and(|now| !dialogs_not_in(dialogs_before, &now).is_empty())
                {
                    return Ok(IntentOutcome::Completed { evidence });
                }
                if std::time::Instant::now() >= deadline {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(DISMISS_POLL_INTERVAL_MS))
                    .await;
            }
            let error = CommandError {
                code: ErrorCode::ObstructionSuspected,
                message:
                    "obstructionPersisted; the dismissal action ran but no recorded dialog was verified closed"
                        .into(),
                layer: ErrorLayer::Page,
                retryable: false,
            };
            Err((error, evidence, "obstructionPersisted"))
        }
        IntentOutcome::Failed { error, evidence } if error.code == ErrorCode::TargetNotFound => {
            let error = CommandError {
                code: ErrorCode::ObstructionSuspected,
                message: format!("{}; a dialog is open over the page", error.message),
                ..error
            };
            Err((error, evidence, "dialogOpen"))
        }
        other => Ok(other),
    }
}

/// Polls the acted-on target until it is detached or no longer visible. Both are checked in
/// one pass, unlike `WaitCondition::Element`: dismiss affordances do either and callers
/// supply no expectation.
async fn wait_until_gone(
    page_id: &PageId,
    browser: &dyn IntentBrowser,
    target: &TargetSpec,
    timeout_ms: u64,
) -> bool {
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
    loop {
        if is_gone(page_id, browser, target).await {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(std::time::Duration::from_millis(DISMISS_POLL_INTERVAL_MS)).await;
    }
}

async fn is_gone(page_id: &PageId, browser: &dyn IntentBrowser, target: &TargetSpec) -> bool {
    let decision = match locate::decide(page_id, browser, target, None).await {
        Ok(decision) => decision,
        // The frame or shadow host on the control's path no longer matches:
        // the control went with it.
        Err(error) => return error.code == ErrorCode::TargetNotFound,
    };
    match decision.resolution {
        Ok(ResolutionDecision::NotFound) => true,
        Ok(ResolutionDecision::Resolved { candidate, .. }) => !candidate.state.visible,
        _ => false,
    }
}

/// Schema-bounded structured extraction. Each field resolves independently and an
/// unresolvable field is recorded as missing in its own `Extraction` evidence, so this
/// always returns `Completed`; the caller inspects per-field evidence.
async fn execute_extract(
    intent: &IntentCommand,
    page_id: &PageId,
    browser: &dyn IntentBrowser,
    vision: &VisionContext,
    fields: Vec<ExtractFieldPlan>,
) -> IntentOutcome {
    let purpose = match intent {
        IntentCommand::Extract(extract) => Some(extract.purpose.clone()),
        _ => None,
    };
    let plan_summary = format!(
        "fields=[{}]",
        fields
            .iter()
            .map(|field| field.name.as_str())
            .collect::<Vec<_>>()
            .join(",")
    );

    let mut evidence = Vec::new();
    let mut missing_fields = Vec::new();
    for (index, field) in fields.iter().enumerate() {
        let mut field = field.clone();
        if let IntentCommand::Extract(extract) = intent {
            if extract.fields.get(index).is_some_and(|declared| {
                declared.hints.role.is_some()
                    && declared.hints.accessible_name.is_none()
                    && declared.hints.near_text.is_none()
            }) {
                field.target.accessible_name = None;
            }
        }
        let mut field_evidence = resolve_extract_field(page_id, browser, vision, &field).await;
        if matches!(
            field_evidence.last(),
            Some(Evidence::Extraction { value: None, .. })
        ) {
            missing_fields.push(field.name.clone());
        }
        evidence.append(&mut field_evidence);
    }

    let verification = if missing_fields.is_empty() {
        "extracted".to_owned()
    } else {
        format!("extractedPartial:missing={}", missing_fields.join(","))
    };
    evidence.push(intent_evidence(execution_record(
        "extract",
        purpose,
        plan_summary,
        Vec::new(),
        None,
        verification,
    )));
    IntentOutcome::Completed { evidence }
}

/// Resolves and reads one `ExtractIntent` field. Always returns evidence ending in exactly
/// one `Evidence::Extraction` for `field.name`, preceded by an `Evidence::Resolution` when
/// the field was found.
async fn resolve_extract_field(
    page_id: &PageId,
    browser: &dyn IntentBrowser,
    vision: &VisionContext,
    field: &ExtractFieldPlan,
) -> Vec<Evidence> {
    let mut located = match locate::decide(page_id, browser, &field.target, None).await {
        Ok(located) => located,
        Err(error) => return vec![missing_extraction(&field.name, Some(error.code))],
    };
    if field.target.role.is_some()
        && field.target.accessible_name.is_none()
        && field.target.text.is_none()
        && field.target.attributes.is_empty()
        && field.target.ordinal.is_none()
    {
        // Keep the purpose-as-name preference while allowing unnamed regions
        // to resolve by their explicit role.
        let mut named = field.target.clone();
        named.accessible_name = Some(field.purpose.clone());
        let resolution = locate::decide_candidates(&named, &located.census, None);
        if matches!(resolution, Ok(ResolutionDecision::Resolved { .. })) {
            located.resolution = resolution;
        }
    }
    let candidates = located.census;

    // An `a11y_snapshot` node passed verbatim can name a role the element
    // collector never emits (`StaticText` and friends). Fail typed when the
    // deterministic resolver cannot place the target, before the stuck path
    // reports a generic not-found that would send the agent
    // re-snapshotting, or worse, a green `completed` with a silently
    // missing field.
    let decision = located.resolution;
    if field.target.role.as_deref().is_some_and(a11y_only_role)
        && !matches!(decision, Ok(ResolutionDecision::Resolved { .. }))
    {
        return a11y_only_role_extraction(field);
    }

    match decision {
        Ok(ResolutionDecision::Resolved {
            candidate,
            evidence,
            best_match_authorized,
        }) => {
            let fingerprint = fingerprint(page_id, &candidate);
            let resolution = Evidence::Resolution {
                target: Box::new(field.target.clone()),
                fingerprint: Box::new(fingerprint),
                candidates: vec![evidence],
                best_match_authorized,
            };
            // Candidates carry a subset of attributes; the live element has the rest.
            let read = match (
                extract_value_from_candidate(&field.value, &candidate),
                extracted_attribute(&field.value),
            ) {
                (Some(value), _) => Ok(Some(value)),
                (None, Some(attribute)) => {
                    let (_, target) = action_target(&candidate, &field.target);
                    browser.read_attribute(page_id, &target, attribute).await
                }
                (None, None) => Ok(None),
            };
            let (value, error_code) = match read {
                Ok(value) => (value, None),
                Err(error) => (None, Some(error.code)),
            };
            vec![
                resolution,
                Evidence::Extraction {
                    field: field.name.clone(),
                    value,
                    resolution_path: IntentResolutionPath::Deterministic,
                    error_code,
                },
            ]
        }
        Ok(ResolutionDecision::NotFound) => {
            escalate_extract_field_with_vision(
                page_id,
                browser,
                vision,
                field,
                &candidates,
                StuckKind::TargetMissing,
                ErrorCode::TargetNotFound,
            )
            .await
        }
        Ok(ResolutionDecision::Ambiguous { .. }) => {
            escalate_extract_field_with_vision(
                page_id,
                browser,
                vision,
                field,
                &candidates,
                StuckKind::TargetAmbiguous,
                ErrorCode::TargetAmbiguous,
            )
            .await
        }
        Err(_) => vec![missing_extraction(
            &field.name,
            Some(ErrorCode::InvalidRequest),
        )],
    }
}

/// Vision fallback for a field the deterministic resolver could not place, under the same
/// double-gate rule as every other vision fallback. Success never touches the page: legacy
/// providers can propose a value, while candidate-index proposals select a runtime-owned value.
async fn escalate_extract_field_with_vision(
    page_id: &PageId,
    browser: &dyn IntentBrowser,
    vision: &VisionContext,
    field: &ExtractFieldPlan,
    candidates: &[Candidate],
    stuck: StuckKind,
    deterministic_fallback_code: ErrorCode,
) -> Vec<Evidence> {
    if never_escalates(deterministic_fallback_code) || !stuck.may_escalate_to_vision() {
        return vec![missing_extraction(
            &field.name,
            Some(deterministic_fallback_code),
        )];
    }

    let gates_open = vision.session_ok && vision.capability_ok;
    let Some(assist) = vision.assist.as_ref() else {
        let code = if gates_open {
            ErrorCode::VisionAssistFailed
        } else {
            ErrorCode::VisionAssistDenied
        };
        return vec![missing_extraction(&field.name, Some(code))];
    };
    if !gates_open {
        return vec![missing_extraction(
            &field.name,
            Some(ErrorCode::VisionAssistDenied),
        )];
    }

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
        Err(_) => {
            return vec![missing_extraction(
                &field.name,
                Some(ErrorCode::VisionAssistFailed),
            )]
        }
    };

    // The provider sees only structural prompt candidates. Keep the matching full DOM
    // candidates in this exact bounded order so an index can be resolved locally without
    // recollecting or accepting provider-authored text.
    let prompt_window = candidates
        .iter()
        .filter(|candidate| {
            vision_window_eligible(candidate.role.as_deref(), candidate.name.as_deref())
        })
        .take(5)
        .cloned()
        .collect::<Vec<_>>();
    let mut context = vision.prompt_context.clone();
    let block = context.get_or_insert_with(crate::VisionPromptContext::default);
    block.candidates = prompt_window
        .iter()
        .map(|candidate| crate::VisionPromptCandidate {
            role: candidate.role.clone().expect("filtered role"),
            name: candidate.name.clone().expect("filtered name"),
            ordinal: None,
        })
        .collect();

    let corpus_screenshot_png = if vision.corpus.is_some() || assist.collects_training_data() {
        capture_sanitized_corpus_screenshot(browser, page_id).await
    } else {
        None
    };
    let propose_started = std::time::Instant::now();
    let metric_context = assist.operational_metrics();
    let proposal = match assist
        .propose(VisionProposeRequest {
            purpose: field.purpose.clone(),
            intent_kind: "extract".to_owned(),
            screenshot_png: Some(png),
            corpus_screenshot_png: corpus_screenshot_png.clone(),
            stuck,
            context,
        })
        .await
    {
        Ok(proposal) => proposal,
        Err(_) => {
            record_vision_metric(
                metric_context.as_ref(),
                propose_started.elapsed().as_millis() as u64,
                None,
                VisionProposalOutcome::Failed,
                None,
            );
            screenshot_evidence.push(missing_extraction(
                &field.name,
                Some(ErrorCode::VisionAssistFailed),
            ));
            return screenshot_evidence;
        }
    };
    let provider_latency_ms = propose_started.elapsed().as_millis() as u64;

    let value = match &proposal.action {
        VisionAction::ExtractValue { value } if proposal.confidence >= VISION_CONFIDENCE_FLOOR => {
            Some(value.clone())
        }
        VisionAction::ExtractFromCandidate { index }
            if proposal.confidence >= VISION_CONFIDENCE_FLOOR =>
        {
            usize::try_from(*index)
                .ok()
                .and_then(|index| prompt_window.get(index))
                .and_then(|candidate| extract_value_from_candidate(&field.value, candidate))
        }
        _ => None,
    };
    let error_code = value.is_none().then_some(ErrorCode::VisionAssistFailed);
    record_vision_metric(
        metric_context.as_ref(),
        provider_latency_ms,
        Some(proposal.confidence),
        if value.is_some() {
            VisionProposalOutcome::Accepted
        } else {
            VisionProposalOutcome::Rejected
        },
        Some(if value.is_some() {
            VerificationMetricResult::Accepted
        } else {
            VerificationMetricResult::OtherRejected
        }),
    );

    if let (Some(corpus), Some(screenshot_png)) = (&vision.corpus, corpus_screenshot_png) {
        let context_candidates = prompt_window
            .iter()
            .map(|candidate| crate::CorpusCandidate {
                role: candidate.role.clone().expect("filtered role"),
                name: candidate.name.clone().expect("filtered name"),
            })
            .collect::<Vec<_>>();
        if !context_candidates.is_empty() {
            let target_index = match proposal.action {
                VisionAction::ExtractFromCandidate { index } if value.is_some() => {
                    usize::try_from(index)
                        .ok()
                        .filter(|index| *index < context_candidates.len())
                }
                _ => None,
            };
            corpus.record(&crate::CorpusRecord {
                image_b64: base64::Engine::encode(
                    &base64::engine::general_purpose::STANDARD,
                    screenshot_png,
                ),
                purpose: field.purpose.clone(),
                intent_kind: "extract".into(),
                stuck: stuck_label(stuck).into(),
                context_url: vision
                    .prompt_context
                    .as_ref()
                    .and_then(|context| context.url.clone()),
                context_candidates,
                target_index,
                resolved_element: None,
                model_response: crate::corpus::CorpusModelResponse {
                    confidence: proposal.confidence,
                    action: crate::corpus::raw_action(&proposal.action, target_index),
                },
                success: value.is_some(),
                journey: "production".into(),
                step: "extract".into(),
                outcome_stage: if value.is_some() {
                    "visionFallback"
                } else {
                    "visionActFailed"
                }
                .into(),
                error_message: value
                    .is_none()
                    .then(|| "candidate extraction failed".into()),
            });
        }
    }

    let mut evidence = screenshot_evidence;
    evidence.push(Evidence::Extraction {
        field: field.name.clone(),
        value,
        resolution_path: IntentResolutionPath::VisionFallback,
        error_code,
    });
    evidence
}

fn missing_extraction(field: &str, error_code: Option<ErrorCode>) -> Evidence {
    Evidence::Extraction {
        field: field.to_owned(),
        value: None,
        resolution_path: IntentResolutionPath::Deterministic,
        error_code,
    }
}

/// Accessibility-tree roles that can never be a DOM candidate: the semantic
/// resolver gathers *elements* (`crates/worker-pool/src/targeting.rs`'s
/// `implicitRole` map), so roles the AX tree emits for text/layout structure
/// (`StaticText`, its label wrapper, select popups, inline text leaves)
/// resolve to nothing by construction. An `a11y_snapshot` advertises them,
/// so an agent that passes a snapshot node verbatim deserves a typed
/// explanation -- not a bare `targetNotFound` that invites retries and a
/// vision escalation that cannot help either.
fn a11y_only_role(role: &str) -> bool {
    matches!(
        role.to_ascii_lowercase().as_str(),
        "statictext"
            | "labeltext"
            | "inlinetextbox"
            | "menulistpopup"
            | "rootwebarea"
            | "genericcontainer"
            | "ignored"
            | "section"
            | "clientsidepushbutton"
            | "layouttable"
            | "layouttablecell"
            | "layouttablerow"
            | "linebreak"
    )
}

/// The typed extraction miss for an `a11y_snapshot`-shaped role the
/// deterministic resolver can never match: `value: None` (a miss, not a
/// failure — the intent still completes) with the a11y-only reason so the
/// agent repairs once instead of re-snapshotting and retrying.
fn a11y_only_role_extraction(field: &ExtractFieldPlan) -> Vec<Evidence> {
    let role = field.target.role.as_deref().unwrap_or("").to_owned();
    vec![
        Evidence::Configuration {
            name: "a11yOnlyRole".into(),
            value: role,
        },
        Evidence::Extraction {
            field: field.name.clone(),
            value: None,
            resolution_path: IntentResolutionPath::Deterministic,
            error_code: Some(ErrorCode::InvalidRequest),
        },
    ]
}

/// The attribute an extraction reads, when it reads one.
fn extracted_attribute(kind: &ExtractValueKind) -> Option<&str> {
    match kind {
        ExtractValueKind::Text => None,
        ExtractValueKind::Attribute { attribute } => Some(attribute),
        ExtractValueKind::Href => Some("href"),
    }
}

fn extract_value_from_candidate(kind: &ExtractValueKind, candidate: &Candidate) -> Option<String> {
    match kind {
        ExtractValueKind::Text => Some(candidate.text.clone()),
        ExtractValueKind::Attribute { attribute } => candidate.attributes.get(attribute).cloned(),
        ExtractValueKind::Href => candidate.attributes.get("href").cloned(),
    }
}

fn expected_url_from_wait(wait: &WaitForCommand) -> Option<String> {
    match &wait.condition {
        types::WaitCondition::Url {
            matcher: types::TextMatch::Exact(url),
        } => Some(url.clone()),
        _ => None,
    }
}

fn wait_condition_kind(condition: &types::WaitCondition) -> &'static str {
    match condition {
        types::WaitCondition::Element { .. } => "element",
        types::WaitCondition::Text { .. } => "text",
        types::WaitCondition::Value { .. } => "value",
        types::WaitCondition::Url { .. } => "url",
        types::WaitCondition::Document { .. } => "document",
        types::WaitCondition::NetworkQuiet { .. } => "networkQuiet",
    }
}

async fn execute_wait_for_state(
    page_id: &PageId,
    browser: &dyn IntentBrowser,
    condition: types::WaitCondition,
    timeout_ms: u64,
) -> IntentOutcome {
    let command = WaitForCommand {
        condition: condition.clone(),
        timeout_ms,
    };
    let plan_summary = format!("wait timeout_ms={timeout_ms}");
    match browser.wait_for(page_id, &command).await {
        Ok(mut evidence) => {
            let wait_elapsed_ms = evidence.iter().find_map(|item| match item {
                Evidence::Wait { elapsed_ms, .. } => Some(*elapsed_ms),
                _ => None,
            });
            evidence.push(intent_evidence(execution_record(
                "waitForState",
                None,
                plan_summary,
                Vec::new(),
                wait_elapsed_ms,
                "waitSatisfied",
            )));
            IntentOutcome::Completed { evidence }
        }
        Err(error) => IntentOutcome::Failed {
            error,
            evidence: vec![intent_evidence(execution_record(
                "waitForState",
                None,
                plan_summary,
                Vec::new(),
                None,
                "waitFailed",
            ))],
        },
    }
}

fn non_escalating_failure(error: CommandError, evidence: Evidence) -> IntentOutcome {
    IntentOutcome::Failed {
        error,
        evidence: vec![evidence],
    }
}

/// Pause between solve iterations: gives the widget time to react to the
/// last action (checkbox flip, grid round, verify) before the next
/// screenshot re-assessment.
const SOLVE_POLL_INTERVAL_MS: u64 = 750;

/// Vision-primary challenge solving. There is no DOM resolution phase: the
/// loop is screenshot → propose → act → reassess until the model reports
/// `challengeSolved` or the deadline passes. Small local models emit a dud
/// (unparseable, low-confidence) every few rounds, so a transient provider
/// error or a below-floor proposal costs one attempt and the loop
/// reassesses; only the deadline is terminal for those. Fails closed on the
/// paths that would act on an unverifiable proposal: a disallowed action or
/// a failed act ends the intent immediately.
async fn execute_solve_challenge(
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
                match execute_vision_action(page_id, browser, &action, &[], &[], None).await {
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

/// Read-only challenge classification: screenshot → vision classify → report.
/// Never acts on the page. Detection carries no confidence floor — acting is
/// what the floor protects, and a caller choosing whether to solve needs the
/// model's honest uncertainty, not a silent retry loop. The site prior
/// enriches the prompt exactly like the solve path; it never blends into the
/// reported detection, so a clean page stays provably clean.
async fn execute_detect_challenge(
    page_id: &PageId,
    browser: &dyn IntentBrowser,
    vision: &VisionContext,
    purpose: String,
    timeout_ms: u64,
) -> IntentOutcome {
    let plan_summary = format!("detectChallenge timeout_ms={timeout_ms}");
    // Site-level prior, same read-only hint contract as the solve loop.
    let challenge_prior = match (&vision.context_store, &vision.prompt_context) {
        (Some(store), Some(ctx)) => match ctx.url.as_deref().and_then(context_store::site_key) {
            Some(key) => store.challenge_prior(&key).await.map(|(kind, _stats)| kind),
            None => None,
        },
        _ => None,
    };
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
                message: format!("detectChallenge requires vision assist; {reason}"),
                layer: ErrorLayer::Page,
                retryable: false,
            },
            evidence: vec![intent_evidence(execution_record(
                "detectChallenge",
                Some(purpose),
                plan_summary,
                Vec::new(),
                None,
                "visionDenied",
            ))],
        };
    };

    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
    let mut attempts = 0_u32;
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
                        "challenge not classified within {timeout_ms}ms ({attempts} attempts){transient}"
                    ),
                    layer: ErrorLayer::Page,
                    retryable: false,
                },
                evidence: vec![intent_evidence(execution_record(
                    "detectChallenge",
                    Some(purpose),
                    plan_summary,
                    Vec::new(),
                    None,
                    format!("detectTimeout attempts={attempts}"),
                ))],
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
                last_transient = Some(format!("vision screenshot failed: {}", error.message));
                tokio::time::sleep(std::time::Duration::from_millis(SOLVE_POLL_INTERVAL_MS)).await;
                continue;
            }
        };

        let propose_started = std::time::Instant::now();
        let metric_context = assist.operational_metrics();
        let proposal = match assist
            .propose(VisionProposeRequest {
                purpose: propose_purpose.clone(),
                intent_kind: "detectChallenge".into(),
                screenshot_png: Some(png),
                corpus_screenshot_png: None,
                stuck: StuckKind::ChallengePresent,
                context: vision.prompt_context.clone(),
            })
            .await
        {
            Ok(proposal) => proposal,
            Err(error) => {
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

        let detection = match &proposal.action {
            VisionAction::ChallengeDetected {
                challenge_type,
                region,
                blocking,
            } => Some(types::ChallengeDetection {
                challenge_type: *challenge_type,
                confidence: proposal.confidence,
                region: *region,
                blocking: *blocking,
                hints: None,
            }),
            VisionAction::NoChallengeDetected => None,
            // Off-task answers (click, typeText, …) are an upstream
            // confusion, not a classification: one attempt and reassess.
            other => {
                record_vision_metric(
                    metric_context.as_ref(),
                    provider_latency_ms,
                    Some(proposal.confidence),
                    VisionProposalOutcome::Rejected,
                    Some(VerificationMetricResult::OtherRejected),
                );
                last_transient = Some(format!("vision action {other:?} is not a detection answer"));
                tokio::time::sleep(std::time::Duration::from_millis(SOLVE_POLL_INTERVAL_MS)).await;
                continue;
            }
        };

        record_vision_metric(
            metric_context.as_ref(),
            provider_latency_ms,
            Some(proposal.confidence),
            VisionProposalOutcome::Accepted,
            Some(VerificationMetricResult::Accepted),
        );
        let artifact_ids = artifact_ids_from(&screenshot_evidence);
        let mut evidence = Vec::new();
        evidence.append(&mut screenshot_evidence);
        evidence.push(Evidence::ChallengeDetection {
            confidence: proposal.confidence,
            detection,
            prior_kind: challenge_prior.clone(),
        });
        evidence.push(intent_evidence(execution_record_with_path(
            "detectChallenge",
            Some(purpose),
            plan_summary,
            Vec::new(),
            None,
            format!("challengeClassified attempts={attempts}"),
            ResolutionDetails {
                path: IntentResolutionPath::VisionFallback,
                vision_proposal_sha256: Some(proposal_hash),
                artifact_ids,
            },
        )));
        return IntentOutcome::Completed { evidence };
    }
}

/// The deterministic-path facts a stuck report carries into failure evidence and
/// into any vision escalation.
#[derive(Debug, Clone)]
struct VisionFillPayload {
    action: ControlAction,
}

struct StuckReport<'a> {
    intent_kind: &'a str,
    kind: StuckKind,
    purpose: Option<String>,
    plan_summary: String,
    candidates: Vec<types::CandidateEvidence>,
    verification: &'a str,
    fill_payload: Option<VisionFillPayload>,
}

async fn stuck_outcome(
    report: StuckReport<'_>,
    page_id: &PageId,
    browser: &dyn IntentBrowser,
    vision: &VisionContext,
) -> IntentOutcome {
    stuck_outcome_with_prior_evidence(report, page_id, browser, vision, Vec::new()).await
}

/// Same as `stuck_outcome`, but preserves evidence gathered before the intent got stuck,
/// such as a resolution plus a completed act that had no effect.
async fn stuck_outcome_with_prior_evidence(
    report: StuckReport<'_>,
    page_id: &PageId,
    browser: &dyn IntentBrowser,
    vision: &VisionContext,
    prior_evidence: Vec<Evidence>,
) -> IntentOutcome {
    let intent_kind = report.intent_kind;
    let verification = report.verification;
    let stuck_code = report.kind.error_code();
    let stuck_evidence = intent_evidence(execution_record(
        intent_kind,
        report.purpose.clone(),
        report.plan_summary.clone(),
        report.candidates.clone(),
        None,
        verification,
    ));

    if never_escalates(stuck_code) || !report.kind.may_escalate_to_vision() {
        let mut evidence = prior_evidence;
        evidence.push(stuck_evidence);
        return IntentOutcome::Failed {
            error: CommandError {
                code: stuck_code,
                message: verification.to_owned(),
                layer: ErrorLayer::Page,
                retryable: false,
            },
            evidence,
        };
    }

    if vision.defer_escalation {
        let mut evidence = prior_evidence;
        evidence.push(stuck_evidence);
        return IntentOutcome::Failed {
            error: CommandError {
                code: stuck_code,
                message: verification.to_owned(),
                layer: ErrorLayer::Page,
                retryable: false,
            },
            evidence,
        };
    }

    let gates_open = vision.session_ok && vision.capability_ok;
    let Some(assist) = vision.assist.as_ref() else {
        return vision_denied_or_unavailable(
            vision,
            prior_evidence,
            stuck_evidence,
            verification,
            stuck_code,
        );
    };
    if !gates_open {
        let mut evidence = prior_evidence;
        evidence.push(stuck_evidence);
        tracing::warn!(intent = intent_kind, "policy.vision_denied");
        return IntentOutcome::Failed {
            error: CommandError {
                code: stuck_code,
                message: vision_denied_message(vision, verification),
                layer: ErrorLayer::Page,
                retryable: false,
            },
            evidence,
        };
    }

    // Prefill cache consult, before any screenshot: a remembered proposal
    // answers the stuck field for free. Only reachable when
    // `[vision].prefill` threaded a cache through an open gate.
    if let Some(proposals) = &vision.proposals {
        let key = report.purpose.clone().unwrap_or_default();
        if let Some(cached) = proposals.proposal_for(page_id, &key) {
            let (action, prompt_candidates) = match cached.action {
                crate::CachedProposalAction::Click { x, y } if report.fill_payload.is_none() => {
                    (VisionAction::Click { x, y }, Vec::new())
                }
                crate::CachedProposalAction::Click { .. } => {
                    proposals.drop_proposal(page_id, &key);
                    if let Some((metrics, _)) = assist.operational_metrics() {
                        metrics.record_prefill(observability::PrefillOutcome::DroppedEntry);
                    }
                    return escalate_with_vision(
                        report,
                        stuck_evidence,
                        prior_evidence,
                        page_id,
                        browser,
                        assist.as_ref(),
                        vision,
                    )
                    .await;
                }
                crate::CachedProposalAction::ClickCandidate { candidates, index } => (
                    VisionAction::ClickCandidate { index },
                    cached_candidate_evidence(candidates),
                ),
                crate::CachedProposalAction::TypeIntoCandidate { candidates, index } => (
                    VisionAction::TypeIntoCandidate { index },
                    cached_candidate_evidence(candidates),
                ),
            };
            match execute_vision_action(
                page_id,
                browser,
                &action,
                &prompt_candidates,
                &[],
                report.fill_payload.as_ref(),
            )
            .await
            {
                Ok(mut act_evidence) => {
                    tracing::info!(intent = intent_kind, "vision.prefill_hit");
                    if let Some((metrics, _)) = assist.operational_metrics() {
                        metrics.record_prefill(observability::PrefillOutcome::Hit);
                        metrics.record_verification(VerificationMetricResult::Accepted);
                    }
                    let mut evidence = prior_evidence;
                    evidence.append(&mut act_evidence);
                    let artifact_ids = artifact_ids_from(&evidence);
                    evidence.push(intent_evidence(execution_record_with_path(
                        report.intent_kind,
                        report.purpose.clone(),
                        report.plan_summary.clone(),
                        report.candidates.clone(),
                        None,
                        "visionPrefill",
                        ResolutionDetails {
                            path: IntentResolutionPath::VisionPrefill,
                            vision_proposal_sha256: None,
                            artifact_ids,
                        },
                    )));
                    return IntentOutcome::Completed { evidence };
                }
                Err(_) => {
                    // A cached proposal that cannot be executed is dropped,
                    // never retried; live escalation proceeds unchanged.
                    tracing::info!(intent = intent_kind, "vision.prefill_entry_dropped");
                    if let Some((metrics, _)) = assist.operational_metrics() {
                        metrics.record_prefill(observability::PrefillOutcome::DroppedEntry);
                    }
                    proposals.drop_proposal(page_id, &key);
                }
            }
        } else if let Some((metrics, _)) = assist.operational_metrics() {
            metrics.record_prefill(observability::PrefillOutcome::Miss);
        }
    }

    // Label consult, before any screenshot: a purpose a verified vision
    // answer resolved on an earlier visit acts without a provider call. A
    // failed act falls through to live escalation.
    let (action, action_kind) = if report.fill_payload.is_some() {
        (
            VisionAction::TypeIntoCandidate { index: 0 },
            "typeIntoCandidate",
        )
    } else {
        (VisionAction::ClickCandidate { index: 0 }, "clickCandidate")
    };
    if types::candidate_action_is_compatible(action_kind, intent_kind) {
        if let Some(label) = remembered_label(vision, report.purpose.as_deref()).await {
            let candidates = [types::CandidateEvidence {
                role: Some(label.role),
                name: Some(label.accessible_name),
                ordinal: None,
                score: 0,
                reasons: vec!["context".into()],
            }];
            match execute_vision_action(
                page_id,
                browser,
                &action,
                &candidates,
                &[],
                report.fill_payload.as_ref(),
            )
            .await
            {
                Ok(mut act_evidence) => {
                    tracing::info!(intent = intent_kind, "context.label_hit");
                    let mut evidence = prior_evidence;
                    evidence.append(&mut act_evidence);
                    let artifact_ids = artifact_ids_from(&evidence);
                    evidence.push(intent_evidence(execution_record_with_path(
                        report.intent_kind,
                        report.purpose.clone(),
                        report.plan_summary.clone(),
                        report.candidates.clone(),
                        None,
                        "context",
                        ResolutionDetails {
                            path: IntentResolutionPath::Context,
                            vision_proposal_sha256: None,
                            artifact_ids,
                        },
                    )));
                    return IntentOutcome::Completed { evidence };
                }
                Err(_) => tracing::info!(intent = intent_kind, "context.label_failed"),
            }
        }
    }

    escalate_with_vision(
        report,
        stuck_evidence,
        prior_evidence,
        page_id,
        browser,
        assist.as_ref(),
        vision,
    )
    .await
}

/// The trusted label for `purpose` on the current page, from the durable
/// context store. Only a first-of-its-name control: the act addresses
/// ordinal 0.
async fn remembered_label(
    vision: &VisionContext,
    purpose: Option<&str>,
) -> Option<context_store::LabelContext> {
    let store = vision.context_store.as_ref()?;
    let url = vision.prompt_context.as_ref()?.url.as_deref()?;
    let key = context_store::label_key(purpose?)?;
    let mut site = store.site(&context_store::site_key(url)?).await?;
    let mut page = site.pages.remove(&context_store::page_pattern(url)?)?;
    let label = page.labels.remove(&key)?;
    (label.trusted() && label.ordinal.unwrap_or(0) == 0).then_some(label)
}

fn cached_candidate_evidence(
    candidates: Vec<crate::VisionPromptCandidate>,
) -> Vec<types::CandidateEvidence> {
    candidates
        .into_iter()
        .map(|candidate| types::CandidateEvidence {
            role: Some(candidate.role),
            name: Some(candidate.name),
            ordinal: None,
            score: 0,
            reasons: vec!["visionPrefill".into()],
        })
        .collect()
}

/// The session-level vision gate sentence, shared verbatim with
/// [`vision_gate_closed`] so the ACP gateway can recognize a closed gate by
/// message content when the stuck path already claimed the error code.
pub const VISION_SESSION_GATE_MESSAGE: &str =
    "vision assist is off for this session (executionPolicy.visionAssist)";

/// The capability-level vision gate sentence, shared verbatim with
/// [`vision_gate_closed`].
pub const VISION_CAPABILITY_GATE_MESSAGE: &str = "the principal lacks the vision:assist capability";

/// The `visionAssistDenied` message leads with the deterministic stuck
/// reason (the actionable part: which target was missing or ambiguous) and
/// then names the closed gate, so an agent that never asked for vision can
/// repair the target instead of reading the code as a policy wall. The code
/// is the stuck kind's own code (`targetNotFound`, `targetAmbiguous`,
/// `obstructionSuspected`), not `visionAssistDenied` -- that code is
/// reserved for the tools where vision *is* the operation itself
/// (`extract_structured`, `intent_solve_challenge`, `intent_detect_challenge`).
fn vision_denied_message(vision: &VisionContext, verification: &str) -> String {
    let gate = if !vision.session_ok {
        VISION_SESSION_GATE_MESSAGE
    } else {
        VISION_CAPABILITY_GATE_MESSAGE
    };
    format!("{verification}; no vision fallback ran because {gate}")
}

/// True when `error` reports a vision gate the ACP gateway's "ask the human
/// for vision, then retry" consent escalation can unblock: either the
/// dedicated `VisionAssistDenied` code, or a deterministic stuck code
/// (`TargetNotFound` | `TargetAmbiguous` | `ObstructionSuspected`) whose
/// message carries one of the gate sentences above. A stuck code whose
/// message instead says no vision provider is configured returns false,
/// since approval cannot help there. The ACP gateway
/// (`crates/acp-gateway/src/server.rs`) keys its consent escalation on this
/// predicate rather than on the error code alone, so prose drift in the
/// stuck path can no longer silently break the escalation.
pub fn vision_gate_closed(error: &types::CommandError) -> bool {
    if error.code == types::ErrorCode::VisionAssistDenied {
        return true;
    }
    let is_escalatable_stuck_code = matches!(
        error.code,
        types::ErrorCode::TargetNotFound
            | types::ErrorCode::TargetAmbiguous
            | types::ErrorCode::ObstructionSuspected
    );
    is_escalatable_stuck_code
        && (error.message.contains(VISION_SESSION_GATE_MESSAGE)
            || error.message.contains(VISION_CAPABILITY_GATE_MESSAGE))
}

#[cfg(test)]
mod vision_gate_closed_tests {
    use super::*;

    fn error(code: ErrorCode, message: &str) -> types::CommandError {
        types::CommandError {
            code,
            message: message.to_owned(),
            layer: ErrorLayer::Page,
            retryable: false,
        }
    }

    #[test]
    fn vision_assist_denied_code_is_always_closed() {
        assert!(vision_gate_closed(&error(
            ErrorCode::VisionAssistDenied,
            "anything"
        )));
    }

    #[test]
    fn target_not_found_with_session_gate_sentence_is_closed() {
        assert!(vision_gate_closed(&error(
            ErrorCode::TargetNotFound,
            &format!("stuck; no vision fallback ran because {VISION_SESSION_GATE_MESSAGE}")
        )));
    }

    #[test]
    fn target_ambiguous_with_capability_gate_sentence_is_closed() {
        assert!(vision_gate_closed(&error(
            ErrorCode::TargetAmbiguous,
            &format!("stuck; no vision fallback ran because {VISION_CAPABILITY_GATE_MESSAGE}")
        )));
    }

    #[test]
    fn target_not_found_with_no_provider_configured_is_not_closed() {
        assert!(!vision_gate_closed(&error(
            ErrorCode::TargetNotFound,
            "stuck; no vision fallback ran because no vision provider is configured"
        )));
    }

    #[test]
    fn unrelated_code_with_gate_sentence_is_not_closed() {
        assert!(!vision_gate_closed(&error(
            ErrorCode::VerificationFailed,
            &format!("stuck; no vision fallback ran because {VISION_SESSION_GATE_MESSAGE}")
        )));
    }
}

#[cfg(test)]
mod screen_window_tests {
    use super::*;

    #[test]
    fn a_window_offers_screen_controls_the_purpose_names_that_no_candidate_does() {
        let control = |name: &str| crate::ScreenControl {
            name: name.into(),
            x: 1.0,
            y: 2.0,
        };
        let candidate = |name: &str| types::CandidateEvidence {
            role: Some("button".into()),
            name: Some(name.into()),
            ordinal: None,
            score: 0,
            reasons: Vec::new(),
        };
        let kept = screen_window(
            [
                "Save draft",
                "Export CSV",
                "Help",
                "export  csv",
                "Export all",
                "Export PDF",
            ]
            .map(control)
            .to_vec(),
            Some("Save and export"),
            &[candidate("Save draft")],
        );
        let names: Vec<&str> = kept.iter().map(|control| control.name.as_str()).collect();
        assert_eq!(names, ["Export CSV", "Export all"]);
        assert!(clicks_candidates("follow"));
        assert!(!clicks_candidates("locate"));
        assert!(!clicks_candidates("fill"));
    }
}

fn vision_denied_or_unavailable(
    vision: &VisionContext,
    prior_evidence: Vec<Evidence>,
    stuck_evidence: Evidence,
    verification: &str,
    stuck_code: ErrorCode,
) -> IntentOutcome {
    let mut evidence = prior_evidence;
    evidence.push(stuck_evidence);
    if vision.session_ok && vision.capability_ok {
        IntentOutcome::Failed {
            error: CommandError {
                code: stuck_code,
                message: format!(
                    "{verification}; no vision fallback ran because no vision provider is configured"
                ),
                layer: ErrorLayer::Page,
                retryable: false,
            },
            evidence,
        }
    } else {
        tracing::warn!("policy.vision_denied");
        IntentOutcome::Failed {
            error: CommandError {
                code: stuck_code,
                message: vision_denied_message(vision, verification),
                layer: ErrorLayer::Page,
                retryable: false,
            },
            evidence,
        }
    }
}

async fn escalate_with_vision(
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
        fill_payload,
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
    let screen = if clicks_candidates(intent_kind) {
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
    // Corpus capture: snapshot the exact prompt inputs before they move into
    // the request, so the record shows what the model actually saw.
    let corpus_screenshot_png = if corpus.is_some() || assist.collects_training_data() {
        capture_sanitized_corpus_screenshot(browser, page_id).await
    } else {
        None
    };
    let corpus_inputs = corpus_screenshot_png.as_ref().map(|image| {
        (
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, image),
            context.as_ref().and_then(|c| c.url.clone()),
            context
                .as_ref()
                .map(|c| {
                    c.candidates
                        .iter()
                        .map(|p| crate::CorpusCandidate {
                            role: p.role.clone(),
                            name: p.name.clone(),
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default(),
        )
    });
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
        record_escalation(
            &corpus,
            corpus_inputs.as_ref(),
            &purpose,
            intent_kind,
            kind,
            &proposal,
            false,
            "visionRejectionFloor",
            Some(format!(
                "proposal confidence {:.2} below floor {VISION_CONFIDENCE_FLOOR}",
                proposal.confidence
            )),
            None,
        );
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
    match vision_click::place_click(
        page_id,
        browser,
        frame_width,
        &proposal.action,
        vision_click::PlacePolicy::Snap,
    )
    .await
    {
        vision_click::PlacedClick::Click { x, y } => action = VisionAction::Click { x, y },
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
            record_escalation(
                &corpus,
                corpus_inputs.as_ref(),
                &purpose,
                intent_kind,
                kind,
                &proposal,
                false,
                "visionPointAmbiguous",
                Some(message.clone()),
                None,
            );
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
        &action,
        &prompt_candidates,
        &screen,
        fill_payload.as_ref(),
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
            record_escalation(
                &corpus,
                corpus_inputs.as_ref(),
                &purpose,
                intent_kind,
                kind,
                &proposal,
                false,
                "visionActFailed",
                Some(format!("vision act failed: {}", error.message)),
                None,
            );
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
    // Ground the executed action back onto the candidate list before the
    // record is written; only clicks resolve (point-based).
    let resolved = match &action {
        VisionAction::Click { x, y } => browser
            .element_at_point(page_id, *x, *y)
            .await
            .ok()
            .flatten(),
        _ => None,
    };
    record_escalation(
        &corpus,
        corpus_inputs.as_ref(),
        &purpose,
        intent_kind,
        kind,
        &proposal,
        true,
        "visionFallback",
        None,
        resolved,
    );
    record_context_ranked_vision_metric(
        metric_context.as_ref(),
        context_ranked,
        provider_latency_ms,
        Some(proposal.confidence),
        VisionProposalOutcome::Accepted,
        Some(VerificationMetricResult::Accepted),
    );
    evidence.push(intent_evidence(execution_record_with_path(
        intent_kind,
        purpose,
        plan_summary,
        candidates,
        None,
        "visionFallback",
        ResolutionDetails {
            path: IntentResolutionPath::VisionFallback,
            vision_proposal_sha256: Some(proposal_hash),
            artifact_ids,
        },
    )));
    IntentOutcome::Completed { evidence }
}

/// Intents whose vision answer clicks the picked candidate; `locate` only
/// reports it.
fn clicks_candidates(intent_kind: &str) -> bool {
    intent_kind != "locate"
        && types::candidate_action_kinds_for_intent(intent_kind)
            .is_some_and(|(kind, _)| kind == "clickCandidate")
}

/// Most on-screen controls a vision window carries.
const MAX_SCREEN_CONTROLS: usize = 2;

/// The on-screen controls a vision window offers: those whose text shares a
/// word with `purpose` and differs from every candidate's name, at most
/// [`MAX_SCREEN_CONTROLS`], in the order given.
fn screen_window(
    controls: Vec<crate::ScreenControl>,
    purpose: Option<&str>,
    candidates: &[types::CandidateEvidence],
) -> Vec<crate::ScreenControl> {
    fn words(text: &str) -> Vec<String> {
        text.split(|c: char| !c.is_alphanumeric())
            .filter(|word| !word.is_empty())
            .map(str::to_lowercase)
            .collect()
    }
    let purpose = words(purpose.unwrap_or_default());
    let mut taken: Vec<Vec<String>> = candidates
        .iter()
        .filter_map(|candidate| candidate.name.as_deref())
        .map(words)
        .collect();
    let mut kept = Vec::new();
    for control in controls {
        let name = words(&control.name);
        if kept.len() == MAX_SCREEN_CONTROLS
            || !name.iter().any(|word| purpose.contains(word))
            || taken.contains(&name)
        {
            continue;
        }
        taken.push(name);
        kept.push(control);
    }
    kept
}

async fn capture_sanitized_corpus_screenshot(
    browser: &dyn IntentBrowser,
    page_id: &PageId,
) -> Option<Vec<u8>> {
    match browser.capture_sanitized_screenshot(page_id).await {
        Ok(bytes) if !bytes.is_empty() => Some(bytes),
        Ok(_) => {
            tracing::warn!("vision.corpus_skipped_empty_sanitized_screenshot");
            None
        }
        Err(error) => {
            tracing::warn!(code = ?error.code, "vision.corpus_skipped_unsanitized_screenshot");
            None
        }
    }
}

fn record_context_ranked_vision_metric(
    metric_context: Option<&(OperationalMetrics, ProviderMode)>,
    context_ranked: bool,
    latency_ms: u64,
    confidence: Option<f32>,
    outcome: VisionProposalOutcome,
    verification: Option<VerificationMetricResult>,
) {
    record_vision_metric(
        metric_context,
        latency_ms,
        confidence,
        outcome,
        verification,
    );
    let (true, Some((metrics, provider_mode))) = (context_ranked, metric_context) else {
        return;
    };
    metrics.record_context_ranked_vision(ContextRankedVisionMetric {
        provider_mode: *provider_mode,
        confidence: confidence.map(f64::from),
        verification,
    });
}

fn record_vision_metric(
    metric_context: Option<&(OperationalMetrics, ProviderMode)>,
    latency_ms: u64,
    confidence: Option<f32>,
    outcome: VisionProposalOutcome,
    verification: Option<VerificationMetricResult>,
) {
    let Some((metrics, provider_mode)) = metric_context else {
        return;
    };
    metrics.record_vision_proposal(VisionProposalMetric {
        provider_mode: *provider_mode,
        latency_ms,
        confidence: confidence.map(f64::from),
        outcome,
    });
    if let Some(verification) = verification {
        metrics.record_verification(verification);
    }
}

/// Write one corpus record for a terminal escalation branch. No-ops unless
/// `[vision].corpus_dir` threaded a sink through the `VisionContext`.
#[allow(clippy::too_many_arguments)]
fn record_escalation(
    corpus: &Option<crate::VisionCorpus>,
    inputs: Option<&(String, Option<String>, Vec<crate::CorpusCandidate>)>,
    purpose: &Option<String>,
    intent_kind: &str,
    kind: StuckKind,
    proposal: &crate::VisionProposal,
    success: bool,
    stage: &'static str,
    error_message: Option<String>,
    resolved: Option<(String, String)>,
) {
    let (Some(corpus), Some((image_b64, context_url, candidates))) = (corpus, inputs) else {
        return;
    };
    // An empty candidate window is not selection signal: the model was asked
    // to pick from nothing, so any outcome — especially a floor rejection —
    // says nothing about its judgment. Recording it would mislabel backend
    // or gather failure as an ambiguous-negative and poison the corpus.
    if candidates.is_empty() {
        tracing::info!(
            intent = intent_kind,
            stage,
            "vision.corpus_skipped_empty_candidates"
        );
        return;
    }
    let resolved_element = resolved.map(|(role, name)| crate::ResolvedElement { role, name });
    let target_index = match proposal.action {
        VisionAction::ClickCandidate { index }
        | VisionAction::TypeIntoCandidate { index }
        | VisionAction::ExtractFromCandidate { index }
            if success =>
        {
            usize::try_from(index)
                .ok()
                .filter(|index| *index < candidates.len())
        }
        _ => resolved_element.as_ref().and_then(|element| {
            crate::corpus::match_resolved(candidates, &(element.role.clone(), element.name.clone()))
        }),
    };
    corpus.record(&crate::CorpusRecord {
        image_b64: image_b64.clone(),
        purpose: purpose.clone().unwrap_or_default(),
        intent_kind: intent_kind.to_owned(),
        stuck: stuck_label(kind).to_owned(),
        context_url: context_url.clone(),
        context_candidates: candidates.clone(),
        target_index,
        resolved_element,
        model_response: crate::corpus::CorpusModelResponse {
            confidence: proposal.confidence,
            action: crate::corpus::raw_action(&proposal.action, target_index),
        },
        success,
        journey: "production".into(),
        step: intent_kind.to_owned(),
        outcome_stage: stage.to_owned(),
        error_message,
    });
}

fn stuck_label(kind: StuckKind) -> &'static str {
    match kind {
        StuckKind::TargetMissing => "targetMissing",
        StuckKind::TargetAmbiguous => "targetAmbiguous",
        StuckKind::ObstructionSuspected => "obstructionSuspected",
        StuckKind::VerifyNoDomSignal => "verifyNoDomSignal",
        StuckKind::ChallengePresent => "challengePresent",
    }
}

/// Width in pixels of a viewport screenshot.
fn frame_width(png: Option<&[u8]>) -> Option<u32> {
    png.and_then(crate::frame::png_size).map(|(width, _)| width)
}

async fn execute_vision_action(
    page_id: &PageId,
    browser: &dyn IntentBrowser,
    action: &VisionAction,
    prompt_candidates: &[types::CandidateEvidence],
    screen: &[crate::ScreenControl],
    fill_payload: Option<&VisionFillPayload>,
) -> Result<Vec<Evidence>, CommandError> {
    match action {
        VisionAction::Click { x, y } => browser.click_xy(page_id, *x, *y).await,
        VisionAction::ClickCandidate { index }
            if (*index as usize) >= prompt_candidates.len()
                && (*index as usize) - prompt_candidates.len() < screen.len() =>
        {
            // Screen controls follow the candidates in the window and have no
            // DOM target: click the control's center.
            let control = &screen[*index as usize - prompt_candidates.len()];
            browser.click_xy(page_id, control.x, control.y).await
        }
        VisionAction::ClickCandidate { index } => {
            // The runtime owns spatial grounding: resolve the index against
            // the exact candidate list the model saw, then click the element
            // through the DOM path rather than by pixel.
            browser
                .click(
                    page_id,
                    &ClickCommand {
                        selector: String::new(),
                        target: Some(prompt_candidate_target(
                            "clickCandidate",
                            *index,
                            prompt_candidates,
                        )?),
                        boundary: false,
                        expected_url: None,
                        modifiers: Vec::new(),
                    },
                )
                .await
        }
        VisionAction::TypeIntoCandidate { index } => {
            let payload = fill_payload.ok_or_else(|| CommandError {
                code: ErrorCode::VisionAssistFailed,
                message: "typeIntoCandidate requires a runtime fill action".into(),
                layer: ErrorLayer::Page,
                retryable: false,
            })?;
            let target = prompt_candidate_target("typeIntoCandidate", *index, prompt_candidates)?;
            let role = target.role.as_deref().unwrap_or_default();
            let compatible = match &payload.action {
                ControlAction::SetFiles { .. } => role == "button",
                _ => compatible_role(&payload.action, role, false),
            };
            if !compatible {
                return Err(CommandError {
                    code: ErrorCode::IntentActionMismatch,
                    message: format!(
                        "typeIntoCandidate fill {} is incompatible with candidate role={role:?}",
                        fill_kind(&payload.action)
                    ),
                    layer: ErrorLayer::Page,
                    retryable: false,
                });
            }
            let evidence = match &payload.action {
                ControlAction::SetText { value, clear_first } => {
                    browser
                        .type_text(
                            page_id,
                            &TypeTextCommand {
                                selector: String::new(),
                                target: Some(target),
                                value: value.clone(),
                                clear_first: *clear_first,
                                expected_url: None,
                            },
                        )
                        .await?
                }
                ControlAction::SelectOne { .. }
                | ControlAction::SelectMany { .. }
                | ControlAction::SetChecked { .. }
                | ControlAction::Clear
                | ControlAction::Credential { .. } => {
                    let control_target = FormControlTarget {
                        attributes: Default::default(),
                        role: target.role.clone().unwrap_or_default(),
                        accessible_name: target.accessible_name.clone().unwrap_or_default(),
                        ordinal: target.ordinal,
                        frame_path: Vec::new(),
                        shadow_path: Vec::new(),
                    };
                    browser
                        .control_action(
                            page_id,
                            &ControlActionCommand {
                                target: control_target,
                                action: payload.action.clone(),
                            },
                        )
                        .await?
                }
                ControlAction::SetFiles { paths } => browser
                    .upload_files(
                        page_id,
                        &UploadFilesCommand {
                            selector: String::new(),
                            target: Some(target),
                            paths: paths.clone(),
                        },
                    )
                    .await
                    .map_err(|error| CommandError {
                        message: "typeIntoCandidate file upload failed".into(),
                        ..error
                    })?,
                ControlAction::Activate | ControlAction::PasswordManagerFill => {
                    return Err(CommandError {
                        code: ErrorCode::IntentActionMismatch,
                        message: format!(
                            "typeIntoCandidate does not support fill {}",
                            fill_kind(&payload.action)
                        ),
                        layer: ErrorLayer::Page,
                        retryable: false,
                    });
                }
            };
            verify_fill(&payload.action, &evidence).map_err(|_| CommandError {
                code: ErrorCode::VerificationFailed,
                message: "typeIntoCandidate verification failed".into(),
                layer: ErrorLayer::Page,
                retryable: false,
            })?;
            Ok(evidence)
        }
        VisionAction::TypeText { text } => {
            browser
                .type_text(
                    page_id,
                    &TypeTextCommand {
                        selector: String::new(),
                        target: None,
                        value: text.clone(),
                        clear_first: false,
                        expected_url: None,
                    },
                )
                .await
        }
        // `ExtractValue` is read-only: `resolve_extract_field` consumes it directly, this
        // act-on-the-page dispatcher never does.
        VisionAction::ExtractValue { .. } => Err(CommandError {
            code: ErrorCode::VisionAssistFailed,
            message: "extractValue vision action is not an actionable page operation".into(),
            layer: ErrorLayer::Page,
            retryable: false,
        }),
        VisionAction::ExtractFromCandidate { .. } => Err(CommandError {
            code: ErrorCode::VisionAssistFailed,
            message: "extractFromCandidate vision action is not an actionable page operation"
                .into(),
            layer: ErrorLayer::Page,
            retryable: false,
        }),
        // Terminal signal, consumed by `execute_solve_challenge` before
        // dispatch; never an act-on-the-page operation.
        VisionAction::ChallengeSolved => Err(CommandError {
            code: ErrorCode::VisionAssistFailed,
            message: "challengeSolved vision action is not an actionable page operation".into(),
            layer: ErrorLayer::Page,
            retryable: false,
        }),
        // Classification answers, consumed by `execute_detect_challenge` and
        // the post-submit reading before dispatch; neither acts on the page.
        VisionAction::ChallengeDetected { .. }
        | VisionAction::NoChallengeDetected
        | VisionAction::OutcomeRead { .. } => Err(CommandError {
            code: ErrorCode::VisionAssistFailed,
            message: "detection vision action is not an actionable page operation".into(),
            layer: ErrorLayer::Page,
            retryable: false,
        }),
    }
}

fn prompt_candidate_target(
    action: &str,
    index: u32,
    prompt_candidates: &[types::CandidateEvidence],
) -> Result<TargetSpec, CommandError> {
    let candidate = prompt_candidates
        .get(index as usize)
        .ok_or_else(|| CommandError {
            code: ErrorCode::VisionAssistFailed,
            message: format!(
                "{action} index {index} out of range ({} candidates)",
                prompt_candidates.len()
            ),
            layer: ErrorLayer::Page,
            retryable: false,
        })?;
    let role = candidate.role.clone().ok_or_else(|| CommandError {
        code: ErrorCode::VisionAssistFailed,
        message: format!("{action} index {index} has no role"),
        layer: ErrorLayer::Page,
        retryable: false,
    })?;
    let name = candidate.name.clone().ok_or_else(|| CommandError {
        code: ErrorCode::VisionAssistFailed,
        message: format!("{action} index {index} has no name"),
        layer: ErrorLayer::Page,
        retryable: false,
    })?;
    let ordinal = prompt_candidates
        .iter()
        .take(index as usize)
        .filter(|prior| prior.role.as_deref() == Some(role.as_str()))
        .filter(|prior| prior.name.as_deref() == Some(name.as_str()))
        .count();
    Ok(TargetSpec {
        role: Some(role),
        accessible_name: Some(name),
        ordinal: Some(ordinal),
        ..TargetSpec::default()
    })
}

fn artifact_ids_from(evidence: &[Evidence]) -> Vec<String> {
    evidence
        .iter()
        .filter_map(|item| match item {
            Evidence::Screenshot { artifact_id, .. } => Some(artifact_id.clone()),
            _ => None,
        })
        .collect()
}

fn intent_evidence(record: ExecutionRecord) -> Evidence {
    Evidence::IntentExecution { record }
}
