use super::*;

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
