use std::collections::BTreeMap;
use std::sync::Arc;

use context_store::{ContextStore, RecordSource};
use page_runtime::ContextPromotion;
use types::{
    CandidateEvidence, Evidence, ExecutionRecord, IntentResolutionPath, PageId, TargetFingerprint,
    TargetSpec,
};

async fn promotion() -> (ContextPromotion, tempfile::TempDir) {
    let temp = tempfile::tempdir().unwrap();
    let (store, report) = ContextStore::open(temp.path(), "profile-a").await.unwrap();
    assert!(report.skipped.is_empty());
    (ContextPromotion::new(store), temp)
}

fn record(kind: &str, path: IntentResolutionPath) -> ExecutionRecord {
    ExecutionRecord {
        intent_kind: kind.to_string(),
        purpose: Some("fill the email field".to_string()),
        resolution_path: path,
        plan_summary: "resolve then fill".to_string(),
        candidates: vec![CandidateEvidence {
            role: Some("textbox".to_string()),
            name: Some("Email address".to_string()),
            ordinal: None,
            score: 92,
            reasons: vec!["accessible name match".to_string()],
        }],
        wait_elapsed_ms: None,
        verification: "resolved".to_string(),
        artifact_ids: Vec::new(),
        vision_proposal_sha256: None,
    }
}

fn resolution(name: &str, ordinal: Option<usize>) -> Evidence {
    Evidence::Resolution {
        target: Box::new(TargetSpec {
            role: Some("textbox".to_string()),
            accessible_name: Some(name.to_string()),
            ordinal,
            ..TargetSpec::default()
        }),
        fingerprint: Box::new(TargetFingerprint {
            page_id: PageId::new(),
            frame: None,
            role: Some("textbox".to_string()),
            name: Some(name.to_string()),
            stable_attributes: BTreeMap::new(),
        }),
        candidates: Vec::new(),
        best_match_authorized: false,
    }
}

const URL: &str = "https://app.example.test/login";

#[tokio::test]
async fn verified_success_promotes_the_resolved_control() {
    let (promotion, temp) = promotion().await;
    let evidence = vec![
        resolution("Email address", Some(1)),
        Evidence::IntentExecution {
            record: record("fill", IntentResolutionPath::Deterministic),
        },
    ];
    promotion.record_outcome(Some(URL), &evidence, true).await;
    promotion.flush().await;
    drop(promotion);

    let (store, report) = ContextStore::open(temp.path(), "profile-a").await.unwrap();
    assert_eq!(report.sites_loaded, 1);
    let site = store.site("https://example.test").await.unwrap();
    let page = site.pages.get("/login").unwrap();
    let control = &page.forms.get("page").unwrap().controls[0];
    assert_eq!(control.role, "textbox");
    assert_eq!(control.accessible_name, "Email address");
    assert_eq!(control.ordinal, Some(1));
    let stats = control.intents.get("fill").unwrap();
    assert_eq!(stats.success_count, 1);
    assert_eq!(stats.failure_count, 0);
    assert_eq!(stats.source, Some(RecordSource::Observed));
    assert!(stats.last_verified_day.is_some());
}

#[tokio::test]
async fn promoted_outcomes_reach_disk_without_a_session_close() {
    let (promotion, temp) = promotion().await;
    let evidence = vec![
        resolution("Email address", Some(1)),
        Evidence::IntentExecution {
            record: record("fill", IntentResolutionPath::Deterministic),
        },
    ];
    promotion.record_outcome(Some(URL), &evidence, true).await;
    drop(promotion);

    let (store, report) = ContextStore::open(temp.path(), "profile-a").await.unwrap();
    assert_eq!(report.sites_loaded, 1, "the outcome stayed in memory only");
    assert!(store.site("https://example.test").await.is_some());
}

fn form_field(name: &str) -> Evidence {
    Evidence::Configuration {
        name: "completeFormField".into(),
        value: name.into(),
    }
}

fn fill_record(verification: &str) -> Evidence {
    let mut record = record("fill", IntentResolutionPath::Deterministic);
    record.verification = verification.into();
    Evidence::IntentExecution { record }
}

#[tokio::test]
async fn every_field_of_a_completed_form_is_promoted() {
    let (promotion, _temp) = promotion().await;
    let evidence = vec![
        form_field("fullName"),
        resolution("Full name", None),
        fill_record("filled"),
        form_field("workEmail"),
        resolution("Work email", None),
        fill_record("filled"),
    ];
    promotion.record_outcome(Some(URL), &evidence, true).await;

    let site = promotion
        .store()
        .site("https://example.test")
        .await
        .unwrap();
    let controls = &site.pages["/login"].forms["page"].controls;
    let names = controls
        .iter()
        .map(|control| control.accessible_name.as_str())
        .collect::<Vec<_>>();
    assert_eq!(names, ["Full name", "Work email"]);
    for control in controls {
        assert_eq!(control.intents["fill"].success_count, 1);
    }
}

#[tokio::test]
async fn every_extracted_field_is_promoted() {
    let (promotion, _temp) = promotion().await;
    let mut record = record("extract", IntentResolutionPath::Deterministic);
    record.verification = "extracted".into();
    let evidence = vec![
        resolution("Invoice number", None),
        resolution("Amount due", None),
        Evidence::IntentExecution { record },
    ];
    promotion.record_outcome(Some(URL), &evidence, true).await;

    let site = promotion
        .store()
        .site("https://example.test")
        .await
        .unwrap();
    let controls = &site.pages["/login"].forms["page"].controls;
    let names = controls
        .iter()
        .map(|control| control.accessible_name.as_str())
        .collect::<Vec<_>>();
    assert_eq!(names, ["Invoice number", "Amount due"]);
    for control in controls {
        assert_eq!(control.intents["extract"].success_count, 1);
    }
}

