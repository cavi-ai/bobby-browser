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

// Separately authored transfer cases. Never mix these into training or the
// original comparison, even when the base comparison is enabled.
const CART_TASKS: [Task; 4] = [
    Task {
        id: "mug",
        purposes: [
            "Remove the 12 oz blue enamel mug from my cart.",
            "Take the blue enamel mug in the twelve-ounce size out of my basket.",
        ],
        names: [
            "Remove blue enamel mug, 12 oz",
            "Remove blue enamel mug, 16 oz",
            "Remove green enamel mug, 12 oz",
            "Remove blue ceramic mug, 12 oz",
        ],
        target: 0,
        replacement: "Remove blue enamel mug, 8 oz",
    },
    Task {
        id: "socks",
        purposes: [
            "Remove the entire cart line for two packs of black crew socks.",
            "Delete both packs of black crew socks from my basket.",
        ],
        names: [
            "Remove one pack of black crew socks",
            "Remove both packs of black crew socks",
            "Remove both packs of black ankle socks",
            "Remove both packs of navy crew socks",
        ],
        target: 1,
        replacement: "Remove both packs of charcoal crew socks",
    },
    Task {
        id: "filter",
        purposes: [
            "Remove the replacement filter for the Brook Mini pitcher.",
            "Take the spare Brook Mini pitcher filter out of my cart.",
        ],
        names: [
            "Remove Brook Mini pitcher",
            "Remove Brook Plus replacement filter",
            "Remove Brook Mini pitcher replacement filter",
            "Remove Brook Mini pitcher replacement lid",
        ],
        target: 2,
        replacement: "Remove Brook Mini bottle replacement filter",
    },
    Task {
        id: "shoes",
        purposes: [
            "Remove the gray Ridge trail shoes in size 9 wide.",
            "Take the wide-fit gray Ridge trail shoes in size nine out of my basket.",
        ],
        names: [
            "Remove gray Ridge trail shoes, size 9 regular",
            "Remove gray Ridge trail shoes, size 9.5 wide",
            "Remove gray Ridge road shoes, size 9 wide",
            "Remove gray Ridge trail shoes, size 9 wide",
        ],
        target: 3,
        replacement: "Remove gray Ridge trail shoes, size 8.5 wide",
    },
];

// Reserved independently of the item rules. Keep the original cart suite as
// regression data and score these families in a separate policy-only run.
const ACCESSORY_TASKS: [Task; 4] = [
    Task {
        id: "optics",
        purposes: [
            "Remove the D42 telescope from my cart.",
            "Take the telescope model D42 out of the cart.",
        ],
        names: [
            "Remove carrying case for D42 telescope",
            "Remove D42 telescope",
            "Remove D42 telescope tripod",
            "Remove D24 telescope",
        ],
        target: 1,
        replacement: "Remove eyepiece for D42 telescope",
    },
    Task {
        id: "printing",
        purposes: [
            "Remove the black ink cartridge for the P730 printer.",
            "Take out the black ink cartridge that fits printer model P730.",
        ],
        names: [
            "Remove black ink cartridge for P730X printer",
            "Remove cyan ink cartridge for P730 printer",
            "Remove black ink cartridge for P370 printer",
            "Remove black ink cartridge for P730 printer",
        ],
        target: 3,
        replacement: "Remove black ink cartridge for P735 printer",
    },
    Task {
        id: "furnishings",
        purposes: [
            "Remove the round walnut side table.",
            "Take the walnut side table with a round top out of my cart.",
        ],
        names: [
            "Remove round walnut side table",
            "Remove square walnut side table",
            "Remove round oak side table",
            "Remove round walnut dining table",
        ],
        target: 0,
        replacement: "Remove oval walnut side table",
    },
    Task {
        id: "stationery",
        purposes: [
            "Remove the 12-pack of blue gel pens.",
            "Take the pack of 12 blue gel pens out of my cart.",
        ],
        names: [
            "Remove 12-pack of black gel pens",
            "Remove 24-pack of blue gel pens",
            "Remove 12-pack of blue gel pens",
            "Remove 12-pack of blue ballpoint pens",
        ],
        target: 2,
        replacement: "Remove 6-pack of blue gel pens",
    },
];

