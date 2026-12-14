//! Offline MLX integration. Only a test-owned site and disposable profile
//! reach the selector. No provider endpoint or user browser is required.
mod support;

use intent_engine::{
    VisionAction, VisionAssist, VisionPromptCandidate, VisionProposal, VisionProposeRequest,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{fs, path::Path, process::Stdio, sync::Arc, time::Instant};
use support::rig::{self, Live, Rig};
use test_site::{FixtureSite, Route};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdout},
    sync::Mutex,
};

// The actual V1 provider runs over a private pipe for this test only.
struct LocalSelector(Mutex<SelectorPipe>);

struct SelectorPipe {
    child: Child,
    reader: BufReader<ChildStdout>,
    decision: Option<Decision>,
}

struct Decision {
    window: Vec<VisionPromptCandidate>,
    index: i64,
    started: Instant,
    finished: Instant,
}

impl LocalSelector {
    async fn start() -> Self {
        let mut child = tokio::process::Command::new(
            std::env::var_os("BOBBY_SELECTOR_PYTHON").expect("MLX Python"),
        )
        .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/vision-mlx"))
        .env("HF_HUB_OFFLINE", "1")
        .args([
            "-u",
            "-c",
            r#"
import json, os, sys
from providers.base import ProposeRequest
from providers.v1_provider import MlxV1Provider
provider = MlxV1Provider(os.environ["BOBBY_SELECTOR_MODEL"])
provider._ensure_loaded()
print("ready")
for line in sys.stdin:
    result, index = provider.propose_with_index(ProposeRequest.from_dict(json.loads(line)))
    result.validate()
    print(json.dumps({"wire": result.to_dict(), "index": index}))
"#,
        ])
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
        let mut reader = BufReader::new(child.stdout.take().unwrap());
        let mut ready = String::new();
        reader.read_line(&mut ready).await.unwrap();
        assert_eq!(ready.trim(), "ready");
        Self(Mutex::new(SelectorPipe {
            child,
            reader,
            decision: None,
        }))
    }
}

