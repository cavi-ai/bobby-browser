use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use dom_engine::{Candidate, CandidateState};
use intent_engine::{
    IntentBrowser, IntentEngine, IntentOutcome, VisionAction, VisionAssist, VisionContext,
    VisionCorpus, VisionProposal, VisionProposeRequest,
};
use types::{
    CaptureScreenshotCommand, ClickCommand, CommandError, ErrorCode, Evidence, ExtractField,
    ExtractIntent, ExtractValueKind, IntentCommand, IntentHints, LocateIntent, PageId, TargetSpec,
    TypeTextCommand, UploadFilesCommand, WaitForCommand,
};

struct FakeVision {
    proposal: VisionProposal,
}

#[async_trait]
impl VisionAssist for FakeVision {
    async fn propose(
        &self,
        _request: VisionProposeRequest,
    ) -> Result<VisionProposal, CommandError> {
        Ok(self.proposal.clone())
    }
}

#[derive(Default)]
struct FakeBrowser {
    candidates: Vec<Candidate>,
    resolved_at_point: Option<(String, String)>,
    element_at_point_called: Arc<AtomicBool>,
    forbid_capture: bool,
}

#[async_trait]
impl IntentBrowser for FakeBrowser {
    async fn collect_candidates(
        &self,
        _page_id: &PageId,
        _target: &TargetSpec,
    ) -> Result<Vec<Candidate>, CommandError> {
        Ok(self.candidates.clone())
    }

    async fn click(
        &self,
        _page_id: &PageId,
        _command: &ClickCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        Err(unsupported("click"))
    }

    async fn click_xy(
        &self,
        _page_id: &PageId,
        _x: f64,
        _y: f64,
    ) -> Result<Vec<Evidence>, CommandError> {
        assert!(self.element_at_point_called.load(Ordering::SeqCst));
        Ok(vec![])
    }

    async fn element_at_point(
        &self,
        _page_id: &PageId,
        _x: f64,
        _y: f64,
    ) -> Result<Option<(String, String)>, CommandError> {
        assert!(
            !self.element_at_point_called.swap(true, Ordering::SeqCst),
            "direct hit should only be resolved before activation"
        );
        Ok(self.resolved_at_point.clone())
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
        _command: &WaitForCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        Err(unsupported("wait_for"))
    }

    async fn capture_screenshot(
        &self,
        _page_id: &PageId,
        _command: &CaptureScreenshotCommand,
    ) -> Result<(Vec<u8>, Vec<Evidence>), CommandError> {
        assert!(!self.forbid_capture);
        Ok((b"png-bytes".to_vec(), vec![]))
    }