// Independently reserved after the accessory suite became regression data.
const VARIANT_TASKS: [Task; 4] = [
    Task {
        id: "mirror",
        purposes: [
            "Remove the round brass wall mirror from my cart.",
            "Take the brass wall mirror with the round frame out of my cart.",
        ],
        names: [
            "Remove round brass wall mirror",
            "Remove oval brass wall mirror",
            "Remove round bronze wall mirror",
            "Remove round brass tabletop mirror",
        ],
        target: 0,
        replacement: "Remove round brass wall mirror mounting kit",
    },
    Task {
        id: "cabinet",
        purposes: [
            "Remove the white steel 3-drawer filing cabinet from the cart.",
            "The 3-drawer filing cabinet in white steel is the one I want you to delete from my cart.",
        ],
        names: [
            "Remove white steel 2-drawer filing cabinet",
            "Remove white steel 3-drawer filing cabinet",
            "Remove white wood 3-drawer filing cabinet",
            "Remove gray steel 3-drawer filing cabinet",
        ],
        target: 1,
        replacement: "Remove white steel 3-drawer filing cabinet base",
    },
    Task {
        id: "lantern",
        purposes: [
            "Remove the 800 lumen rechargeable camping lantern from my cart.",
            "Please drop the rechargeable camping lantern rated at 800 lumens from my cart.",
        ],
        names: [
            "Remove 800 lumen rechargeable camping flashlight",
            "Remove 600 lumen rechargeable camping lantern",
            "Remove 800 lumen rechargeable camping lantern",
            "Remove 800 lumen disposable battery camping lantern",
        ],
        target: 2,
        replacement: "Remove 800 lumen rechargeable camping lantern case",
    },
    Task {
        id: "clamps",
        purposes: [
            "Remove the 4-pack of 6-inch bar clamps from my cart.",
            "From my cart, take out the set of four bar clamps that measure 6 inches each.",
        ],
        names: [
            "Remove 2-pack of 6-inch bar clamps",
            "Remove 4-pack of 12-inch bar clamps",
            "Remove 4-pack of 6-inch spring clamps",
            "Remove 4-pack of 6-inch bar clamps",
        ],
        target: 3,
        replacement: "Remove 4-pack of 6-inch bar clamp pads",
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

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires installed Chromium"]
async fn stale_follow_destination() {
    let rig = Rig::chromium().await;
    let site = FixtureSite::spawn(vec![
        ("/start", Route::Html(r#"
            <a href="/old">Details</a><a href="/other">Details</a>
            <button onclick="document.querySelector('a').href='/current';
                document.querySelectorAll('a')[1].remove(); location.hash='updated'">Refresh choices</button>
        "#.into())),
        ("/old", Route::Html("Old".into())),
        ("/other", Route::Html("Other".into())),
        ("/current", Route::Html("Current".into())),
    ]).await;
    let live = Live::open_with_state(&rig, &site.url("/start")).await;
    let link = ("link", "Details");
    inspect_controls(
        &live.initial_state()["observationOutcome"],
        &[link, link, ("button", REFRESH)],
    );
    let updated = follow(&live, "button", REFRESH, "#updated").await;
    inspect_controls(
        &live.post_state(&updated)["observationOutcome"],
        &[link, ("button", REFRESH)],
    );
    let mut args = json!({
        "purpose":"Open details", "targetWaitMs":0,
        "hints":{"role":"link", "accessibleName":"Details", "ordinal":1},
        "expectedState":{"condition":{"kind":"url","matcher":{"kind":"contains","value":"/current"}},"timeoutMs":5000}
    });
    let stale = live.call("intent_follow", args.clone()).await;
    assert_eq!(stale["error"]["code"], "targetNotFound", "{stale}");
    args["hints"] =
        json!({"role":"link", "accessibleName":"Details", "attributes":{"href":"/old"}});
    let stale = live.call("intent_follow", args.clone()).await;
    assert_eq!(stale["error"]["code"], "targetNotFound", "{stale}");
    assert_eq!(site.hits("/current"), 0);
    args["hints"]["attributes"]["href"] = json!("/current");
    let result = live.call("intent_follow", args).await;
    assert_eq!(result["status"], "completed", "{result}");
    assert_eq!(site.hits("/current"), 1);
    assert_eq!(site.hits("/old") + site.hits("/other"), 0);
    live.close().await;
}

async fn collect(tasks: &[Task; 4]) -> Vec<Value> {
    let rig = Rig::chromium().await;
    let mut rows = Vec::new();
    for task in tasks {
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
    verify(&TASKS, "--holdout").await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires installed Chromium and Python selector dependencies"]
async fn verified_cart_holdout() {
    verify(&CART_TASKS, "--cart-holdout").await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires installed Chromium and Python selector dependencies"]
async fn verified_accessory_holdout() {
    distinct_cases(&ACCESSORY_TASKS, &[&TASKS, &CART_TASKS]);
    verify(&ACCESSORY_TASKS, "--cart-holdout").await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires installed Chromium and Python selector dependencies"]
async fn verified_variant_holdout() {
    distinct_cases(&VARIANT_TASKS, &[&TASKS, &CART_TASKS, &ACCESSORY_TASKS]);
    verify(&VARIANT_TASKS, "--variant-holdout").await;
}

fn distinct_cases(tasks: &[Task], earlier: &[&[Task]]) {
    for task in tasks {
        for known in earlier.iter().flat_map(|suite| suite.iter()) {
            assert_ne!(task.id, known.id);
            assert!(task.purposes.iter().all(|p| !known.purposes.contains(p)));
            for name in task.names.into_iter().chain([task.replacement]) {
                assert!(!known.names.contains(&name) && known.replacement != name);
            }
        }
    }
}

async fn verify(tasks: &[Task; 4], mode: &str) {
    let rows = tokio::time::timeout(Duration::from_secs(180), collect(tasks))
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
        .args(["-c", include_str!("selector_capture.py"), mode])
        .arg(&file)
        .arg(sha(&bytes))
        .kill_on_drop(true)
        .status()
        .await
        .unwrap();
    assert!(result.success());
    assert_eq!(fs::read(file).unwrap(), bytes);
}