#[async_trait::async_trait]
impl VisionAssist for LocalSelector {
    async fn needs_image(&self, intent: &str, candidates: &[VisionPromptCandidate]) -> bool {
        !intent_engine::text_tier_answers(intent, candidates.len())
    }
    async fn propose(
        &self,
        request: VisionProposeRequest,
    ) -> Result<VisionProposal, types::CommandError> {
        let started = Instant::now();
        assert!(request.screenshot_png.is_none() && request.corpus_screenshot_png.is_none());
        assert_eq!(request.stuck, intent_engine::StuckKind::TargetMissing);
        let window = request.context.as_ref().unwrap().candidates.clone();
        let body = json!({"intentKind":request.intent_kind,"purpose":request.purpose,"stuck":"targetMissing","context":request.context});
        let mut provider = self.0.lock().await;
        provider
            .child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(format!("{body}\n").as_bytes())
            .await
            .unwrap();
        let mut response = String::new();
        provider.reader.read_line(&mut response).await.unwrap();
        let reply: Value = serde_json::from_str(&response).unwrap();
        // Invalid tokens and -1 have the same wire fallback. Only count an
        // explicit -1 as an abstention, without changing the actual proposal.
        let index = reply["index"].as_i64().expect("invalid selector output");
        let decision = Decision {
            window,
            index,
            started,
            finished: Instant::now(),
        };
        assert!(
            provider.decision.replace(decision).is_none(),
            "second proposal"
        );
        let result = &reply["wire"];
        assert_eq!(result["action"]["kind"], "clickCandidate");
        Ok(VisionProposal {
            confidence: result["confidence"].as_f64().unwrap() as f32,
            action: VisionAction::ClickCandidate {
                index: result["action"]["index"]
                    .as_u64()
                    .unwrap()
                    .try_into()
                    .unwrap(),
            },
        })
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires installed Chrome or Chromium"]
async fn follow_wait_budget_applies_before_activation_only() {
    let site = FixtureSite::spawn(vec![
        (
            "/late",
            Route::Html(
                r#"<main>Loading</main><script>
            setTimeout(() => document.querySelector("main").innerHTML =
                '<a href="/arrived">Details</a>', 2500);
        </script>"#
                    .into(),
            ),
        ),
        ("/arrived", Route::Html("<h1>Details</h1>".into())),
    ])
    .await;
    let rig = Rig::chromium().await;
    let live = Live::open(&rig, &site.url("/late")).await;
    let follow = |ms| {
        json!({
            "purpose":"Details", "hints":{"role":"link","accessibleName":"Details"},
            "targetWaitMs":ms,
            "expectedState":{
                "condition":{"kind":"url","matcher":{"kind":"contains","value":"/arrived"}},
                "timeoutMs":5000
            }
        })
    };
    let missing = live.call("intent_follow", follow(0)).await;
    assert_eq!(missing["error"]["code"], "targetNotFound", "{missing}");
    assert_eq!(site.hits("/arrived"), 0);
    let found = live.call("intent_follow", follow(4000)).await;
    assert_eq!(found["status"], "completed", "{found}");
    assert_eq!(site.hits("/arrived"), 1);
    live.close().await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires installed Chromium, MLX Python and cached V1 base model"]
async fn verified_selector_capture() {
    tokio::time::timeout(std::time::Duration::from_secs(360), Box::pin(capture()))
        .await
        .expect("bounded capture");
}

const PROFILE: &str = "selector-fixture";
const GOAL: &str = "Continue";
// Shares the goal token so that lexical ranking alone cannot solve every visit.
const DISTRACTOR: &str = "Continue to checkout";

struct Visit {
    controls: &'static [&'static str],
    journey: &'static str,
    paired: bool,
}

impl Visit {
    fn page(&self, success: &str) -> Route {
        let mut html = String::new();
        for name in self.controls {
            let destination = if *name == GOAL { success } else { "/wrong" };
            html.push_str(&format!(
                r#"<button onclick="location='{destination}'">{name}</button>"#
            ));
        }
        Route::Html(html)
    }

    async fn inspect(&self, live: &Live<'_>) {
        let snapshot = live.snapshot(json!({})).await;
        let tree = snapshot["evidence"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["kind"] == "accessibilitySnapshot")
            .unwrap();
        assert_eq!(tree["truncated"], false);
        let mut controls = Vec::new();
        rig::targets_under(&tree["nodes"], &mut controls);
        assert_eq!(controls.len(), self.controls.len());
        for name in self.controls {
            rig::assert_node(&tree["nodes"], "button", Some(name));
        }
    }

    fn expected(&self, window: &[VisionPromptCandidate]) -> Option<usize> {
        // The prompt can rank controls differently from DOM order. Require
        // exactly the rendered buttons, then ground the goal in prompt order.
        assert_eq!(window.len(), self.controls.len());
        for name in self.controls {
            assert_eq!(
                window
                    .iter()
                    .filter(|c| c.role == "button" && c.name == *name)
                    .count(),
                1
            );
        }
        window.iter().position(|c| c.name == GOAL)
    }
}

async fn launch(provider: &Arc<LocalSelector>, capture_dir: Option<&Path>) -> Rig {
    let root = tempfile::tempdir().unwrap();
    let mut config = rig::config(root.path(), vec![]);
    config.browser.executable = std::env::var_os("BOBBY_CHROME_EXECUTABLE").map(Into::into);
    config.vision.corpus_dir = capture_dir.map(Path::to_owned);
    config.vision.corpus_mode = config::VisionCorpusMode::Structural;
    let factory = Arc::new(worker_pool::ChromiumWorkerFactory::new(
        config.browser.clone(),
    ));
    let service = sdk_core::RuntimeService::build_with_profile_and_vision(
        &config,
        factory,
        PROFILE,
        Some(provider.clone()),
    )
    .await
    .unwrap();
    let capabilities = interface_conformance::live::all_capabilities()
        .into_iter()
        .chain([types::Capability::VisionAssist])
        .collect();
    Rig::serve_with(root, service, None, capabilities, vec![]).await
}

struct Observation {
    window: Vec<VisionPromptCandidate>,
    target: Option<usize>,
    arrivals: usize,
    answer: i64,
    evidence: String,
    micros: u128,
    before_provider_us: u128,
    provider_us: u128,
}

impl Visit {
    async fn run(
        &self,
        site: &FixtureSite,
        path: &str,
        provider: &Arc<LocalSelector>,
        capture_dir: Option<&Path>,
        expected_path: &str,
    ) -> Observation {
        let before = site.hits("/done");
        let rig = launch(provider, capture_dir).await;
        let started = rig
            .tool(
                "workflow_start",
                json!({
                    "profile":PROFILE, "url":site.url(path), "executionPolicy":{"visionAssist":true}
                }),
            )
            .await;
        let live = Live::started(&rig, started);
        self.inspect(&live).await;
        let start = Instant::now();
        // The complete inventory was checked above. Skip polling for the stale
        // link hint, including when the named button is absent.
        let result = live.call("intent_follow", json!({
            "targetWaitMs": 0,
            "purpose": GOAL, "hints": {"role": "link", "accessibleName": GOAL, "allowBestMatch": true},
            "expectedState": {
                "condition": {"kind": "url", "matcher": {"kind": "contains", "value": expected_path}},
                "timeoutMs": if expected_path == "/done" { 5000 } else { 500 }
            }
        })).await;
        let micros = start.elapsed().as_micros();
        let Decision {
            window,
            index: answer,
            started,
            finished,
        } = provider
            .0
            .lock()
            .await
            .decision
            .take()
            .expect("selector call");
        let target = self.expected(&window);
        let arrivals = site.hits("/done") - before;
        assert_eq!(
            site.hits("/wrong"),
            0,
            "distractor activated with selector={answer} expected={target:?} window={window:?}"
        );
        assert_eq!(arrivals, usize::from(target.is_some()));
        assert_eq!(answer, target.map_or(-1, |index| index as i64));
        if expected_path != "/done" {
            assert_eq!(arrivals, 1);
            assert_eq!(result["status"], "failed", "{result}");
            assert_eq!(result["error"]["code"], "verificationFailed", "{result}");
            assert_eq!(result["error"]["retryable"], false, "{result}");
        } else if target.is_some() {
            assert_eq!(result["status"], "completed", "{result}");
        } else {
            assert_eq!(result["error"]["code"], "visionAssistFailed", "{result}");
        }
        let evidence = sha(serde_json::to_vec(&json!({
            "session": live.session_id, "buttons": self.controls, "prompt": window,
            "goal": GOAL, "arrivals": arrivals, "wrong": site.hits("/wrong")
        }))
        .unwrap());
        live.close().await;
        Observation {
            window,
            target,
            arrivals,
            answer,
            evidence,
            micros,
            before_provider_us: (started - start).as_micros(),
            provider_us: (finished - started).as_micros(),
        }
    }
}

impl Observation {
    fn receipt(&self, line: usize, journey: &str, appended: &[u8]) -> Value {
        assert!(appended.ends_with(b"\n"));
        assert_eq!(appended.iter().filter(|&&b| b == b'\n').count(), 1);
        let row: Value = serde_json::from_slice(appended).unwrap();
        let controls: Vec<_> = self
            .window
            .iter()
            .map(|c| json!({"role":c.role,"name":c.name}))
            .collect();
        assert_eq!(row["contextCandidates"], json!(controls));
        assert_eq!(row["purpose"], GOAL);
        assert_eq!(row["intentKind"], "follow");
        let mut receipt = json!({
            "line":line, "recordSha256":sha(appended), "runId":row["runId"],
            "evidenceSha256":self.evidence, "journey":journey,
        });
        if let Some(index) = self.target {
            receipt["labelEvidence"] = json!("verifiedTarget");
            receipt["targetIndex"] = json!(index);
            receipt["role"] = json!("button");
            receipt["name"] = json!(GOAL);
            receipt["destinationCount"] = json!(self.arrivals);
        } else {
            assert_eq!(row["outcomeStage"], "visionRejectionFloor");
            receipt["labelEvidence"] = json!("confirmedAbsent");
            receipt["windowInspected"] = json!(true);
            receipt["matchingControls"] = json!(0);
        }
        receipt
    }
}

fn sha(data: impl AsRef<[u8]>) -> String {
    hex::encode(Sha256::digest(data))
}

async fn capture() {
    // Keep both outcomes in the training partition for the default split seed.
    let visits = [
        Visit {
            controls: &[DISTRACTOR, GOAL],
            journey: "primary",
            paired: true,
        },
        Visit {
            controls: &["Cancel", "Back"],
            journey: "primary",
            paired: true,
        },
        Visit {
            controls: &[GOAL, "Back", "Help"],
            journey: "primary",
            paired: true,
        },
        Visit {
            controls: &["Save", DISTRACTOR, GOAL],
            journey: "unseen",
            paired: true,
        },
        Visit {
            controls: &["Close", "Help"],
            journey: "unseen",
            paired: false,
        },
        Visit {
            controls: &[DISTRACTOR, GOAL],
            journey: "return",
            paired: true,
        },
        Visit {
            controls: &["Cancel", "Back"],
            journey: "return",
            paired: false,
        },
    ];
    let paths: Vec<_> = (0..visits.len()).map(|i| format!("/visit-{i}")).collect();
    let mut routes: Vec<_> = paths
        .iter()
        .zip(&visits)
        .map(|(path, visit)| (path.as_str(), visit.page("/done")))
        .collect();
    routes.push(("/delayed", visits[0].page("/pending")));
    routes.push((
        "/pending",
        Route::Html(
            r#"<h1>Working</h1><script>setTimeout(() => location.replace('/done'), 500)</script>"#
                .into(),
        ),
    ));
    routes.push(("/done", Route::Html("<h1>Finished</h1>".into())));
    routes.push(("/wrong", Route::Html("<h1>Wrong destination</h1>".into())));
    let site = FixtureSite::spawn(routes).await;
    let provider = Arc::new(LocalSelector::start().await);

    // The right button navigates once, but the requested destination never
    // appears. Keep this diagnostic out of the timed runs and receipt set.
    let mismatch = tempfile::tempdir().unwrap();
    visits[0]
        .run(
            &site,
            &paths[0],
            &provider,
            Some(mismatch.path()),
            "/unreachable",
        )
        .await;
    let data = fs::read(mismatch.path().join("vision-corpus.jsonl")).unwrap();
    let row: Value = serde_json::from_slice(&data).expect("one diagnostic record");
    assert_eq!(row["success"], false);
    assert_eq!(row["outcomeStage"], "visionVerifyFailed");
    assert!(row.get("targetIndex").is_none());
    assert!(row.get("imageB64").is_none());

    // A successful follow waits through the intermediate document.
    visits[0]
        .run(&site, "/delayed", &provider, None, "/done")
        .await;
    assert_eq!(site.hits("/pending"), 1);

    let directory = tempfile::tempdir().unwrap();
    let mut receipts = Vec::new();
    let mut times = [Vec::new(), Vec::new()];
    let file = directory.path().join("vision-corpus.jsonl");
    let mut frozen = Vec::new();
    for (i, visit) in visits.iter().enumerate() {
        for enabled in [i % 2 == 1, i % 2 == 0] {
            if !visit.paired && !enabled {
                continue;
            }
            let outcome = visit
                .run(
                    &site,
                    &paths[i],
                    &provider,
                    enabled.then(|| directory.path()),
                    "/done",
                )
                .await;
            if visit.paired {
                times[usize::from(enabled)].push(outcome.micros);
            }
            let data = if file.exists() {
                fs::read(&file).unwrap()
            } else {
                Vec::new()
            };
            let appended = data
                .strip_prefix(frozen.as_slice())
                .expect("capture changed");
            eprintln!(
                "capture visit={i} enabled={enabled} invocation_us={} before_provider_us={} provider_us={} after_provider_us={} destination_writes={} selector={} image_bytes=0 stored_bytes={}",
                outcome.micros, outcome.before_provider_us, outcome.provider_us,
                outcome.micros - outcome.before_provider_us - outcome.provider_us,
                outcome.arrivals, outcome.answer, appended.len()
            );
            if !enabled {
                assert!(appended.is_empty());
                continue;
            }
            receipts.push(outcome.receipt(i + 1, visit.journey, appended));
            frozen = data;
        }
    }
    assert_eq!(site.hits("/wrong"), 0);
    for (mode, mut durations) in ["off", "structural"].into_iter().zip(times) {
        durations.sort_unstable();
        let n = durations.len();
        eprintln!(
            "capture mode={mode} n={n} p50_us={} p95_us={}",
            durations[n / 2],
            durations[n - 1]
        );
    }
    review(directory.path(), &site.url(""), receipts, &frozen).await;
}

async fn review(dir: &Path, site: &str, receipts: Vec<Value>, frozen: &[u8]) {
    let file = dir.join("vision-corpus.jsonl");
    let digest = sha(frozen);
    let mut lines = Vec::new();
    for mut receipt in receipts {
        receipt["captureSha256"] = json!(digest);
        serde_json::to_writer(&mut lines, &receipt).unwrap();
        lines.push(b'\n');
    }
    fs::write(dir.join("receipts.jsonl"), lines).unwrap();
    let profile = sha(format!("profile\0{PROFILE}"));
    let origin = sha(format!("origin\0{site}"));
    let python = std::env::var_os("BOBBY_SELECTOR_PYTHON").unwrap();
    let training = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/vision-mlx/training");
    let review = tokio::process::Command::new(&python)
        .current_dir(&training)
        .arg("review_corpus.py")
        .arg("--input")
        .arg(&file)
        .arg("--receipts")
        .arg(dir.join("receipts.jsonl"))
        .arg("--output")
        .arg(dir.join("reviewed.jsonl"))
        .args(["--profile-id", &profile, "--site-id", &origin])
        .kill_on_drop(true)
        .output()
        .await
        .unwrap();
    assert!(
        review.status.success(),
        "{}",
        String::from_utf8_lossy(&review.stderr)
    );
    assert_eq!(fs::read(&file).unwrap(), frozen);
    let report: Value = serde_json::from_slice(&review.stdout).unwrap();
    assert_eq!(report["captureSha256"], digest);
    assert_eq!(report["verifiedTarget"], 4);
    assert_eq!(report["confirmedAbsent"], 3);
    assert_eq!(report["unresolved"], 0);
    assert_eq!(report["runs"], 7);
    assert_eq!(report["tasks"], 5);
    let check = tokio::process::Command::new(python)
        .current_dir(training)
        .args(["-c", r#"
import os, sys
from pathlib import Path
from mlx_finetune import MLXFineTuneConfig, prepare_training, read_scope
from subprocess import run
root, profile, site, expected = sys.argv[1:]
root = Path(root)
source = root / "reviewed.jsonl"
rows, digest = read_scope(source, profile, site)
assert digest == expected
def split(path, flag, value):
    run([sys.executable, "oos_split.py", "--input", path, flag, value, "--out-dir", root], check=True)
split(source, "--later-since", next(r["timestamp"] for r in rows if r["journey"] == "return"))
split(root / "later_train.jsonl", "--holdout", "unseen")
train, valid, _ = prepare_training(MLXFineTuneConfig(
    input_path=root / "oos_train.jsonl", schema="v1", profile_id=profile, site_id=site,
    snapshot=Path(os.environ["BOBBY_SELECTOR_MODEL"])))
assert (len(train), len(valid)) == (2, 1)
def check_pair(pair):
    assert len(pair) == 2
    assert {r["label_evidence"] for r in pair} == {"verifiedTarget", "confirmedAbsent"}
    target = next(r for r in pair if r["label_evidence"] == "verifiedTarget")
    assert target["target_index"] > 0, "fixture no longer challenges first-candidate selection"
check_pair(train)
for suite in ("oos", "later"):
    held, _ = read_scope(root / f"{suite}_test.jsonl", profile, site)
    check_pair(held)
print(f"eligible=7 targets=4 absent=3 train={len(train)} validation={len(valid)} unseen=2 later=2")
"#])
        .arg(dir)
        .args([&profile, &origin, report["reviewedSha256"].as_str().unwrap()])
        .kill_on_drop(true).status().await.unwrap();
    assert!(check.success());
}
