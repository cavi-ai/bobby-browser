//! Paired tasks over production MCP and real browser engines. Every sample
//! opens a new session. Only visits in one sample share a profile.
mod support;

use serde_json::{json, Value};
use std::time::Instant;
use support::{journey_budget::Trial, rig::Rig};
use test_site::{FixtureSite, Route};

async fn call(rig: &Rig, trial: &mut Trial, name: &str, args: Value) -> Value {
    let mut params = json!({"name": name, "arguments": args});
    if trial.structured_only {
        params["_meta"] = json!({"cavi-ai.xyz/structuredOnly": true});
    }
    let response = rig.request("tools/call", params).await;
    trial.record(name, &response);
    let result = &response["result"]["structuredContent"];
    assert_eq!(result["status"], "completed", "{name}: {response}");
    result.clone()
}

async fn visit(rig: &Rig, site: &FixtureSite, variant: &str, changed: bool) -> u128 {
    let before = site.hits("/sent");
    let mut trial = if variant == "structured" {
        Trial::structured_only()
    } else {
        Trial::default()
    };
    let named = matches!(variant, "workflow" | "structured");
    let started = Instant::now();
    let url = site.url(if changed { "/changed" } else { "/form" });
    let open = call(
        rig,
        &mut trial,
        "workflow_start",
        json!({"profile":"site-regressions","url":url}),
    )
    .await;
    let handle = &open["workflowHandle"];
    let mut fields = json!([{"name":"Name","purpose":"name","value":{"kind":"setText","value":"Ada"},"hints":{"role":"textbox","accessibleName":"Name"}}]);
    let mut submit = json!({"purpose":"send the form","hints":{"role":"button","accessibleName":"Send"},
        "expectedState":{"condition":{"kind":"url","matcher":{"kind":"contains","value":"/sent"}},"timeoutMs":5000}});
    if named {
        let args = json!({
            "workflowHandle":handle, "workflow":"fillForm",
            "inputs":{"fields":fields,"submit":submit}
        });
        let receipt = call(rig, &mut trial, "workflow_run", args).await;
        assert_eq!(receipt["pageDerived"], true);
        assert_eq!(trial.text_bytes == 0, trial.structured_only);
    } else {
        let observation = call(
            rig,
            &mut trial,
            "workflow_observe",
            json!({"workflowHandle":handle,"goal":"Name"}),
        )
        .await;
        if variant == "memory" {
            assert_eq!(observation["source"], "retained", "{observation}");
            assert_eq!(
                observation["retainedAnswer"]["observedAt"]["kind"], "persisted",
                "{observation}"
            );
            let target = &observation["retainedAnswer"]["target"];
            assert_eq!(target["accessibleName"], "Name", "{observation}");
            fields[0]["hints"] = target.clone();
        } else {
            assert!(observation["retainedAnswer"].is_null(), "{observation}");
            assert!(
                observation["observationOutcome"].is_object(),
                "{observation}"
            );
        }
        call(
            rig,
            &mut trial,
            "intent_complete_form",
            json!({"workflowHandle":handle,"purpose":"Fill name","fields":fields}),
        )
        .await;
        submit["workflowHandle"] = handle.clone();
        call(rig, &mut trial, "intent_submit_and_verify", submit).await;
    }
    let elapsed = started.elapsed().as_micros();
    assert_eq!(site.hits("/sent"), before + 1, "wrong submission count");
    assert_eq!(
        site.bodies("/sent")[before],
        b"name=Ada",
        "wrong destination fields"
    );
    trial.check(if named { 2 } else { 4 }).unwrap();
    eprintln!("visit variant={variant} changed={changed} calls={} text={} structured={} image_base64={} repeats={} elapsed_us={elapsed} writes=1",trial.calls,trial.text_bytes,trial.structured_bytes,trial.image_base64_bytes,trial.repeated_reads);
    rig.tool("session_close", json!({"sessionId":open["sessionId"]}))
        .await;
    elapsed
}

async fn compare(firefox: bool) {
    let variants = ["cold", "memory", "workflow", "structured"];
    let mut samples: [Vec<u128>; 4] = std::array::from_fn(|_| Vec::with_capacity(5));
    for i in 0..5 {
        let rig = Rig::with_memory(firefox).await;
        let route = |extra: &str| {
            Route::Html(format!(
                r#"<!doctype html><title>Details</title><main><h1>Details</h1><form method="post" action="/sent">{extra}<label>Name <input name="name"></label><button type="submit">Send</button></form></main>"#
            ))
        };
        let site = FixtureSite::spawn(vec![
            ("/form", route("")),
            ("/changed", route("<label>Notes <input></label>")),
            ("/sent", Route::Html("<!doctype html><h1>Saved</h1>".into())),
        ])
        .await;
        for (times, variant) in samples.iter_mut().zip(variants) {
            times.push(Box::pin(visit(&rig, &site, variant, false)).await);
        }
        if i == 0 {
            Box::pin(visit(&rig, &site, "memory", true)).await;
        }
    }
    for (name, mut times) in variants.iter().zip(samples) {
        times.sort_unstable();
        eprintln!("repeat_workflow firefox={firefox} variant={name} n={} p50_us={} p95_us={} tokens=unobserved provider_calls=0",times.len(),times[2],times[4]);
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires installed Chromium"]
async fn repeat_workflow_chromium() {
    Box::pin(compare(false)).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires installed Firefox and a paired test native host"]
async fn repeat_workflow_firefox() {
    Box::pin(compare(true)).await;
}