    async fn capture_sanitized_screenshot(
        &self,
        _page_id: &PageId,
    ) -> Result<Vec<u8>, CommandError> {
        assert!(!self.forbid_capture);
        Ok(b"sanitized-png-bytes".to_vec())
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

fn candidate(role: &str, name: &str) -> Candidate {
    Candidate {
        id: name.into(),
        css: Some(format!("[aria-label='{name}']")),
        tag: None,
        test_id: None,
        role: Some(role.into()),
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

/// The locate asks for a link; the page only has buttons, so resolution
/// fails with candidates present and the escalation carries them.
fn unresolvable_locate() -> IntentCommand {
    IntentCommand::Locate(LocateIntent {
        purpose: "Continue to checkout".into(),
        hints: IntentHints {
            role: Some("link".into()),
            ..IntentHints::default()
        },
    })
}

fn read_records(dir: &std::path::Path) -> Vec<serde_json::Value> {
    std::fs::read_to_string(dir.join("vision-corpus.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("valid corpus jsonl"))
        .collect()
}

#[tokio::test]
async fn candidate_grounded_corpus_actions_are_index_only() {
    for action in [
        VisionAction::TypeIntoCandidate { index: 1 },
        VisionAction::ExtractFromCandidate { index: 1 },
    ] {
        let assist = Arc::new(FakeVision {
            proposal: VisionProposal {
                confidence: 0.10,
                action,
            },
        });
        let dir = tempfile::tempdir().unwrap();
        let corpus = VisionCorpus::new(dir.path()).unwrap();
        let outcome = IntentEngine::execute(
            &unresolvable_locate(),
            &PageId::new(),
            &FakeBrowser {
                candidates: vec![
                    candidate("button", "Continue"),
                    candidate("button", "Cancel"),
                ],
                resolved_at_point: None,
                element_at_point_called: Arc::new(AtomicBool::new(false)),
                forbid_capture: false,
            },
            &VisionContext {
                session_ok: true,
                capability_ok: true,
                assist: Some(assist),
                proposals: None,
                defer_escalation: false,
                prompt_context: None,
                corpus: Some(corpus),
                context_store: None,
            },
        )
        .await;
        assert!(matches!(outcome, IntentOutcome::Failed { .. }));

        let records = read_records(dir.path());
        assert!(records[0].get("targetIndex").is_none());
        let action = &records[0]["modelResponse"]["action"];
        assert!(matches!(
            action["kind"].as_str(),
            Some("typeIntoCandidate" | "extractFromCandidate")
        ));
        assert_eq!(action["index"], 1);
        assert!(action.get("text").is_none());
        assert!(action.get("value").is_none());
    }
}

#[tokio::test]
async fn completed_escalation_writes_a_corpus_record_with_target_index() {
    let assist = Arc::new(FakeVision {
        proposal: VisionProposal {
            confidence: 0.91,
            action: VisionAction::Click { x: 12.0, y: 34.0 },
        },
    });
    let element_at_point_called = Arc::new(AtomicBool::new(false));
    let browser = FakeBrowser {
        candidates: vec![
            candidate("button", "Continue"),
            candidate("button", "Cancel"),
        ],
        resolved_at_point: Some(("button".into(), "Continue".into())),
        element_at_point_called: element_at_point_called.clone(),
        forbid_capture: false,
    };
    let page_id = PageId::new();
    let dir = tempfile::tempdir().unwrap();
    let corpus = VisionCorpus::new(dir.path()).unwrap();

    let outcome = IntentEngine::execute(
        &unresolvable_locate(),
        &page_id,
        &browser,
        &VisionContext {
            session_ok: true,
            capability_ok: true,
            assist: Some(assist),
            proposals: None,
            defer_escalation: false,
            prompt_context: None,
            corpus: Some(corpus),
            context_store: None,
        },
    )
    .await;

    let IntentOutcome::Completed { .. } = outcome else {
        panic!("expected Completed, got {outcome:?}");
    };
    assert!(element_at_point_called.load(Ordering::SeqCst));

    let records = read_records(dir.path());
    assert_eq!(records.len(), 1, "one corpus record expected");
    let record = &records[0];
    assert_eq!(record["success"], true);
    assert_eq!(record["outcomeStage"], "visionFallback");
    assert_eq!(record["targetIndex"], 0);
    assert_eq!(record["resolvedElement"]["role"], "button");
    assert_eq!(record["resolvedElement"]["name"], "Continue");
    assert_eq!(record["stuck"], "targetMissing");
    assert_eq!(record["purpose"], "Continue to checkout");
    assert_eq!(
        record["modelResponse"]["action"],
        serde_json::json!({"kind": "clickCandidate", "index": 0})
    );
    assert_eq!(record["privacyVersion"], 1);
    let candidates = record["contextCandidates"].as_array().unwrap();
    assert_eq!(candidates.len(), 2);
    assert_eq!(candidates[0]["name"], "Continue");
    assert!(!record["imageB64"].as_str().unwrap().is_empty());
}

#[tokio::test]
async fn floor_rejection_writes_a_failed_record_without_resolution() {
    let assist = Arc::new(FakeVision {
        proposal: VisionProposal {
            confidence: 0.10,
            action: VisionAction::Click { x: 12.0, y: 34.0 },
        },
    });
    let element_at_point_called = Arc::new(AtomicBool::new(false));
    let browser = FakeBrowser {
        candidates: vec![candidate("button", "Continue")],
        resolved_at_point: None,
        element_at_point_called: element_at_point_called.clone(),
        forbid_capture: false,
    };
    let page_id = PageId::new();
    let dir = tempfile::tempdir().unwrap();
    let corpus = VisionCorpus::new(dir.path()).unwrap();

    let outcome = IntentEngine::execute(
        &unresolvable_locate(),
        &page_id,
        &browser,
        &VisionContext {
            session_ok: true,
            capability_ok: true,
            assist: Some(assist),
            proposals: None,
            defer_escalation: false,
            prompt_context: None,
            corpus: Some(corpus),
            context_store: None,
        },
    )
    .await;

    let IntentOutcome::Failed { .. } = outcome else {
        panic!("expected Failed, got {outcome:?}");
    };
    assert!(
        !element_at_point_called.load(Ordering::SeqCst),
        "resolution must not run for an unexecuted proposal"
    );

    let records = read_records(dir.path());
    assert_eq!(records.len(), 1);
    let record = &records[0];
    assert_eq!(record["success"], false);
    assert_eq!(record["outcomeStage"], "visionRejectionFloor");
    assert!(record.get("targetIndex").is_none() || record["targetIndex"].is_null());
}

#[tokio::test]
async fn no_corpus_configured_writes_nothing() {
    let assist = Arc::new(FakeVision {
        proposal: VisionProposal {
            confidence: 0.91,
            action: VisionAction::Click { x: 12.0, y: 34.0 },
        },
    });
    let browser = FakeBrowser {
        candidates: vec![candidate("button", "Continue")],
        resolved_at_point: Some(("button".into(), "Continue".into())),
        element_at_point_called: Arc::new(AtomicBool::new(false)),
        forbid_capture: false,
    };
    let page_id = PageId::new();

    let outcome = IntentEngine::execute(
        &unresolvable_locate(),
        &page_id,
        &browser,
        &VisionContext {
            session_ok: true,
            capability_ok: true,
            assist: Some(assist),
            proposals: None,
            defer_escalation: false,
            prompt_context: None,
            corpus: None,
            context_store: None,
        },
    )
    .await;
    let IntentOutcome::Completed { .. } = outcome else {
        panic!("expected Completed, got {outcome:?}");
    };
    // Nothing to assert on disk: the sink was never constructed. Reaching
    // Completed without a corpus is the regression guard for the
    // byte-identical default path.
    assert!(matches!(outcome, IntentOutcome::Completed { .. }));
}

#[tokio::test]
async fn extraction_and_selection_freeze_the_prompt_and_exclude_private_values() {
    let dir = tempfile::tempdir().unwrap();
    let corpus = VisionCorpus::new(dir.path()).unwrap();
    let command = IntentCommand::Extract(ExtractIntent {
        purpose: "Summary".into(),
        fields: vec![ExtractField {
            name: "summary".into(),
            purpose: "Account".into(),
            hints: IntentHints::default(),
            value: ExtractValueKind::Text,
        }],
    });
    let browser = FakeBrowser {
        candidates: vec![
            candidate("button", "Account"),
            candidate("button", "Account"),
        ],
        ..FakeBrowser::default()
    };
    for (command, action) in [
        (
            command.clone(),
            VisionAction::ExtractFromCandidate { index: 1 },
        ),
        (
            command.clone(),
            VisionAction::ExtractFromCandidate { index: 9 },
        ),
        (
            command,
            VisionAction::ExtractValue {
                value: "private extracted value".into(),
            },
        ),
        (
            unresolvable_locate(),
            VisionAction::ClickCandidate { index: 9 },
        ),
    ] {
        IntentEngine::execute(
            &command,
            &PageId::new(),
            &browser,
            &VisionContext {
                session_ok: true,
                capability_ok: true,
                assist: Some(Arc::new(FakeVision {
                    proposal: VisionProposal {
                        action,
                        confidence: 0.95,
                    },
                })),
                proposals: None,
                defer_escalation: false,
                prompt_context: None,
                corpus: Some(corpus.clone()),
                context_store: None,
            },
        )
        .await;
    }
    let rows = read_records(dir.path());
    assert_eq!(rows.len(), 4, "{rows:?}");
    for row in &rows {
        assert_eq!(
            row["contextCandidates"],
            serde_json::json!([
                {"role":"button","name":"Account"},
                {"role":"button","name":"Account"},
            ])
        );
        assert_eq!(row["privacyVersion"], 1);
        assert!(row.get("labelEvidence").is_none());
        assert!(!row.to_string().contains("private extracted value"));
    }
    // Two controls share role and name, so the selected one is excluded from training.
    assert_eq!(rows[0]["outcomeStage"], "visionTargetAmbiguous");
    for row in &rows {
        assert!(row.get("targetIndex").is_none());
    }
    assert_eq!(rows[2]["success"], true);
    for i in [1, 3] {
        assert_eq!(rows[i]["outcomeStage"], "visionActFailed");
        assert_eq!(rows[i]["success"], false);
    }
}

#[tokio::test]
async fn structural_capture_omits_frames_and_unapproved_text() {
    struct TextProvider;

    #[async_trait]
    impl VisionAssist for TextProvider {
        async fn needs_image(&self, _: &str, _: &[intent_engine::VisionPromptCandidate]) -> bool {
            false
        }
        async fn propose(
            &self,
            request: VisionProposeRequest,
        ) -> Result<VisionProposal, CommandError> {
            assert!(request.screenshot_png.is_none());
            assert!(request.corpus_screenshot_png.is_none());
            Ok(VisionProposal {
                confidence: 0.91,
                action: VisionAction::Click { x: 12., y: 34. },
            })
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let corpus = VisionCorpus::new(dir.path())
        .unwrap()
        .structural(Some("private-profile"));
    let browser = FakeBrowser {
        candidates: vec![
            candidate("button", "Continue"),
            candidate("button", "Save private note"),
        ],
        resolved_at_point: Some(("button".into(), "Continue".into())),
        forbid_capture: true,
        ..Default::default()
    };
    let outcome = IntentEngine::execute(
        &unresolvable_locate(),
        &PageId::new(),
        &browser,
        &VisionContext {
            session_ok: true,
            capability_ok: true,
            assist: Some(Arc::new(TextProvider)),
            proposals: None,
            defer_escalation: false,
            prompt_context: Some(intent_engine::VisionPromptContext {
                url: Some("https://private.example/account?q=secret".into()),
                ..Default::default()
            }),
            corpus: Some(corpus),
            context_store: None,
        },
    )
    .await;
    assert!(matches!(outcome, IntentOutcome::Completed { .. }));
    let row = &read_records(dir.path())[0];
    assert_eq!(row["corpusSchema"], "selector/1");
    assert_eq!(row["purpose"], "Continue to checkout");
    assert_eq!(row["targetIndex"], 0);
    assert_eq!(row["contextCandidates"][1]["name"], "[redacted]");
    assert!(!row.to_string().contains("private"));
    for key in ["imageB64", "contextUrl", "resolvedElement", "labelEvidence"] {
        assert!(row.get(key).is_none());
    }
    for key in ["runId", "siteId", "profileId"] {
        assert_eq!(row[key].as_str().unwrap().len(), 64);
    }
}

#[test]
fn inspection_counts_large_files_and_distinguishes_oversized_rows_from_torn_tails() {
    use std::io::Write;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vision-corpus.jsonl");
    let mut file = std::fs::File::create(&path).unwrap();
    let block = format!("{{\"imageB64\":\"{}\"}}\n", "a".repeat(65536));
    for _ in 0..300 {
        file.write_all(block.as_bytes()).unwrap();
    }
    file.write_all(b"{\"body\":\"").unwrap();
    std::io::copy(
        &mut std::io::Read::take(std::io::repeat(b'z'), 17 * 1024 * 1024),
        &mut file,
    )
    .unwrap();
    let health = VisionCorpus::inspect(&path).unwrap();
    assert_eq!(health.records, 300);
    assert!(health.torn_tail);
    assert_eq!(health.corrupt_line, None);
    file.write_all(b"\"}\n{").unwrap();
    let health = VisionCorpus::inspect(&path).unwrap();
    assert_eq!(health.records, 300);
    assert!(health.torn_tail);
    assert_eq!(health.corrupt_line, Some(301));
    assert_eq!(health.bytes, file.metadata().unwrap().len());
}

#[test]
fn concurrent_writers_append_whole_rows_and_preserve_a_torn_tail() {
    use intent_engine::CorpusLine;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vision-corpus.jsonl");
    std::thread::scope(|scope| {
        for worker in 0..8 {
            let path = &path;
            scope.spawn(move || {
                for sequence in 0..16 {
                    CorpusLine::encode(&serde_json::json!({
                        "worker": worker, "sequence": sequence, "data": "a".repeat(8192)
                    }))
                    .unwrap()
                    .append(path)
                    .unwrap();
                }
            });
        }
    });
    let rows = read_records(dir.path());
    assert_eq!(rows.len(), 128);
    let keys: std::collections::BTreeSet<_> = rows
        .iter()
        .map(|row| {
            (
                row["worker"].as_u64().unwrap(),
                row["sequence"].as_u64().unwrap(),
            )
        })
        .collect();
    assert_eq!(keys.len(), rows.len());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    }
    std::fs::write(&path, b"{").unwrap();
    assert!(CorpusLine::encode(&serde_json::json!({}))
        .unwrap()
        .append(&path)
        .is_err());
    assert_eq!(std::fs::read(path).unwrap(), b"{");
}
