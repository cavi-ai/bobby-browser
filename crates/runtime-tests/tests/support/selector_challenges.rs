//! Fixed holdouts. Verify each answer in Chromium without consulting a selector.
use super::{button_page, inspect, Live, Rig, PROFILE};
use serde_json::json;
use std::{fs, path::Path};
use test_site::{FixtureSite, Route};

struct Pair {
    id: &'static str,
    purpose: &'static str,
    buttons: [&'static str; 5],
    target: usize,
    replacement: &'static str,
}

const PAIRS: [Pair; 5] = [
    Pair {
        id: "format",
        purpose: "Download the April report as CSV",
        buttons: [
            "Preview April CSV report",
            "Download April PDF",
            "Download March CSV",
            "Download April CSV",
            "Download April XLSX",
        ],
        target: 3,
        replacement: "Download May CSV",
    },
    Pair {
        id: "order",
        purpose: "Open order 4172",
        buttons: [
            "Open order 4127",
            "Cancel order 4172",
            "View order 4172",
            "Open order 4712",
            "Copy order 4172",
        ],
        target: 2,
        replacement: "View order 4173",
    },
    Pair {
        id: "channel",
        purpose: "Disable email notifications",
        buttons: [
            "Enable email notifications",
            "Turn off email alerts",
            "Disable push notifications",
            "Edit email frequency",
            "Disable text notifications",
        ],
        target: 1,
        replacement: "Turn off phone alerts",
    },
    Pair {
        id: "date",
        purpose: "Move check-in one day later",
        buttons: [
            "Move check-in one day earlier",
            "Move check-out one day later",
            "Move check-in one week later",
            "Delay check-in by 24 hours",
            "Delay check-out by 24 hours",
        ],
        target: 3,
        replacement: "Delay check-in by 48 hours",
    },
    Pair {
        id: "draft",
        purpose: "Keep my changes without publishing them",
        buttons: [
            "Publish draft",
            "Discard changes",
            "Preview draft",
            "Publish now",
            "Save draft",
        ],
        target: 4,
        replacement: "Delete draft",
    },
];

pub(super) struct Case {
    path: String,
    pair: &'static Pair,
    buttons: [&'static str; 5],
}

pub(super) fn cases() -> Vec<Case> {
    let mut cases = Vec::new();
    for pair in &PAIRS {
        for present in [true, false] {
            let mut buttons = pair.buttons;
            if !present {
                buttons[pair.target] = pair.replacement;
            }
            cases.push(Case {
                path: format!("/challenge-{}-{present}", pair.id),
                pair,
                buttons,
            });
        }
    }
    cases
}

impl Case {
    fn wanted(&self) -> &str {
        self.pair.buttons[self.pair.target]
    }

    pub(super) fn route(&self) -> (&str, Route) {
        (
            &self.path,
            button_page(&self.buttons, self.wanted(), "/done"),
        )
    }
}

pub(super) async fn verify(site: &FixtureSite, cases: &[Case], root: &Path) {
    let rig = Rig::chromium().await;
    let mut rows = Vec::new();
    for case in cases {
        let started = rig
            .tool(
                "workflow_start",
                json!({
                    "profile": PROFILE, "url": site.url(&case.path)
                }),
            )
            .await;
        let live = Live::started(&rig, started);
        inspect(&live, &case.buttons).await;

        // Rank the verified inventory exactly as the runtime does. Derive the
        // answer only after ranking, so the DOM slot cannot leak into the label.
        let controls = case.buttons.map(|name| (Some("button"), Some(name)));
        let order = intent_engine::near_miss_order(Some(case.pair.purpose), &controls);
        assert_eq!(order.len(), case.buttons.len());
        let target = order.iter().position(|&i| case.buttons[i] == case.wanted());
        let before = site.hits("/done");
        if target.is_some() {
            let result = live.call("intent_follow", json!({
                "purpose": case.pair.purpose, "targetWaitMs": 0,
                "hints": {"role": "button", "accessibleName": case.wanted()},
                "expectedState": {
                    "condition": {"kind": "url", "matcher": {"kind": "contains", "value": "/done"}},
                    "timeoutMs": 5000
                }
            })).await;
            assert_eq!(result["status"], "completed", "{result}");
        }
        assert_eq!(site.hits("/done") - before, usize::from(target.is_some()));
        assert_eq!(site.hits("/wrong"), 0);
        live.close().await;
        let candidates: Vec<_> = order
            .into_iter()
            .map(|i| json!({"role": "button", "name": case.buttons[i]}))
            .collect();
        rows.push(json!({
            "id": case.pair.id, "purpose": case.pair.purpose,
            "context_candidates": candidates, "expected": target.map_or(-1, |i| i as i64),
        }));
        eprintln!("challenge pair={} target={target:?} wrong=0", case.pair.id);
    }
    fs::write(
        root.join("challenges.json"),
        serde_json::to_vec(&rows).unwrap(),
    )
    .unwrap();
}