#[tokio::test]
async fn a_failed_form_counts_only_the_field_that_failed() {
    let (promotion, _temp) = promotion().await;
    let evidence = vec![
        form_field("fullName"),
        resolution("Full name", None),
        fill_record("filled"),
        form_field("workEmail"),
        resolution("Work email", None),
        fill_record("verifyFailed"),
    ];
    promotion.record_outcome(Some(URL), &evidence, false).await;

    let site = promotion
        .store()
        .site("https://example.test")
        .await
        .unwrap();
    let controls = &site.pages["/login"].forms["page"].controls;
    assert_eq!(controls.len(), 1, "{controls:?}");
    assert_eq!(controls[0].accessible_name, "Work email");
    assert_eq!(controls[0].intents["fill"].failure_count, 1);
    assert_eq!(controls[0].intents["fill"].success_count, 0);
}

#[tokio::test]
async fn repeated_outcomes_accumulate_counters() {
    let (promotion, _temp) = promotion().await;
    let evidence = vec![
        resolution("Email address", Some(1)),
        Evidence::IntentExecution {
            record: record("fill", IntentResolutionPath::Deterministic),
        },
    ];
    for _ in 0..3 {
        promotion.record_outcome(Some(URL), &evidence, true).await;
    }
    let stats = promotion
        .store()
        .site("https://example.test")
        .await
        .unwrap()
        .pages["/login"]
        .forms["page"]
        .controls[0]
        .intents["fill"]
        .clone();
    assert_eq!(stats.success_count, 3);
}

#[tokio::test]
async fn failure_increments_against_the_best_candidate_without_verification() {
    let (promotion, _temp) = promotion().await;
    let evidence = vec![Evidence::IntentExecution {
        record: record("fill", IntentResolutionPath::Deterministic),
    }];
    promotion.record_outcome(Some(URL), &evidence, false).await;

    let site = promotion
        .store()
        .site("https://example.test")
        .await
        .unwrap();
    let control = &site.pages["/login"].forms["page"].controls[0];
    assert_eq!(control.accessible_name, "Email address");
    let stats = control.intents.get("fill").unwrap();
    assert_eq!(stats.failure_count, 1);
    assert_eq!(stats.success_count, 0);
    assert_eq!(stats.last_verified_day, None);
    assert_eq!(stats.source, None);
}

#[tokio::test]
async fn vision_fallback_resolution_is_marked_vision_promoted() {
    let (promotion, _temp) = promotion().await;
    let evidence = vec![
        resolution("Email address", None),
        Evidence::IntentExecution {
            record: record("fill", IntentResolutionPath::VisionFallback),
        },
    ];
    promotion.record_outcome(Some(URL), &evidence, true).await;

    let site = promotion
        .store()
        .site("https://example.test")
        .await
        .unwrap();
    let stats = site.pages["/login"].forms["page"].controls[0].intents["fill"].clone();
    assert_eq!(stats.source, Some(RecordSource::VisionPromoted));
}

#[tokio::test]
async fn commands_without_an_intent_record_promote_nothing() {
    let (promotion, _temp) = promotion().await;
    let evidence = vec![resolution("Email address", None)];
    promotion.record_outcome(Some(URL), &evidence, true).await;
    assert!(promotion
        .store()
        .site("https://example.test")
        .await
        .is_none());
}

/// A challenge solve acts on pixels inside a widget iframe, so no control
/// resolution exists to promote; the outcome lands on the site's challenge
/// priors instead.
#[tokio::test]
async fn solve_challenge_outcomes_promote_to_site_challenge_priors() {
    let (promotion, temp) = promotion().await;
    let evidence = vec![Evidence::IntentExecution {
        record: record("solveChallenge", IntentResolutionPath::VisionFallback),
    }];
    promotion.record_outcome(Some(URL), &evidence, true).await;
    promotion.record_outcome(Some(URL), &evidence, false).await;
    promotion.flush().await;
    drop(promotion);

    let (store, report) = ContextStore::open(temp.path(), "profile-a").await.unwrap();
    assert_eq!(report.sites_loaded, 1);
    let site = store.site("https://example.test").await.unwrap();
    assert!(site.pages.is_empty());
    let stats = site.challenges.get("solveChallenge").unwrap();
    assert_eq!(stats.success_count, 1);
    assert_eq!(stats.failure_count, 1);
    assert!(stats.last_verified_day.is_some());
    let (kind, prior) = store.challenge_prior("https://example.test").await.unwrap();
    assert_eq!(kind, "solveChallenge");
    assert_eq!(prior.success_count, 1);
    assert_eq!(prior.failure_count, 1);
}

#[tokio::test]
async fn non_http_pages_promote_nothing() {
    let (promotion, _temp) = promotion().await;
    let evidence = vec![
        resolution("Email address", None),
        Evidence::IntentExecution {
            record: record("fill", IntentResolutionPath::Deterministic),
        },
    ];
    promotion
        .record_outcome(Some("about:blank"), &evidence, true)
        .await;
    promotion.record_outcome(None, &evidence, true).await;
    assert!(promotion.store().list_sites().await.is_empty());
}

