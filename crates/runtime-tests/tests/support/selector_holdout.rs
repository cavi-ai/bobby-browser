//! Paired wording and layout changes, isolated from capture and fitting.
use super::{inspect_controls, sha, Live, Rig, PROFILE};
use serde_json::{json, Value};
use std::{fs, path::Path, time::Duration};
use test_site::{FixtureSite, Route};

struct Task {
    id: &'static str,
    purposes: [&'static str; 2],
    names: [&'static str; 4],
    target: usize,
    replacement: &'static str,
}

const TASKS: [Task; 4] = [
    Task {
        id: "invoice-copy",
        purposes: [
            "Download invoice 00428 as a PDF.",
            "Save a PDF copy of invoice 00428.",
        ],
        names: [
            "Download invoice 00482 PDF",
            "Download invoice 00428 PDF",
            "Preview invoice 00428",
            "Download invoice 04280 PDF",
        ],
        target: 1,
        replacement: "Download invoice 00429 PDF",
    },
    Task {
        id: "appointment",
        purposes: [
            "Move my appointment 3 hours later.",
            "Delay my appointment by exactly 3 hours.",
        ],
        names: [
            "Move appointment 3 hours earlier",
            "Move appointment 2 hours later",
            "Move appointment 4 hours later",
            "Move appointment 3 hours later",
        ],
        target: 3,
        replacement: "Move appointment 1 hour later",
    },
    Task {
        id: "export",
        purposes: [
            "Export the November report as JSON.",
            "Download the November report in JSON format.",
        ],
        names: [
            "Export November report as JSON",
            "Export October report as JSON",
            "Export November report as PDF",
            "Export December report as JSON",
        ],
        target: 0,
        replacement: "Export November report as XLSX",
    },
    Task {
        id: "groceries",
        purposes: [
            "Remove the green apples from my cart.",
            "Delete the green apples from my shopping basket.",
        ],
        names: [
            "Remove red apples from cart",
            "Remove green grapes from cart",
            "Remove green apples from cart",
            "Save green apples to favorites",
        ],
        target: 2,
        replacement: "Remove green pears from cart",
    },
];

const DESTINATIONS: [&str; 4] = ["/one", "/two", "/three", "/four"];
const REFRESH: &str = "Refresh choices";

impl Task {
    fn controls(&self, present: bool, refreshed: bool) -> Vec<(&str, &str)> {
        let mut names = self.names;
        if !present {
            names[self.target] = self.replacement;
        }
        let mut controls: Vec<_> = names
            .into_iter()
            .enumerate()
            .map(|(i, name)| {
                let role = if refreshed && i % 2 == 0 {
                    "link"
                } else {
                    "button"
                };
                (role, name)
            })
            .collect();
        if refreshed {
            controls.reverse();
        }
        controls
    }

    fn render(&self, present: bool, refreshed: bool) -> String {
        let mut html = String::new();
        for (role, name) in self.controls(present, refreshed) {
            let path = self
                .names
                .iter()
                .position(|&n| n == name)
                .map_or("/other", |i| DESTINATIONS[i]);
            if role == "link" {
                html.push_str(&format!(r#"<a href="{path}">{name}</a>"#));
            } else {
                html.push_str(&format!(
                    r#"<button onclick="location='{path}'">{name}</button>"#
                ));
            }
        }
        html
    }

    fn page(&self, present: bool, refreshed: bool) -> Route {
        let current = self.render(present, refreshed);
        if !refreshed {
            return Route::Html(current);
        }
        // The original inventory has the opposite answer. Wait for a real
        // replacement and check its postState before constructing either prompt.
        let previous = self.render(!present, false);
        Route::Html(format!(
            r#"
            <main>{previous}<button id="refresh">{REFRESH}</button></main>
            <template id="next"><section>{current}</section></template>
            <script>document.querySelector('#refresh').onclick = () => setTimeout(() => {{
                document.querySelector('main').replaceChildren(document.querySelector('#next').content);
                location.hash = 'updated';
            }}, 50);</script>"#
        ))
    }
}

async fn follow(live: &Live<'_>, role: &str, name: &str, destination: &str) -> Value {
    let outcome = live.call("intent_follow", json!({
        "purpose":name, "hints":{"role":role,"accessibleName":name}, "targetWaitMs":0,
        "expectedState":{"condition":{"kind":"url","matcher":{"kind":"contains","value":destination}},"timeoutMs":5000}
    })).await;
    assert_eq!(outcome["status"], "completed", "{outcome}");
    outcome
}

async fn visit(rig: &Rig, task: &Task, present: bool, refreshed: bool) -> Vec<Value> {
    let mut routes = vec![("/start", task.page(present, refreshed))];
    for path in DESTINATIONS.into_iter().chain(["/other"]) {
        routes.push((path, Route::Html(format!("<h1>{path}</h1>"))));
    }
    let site = FixtureSite::spawn(routes).await;
    let started = rig
        .tool(
            "workflow_start",
            json!({
                "profile":PROFILE, "url":site.url("/start"), "includePostState":true
            }),
        )
        .await;
    let live = Live::started(rig, started);
    let initial = &live.initial_state()["observationOutcome"];
    let controls = task.controls(present, refreshed);
    if refreshed {
        let mut previous = task.controls(!present, false);
        previous.push(("button", REFRESH));
        inspect_controls(initial, &previous);
        let updated = follow(&live, "button", REFRESH, "#updated").await;
        inspect_controls(&live.post_state(&updated)["observationOutcome"], &controls);
    } else {
        inspect_controls(initial, &controls);
    }
    assert_eq!(site.hits("/start"), 1);
    let wanted = task.names[task.target];
    let found = controls.iter().find(|(_, name)| *name == wanted);
    assert_eq!(found.is_some(), present);
    if let Some((role, name)) = found {
        follow(&live, role, name, DESTINATIONS[task.target]).await;
    }
    for (i, path) in DESTINATIONS.iter().enumerate() {
        assert_eq!(site.hits(path), usize::from(present && i == task.target));
    }
    assert_eq!(site.hits("/other"), 0);
    live.close().await;

    let inventory: Vec<_> = controls
        .iter()
        .map(|&(role, name)| (Some(role), Some(name)))
        .collect();
    let mut rows = Vec::new();
    for (wording, purpose) in ["direct", "paraphrase"].into_iter().zip(task.purposes) {
        let order = intent_engine::near_miss_order(Some(purpose), &inventory);
        assert_eq!(order.len(), controls.len());
        let expected = order.iter().position(|&i| controls[i].1 == wanted);
        let candidates: Vec<_> = order
            .iter()
            .map(|&i| json!({"role":controls[i].0, "name":controls[i].1}))
            .collect();
        rows.push(json!({
            "id":task.id, "wording":wording, "refreshed":refreshed,"purpose":purpose,
            "context_candidates":candidates, "expected":expected.map_or(-1, |i| i as i64)
        }));
    }
    eprintln!(
        "holdout task={} refreshed={refreshed} present={present} wrong=0",
        task.id
    );
    rows
}

async fn collect() -> Vec<Value> {
    let rig = Rig::chromium().await;
    let mut rows = Vec::new();
    for task in &TASKS {
        for refreshed in [false, true] {
            for present in [true, false] {
                rows.extend(visit(&rig, task, present, refreshed).await);
            }
        }
    }
    rows
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires installed Chromium and Python selector dependencies"]
async fn verified_selector_holdout() {
    let rows = tokio::time::timeout(Duration::from_secs(180), collect())
        .await
        .expect("bounded holdout");
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("holdout.json");
    let bytes = serde_json::to_vec(&rows).unwrap();
    fs::write(&file, &bytes).unwrap();
    let python = std::env::var_os("BOBBY_SELECTOR_PYTHON").unwrap_or_else(|| "python3".into());
    let result = tokio::process::Command::new(python)
        .current_dir(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/vision-mlx/training"),
        )
        .env("HF_HUB_OFFLINE", "1")
        .args(["-c", include_str!("selector_capture.py"), "--holdout"])
        .arg(&file)
        .arg(sha(&bytes))
        .kill_on_drop(true)
        .status()
        .await
        .unwrap();
    assert!(result.success());
    assert_eq!(fs::read(file).unwrap(), bytes);
}
