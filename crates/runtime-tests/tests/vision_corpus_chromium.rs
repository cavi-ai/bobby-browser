//! Component regression for point grounding. The proposal follows the marked
//! control in screenshot pixels before the page replaces that control.
mod support;

use serde_json::{json, Value};
use support::rig::{Live, Rig};
use test_site::{FixtureSite, Route};

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires installed Chrome or Chromium"]
async fn coordinate_corpus_uses_the_control_before_replacement() {
    let dir = tempfile::tempdir().unwrap();
    let endpoint = runtime_tests::pointing_vision_node().await;
    let rig = Rig::chromium_with_vision_config(&endpoint, 2., |config| {
        config.vision.corpus_dir = Some(dir.path().to_owned());
    })
    .await;
    for (index, other) in ["Cancel", "Save"].iter().enumerate() {
        // Higher lexical overlap must not let text inputs crowd both
        // clickable controls out of the ten-slot follow window.
        let fields = r#"<input aria-label="Continue">"#.repeat(12);
        let html = format!(
            r#"<!doctype html><title>Step</title>{fields}
            <button id="go" style="position:fixed;left:100px;top:90px;width:160px;height:60px;background:#ff00aa">Save</button>
            <button>{other}</button>
            <p role="status" aria-label="Result" id="result">idle</p>
            <script>
              document.getElementById("go").onclick = event => {{
                if (!event.isTrusted) return;
                const replacement = event.currentTarget.cloneNode(false);
                replacement.textContent = "Delete";
                event.currentTarget.replaceWith(replacement);
                document.getElementById("result").textContent = "replaced with " + replacement.textContent;
              }};
            </script>"#
        );
        let site = FixtureSite::spawn(vec![("/step", Route::Html(html))]).await;
        let started = rig.tool("workflow_start", json!({
            "profile":"site-regressions", "url":site.url("/step"), "executionPolicy":{"visionAssist":true}
        })).await;
        assert_eq!(started["status"], "completed", "{started}");
        let live = Live::started(&rig, started);
        let condition = json!({"condition":{"kind":"text",
            "target":{"role":"status","accessibleName":"Result"},
            "matcher":{"kind":"contains","value":"replaced with Delete"}},"timeoutMs":5000});
        let followed = live
            .call(
                "intent_follow",
                json!({
                    "purpose":"Continue","hints":{"role":"link","accessibleName":"Continue"},
                    "expectedState":condition
                }),
            )
            .await;
        assert_eq!(followed["status"], "completed", "{followed}");

        let bytes = std::fs::read_to_string(dir.path().join("vision-corpus.jsonl")).unwrap();
        let mut row: Value = serde_json::from_str(bytes.lines().nth(index).unwrap()).unwrap();
        row.as_object_mut().unwrap().remove("imageB64");
        assert_eq!(row["resolvedElement"]["name"], "Save", "{row}");
        let observed = live.call("wait_for", condition).await;
        assert_eq!(observed["status"], "completed", "{observed}");
        live.close().await;
        let names: Vec<_> = row["contextCandidates"]
            .as_array()
            .unwrap()
            .iter()
            .map(|candidate| candidate["name"].as_str().unwrap())
            .collect();
        assert_eq!(names.len(), 2, "{row}");
        assert_eq!(
            names.iter().filter(|&&name| name == "Save").count(),
            index + 1
        );
        if index == 0 {
            let i = row["targetIndex"].as_u64().unwrap() as usize;
            assert_eq!(row["contextCandidates"][i]["name"], "Save");
        } else {
            assert!(row.get("targetIndex").is_none(), "{row}");
        }
    }
}
