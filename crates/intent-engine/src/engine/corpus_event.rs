//! Freeze the exact candidate window before a proposal. An executed action
//! supplies diagnostic evidence only. An independently verified postcondition
//! is needed before a decision can become supervision.

use base64::{engine::general_purpose::STANDARD, Engine as _};
use types::PageId;

use super::{IntentBrowser, StuckKind};
use crate::{
    corpus::{match_resolved, raw_action, CorpusModelResponse},
    selector_target_exclusion, CorpusCandidate, CorpusRecord, ResolvedElement, VisionAction,
    VisionCorpus, VisionPromptContext, VisionProposal,
};

pub(super) enum DecisionOutcome {
    Completed(Option<(String, String)>),
    Failed,
    Unverified,
    Rejected,
    Ambiguous,
}

pub(super) struct CorpusEvent(Option<Inputs>);

struct Inputs {
    sink: VisionCorpus,
    image: Option<Vec<u8>>,
    url: Option<String>,
    candidates: Vec<CorpusCandidate>,
    exclusions: Vec<Option<&'static str>>,
}

impl CorpusEvent {
    /// The proxy collector and the local sink can be enabled independently.
    /// Only a sanitized frame may be shared by those two consumers.
    pub(super) async fn prepare<'a>(
        sink: Option<&VisionCorpus>,
        browser: &dyn IntentBrowser,
        page_id: &PageId,
        proxy_collects: bool,
        context: Option<&VisionPromptContext>,
        observed: impl Iterator<Item = (&'a str, &'a str, bool)> + Clone,
    ) -> (Self, Option<Vec<u8>>) {
        let context = context.filter(|c| !c.candidates.is_empty());
        let local = sink.zip(context);
        let needs_mask = local.is_some_and(|(sink, _)| sink.needs_image());
        let mut image = if needs_mask || proxy_collects {
            capture_sanitized_corpus_screenshot(browser, page_id).await
        } else {
            None
        };
        let proxy_image = if !proxy_collects {
            None
        } else if needs_mask {
            image.clone()
        } else {
            image.take()
        };
        let inputs = local
            .filter(|_| !needs_mask || image.is_some())
            .map(|(sink, context)| Inputs {
                sink: sink.clone(),
                image,
                url: context.url.clone(),
                // Check both the evidence before truncation and the prompt
                // itself, which can also contain screen controls.
                exclusions: context
                    .candidates
                    .iter()
                    .map(|target| {
                        selector_target_exclusion(&target.role, &target.name, observed.clone())
                            .or_else(|| {
                                selector_target_exclusion(
                                    &target.role,
                                    &target.name,
                                    context.candidates.iter().map(|row| {
                                        (
                                            row.role.as_str(),
                                            row.name.as_str(),
                                            row.ordinal.is_some(),
                                        )
                                    }),
                                )
                            })
                    })
                    .collect(),
                candidates: context
                    .candidates
                    .iter()
                    .map(|candidate| CorpusCandidate {
                        role: candidate.role.clone(),
                        name: candidate.name.clone(),
                    })
                    .collect(),
            });
        (Self(inputs), proxy_image)
    }

    pub(super) async fn record(
        self,
        purpose: &str,
        intent_kind: &str,
        stuck: StuckKind,
        proposal: &VisionProposal,
        outcome: DecisionOutcome,
    ) {
        let Some(Inputs {
            sink,
            image,
            url,
            candidates,
            exclusions,
        }) = self.0
        else {
            return;
        };
        let (success, stage, resolved) = match outcome {
            DecisionOutcome::Completed(hit) => (true, "visionFallback", hit),
            DecisionOutcome::Unverified => (false, "visionVerifyFailed", None),
            DecisionOutcome::Failed => (false, "visionActFailed", None),
            DecisionOutcome::Rejected => (false, "visionRejectionFloor", None),
            DecisionOutcome::Ambiguous => (false, "visionPointAmbiguous", None),
        };
        let target_index = match proposal.action {
            VisionAction::ClickCandidate { index }
            | VisionAction::TypeIntoCandidate { index }
            | VisionAction::ExtractFromCandidate { index }
                if success =>
            {
                usize::try_from(index)
                    .ok()
                    .filter(|&i| i < candidates.len())
            }
            _ => resolved
                .as_ref()
                .and_then(|hit| match_resolved(&candidates, hit)),
        };
        // Keep the action and outcome for diagnostics. A successful click by
        // occurrence provides neither a text-only label nor proof of absence.
        let (stage, target_index) = if let Some(reason) = target_index.and_then(|i| exclusions[i]) {
            (reason, None)
        } else {
            (stage, target_index)
        };
        let mut record = CorpusRecord {
            image_b64: String::new(),
            purpose: purpose.to_owned(),
            intent_kind: intent_kind.to_owned(),
            stuck: stuck_label(stuck).into(),
            context_url: url,
            context_candidates: candidates,
            target_index,
            resolved_element: resolved.map(|(role, name)| ResolvedElement { role, name }),
            model_response: CorpusModelResponse {
                confidence: proposal.confidence,
                action: raw_action(&proposal.action, target_index),
            },
            success,
            journey: "production".into(),
            step: intent_kind.to_owned(),
            outcome_stage: stage.to_owned(),
            error_message: None,
        };
        // Keep encoding and filesystem I/O off the browser's async executor.
        if let Err(error) = tokio::task::spawn_blocking(move || {
            if let Some(image) = image {
                record.image_b64 = STANDARD.encode(image);
            }
            sink.record(&record);
        })
        .await
        {
            tracing::warn!(%error, "vision.corpus_task_failed");
        }
    }
}

pub(super) async fn capture_sanitized_corpus_screenshot(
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

fn stuck_label(kind: StuckKind) -> &'static str {
    match kind {
        StuckKind::TargetMissing => "targetMissing",
        StuckKind::TargetAmbiguous => "targetAmbiguous",
        StuckKind::ObstructionSuspected => "obstructionSuspected",
        StuckKind::VerifyNoDomSignal => "verifyNoDomSignal",
        StuckKind::ChallengePresent => "challengePresent",
    }
}
