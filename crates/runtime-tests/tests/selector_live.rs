//! Run with BOBBY_PUBLIC_NAVIGATION pointing to a private JSON array of
//! reviewed links and cargo test -p runtime-tests --test selector_live -- --ignored.
//! Each entry supplies source, purpose, label, href (exact), method, destination
//! (final origin and path after redirects) and title (case-insensitive fragment).
//! Use follow for same-tab controls and navigate for an external href.
//! No saved profile, model provider or training capture.
mod support;

use serde::Deserialize;
use serde_json::{json, Value};
use std::{env, fs, time::Instant};
use support::rig::Rig;
use url::Url;

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Method {
    Follow,
    Navigate,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Visit {
    source: String,
    purpose: String,
    label: String,
    href: String,
    method: Method,
    destination: String,
    title: String,
}

fn https(value: &str) -> Url {
    let url = Url::parse(value).expect("absolute public URL");
    assert!(url.scheme() == "https" && url.username().is_empty() && url.password().is_none());
    url
}

fn links<'a>(nodes: &'a Value, out: &mut Vec<&'a Value>) {
    for node in nodes.as_array().into_iter().flatten() {
        if node["target"]["role"] == "link" {
            out.push(node);
        }
        links(&node["children"], out);
    }
}

fn ranked_link<'a>(start: &'a Value, case: &Visit) -> Result<(&'a Value, usize), &'static str> {
    let mut inventory = Vec::new();
    let evidence = &start["postState"]["observationOutcome"]["evidence"];
    for item in evidence.as_array().ok_or("missing observation")? {
        if item["kind"] == "accessibilitySnapshot" && item["pageId"] == start["pageId"] {
            links(&item["nodes"], &mut inventory);
        }
    }
    // Keep duplicates and links without URLs. Only consult the reviewed answer
    // after ranking the observed names in their original order.
    let rows: Vec<_> = inventory
        .iter()
        .map(|n| (Some("link"), n["target"]["accessibleName"].as_str()))
        .collect();
    let order = intent_engine::near_miss_order(Some(&case.purpose), &rows);
    let selected = inventory[*order.first().ok_or("no named links")?];
    if selected["target"]["accessibleName"] != case.label || selected["url"] != case.href {
        return Err("first-ranked link did not match the reviewed label and URL");
    }
    Ok((selected, inventory.len()))
}

// Snapshot URLs are absolute. The DOM resolver checks the literal attribute,
// which can be relative. Constrain the click itself to the reviewed link.
async fn follow_hints(
    rig: &Rig,
    handle: &Value,
    target: &Value,
    case: &Visit,
) -> Result<Value, &'static str> {
    let read = rig
        .tool(
            "intent_extract",
            json!({
                "workflowHandle": handle, "purpose": "Read the selected link destination",
                "fields": [{
                    "name": "destination", "purpose": case.purpose,
                    "hints": target, "value": {"kind":"href"}
                }]
            }),
        )
        .await;
    let href = read["evidence"]
        .as_array()
        .and_then(|items| {
            items
                .iter()
                .find(|item| item["kind"] == "extraction" && item["field"] == "destination")
        })
        .and_then(|item| item["value"].as_str())
        .ok_or("missing DOM link destination")?;
    if read["status"] != "completed"
        || https(&case.source).join(href).ok() != Some(https(&case.href))
    {
        return Err("DOM link does not match the reviewed URL");
    }
    let mut hints = target.clone();
    hints["attributes"]["href"] = json!(href);
    Ok(hints)
}

async fn navigate(rig: &Rig, start: &Value, case: &Visit) -> Result<usize, &'static str> {
    if start["status"] != "completed"
        || start["page"]["url"] != case.source
        || start["postStateStatus"]["status"] != "available"
        || start["postState"]["status"] != "completed"
    {
        return Err("unexpected source page or missing post-state");
    }
    let (selected, count) = ranked_link(start, case)?;
    let handle = &start["workflowHandle"];
    let outcome = match case.method {
        Method::Follow => {
            let hints = follow_hints(rig, handle, &selected["target"], case).await?;
            rig.tool(
                "intent_follow",
                json!({
                    "workflowHandle": handle,
                    "purpose": case.purpose,
                    "hints": hints,
                    "targetWaitMs": 0,
                    "expectedState": {
                        "condition": {
                            "kind": "url",
                            "matcher": {"kind": "contains", "value": case.destination}
                        },
                        "timeoutMs": 10000
                    }
                }),
            )
            .await
        }
        Method::Navigate => {
            rig.tool(
                "navigate",
                json!({
                    "workflowHandle": handle, "url": selected["url"], "includePostState": true
                }),
            )
            .await
        }
    };
    if outcome["status"] != "completed" {
        return Err("navigation did not complete");
    }
    // Check the browser's page independently of the action receipt.
    let listed = rig
        .tool("page_list", json!({"sessionId":start["sessionId"]}))
        .await;
    let page = listed["evidence"]
        .as_array()
        .ok_or("missing page list")?
        .iter()
        .filter_map(|e| e["pages"].as_array())
        .flatten()
        .find(|p| p["pageId"] == start["pageId"])
        .ok_or("missing live page")?;
    let reached =
        Url::parse(page["url"].as_str().unwrap_or_default()).map_err(|_| "missing URL")?;
    let expected = https(&case.destination);
    if listed["status"] != "completed"
        || reached.origin() != expected.origin()
        || reached.path() != expected.path()
        || !page["title"]
            .as_str()
            .unwrap_or_default()
            .to_lowercase()
            .contains(&case.title.to_lowercase())
    {
        return Err("destination origin, path or title mismatch");
    }
    Ok(count)
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires installed Chromium and approved public destinations"]
async fn public_navigation() {
    let path = env::var_os("BOBBY_PUBLIC_NAVIGATION").expect("public navigation file");
    let cases: Vec<Visit> = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert!(!cases.is_empty());
    for (index, case) in cases.iter().enumerate() {
        assert!(
            !case.purpose.trim().is_empty()
                && !case.label.trim().is_empty()
                && !case.title.trim().is_empty()
        );
        let source = https(&case.source);
        let href = https(&case.href);
        let destination = https(&case.destination);
        assert!(destination.query().is_none() && destination.fragment().is_none());
        assert!(source.origin() != destination.origin() || source.path() != destination.path());
        assert!(href.origin() == destination.origin());
        let rig = Rig::chromium().await;
        let info = rig.tool("runtime_info", json!({})).await;
        assert!(info["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c == "headless-chromium"));
        let started = Instant::now();
        let start = rig
            .tool(
                "workflow_start",
                json!({
                    "url":case.source,"profile":"site-regressions","includePostState":true
                }),
            )
            .await;
        let loaded = started.elapsed().as_millis();
        let truncated = start["postState"]["observationOutcome"]["evidence"]
            .as_array()
            .is_some_and(|items| items.iter().any(|item| item["truncated"] == true));
        let result = navigate(&rig, &start, case).await;
        if let Some(session) = start.get("sessionId") {
            let closed = rig
                .tool("session_close", json!({"sessionId":session}))
                .await;
            assert_eq!(closed["closed"], true);
        }
        let count = result.unwrap_or_else(|reason| panic!("visit {}: {reason}", index + 1));
        println!(
            "verified visit={} links={count} truncated={truncated} load_ms={loaded} total_ms={}",
            index + 1,
            started.elapsed().as_millis()
        );
    }
}
