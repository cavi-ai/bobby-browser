//! Compact MCP evidence without changing journaled runtime outcomes.

use serde_json::{json, Value};

pub(crate) fn apply_text(response: &mut Value, mode: Option<bool>) {
    match mode {
        Some(true) => prepend_compact_text(response),
        Some(false) => prepend_json_text(response),
        None => {}
    }
}

/// Measure the actual serialization (including escaped legacy text) without
/// allocating another frame, stopping at the first byte beyond the limit.
pub(crate) fn exceeds(value: &Value, budget: usize) -> bool {
    !write_limited(value, budget, std::io::sink())
}

pub(crate) fn limited_json(value: &Value, budget: usize) -> Option<String> {
    let mut bytes = Vec::new();
    write_limited(value, budget, &mut bytes)
        .then(|| String::from_utf8(bytes).expect("serialized JSON"))
}

fn write_limited(value: &Value, budget: usize, out: impl std::io::Write) -> bool {
    struct Remaining<W>(usize, W);
    impl<W: std::io::Write> std::io::Write for Remaining<W> {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0 = self
                .0
                .checked_sub(buf.len())
                .ok_or(std::io::ErrorKind::WriteZero)?;
            self.1.write_all(buf)?;
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    serde_json::to_writer(Remaining(budget, out), value).is_ok()
}

pub(crate) fn limit_workflow(response: &mut Value, details: Option<String>, mode: Option<bool>) {
    let result = &mut response["result"];
    result["content"] = json!([]);
    let value = &mut result["structuredContent"];
    value["steps"] = json!([]);
    value["truncated"] = json!(true);
    if let Some(uri) = details {
        value["detailsUri"] = json!(uri);
    } else {
        value["detailsUnavailable"] = json!(true);
    }
    if let Some(fields) = value.as_object_mut() {
        fields.remove("evidence");
        for key in ["links", "outputs"] {
            if fields
                .get(key)
                .is_some_and(|value| exceeds(value, 32 * 1024))
            {
                fields.remove(key);
            }
        }
        if let Some(error) = fields.get_mut("error").and_then(Value::as_object_mut) {
            error.retain(|key, value| {
                matches!(
                    key.as_str(),
                    "code" | "message" | "repair" | "retryable" | "reconciliationRequired"
                ) && !exceeds(value, 16 * 1024)
            });
        }
    }
    apply_text(response, mode);
}

pub(crate) fn compact_tool_response(response: &mut Value) {
    if let Some(outcome) = response.pointer_mut("/result/structuredContent") {
        compact_outcome(outcome, false);
    }
}

pub(crate) fn prepend_json_text(response: &mut Value) {
    prepend_tool_text(response, Value::to_string);
}

pub(crate) fn prepend_compact_text(response: &mut Value) {
    prepend_tool_text(response, |outcome| {
        match outcome.get("status").and_then(Value::as_str) {
            Some("completed") => "Completed. Evidence in structuredContent.",
            Some("needsReconciliation") => "Outcome uncertain. See structuredContent for recovery.",
            Some("failed" | "retryableFailure" | "policyDenied" | "resourceExhausted") => {
                "Failed. See structuredContent for the error and repair."
            }
            _ => "Result in structuredContent.",
        }
        .into()
    });
}

fn prepend_tool_text(response: &mut Value, project: impl FnOnce(&Value) -> String) {
    if let Some(result) = response.get_mut("result") {
        if let Some(text) = result.get("structuredContent").map(project) {
            if let Some(content) = result.get_mut("content").and_then(Value::as_array_mut) {
                content.insert(0, json!({"type":"text","text":text}));
            }
        }
    }
}

/// `nested` marks a runtime-owned page-state wrapper; a direct snapshot result
/// keeps every option.
fn compact_outcome(outcome: &mut Value, nested: bool) {
    // Failures and uncertain side effects need their complete repair evidence.
    if outcome.get("status").and_then(Value::as_str) != Some("completed") {
        return;
    }
    if outcome.get("commandId").is_some() {
        if let Some(evidence) = outcome.get_mut("evidence").and_then(Value::as_array_mut) {
            evidence.retain_mut(|item| {
                match item.get("kind").and_then(Value::as_str) {
                    // A completed read may still have received an HTTP error.
                    // Preserve that status and its transport context for repair.
                    Some("executionPath")
                        if item
                            .get("status")
                            .and_then(Value::as_u64)
                            .is_some_and(|status| status >= 400) => {}
                    Some("executionPath" | "browserExecution" | "humanization") => return false,
                    Some("resolution") => {
                        if let Some(item) = item.as_object_mut() {
                            omit_candidate_details(item);
                        }
                    }
                    Some("accessibilitySnapshot") if nested => {
                        for node in item
                            .get_mut("nodes")
                            .and_then(Value::as_array_mut)
                            .into_iter()
                            .flatten()
                        {
                            collapse_combobox_options(node, false);
                        }
                    }
                    Some("intentExecution") => {
                        if let Some(record) = item.get_mut("record").and_then(Value::as_object_mut)
                        {
                            omit_candidate_details(record);
                            for field in ["purpose", "waitElapsedMs", "visionProposalSha256"] {
                                record.remove(field);
                            }
                        }
                    }
                    _ => {}
                }
                true
            });
        }
    }
    // These are runtime-owned wrappers, never arbitrary extracted/page data,
    // checkpoints, or events. Unknown evidence and nested payloads stay intact.
    for field in ["postState", "observationOutcome", "navigationOutcome"] {
        if let Some(child) = outcome.get_mut(field) {
            compact_outcome(child, true);
        }
    }
}

/// Option children kept per list inside a combobox; `selectOne` matches any
/// option by value or label, so the rest is counted in `optionsOmitted`.
const MAX_COMBOBOX_OPTIONS: usize = 10;

fn collapse_combobox_options(node: &mut Value, in_combobox: bool) {
    let Some(node) = node.as_object_mut() else {
        return;
    };
    let in_combobox = in_combobox || node.get("role").and_then(Value::as_str) == Some("combobox");
    let Some(children) = node.get_mut("children").and_then(Value::as_array_mut) else {
        return;
    };
    let mut kept = 0;
    let mut omitted = 0usize;
    children.retain_mut(|child| {
        if !in_combobox || child.get("role").and_then(Value::as_str) != Some("option") {
            collapse_combobox_options(child, in_combobox);
            return true;
        }
        kept += 1;
        omitted += usize::from(kept > MAX_COMBOBOX_OPTIONS);
        kept <= MAX_COMBOBOX_OPTIONS
    });
    if omitted > 0 {
        node.insert("optionsOmitted".into(), Value::from(omitted));
    }
}

fn omit_candidate_details(record: &mut serde_json::Map<String, Value>) {
    let Some(candidates) = record.get_mut("candidates").and_then(Value::as_array_mut) else {
        return;
    };
    if candidates.is_empty() {
        return;
    }
    // Keep the required array for existing typed MCP consumers. The marker
    // distinguishes withheld diagnostic details from an observed empty list.
    candidates.clear();
    record.insert("candidateDetailsOmitted".into(), Value::Bool(true));
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn response(outcome: Value) -> Value {
        json!({"result":{
            "content":[{"type":"resource_link","uri":"artifact://proof"}],
            "structuredContent":outcome,"isError":false
        }})
    }

    #[test]
    fn large_reconciliation_receipts_keep_the_action_and_loop_location() {
        let mut call = response(json!({
            "workflow":"batch","runId":"run","workflowId":"workflow","pageDerived":true,
            "status":"needsReconciliation","stoppedAt":"send","stoppedItem":1,"commandId":"command",
            "steps":[],"outputs":{"body":"x".repeat(40 * 1024)},
            "error":{"code":"deadlineExceeded","repair":crate::repair::reconciliation_repair()}
        }));
        call["result"]["isError"] = json!(true);
        limit_workflow(&mut call, None, Some(false));
        let summary = &call["result"]["structuredContent"];
        assert_eq!(summary["stoppedItem"], 1);
        assert_eq!(summary["commandId"], "command");
        assert_eq!(
            summary["error"]["repair"],
            crate::repair::reconciliation_repair()
        );
        assert_eq!(summary["detailsUnavailable"], true);
        assert!(summary.get("outputs").is_none());
        assert!(!exceeds(&call, 4096));
    }

    fn completed() -> Value {
        let candidates = (0..32)
            .map(|index| {
                json!({
                    "role":"button","name":format!("Action {index}"),"score":100-index,
                    "reasons":["role match","name match","visible","enabled"]
                })
            })
            .collect::<Vec<_>>();
        json!({"status":"completed","commandId":"command-1","pageDerived":true,
            "workflowHandle":"wf_binding","postStateStatus":{"status":"unavailable","code":"readFailed","reconciliationRequired":true},
            "evidence":[
                {"kind":"executionPath","elapsedMs":34,"path":"chromium"},
                {"kind":"browserExecution","engine":"chromium","browserVersion":"155","profileId":"profile","interactionPath":"cdp"},
                {"kind":"humanization","engine":"chromium","actions":4,"synthesizedMs":120},
                {"kind":"resolution","target":{"role":"button","accessibleName":"Continue","ordinal":2,"framePath":[{"role":"iframe","accessibleName":"Billing"}]},"fingerprint":{"pageId":"page-1"},"candidates":candidates,"bestMatchAuthorized":false},
                {"kind":"intentExecution","record":{"intentKind":"follow","purpose":"Continue","resolutionPath":"deterministic","planSummary":"Resolve, activate, and verify the control","candidates":candidates,"waitElapsedMs":4,"verification":"matchedExpectedState","artifactIds":["proof"],"visionProposalSha256":null}},
                {"kind":"wait","condition":{"kind":"url"},"observed":"https://example.test/next","elapsedMs":4,"observations":2},
                {"kind":"extraction","field":"account","errorCode":"targetNotFound"},
                {"kind":"popupClosed","openerPageId":"opener","popupPageId":"popup"},
                {"kind":"futureEvidence","data":{"candidates":["keep"]}}
        ]})
    }

    #[test]
    fn compact_success_keeps_decisions_and_reduces_response_bytes() {
        let raw = completed();
        let mut wire = response(raw.clone());
        let mut legacy = wire.clone();
        prepend_json_text(&mut legacy);
        let before = legacy.to_string().len();
        compact_tool_response(&mut wire);
        prepend_json_text(&mut wire);
        let compact = &wire["result"]["structuredContent"];
        assert!(
            wire.to_string().len() * 4 < before,
            "compact response must remove ranking duplication"
        );
        assert_eq!(compact["commandId"], raw["commandId"]);
        assert_eq!(compact["workflowHandle"], raw["workflowHandle"]);
        assert_eq!(compact["postStateStatus"], raw["postStateStatus"]);
        let evidence = compact["evidence"].as_array().unwrap();
        assert_eq!(evidence.len(), 6);
        assert_eq!(evidence[0]["target"], raw["evidence"][3]["target"]);
        assert_eq!(evidence[0]["bestMatchAuthorized"], false);
        assert_eq!(evidence[0]["candidates"], json!([]));
        assert_eq!(evidence[0]["candidateDetailsOmitted"], true);
        assert_eq!(
            evidence[1]["record"]["verification"],
            "matchedExpectedState"
        );
        assert_eq!(evidence[1]["record"]["artifactIds"], json!(["proof"]));
        assert_eq!(
            evidence[1]["record"]["planSummary"],
            raw["evidence"][4]["record"]["planSummary"]
        );
        assert_eq!(evidence[1]["record"]["candidateDetailsOmitted"], true);
        assert_eq!(&evidence[2..], &raw["evidence"].as_array().unwrap()[5..]);
        assert_eq!(
            serde_json::from_str::<Value>(wire["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap(),
            *compact
        );
        assert_eq!(wire["result"]["content"][1]["uri"], "artifact://proof");
        eprintln!("response bytes: {before} -> {}", wire.to_string().len());
    }

    #[test]
    fn compact_success_collapses_long_option_lists_inside_a_combobox() {
        let options = |count: usize| {
            (0..count)
                .map(|index| {
                    let label = format!("{}", 1900 + index);
                    json!({"role":"option","target":{"role":"option","accessibleName":label}})
                })
                .collect::<Vec<_>>()
        };
        let snapshot = json!({"kind":"accessibilitySnapshot","pageId":"page-1","truncated":false,"nodes":[
            {"role":"combobox","target":{"role":"combobox","accessibleName":"Year"},"value":"1950",
             "children":[{"role":"MenuListPopup","children":options(120)}]},
            {"role":"listbox","target":{"role":"listbox","accessibleName":"Pick one"},"children":options(20)}
        ]});
        let post_state =
            json!({"status":"completed","commandId":"command-2","evidence":[snapshot.clone()]});
        let raw = json!({"status":"completed","commandId":"command-1",
            "evidence":[snapshot],"postState":post_state});
        let mut wire = response(raw.clone());
        compact_tool_response(&mut wire);
        prepend_json_text(&mut wire);
        let compact = &wire["result"]["structuredContent"];
        assert_eq!(compact["evidence"], raw["evidence"]);
        let nodes = &compact["postState"]["evidence"][0]["nodes"];
        let popup = &nodes[0]["children"][0];
        assert_eq!(popup["children"].as_array().unwrap().len(), 10);
        assert_eq!(popup["optionsOmitted"], 110);
        assert_eq!(
            popup["children"][0],
            raw["evidence"][0]["nodes"][0]["children"][0]["children"][0]
        );
        assert_eq!(nodes[0]["value"], "1950");
        assert_eq!(nodes[1], raw["evidence"][0]["nodes"][1]);
        assert_eq!(
            serde_json::from_str::<Value>(wire["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap(),
            wire["result"]["structuredContent"]
        );
    }

    #[test]
    fn every_non_completed_outcome_keeps_all_failure_evidence() {
        for status in [
            "failed",
            "retryableFailure",
            "needsReconciliation",
            "policyDenied",
            "resourceExhausted",
            "restarted",
        ] {
            let mut outcome = completed();
            outcome["status"] = json!(status);
            outcome["error"] =
                json!({"code":"verificationFailed","repair":{"action":"recovery_status"}});
            let raw = response(outcome);
            let mut wire = raw.clone();
            compact_tool_response(&mut wire);
            assert_eq!(wire, raw, "{status}");

            let mut parent = response(
                json!({"status":"completed","postState":raw["result"]["structuredContent"]}),
            );
            let original = parent.clone();
            compact_tool_response(&mut parent);
            assert_eq!(parent, original, "nested {status}");
        }
    }

    #[test]
    fn completed_reads_keep_http_error_status_and_partial_data() {
        let evidence = json!([
            {"kind":"executionPath","path":"directHttp","status":429,"elapsedMs":10},
            {"kind":"structuredExtraction","value":{"partial":true},"truncated":true}
        ]);
        let raw = response(json!({"status":"completed","commandId":"read-1","evidence":evidence}));
        let mut wire = raw.clone();
        compact_tool_response(&mut wire);
        assert_eq!(wire, raw);
    }

    #[test]
    fn only_known_outcome_wrappers_are_traversed() {
        let page_data = completed();
        let mut parent = completed();
        parent["evidence"] = json!([
            {"kind":"javaScriptResult","value":page_data,"truncated":false},
            {"kind":"structuredExtraction","value":page_data,"truncated":false}
        ]);
        parent["postState"] =
            json!({"status":"completed","observationOutcome":completed(),"formSnapshot":page_data});
        let mut wire = response(parent.clone());
        compact_tool_response(&mut wire);
        let compact = &wire["result"]["structuredContent"];
        assert_eq!(compact["evidence"], parent["evidence"]);
        assert_eq!(compact["postState"]["formSnapshot"], page_data);
        assert_eq!(
            compact["postState"]["observationOutcome"]["evidence"]
                .as_array()
                .unwrap()
                .len(),
            6
        );
        let mut diagnostic = response(json!({"checkpoint":page_data,"events":[page_data]}));
        let original = diagnostic.clone();
        compact_tool_response(&mut diagnostic);
        assert_eq!(diagnostic, original);
    }
}
