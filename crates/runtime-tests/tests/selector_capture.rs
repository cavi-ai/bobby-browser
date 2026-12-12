//! Offline MLX integration. Only a test-owned site and disposable profile
//! reach the selector. No provider endpoint or user browser is required.
mod support;

use intent_engine::{
    VisionAction, VisionAssist, VisionPromptCandidate, VisionProposal, VisionProposeRequest,
};
use serde_json::{json, Value};
use std::{path::Path, process::Stdio, sync::Arc, time::Instant};
use support::rig::{self, Live, Rig};
use test_site::{FixtureSite, Route};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdout},
    sync::Mutex,
};

// The actual V1 provider runs over a private pipe for this test only.
struct LocalSelector(Mutex<(Child, BufReader<ChildStdout>)>);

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
    result = provider.propose(ProposeRequest.from_dict(json.loads(line)))
    result.validate()
    print(json.dumps(result.to_dict()))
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
        Self(Mutex::new((child, reader)))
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
        assert!(request.screenshot_png.is_none() && request.corpus_screenshot_png.is_none());
        assert_eq!(request.stuck, intent_engine::StuckKind::TargetMissing);
        let body = json!({"intentKind":request.intent_kind,"purpose":request.purpose,"stuck":"targetMissing","context":request.context});
        let mut provider = self.0.lock().await;
        provider
            .0
            .stdin
            .as_mut()
            .unwrap()
            .write_all(format!("{body}\n").as_bytes())
            .await
            .unwrap();
        let mut response = String::new();
        provider.1.read_line(&mut response).await.unwrap();
        let result: Value = serde_json::from_str(&response).unwrap();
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
#[ignore = "requires installed Chromium, MLX Python and cached V1 base model"]
async fn verified_selector_capture() {
    tokio::time::timeout(std::time::Duration::from_secs(360), Box::pin(capture()))
        .await
        .expect("bounded capture");
}

async fn capture() {
    let site=FixtureSite::spawn(vec![
        ("/first",Route::Html(r#"<button>Cancel</button><button onclick="location='/done'">Continue</button>"#.into())),
        ("/second",Route::Html(r#"<button onclick="location='/done'">Continue</button><button>Back</button><button>Help</button>"#.into())),
        ("/third",Route::Html(r#"<button>Save</button><button>Back</button><button onclick="location='/done'">Continue</button>"#.into())),
        ("/done",Route::Html("<h1>Finished</h1>".into()))
    ]).await;
    let provider = Arc::new(LocalSelector::start().await);
    let directory = tempfile::tempdir().unwrap();
    let mut records = Vec::new();
    let mut times = [Vec::new(), Vec::new()];
    let file = directory.path().join("vision-corpus.jsonl");
    for (i, path) in ["/first", "/second", "/third", "/first"]
        .into_iter()
        .enumerate()
    {
        // Alternate ordering to avoid always giving the second call to
        // one variant. No model or browser state is changed by recording.
        for enabled in [i % 2 == 1, i % 2 == 0] {
            let before = site.hits("/done");
            let length = std::fs::metadata(&file).map(|m| m.len()).unwrap_or(0);
            let root = tempfile::tempdir().unwrap();
            let mut config = rig::config(root.path(), vec![]);
            config.browser.executable = std::env::var_os("BOBBY_CHROME_EXECUTABLE").map(Into::into);
            config.vision.corpus_dir = enabled.then(|| directory.path().into());
            config.vision.corpus_mode = config::VisionCorpusMode::Structural;
            let factory = Arc::new(worker_pool::ChromiumWorkerFactory::new(
                config.browser.clone(),
            ));
            let service = sdk_core::RuntimeService::build_with_profile_and_vision(
                &config,
                factory,
                "selector-fixture",
                Some(provider.clone()),
            )
            .await
            .unwrap();
            let capabilities = interface_conformance::live::all_capabilities()
                .into_iter()
                .chain([types::Capability::VisionAssist])
                .collect();
            let rig = Rig::serve_with(root, service, None, capabilities, vec![]).await;
            let started=rig.tool("workflow_start",json!({"profile":"selector-fixture","url":site.url(path),"executionPolicy":{"visionAssist":true}})).await;
            let live = Live::started(&rig, started);
            let start = Instant::now();
            let result=live.call("intent_follow",json!({"purpose":"Continue","hints":{"role":"link","accessibleName":"Continue"},
            "expectedState":{"condition":{"kind":"url","matcher":{"kind":"contains","value":"/done"}},"timeoutMs":5000}})).await;
            assert_eq!(result["status"], "completed", "{result}");
            let micros = start.elapsed().as_micros();
            assert_eq!(site.hits("/done"), before + 1);
            times[usize::from(enabled)].push(micros);
            live.close().await;
            let after = std::fs::metadata(&file).map(|m| m.len()).unwrap_or(0);
            eprintln!("capture visit={i} enabled={enabled} invocation_us={micros} destination_writes=1 image_bytes=0 stored_bytes={}",after-length);
            if !enabled {
                assert_eq!(length, after);
                continue;
            }
            let data = std::fs::read_to_string(&file).unwrap();
            assert_eq!(data.lines().count(), i + 1);
            let mut record: Value = serde_json::from_str(data.lines().last().unwrap()).unwrap();
            assert_eq!(record["corpusSchema"], "selector/1");
            assert!(
                record["profileId"].is_string() && record["siteId"].is_string(),
                "{record}"
            );
            for forbidden in ["imageB64", "contextUrl", "labelEvidence"] {
                assert!(record.get(forbidden).is_none());
            }
            let index = record["targetIndex"].as_u64().unwrap() as usize;
            assert_eq!(record["contextCandidates"][index]["name"], "Continue");
            // Only this fixture's Continue button can reach /done. Join the
            // independent receipt on a copy and keep the engine output unlabelled.
            record["labelEvidence"] = json!("verifiedTarget");
            record["journey"] = json!(if i == 2 { "unseen" } else { "primary" });
            records.push(record);
        }
    }
    for (mode, mut durations) in ["off", "structural"].into_iter().zip(times) {
        durations.sort_unstable();
        eprintln!(
            "capture mode={mode} n=4 p50_us={} p95_us={}",
            durations[1], durations[3]
        );
    }
    let mut check =
        tokio::process::Command::new(std::env::var_os("BOBBY_SELECTOR_PYTHON").unwrap())
            .current_dir(
                Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/vision-mlx/training"),
            )
            .args([
                "-c",
                r#"
import json, sys
from corpus import supervised_examples
from corpus_split import grouped_split, split_manifest
records = supervised_examples(json.load(sys.stdin), "v1")
assert len(records) == 4
grouped_split(records[:2], .5, 42, "v1")
split_manifest(records[:2], records[2:3], "unseen-layout")
split_manifest(records[:3], records[3:], "later-visit")
print("eligible=4 train=1 validation=1 unseen=1 later=1")
"#,
            ])
            .stdin(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
    check
        .stdin
        .take()
        .unwrap()
        .write_all(&serde_json::to_vec(&records).unwrap())
        .await
        .unwrap();
    assert!(check.wait().await.unwrap().success());
}