/// The privacy canary for the write path: a typed value present in command
/// evidence must never reach a persisted byte.
#[tokio::test]
async fn typed_values_never_reach_the_store() {
    let canary = "canary-4f8b-typed-secret-value";
    let (promotion, temp) = promotion().await;
    let evidence = vec![
        resolution("Password", None),
        Evidence::Inspection {
            selector: Some("input[type=password]".to_string()),
            url: URL.to_string(),
            title: "Sign in".to_string(),
            text: canary.to_string(),
            html: Some(format!("<input value='{canary}'>")),
            truncated: false,
        },
        Evidence::IntentExecution {
            record: record("fill", IntentResolutionPath::Deterministic),
        },
    ];
    promotion.record_outcome(Some(URL), &evidence, true).await;
    promotion.flush().await;
    let profile_dir = promotion.store().root().to_path_buf();
    drop(promotion);

    for entry in std::fs::read_dir(profile_dir).unwrap() {
        let bytes = std::fs::read(entry.unwrap().path()).unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            !text.contains(canary),
            "typed value leaked into the context store: {text}"
        );
    }
    let (store, _) = ContextStore::open(temp.path(), "profile-a").await.unwrap();
    let site = store.site("https://example.test").await.unwrap();
    assert_eq!(
        site.pages["/login"].forms["page"].controls[0].accessible_name,
        "Password"
    );
}

#[tokio::test]
async fn per_entity_urls_share_one_page_pattern() {
    let (promotion, _temp) = promotion().await;
    for id in ["cus_1001", "cus_2002"] {
        let url = format!("https://app.example.test/customers/{id}?tab=overview");
        let evidence = vec![
            resolution("Customer priority", None),
            Evidence::IntentExecution {
                record: record("locate", IntentResolutionPath::Deterministic),
            },
        ];
        promotion.record_outcome(Some(&url), &evidence, true).await;
    }
    let site = promotion
        .store()
        .site("https://example.test")
        .await
        .unwrap();
    assert_eq!(site.pages.len(), 1);
    let page = site.pages.get("/customers/{}").unwrap();
    let stats = page.forms["page"].controls[0].intents["locate"].clone();
    assert_eq!(stats.success_count, 2);
}

#[tokio::test]
async fn a_runtime_without_durable_profile_has_no_promotion_sink() {
    // Chromium sessions are built without a promotion handle, so the
    // executor's promote hook is a no-op for them.
    let runtime = page_runtime::PageRuntime::default();
    assert!(runtime.context_promotion().is_none());
    let temp = tempfile::tempdir().unwrap();
    let (store, _) = ContextStore::open(temp.path(), "profile-a").await.unwrap();
    let runtime = runtime.with_context_promotion(Arc::new(ContextPromotion::new(store)));
    assert!(runtime.context_promotion().is_some());
}

async fn seeded(name: &str, role: &str, ordinal: Option<usize>) -> ContextPromotion {
    let (promotion, _temp) = promotion().await;
    let evidence = vec![
        Evidence::Resolution {
            target: Box::new(TargetSpec {
                role: Some(role.to_string()),
                accessible_name: Some(name.to_string()),
                ordinal,
                ..TargetSpec::default()
            }),
            fingerprint: Box::new(TargetFingerprint {
                page_id: PageId::new(),
                frame: None,
                role: Some(role.to_string()),
                name: Some(name.to_string()),
                stable_attributes: BTreeMap::new(),
            }),
            candidates: Vec::new(),
            best_match_authorized: false,
        },
        Evidence::IntentExecution {
            record: record("fill", IntentResolutionPath::Deterministic),
        },
    ];
    promotion.record_outcome(Some(URL), &evidence, true).await;
    promotion
}

#[tokio::test]
async fn persisted_ladder_scores_are_pinned() {
    let promotion = seeded("Email address", "textbox", Some(1)).await;
    let url = Some(URL);

    let exact = promotion.ask(url, "Email address").await.unwrap();
    assert_eq!(exact.confidence, 1.0);
    let role_name = promotion.ask(url, "textbox Email address").await.unwrap();
    assert_eq!(role_name.confidence, 0.9);
    let fuzzy_full = promotion.ask(url, "address email").await.unwrap();
    assert_eq!(fuzzy_full.confidence, 0.8);
    assert!(
        promotion
            .ask(url, "email address missing-token")
            .await
            .is_none(),
        "partial token coverage must score under the floor"
    );
    assert!(
        promotion.ask(url, "email").await.is_none(),
        "single-token needles never fuzzy-match"
    );
}

#[tokio::test]
async fn fuzzy_never_beats_exact() {
    // "Sign in" exact-matches one control and fuzzy-matches none; a needle
    // that exact-matches one control and only partially covers another must
    // return the exact control at 1.0.
    let promotion = seeded("Sign in", "button", None).await;
    let evidence = vec![
        Evidence::Resolution {
            target: Box::new(TargetSpec {
                role: Some("link".into()),
                accessible_name: Some("Sign in with SSO".into()),
                ordinal: None,
                ..TargetSpec::default()
            }),
            fingerprint: Box::new(TargetFingerprint {
                page_id: PageId::new(),
                frame: None,
                role: Some("link".into()),
                name: Some("Sign in with SSO".into()),
                stable_attributes: BTreeMap::new(),
            }),
            candidates: Vec::new(),
            best_match_authorized: false,
        },
        Evidence::IntentExecution {
            record: record("follow", IntentResolutionPath::Deterministic),
        },
    ];
    promotion.record_outcome(Some(URL), &evidence, true).await;

    let answer = promotion.ask(Some(URL), "sign in").await.unwrap();
    assert_eq!(answer.confidence, 1.0);
    assert_eq!(answer.target.accessible_name, "Sign in");
}

#[tokio::test]
async fn persisted_answers_are_marked_with_provenance() {
    let promotion = seeded("Email address", "textbox", Some(2)).await;
    let answer = promotion.ask(Some(URL), "Email address").await.unwrap();
    assert_eq!(
        answer.observed_at,
        types::ContextObservedAt::Persisted,
        "a remembered answer must not claim a live generation"
    );
    assert_eq!(answer.source, Some(types::ContextAnswerSource::Observed));
    assert_eq!(answer.target.ordinal, Some(2));
}

#[tokio::test]
async fn vision_seeded_answers_carry_their_source() {
    let (promotion, _temp) = promotion().await;
    let evidence = vec![
        Evidence::Resolution {
            target: Box::new(TargetSpec {
                role: Some("button".into()),
                accessible_name: Some("Sign in".into()),
                ordinal: None,
                ..TargetSpec::default()
            }),
            fingerprint: Box::new(TargetFingerprint {
                page_id: PageId::new(),
                frame: None,
                role: Some("button".into()),
                name: Some("Sign in".into()),
                stable_attributes: BTreeMap::new(),
            }),
            candidates: Vec::new(),
            best_match_authorized: false,
        },
        Evidence::IntentExecution {
            record: record("locate", IntentResolutionPath::VisionFallback),
        },
    ];
    promotion.record_outcome(Some(URL), &evidence, true).await;

    let answer = promotion.ask(Some(URL), "Sign in").await.unwrap();
    assert_eq!(
        answer.source,
        Some(types::ContextAnswerSource::VisionPromoted)
    );
}

#[tokio::test]
async fn unknown_sites_answer_nothing() {
    let (promotion, _temp) = promotion().await;
    assert!(promotion
        .ask(Some("https://never-seen.example/login"), "Email address")
        .await
        .is_none());
    assert!(promotion.ask(None, "Email address").await.is_none());
}

#[tokio::test]
async fn ambiguous_remembered_controls_answer_nothing() {
    let promotion = seeded("Address", "textbox", Some(1)).await;
    let evidence = vec![
        Evidence::Resolution {
            target: Box::new(TargetSpec {
                role: Some("textbox".into()),
                accessible_name: Some("Address".into()),
                ordinal: Some(2),
                ..TargetSpec::default()
            }),
            fingerprint: Box::new(TargetFingerprint {
                page_id: PageId::new(),
                frame: None,
                role: Some("textbox".into()),
                name: Some("Address".into()),
                stable_attributes: BTreeMap::new(),
            }),
            candidates: Vec::new(),
            best_match_authorized: false,
        },
        Evidence::IntentExecution {
            record: record("fill", IntentResolutionPath::Deterministic),
        },
    ];
    promotion.record_outcome(Some(URL), &evidence, true).await;

    assert!(
        promotion.ask(Some(URL), "Address").await.is_none(),
        "two same-name remembered controls must tie-refuse"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_promotions_preserve_independent_controls_and_counters() {
    let (promotion, temp) = promotion().await;
    let promotion = Arc::new(promotion);
    let barrier = Arc::new(tokio::sync::Barrier::new(32));
    let mut tasks = Vec::new();
    for index in 0..32 {
        let promotion = promotion.clone();
        let barrier = barrier.clone();
        tasks.push(tokio::spawn(async move {
            let evidence = vec![
                resolution(&format!("Field {index}"), None),
                Evidence::IntentExecution {
                    record: record("fill", IntentResolutionPath::Deterministic),
                },
            ];
            barrier.wait().await;
            promotion.record_outcome(Some(URL), &evidence, true).await;
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }
    promotion.flush().await;
    drop(promotion);
    let (store, _) = ContextStore::open(temp.path(), "profile-a").await.unwrap();
    let site = store.site("https://example.test").await.unwrap();
    let controls = &site.pages["/login"].forms["page"].controls;
    assert_eq!(controls.len(), 32);
    assert!(controls
        .iter()
        .all(|control| control.intents["fill"].success_count == 1));
}

async fn persisted_controls(
    root: &std::path::Path,
    controls: Vec<context_store::ControlContext>,
) -> ContextPromotion {
    let (store, _) = ContextStore::open(root, "profile-a").await.unwrap();
    store
        .upsert_site(
            "https://example.test",
            context_store::SiteContext {
                pages: BTreeMap::from([(
                    "/login".into(),
                    context_store::PageContext {
                        forms: BTreeMap::from([(
                            "page".into(),
                            context_store::FormContext { controls },
                        )]),
                        ..Default::default()
                    },
                )]),
                ..Default::default()
            },
        )
        .await;
    assert!(store.flush().await.is_empty());
    drop(store);
    let (store, report) = ContextStore::open(root, "profile-a").await.unwrap();
    assert_eq!(report.sites_loaded, 1);
    ContextPromotion::new(store)
}

fn saturated_control(ordinal: u32, intents: usize) -> context_store::ControlContext {
    context_store::ControlContext {
        role: "textbox".into(),
        accessible_name: "Email address".into(),
        ordinal: Some(ordinal),
        form_membership: "page".into(),
        intents: (0..intents)
            .map(|index| {
                (
                    if index == 0 {
                        "fill".into()
                    } else {
                        "locate".into()
                    },
                    context_store::IntentStats {
                        success_count: u64::MAX,
                        failure_count: u64::MAX,
                        last_verified_day: Some(10),
                        source: Some(RecordSource::Observed),
                    },
                )
            })
            .collect(),
    }
}

#[tokio::test]
async fn saturated_control_outcomes_preserve_counts_and_provenance_across_reopen() {
    for success in [true, false] {
        let root = tempfile::tempdir().unwrap();
        let promotion = persisted_controls(root.path(), vec![saturated_control(1, 1)]).await;
        let evidence = vec![
            resolution("Email address", Some(1)),
            Evidence::IntentExecution {
                record: record("fill", IntentResolutionPath::VisionFallback),
            },
        ];
        promotion
            .record_outcome(Some(URL), &evidence, success)
            .await;
        drop(promotion);
        let (store, report) = ContextStore::open(root.path(), "profile-a").await.unwrap();
        assert_eq!(report.sites_loaded, 1);
        let site = store.site("https://example.test").await.unwrap();
        let stats = &site.pages["/login"].forms["page"].controls[0].intents["fill"];
        assert_eq!(stats.success_count, u64::MAX);
        assert_eq!(stats.failure_count, u64::MAX);
        if success {
            assert!(stats.last_verified_day.unwrap() > 10);
            assert_eq!(stats.source, Some(RecordSource::VisionPromoted));
        } else {
            assert_eq!(stats.last_verified_day, Some(10));
            assert_eq!(stats.source, Some(RecordSource::Observed));
        }
    }
}

#[tokio::test]
async fn recall_ranks_persisted_control_totals_above_u64_without_false_ties() {
    let root = tempfile::tempdir().unwrap();
    // Both controls have the same reliability and age. The larger history
    // must still get its validation boost, even when every sum exceeds u64.
    let promotion = persisted_controls(
        root.path(),
        vec![saturated_control(1, 2), saturated_control(2, 1)],
    )
    .await;
    let answer = promotion.ask(Some(URL), "Email address").await.unwrap();
    assert_eq!(answer.target.ordinal, Some(1));
    assert_eq!(answer.confidence, 1.0);
}

#[tokio::test]
async fn navigating_intent_promotes_under_pre_url_not_post_navigation_url() {
    use async_trait::async_trait;
    use jiff::SignedDuration as Duration;
    use std::path::{Path, PathBuf};
    use types::{
        AttemptId, CommandEnvelope, CommandError, CommandId, CommandOutcome, FollowIntent,
        IntentCommand, IntentHints, RuntimeCommand, SessionId, WorkerId, WorkflowId,
    };
    use worker_pool::{BrowserWorker, WorkerFactory, WorkerPool};

    struct FollowNavWorker {
        id: WorkerId,
        profile: PathBuf,
        url: tokio::sync::Mutex<String>,
    }

    #[async_trait]
    impl BrowserWorker for FollowNavWorker {
        fn worker_id(&self) -> WorkerId {
            self.id.clone()
        }
        fn profile_dir(&self) -> &Path {
            &self.profile
        }
        async fn close(&self) -> Result<(), CommandError> {
            Ok(())
        }
        fn tabs(&self) -> Option<&dyn worker_pool::TabsEngine> {
            Some(self)
        }
        fn navigation(&self) -> Option<&dyn worker_pool::NavigationEngine> {
            Some(self)
        }
        fn observation(&self) -> Option<&dyn worker_pool::ObservationEngine> {
            Some(self)
        }
        fn input(&self) -> Option<&dyn worker_pool::InputEngine> {
            Some(self)
        }
        fn wait_provider(&self) -> Option<&dyn worker_pool::WaitProvider> {
            Some(self)
        }
    }

    struct FollowWaitObserver<'a>(&'a FollowNavWorker);

    #[async_trait]
    impl worker_pool::wait::WaitObserver for FollowWaitObserver<'_> {
        async fn observe(
            &self,
            condition: &types::WaitCondition,
        ) -> Result<worker_pool::wait::WaitObservation, CommandError> {
            match condition {
                types::WaitCondition::Url { .. } => Ok(worker_pool::wait::WaitObservation::Url(
                    self.0.url.lock().await.clone(),
                )),
                _ => Ok(worker_pool::wait::WaitObservation::Document(
                    "complete".into(),
                )),
            }
        }
    }

    impl worker_pool::WaitProvider for FollowNavWorker {
        fn observer<'a>(
            &'a self,
            _page_id: &'a PageId,
        ) -> Box<dyn worker_pool::wait::WaitObserver + 'a> {
            Box::new(FollowWaitObserver(self))
        }
    }

    #[async_trait]
    impl worker_pool::TabsEngine for FollowNavWorker {
        async fn open_page(&self, _: PageId) -> Result<(), CommandError> {
            Ok(())
        }
    }

    #[async_trait]
    impl worker_pool::NavigationEngine for FollowNavWorker {
        async fn navigate(
            &self,
            _: &PageId,
            cmd: &types::NavigateCommand,
        ) -> Result<Vec<Evidence>, CommandError> {
            *self.url.lock().await = cmd.url.clone();
            Ok(vec![Evidence::Navigation {
                url: cmd.url.clone(),
                title: "Nav".into(),
            }])
        }
    }

    #[async_trait]
    impl worker_pool::ObservationEngine for FollowNavWorker {
        async fn inspect(
            &self,
            _: &PageId,
            _: &types::InspectCommand,
        ) -> Result<Vec<Evidence>, CommandError> {
            let url = self.url.lock().await.clone();
            Ok(vec![Evidence::Inspection {
                selector: None,
                url,
                title: "Page".into(),
                text: "Dashboard".into(),
                html: None,
                truncated: false,
            }])
        }

        async fn collect_candidates(
            &self,
            _: &PageId,
            _: &TargetSpec,
        ) -> Result<Vec<dom_engine::Candidate>, CommandError> {
            Ok(vec![dom_engine::Candidate {
                id: "c1".into(),
                css: Some("a#dash".into()),
                tag: Some("a".into()),
                test_id: None,
                role: Some("link".into()),
                name: Some("Open dashboard".into()),
                label: Some("Open dashboard".into()),
                text: "Open dashboard".into(),
                attributes: BTreeMap::new(),
                state: dom_engine::CandidateState {
                    attached: true,
                    visible: true,
                    enabled: true,
                },
                frame_path: Vec::new(),
            }])
        }

        async fn current_url(&self, _: &PageId) -> Option<String> {
            Some(self.url.lock().await.clone())
        }
    }

    #[async_trait]
    impl worker_pool::InputEngine for FollowNavWorker {
        async fn click(
            &self,
            page_id: &PageId,
            _: &types::ClickCommand,
        ) -> Result<Vec<Evidence>, CommandError> {
            *self.url.lock().await = "https://app.example.test/dashboard".into();
            Ok(vec![Evidence::Resolution {
                target: Box::new(TargetSpec {
                    role: Some("link".into()),
                    accessible_name: Some("Open dashboard".into()),
                    ..TargetSpec::default()
                }),
                fingerprint: Box::new(TargetFingerprint {
                    page_id: page_id.clone(),
                    frame: None,
                    role: Some("link".into()),
                    name: Some("Open dashboard".into()),
                    stable_attributes: BTreeMap::new(),
                }),
                candidates: Vec::new(),
                best_match_authorized: false,
            }])
        }
        async fn type_text(
            &self,
            _: &PageId,
            _: &types::TypeTextCommand,
        ) -> Result<Vec<Evidence>, CommandError> {
            Ok(Vec::new())
        }
    }

    struct FollowNavFactory {
        root: PathBuf,
    }

    #[async_trait]
    impl WorkerFactory for FollowNavFactory {
        async fn launch(&self, _: &SessionId) -> Result<Arc<dyn BrowserWorker>, CommandError> {
            Ok(Arc::new(FollowNavWorker {
                id: WorkerId::new(),
                profile: self.root.clone(),
                url: tokio::sync::Mutex::new("https://app.example.test/login".into()),
            }))
        }
    }

    let root = tempfile::tempdir().unwrap();
    let (store, _) = ContextStore::open(root.path(), "profile-nav")
        .await
        .unwrap();
    let promotion = Arc::new(ContextPromotion::new(store));
    let journal = Arc::new(
        workflow_journal::JsonlJournal::open(root.path().join("commands.jsonl"))
            .await
            .unwrap(),
    );
    let workers = Arc::new(WorkerPool::new(
        2,
        Arc::new(FollowNavFactory {
            root: root.path().to_path_buf(),
        }),
    ));
    let runtime =
        page_runtime::PageRuntime::new(journal, workers).with_context_promotion(promotion.clone());

    let session = SessionId::new();
    let page = runtime.open_browser(session.clone()).await.unwrap();
    runtime
        .set_url(
            &page.id,
            "https://app.example.test/login".into(),
            "interactive",
        )
        .await
        .unwrap();

    let outcome = runtime
        .execute(CommandEnvelope {
            schema_version: CommandEnvelope::SCHEMA_VERSION,
            command_id: CommandId::new(),
            workflow_id: WorkflowId::new(),
            attempt_id: AttemptId::new(),
            session_id: session,
            page_id: Some(page.id.clone()),
            deadline: types::WireTimestamp::now() + Duration::from_secs(30),
            command: RuntimeCommand::Intent(IntentCommand::Follow(FollowIntent {
                target_wait_ms: None,
                purpose: "open dashboard".into(),
                hints: IntentHints {
                    accessible_name: Some("Open dashboard".into()),
                    ..Default::default()
                },
                boundary: false,
                expected_destination: types::WaitForCommand {
                    condition: types::WaitCondition::Url {
                        matcher: types::TextMatch::Contains("/dashboard".into()),
                    },
                    timeout_ms: 5_000,
                },
            })),
        })
        .await;
    assert!(
        matches!(outcome, CommandOutcome::Completed { .. }),
        "{outcome:?}"
    );

    // PageState.url MUST be updated to the post-navigation URL.
    assert_eq!(
        runtime.get(&page.id).await.unwrap().url.as_deref(),
        Some("https://app.example.test/dashboard")
    );

    // ContextPromotion MUST have recorded the control under pre_url (/login), NOT /dashboard.
    promotion.flush().await;
    drop(runtime);
    drop(promotion);
    let (reopened, _) = ContextStore::open(root.path(), "profile-nav")
        .await
        .unwrap();
    let site = reopened.site("https://example.test").await.unwrap();
    assert!(
        site.pages.contains_key("/login"),
        "expected promotion under /login, got {:?}",
        site.pages.keys().collect::<Vec<_>>()
    );
    assert!(
        !site.pages.contains_key("/dashboard"),
        "must not corrupt /dashboard with a control from /login"
    );
}

#[tokio::test]
async fn failed_navigating_intent_records_failure_under_source_url() {
    use async_trait::async_trait;
    use jiff::SignedDuration as Duration;
    use std::path::{Path, PathBuf};
    use types::{
        AttemptId, CommandEnvelope, CommandError, CommandId, CommandOutcome, FollowIntent,
        IntentCommand, IntentHints, RuntimeCommand, SessionId, WorkerId, WorkflowId,
    };
    use worker_pool::{BrowserWorker, WorkerFactory, WorkerPool};

    struct StalledFollowWorker {
        id: WorkerId,
        profile: PathBuf,
        url: tokio::sync::Mutex<String>,
        clicked: Arc<tokio::sync::Notify>,
        resume: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl BrowserWorker for StalledFollowWorker {
        fn worker_id(&self) -> WorkerId {
            self.id.clone()
        }
        fn profile_dir(&self) -> &Path {
            &self.profile
        }
        async fn close(&self) -> Result<(), CommandError> {
            Ok(())
        }
        fn tabs(&self) -> Option<&dyn worker_pool::TabsEngine> {
            Some(self)
        }
        fn navigation(&self) -> Option<&dyn worker_pool::NavigationEngine> {
            Some(self)
        }
        fn observation(&self) -> Option<&dyn worker_pool::ObservationEngine> {
            Some(self)
        }
        fn input(&self) -> Option<&dyn worker_pool::InputEngine> {
            Some(self)
        }
        fn wait_provider(&self) -> Option<&dyn worker_pool::WaitProvider> {
            Some(self)
        }
    }

    struct StalledWaitObserver<'a>(&'a StalledFollowWorker);

    #[async_trait]
    impl worker_pool::wait::WaitObserver for StalledWaitObserver<'_> {
        async fn observe(
            &self,
            condition: &types::WaitCondition,
        ) -> Result<worker_pool::wait::WaitObservation, CommandError> {
            match condition {
                types::WaitCondition::Url { .. } => Ok(worker_pool::wait::WaitObservation::Url(
                    self.0.url.lock().await.clone(),
                )),
                _ => Ok(worker_pool::wait::WaitObservation::Document(
                    "complete".into(),
                )),
            }
        }
    }

    impl worker_pool::WaitProvider for StalledFollowWorker {
        fn observer<'a>(
            &'a self,
            _page_id: &'a PageId,
        ) -> Box<dyn worker_pool::wait::WaitObserver + 'a> {
            Box::new(StalledWaitObserver(self))
        }
    }

    #[async_trait]
    impl worker_pool::TabsEngine for StalledFollowWorker {
        async fn open_page(&self, _: PageId) -> Result<(), CommandError> {
            Ok(())
        }
    }

    #[async_trait]
    impl worker_pool::NavigationEngine for StalledFollowWorker {
        async fn navigate(
            &self,
            _: &PageId,
            cmd: &types::NavigateCommand,
        ) -> Result<Vec<Evidence>, CommandError> {
            *self.url.lock().await = cmd.url.clone();
            Ok(vec![Evidence::Navigation {
                url: cmd.url.clone(),
                title: "Nav".into(),
            }])
        }
    }

    #[async_trait]
    impl worker_pool::ObservationEngine for StalledFollowWorker {
        async fn inspect(
            &self,
            _: &PageId,
            _: &types::InspectCommand,
        ) -> Result<Vec<Evidence>, CommandError> {
            let url = self.url.lock().await.clone();
            Ok(vec![Evidence::Inspection {
                selector: None,
                url,
                title: "Login".into(),
                text: "Open dashboard".into(),
                html: None,
                truncated: false,
            }])
        }

        async fn collect_candidates(
            &self,
            _: &PageId,
            _: &TargetSpec,
        ) -> Result<Vec<dom_engine::Candidate>, CommandError> {
            Ok(vec![dom_engine::Candidate {
                id: "c1".into(),
                css: Some("a#dash".into()),
                tag: Some("a".into()),
                test_id: None,
                role: Some("link".into()),
                name: Some("Open dashboard".into()),
                label: Some("Open dashboard".into()),
                text: "Open dashboard".into(),
                attributes: BTreeMap::new(),
                state: dom_engine::CandidateState {
                    attached: true,
                    visible: true,
                    enabled: true,
                },
                frame_path: Vec::new(),
            }])
        }

        async fn current_url(&self, _: &PageId) -> Option<String> {
            Some(self.url.lock().await.clone())
        }
    }

    #[async_trait]
    impl worker_pool::InputEngine for StalledFollowWorker {
        async fn click(
            &self,
            page_id: &PageId,
            _: &types::ClickCommand,
        ) -> Result<Vec<Evidence>, CommandError> {
            // Pause at the real command boundary while the registry changes.
            self.clicked.notify_one();
            self.resume.notified().await;
            Ok(vec![Evidence::Resolution {
                target: Box::new(TargetSpec {
                    role: Some("link".into()),
                    accessible_name: Some("Open dashboard".into()),
                    ..TargetSpec::default()
                }),
                fingerprint: Box::new(TargetFingerprint {
                    page_id: page_id.clone(),
                    frame: None,
                    role: Some("link".into()),
                    name: Some("Open dashboard".into()),
                    stable_attributes: BTreeMap::new(),
                }),
                candidates: Vec::new(),
                best_match_authorized: false,
            }])
        }
        async fn type_text(
            &self,
            _: &PageId,
            _: &types::TypeTextCommand,
        ) -> Result<Vec<Evidence>, CommandError> {
            Ok(Vec::new())
        }
    }

    struct StalledFollowFactory {
        root: PathBuf,
        clicked: Arc<tokio::sync::Notify>,
        resume: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl WorkerFactory for StalledFollowFactory {
        async fn launch(&self, _: &SessionId) -> Result<Arc<dyn BrowserWorker>, CommandError> {
            Ok(Arc::new(StalledFollowWorker {
                id: WorkerId::new(),
                profile: self.root.clone(),
                url: tokio::sync::Mutex::new("https://app.example.test/login".into()),
                clicked: self.clicked.clone(),
                resume: self.resume.clone(),
            }))
        }
    }

    let root = tempfile::tempdir().unwrap();
    let (store, _) = ContextStore::open(root.path(), "profile-nav-fail")
        .await
        .unwrap();
    let promotion = Arc::new(ContextPromotion::new(store));
    let journal = Arc::new(
        workflow_journal::JsonlJournal::open(root.path().join("commands.jsonl"))
            .await
            .unwrap(),
    );
    let clicked = Arc::new(tokio::sync::Notify::new());
    let resume = Arc::new(tokio::sync::Notify::new());
    let workers = Arc::new(WorkerPool::new(
        2,
        Arc::new(StalledFollowFactory {
            root: root.path().to_path_buf(),
            clicked: clicked.clone(),
            resume: resume.clone(),
        }),
    ));
    let runtime =
        page_runtime::PageRuntime::new(journal, workers).with_context_promotion(promotion.clone());

    let session = SessionId::new();
    let page = runtime.open_browser(session.clone()).await.unwrap();
    runtime
        .set_url(
            &page.id,
            "https://app.example.test/login".into(),
            "interactive",
        )
        .await
        .unwrap();

    let execution = runtime.execute(CommandEnvelope {
        schema_version: CommandEnvelope::SCHEMA_VERSION,
        command_id: CommandId::new(),
        workflow_id: WorkflowId::new(),
        attempt_id: AttemptId::new(),
        session_id: session,
        page_id: Some(page.id.clone()),
        deadline: types::WireTimestamp::now() + Duration::from_secs(30),
        command: RuntimeCommand::Intent(IntentCommand::Follow(FollowIntent {
            target_wait_ms: None,
            purpose: "open dashboard".into(),
            hints: IntentHints {
                accessible_name: Some("Open dashboard".into()),
                ..Default::default()
            },
            boundary: false,
            expected_destination: types::WaitForCommand {
                condition: types::WaitCondition::Url {
                    matcher: types::TextMatch::Contains("/dashboard".into()),
                },
                timeout_ms: 100,
            },
        })),
    });
    let update = async {
        clicked.notified().await;
        runtime
            .set_url(
                &page.id,
                "https://app.example.test/newer".into(),
                "interactive",
            )
            .await
            .unwrap();
        resume.notify_one();
    };
    let (outcome, ()) = tokio::join!(execution, update);
    assert!(
        matches!(
            outcome,
            CommandOutcome::Failed { .. } | CommandOutcome::NeedsReconciliation { .. }
        ),
        "expected failed follow outcome, got {outcome:?}"
    );

    // Failure must still demote / record failure_count under the source URL (/login).
    promotion.flush().await;
    drop(runtime);
    drop(promotion);
    let (reopened, _) = ContextStore::open(root.path(), "profile-nav-fail")
        .await
        .unwrap();
    let site = reopened.site("https://example.test").await.unwrap();
    let login_page = site.pages.get("/login").unwrap_or_else(|| {
        panic!(
            "expected failure recorded under /login, got {:?}",
            site.pages.keys().collect::<Vec<_>>()
        )
    });
    let control = &login_page.forms["page"].controls[0];
    assert_eq!(control.accessible_name, "Open dashboard");
    let stats = control.intents.get("follow").unwrap();
    assert_eq!(stats.failure_count, 1);
    assert_eq!(stats.success_count, 0);
    assert!(!site.pages.contains_key("/dashboard"));
}

#[tokio::test]
async fn neighbors_uses_the_winning_control_when_names_repeat_across_pages() {
    let (promotion, _temp) = promotion().await;
    let evidence = [
        resolution("Email address", None),
        Evidence::IntentExecution {
            record: record("fill", IntentResolutionPath::Deterministic),
        },
    ];
    let start = "https://app.example.test/account";
    promotion.record_outcome(Some(start), &evidence, true).await;
    promotion.record_outcome(Some(URL), &evidence, true).await;
    assert!(promotion
        .neighbors(Some(URL), "Email address")
        .await
        .is_none());
    promotion.record_outcome(Some(URL), &evidence, true).await;
    let result = promotion
        .neighbors(Some(URL), "Email address")
        .await
        .unwrap();
    assert_eq!(result.page_pattern, "/login");
}
