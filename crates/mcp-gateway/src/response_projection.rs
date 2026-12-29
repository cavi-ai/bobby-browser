//! Compact MCP evidence without changing journaled runtime outcomes.

use serde_json::{json, Value};

/// How `tools/call` text is written beside `structuredContent`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TextMode {
    /// One line naming the status.
    Summary,
    /// The result without runtime bookkeeping: what a model reads.
    Agent,
    /// The whole result as JSON.
    Full,
}

pub(crate) fn apply_text(response: &mut Value, mode: Option<TextMode>) {
    match mode {
        Some(TextMode::Summary) => prepend_compact_text(response),
        Some(TextMode::Agent) => prepend_tool_text(response, agent_text),
        Some(TextMode::Full) => prepend_json_text(response),
        None => {}
    }
}

/// A completed result without command ids, page generations, nulls, empty
/// lists or default flags. Failures and uncertain outcomes stay whole for repair.
pub(crate) fn agent_text(outcome: &Value) -> String {
    if outcome
        .get("status")
        .and_then(Value::as_str)
        .is_some_and(|status| status != "completed")
    {
        return outcome.to_string();
    }
    let mut lean = outcome.clone();
    if let Some(fields) = lean.as_object_mut() {
        for key in ["commandId", "attemptId", "checkpointId"] {
            fields.remove(key);
        }
        // The handle and ids above already name the session and page.
        if fields.contains_key("workflowHandle") {
            fields.remove("session");
            fields.remove("page");
        }
    }
    lean_value(&mut lean, true);
    lean.to_string()
}

/// Page or caller data, kept exactly as returned.
const DATA_KEYS: [&str; 6] = ["value", "values", "outputs", "extracted", "data", "cookies"];
/// Ids that repeat the top-level result inside nested wrappers.
const NESTED_IDS: [&str; 6] = [
    "sessionId",
    "pageId",
    "workflowId",
    "commandId",
    "attemptId",
    "checkpointId",
];
/// Flags whose `false` is the default and carries nothing.
const DEFAULT_FLAGS: [&str; 6] = [
    "invalid",
    "readOnly",
    "required",
    "truncated",
    "allowBestMatch",
    "bestMatchAuthorized",
];
/// Unnamed accessibility containers whose children stand for them.
const WRAPPER_ROLES: [&str; 4] = ["generic", "none", "LabelText", "paragraph"];
/// Nested snapshots summarize links. Direct snapshots supply usable URLs.
const MAX_LINK_URL_CHARS: usize = 120;

fn empty(value: &Value) -> bool {
    value.is_null()
        || value.as_array().is_some_and(Vec::is_empty)
        || value.as_object().is_some_and(serde_json::Map::is_empty)
}

fn lean_value(value: &mut Value, top: bool) {
    match value {
        Value::Array(items) => {
            items.retain(|item| item.get("kind").and_then(Value::as_str) != Some("pageGeneration"));
            for item in items.iter_mut() {
                lean_value(item, false);
            }
        }
        Value::Object(fields) => {
            fields.retain(|key, field| {
                let key = key.as_str();
                DATA_KEYS.contains(&key)
                    || !((!top && empty(field))
                        || (top && field.is_null())
                        || (!top && NESTED_IDS.contains(&key))
                        || (!top && key == "status" && field.as_str() == Some("completed"))
                        || (DEFAULT_FLAGS.contains(&key) && field.as_bool() == Some(false))
                        || (key == "verificationStatus" && field.as_str() == Some("notReported"))
                        || (key == "postStateStatus" && field["status"] == "available")
                        || (key == "fingerprint" && field.is_object()))
            });
            if let Some(Value::Array(evidence)) = fields.get_mut("evidence") {
                for item in evidence {
                    if item["kind"] == "accessibilitySnapshot" {
                        lean_snapshot_nodes(item.get_mut("nodes"), !top);
                    }
                }
            }
            for (key, field) in fields.iter_mut() {
                if !DATA_KEYS.contains(&key.as_str()) {
                    lean_value(field, false);
                }
            }
            if !top {
                fields.retain(|key, field| DATA_KEYS.contains(&key.as_str()) || !empty(field));
            }
        }
        _ => {}
    }
}

fn lean_snapshot_nodes(nodes: Option<&mut Value>, nested: bool) {
    let Some(Value::Array(nodes)) = nodes else {
        return;
    };
    for node in nodes.iter_mut().filter_map(Value::as_object_mut) {
        // Compare sibling targets before turning them into names.
        lean_node_children(node, nested);
        lean_snapshot_nodes(node.get_mut("children"), nested);
    }
}

fn lean_node_children(node: &mut serde_json::Map<String, Value>, nested: bool) {
    if !node.contains_key("role") {
        return;
    }
    fold_plain_target(node);
    if nested && node.get("role").and_then(Value::as_str) == Some("link") {
        if let Some(Value::String(url)) = node.get_mut("url") {
            if let Some((end, _)) = url.char_indices().nth(MAX_LINK_URL_CHARS) {
                url.truncate(end);
                url.push('…');
            }
        }
    }
    let mut repeated: Vec<String> = ["name", "value"]
        .iter()
        .filter_map(|key| node.get(*key).and_then(Value::as_str).map(str::to_owned))
        .chain(
            node.get("target")
                .and_then(|target| target.get("accessibleName"))
                .and_then(Value::as_str)
                .map(str::to_owned),
        )
        .collect();
    let Some(Value::Array(children)) = node.get_mut("children") else {
        return;
    };
    let mut flat = Vec::with_capacity(children.len());
    for child in children.drain(..) {
        flatten_wrapper(child, &mut flat);
    }
    repeated.extend(flat.iter().filter_map(|child| {
        child["target"]["accessibleName"]
            .as_str()
            .map(str::to_owned)
    }));
    flat.retain(|child| {
        !(child["role"] == "StaticText"
            && child.get("children").is_none()
            && child["name"]
                .as_str()
                .is_none_or(|name| repeated.iter().any(|text| text == name)))
    });
    *children = flat;
}

/// A target that only repeats the node's role and accessible name is written
/// as `name`: `{role, accessibleName: name}` or the `snapshotRef` still targets it.
fn fold_plain_target(node: &mut serde_json::Map<String, Value>) {
    if node.contains_key("name") {
        return;
    }
    let Some(Value::Object(target)) = node.get("target") else {
        return;
    };
    let Some(name) = target.get("accessibleName").and_then(Value::as_str) else {
        return;
    };
    if target.len() != 2 || target.get("role") != node.get("role") {
        return;
    }
    let name = Value::from(name);
    let entries = std::mem::take(node);
    for (key, value) in entries {
        if key == "target" {
            node.insert("name".into(), name.clone());
        } else {
            node.insert(key, value);
        }
    }
}

fn flatten_wrapper(child: Value, out: &mut Vec<Value>) {
    let wrapper = child["role"]
        .as_str()
        .is_some_and(|role| WRAPPER_ROLES.contains(&role))
        && child.as_object().is_some_and(|fields| {
            fields
                .keys()
                .all(|key| matches!(key.as_str(), "role" | "children"))
        });
    if !wrapper {
        out.push(child);
        return;
    }
    if let Some(Value::Array(grandchildren)) = child.get("children").cloned() {
        for grandchild in grandchildren {
            flatten_wrapper(grandchild, out);
        }
    }
}

/// Measure the actual serialization (including escaped legacy text) without
/// allocating another frame, stopping at the first byte beyond the limit.
pub(crate) fn exceeds(value: &Value, budget: usize) -> bool {
    !write_limited(value, budget, std::io::sink())
}

/// Serialized size of `value`, without building the text.
pub(crate) fn serialized_bytes(value: &Value) -> u64 {
    struct Count(u64);
    impl std::io::Write for Count {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0 += buf.len() as u64;
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut count = Count(0);
    serde_json::to_writer(&mut count, value).expect("counting writes cannot fail");
    count.0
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

pub(crate) fn limit_workflow(
    response: &mut Value,
    details: Option<String>,
    mode: Option<TextMode>,
) {
    let result = &mut response["result"];
    result["content"] = json!([]);
    let value = &mut result["structuredContent"];
    value["pageErrorsObserved"] = json!(workflow_has_page_errors(value));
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

fn workflow_has_page_errors(value: &Value) -> bool {
    if value["pageErrorsObserved"] == true {
        return true;
    }
    if let Some(items) = value.as_array() {
        return items.iter().any(workflow_has_page_errors);
    }
    value["evidence"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|item| {
            item["kind"] == "pageHealth"
                && (item["entries"]
                    .as_array()
                    .is_some_and(|entries| !entries.is_empty())
                    || item["dropped"].as_u64().is_some_and(|count| count > 0))
        })
        || value["steps"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|step| workflow_has_page_errors(&step["result"]))
        || ["postState", "observationOutcome", "navigationOutcome"]
            .into_iter()
            .filter_map(|key| value.get(key))
            .any(workflow_has_page_errors)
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
            let full = result["structuredContent"].to_string();
            if let Some(content) = result.get_mut("content").and_then(Value::as_array_mut) {
                let item = json!({"type":"text","text":text});
                // A result that carries images already leads with its JSON text.
                if content
                    .first()
                    .is_some_and(|first| first["type"] == "text" && first["text"] == full)
                {
                    content[0] = item;
                } else {
                    content.insert(0, item);
                }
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
        limit_workflow(&mut call, None, Some(TextMode::Full));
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

#[cfg(test)]
mod agent_text_tests {
    use super::*;
    use serde_json::json;

    fn follow_outcome() -> Value {
        json!({"status":"completed","commandId":"d016b40a-af34-4f80-aae1-854feb054d07","evidence":[
            {"kind":"wait","condition":{"kind":"text","target":{"css":"#status","testId":null,"role":null,"accessibleName":null,"label":null,"text":null,"attributes":{},"framePath":[],"shadowPath":[],"ordinal":null,"allowBestMatch":false},"matcher":{"kind":"exact","value":"Status: Active"}},"elapsedMs":27,"observations":2,"observed":"Status: Active"},
            {"kind":"pageGeneration","pageId":"64946d46-71d9-41fb-8f76-64765a14d563","generation":4}],
            "workflowId":"d41f8910-22ac-47f4-acc2-36666aa94bbb","attemptId":"63fa6fb7-c264-4d4a-87f9-3b2aee2175ae","checkpointId":"49cc400e-0278-4e5b-9fdb-d8754b399782",
            "postState":{"status":"completed","source":"live","sessionId":"cedbcb6e-e216-4773-b0e5-f4cc184fd46d","pageId":"64946d46-71d9-41fb-8f76-64765a14d563","workflowId":"d41f8910-22ac-47f4-acc2-36666aa94bbb","retainedAnswer":null,
              "observationOutcome":{"status":"completed","commandId":"049602d8-90ea-459f-a6f3-2a1b54fd6c53","evidence":[
                {"kind":"accessibilitySnapshot","pageId":"64946d46-71d9-41fb-8f76-64765a14d563","nodes":[{"role":"RootWebArea","name":"Atlas","children":[{"role":"main","children":[
                  {"role":"heading","name":"Atlas"},
                  {"role":"LabelText","children":[{"role":"StaticText","name":"Notes"},{"role":"textbox","snapshotRef":"e3","target":{"role":"textbox","accessibleName":"Notes"},"value":"draft","required":false,"readOnly":false,"invalid":false,"children":[{"role":"StaticText","name":"draft"}]}]},
                  {"role":"checkbox","snapshotRef":"e4","target":{"role":"checkbox","accessibleName":"Pinned"},"checked":false},
                  {"role":"paragraph","children":[{"role":"StaticText","name":"Status: Active"}]},
                  {"role":"button","snapshotRef":"e9","target":{"role":"button","accessibleName":"Archive project"},"invalid":false},
                  {"role":"StaticText"},
                  {"role":"link","snapshotRef":"e10","target":{"role":"link","accessibleName":"Open report"},"url":(format!("https://example.test/report?ref={}", "x".repeat(150))),"children":[{"role":"paragraph","children":[{"role":"StaticText","name":"Open report"}]}]},
                  {"role":"button","snapshotRef":"e11","target":{"role":"button","accessibleName":"Edit","ordinal":1}}]}]}],"truncated":false,"pageDerived":true},
                {"kind":"pageGeneration","pageId":"64946d46-71d9-41fb-8f76-64765a14d563","generation":4}],
              "verificationStatus":"notReported","workflowId":"d41f8910-22ac-47f4-acc2-36666aa94bbb","attemptId":"7c9bd01e-0a74-449e-8a3e-36c15ce73c0f"},
            "formSnapshot":null,"pageDerived":true},"postStateStatus":{"status":"available"}})
    }

    #[test]
    fn completed_text_keeps_what_an_agent_acts_on_and_drops_bookkeeping() {
        let outcome = follow_outcome();
        let text = agent_text(&outcome);
        let lean: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(lean["status"], "completed");
        assert_eq!(
            lean["workflowId"], outcome["workflowId"],
            "top-level ids stay"
        );
        for gone in [
            "commandId",
            "attemptId",
            "checkpointId",
            "pageGeneration",
            "notReported",
            "testId",
            "framePath",
            "retainedAnswer",
            "postStateStatus",
        ] {
            assert!(!text.contains(gone), "{gone} is bookkeeping: {text}");
        }
        assert!(
            !text.contains("64946d46"),
            "nested page ids repeat the result: {text}"
        );
        let main = &lean["postState"]["observationOutcome"]["evidence"][0]["nodes"][0]["children"]
            [0]["children"];
        let roles: Vec<&str> = main
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n["role"].as_str().unwrap())
            .collect();
        assert_eq!(
            roles,
            [
                "heading",
                "textbox",
                "checkbox",
                "StaticText",
                "button",
                "link",
                "button"
            ],
            "unnamed paragraphs and empty text fold away: {main}"
        );
        assert_eq!(
            main[1],
            json!({"role":"textbox","snapshotRef":"e3","name":"Notes","value":"draft"}),
            "a plain target is written as the name and value text is not repeated"
        );
        assert_eq!(main[2]["checked"], false, "control state survives");
        assert_eq!(
            main[3],
            json!({"role":"StaticText","name":"Status: Active"})
        );
        assert_eq!(main[5]["name"], "Open report");
        assert!(
            main[5].get("children").is_none(),
            "text repeating the link's name is dropped: {}",
            main[5]
        );
        let url = main[5]["url"].as_str().unwrap();
        assert!(
            url.starts_with("https://example.test/report?ref=x")
                && url.ends_with('…')
                && url.chars().count() == MAX_LINK_URL_CHARS + 1,
            "{url}"
        );
        assert_eq!(
            main[6]["target"],
            json!({"role":"button","accessibleName":"Edit","ordinal":1}),
            "a target with an ordinal stays whole"
        );
        assert_eq!(
            lean["evidence"][0]["condition"]["target"],
            json!({"css":"#status"})
        );
        assert!(
            text.len() * 2 < outcome.to_string().len(),
            "{} of {} bytes",
            text.len(),
            outcome.to_string().len()
        );
    }

    #[test]
    fn direct_snapshot_keeps_the_full_download_url() {
        let url = format!(
            "https://example.test/report?token={}&sig=abc",
            "x".repeat(150)
        );
        let outcome = json!({"status":"completed","evidence":[
            {"kind":"accessibilitySnapshot","nodes":[{"role":"main","children":[
                {"role":"link","target":{"role":"link","accessibleName":"Report"},"url":url}
            ]}]}
        ]});
        let lean: Value = serde_json::from_str(&agent_text(&outcome)).unwrap();
        let link = &lean["evidence"][0]["nodes"][0]["children"][0];
        assert_eq!(link["url"], url);
        assert_eq!(link["name"], "Report");
    }

    #[test]
    fn snapshot_preserves_paragraph_descriptions() {
        let paragraph = json!({"role":"paragraph","description":"Cannot be undone",
            "children":[{"role":"StaticText","name":"Delete account"}]});
        let outcome = json!({"status":"completed","postState":{"evidence":[
            {"kind":"accessibilitySnapshot","nodes":[{"role":"main","children":[paragraph]}]}
        ]}});
        let lean: Value = serde_json::from_str(&agent_text(&outcome)).unwrap();
        assert_eq!(
            lean["postState"]["evidence"][0]["nodes"][0]["children"][0],
            paragraph
        );
    }

    #[test]
    fn wait_target_attributes_are_not_snapshot_nodes() {
        let attributes =
            json!({"role":"link","url":format!("https://example.test/{}", "x".repeat(150))});
        let mut outcome = follow_outcome();
        let target = &mut outcome["evidence"][0]["condition"]["target"];
        *target = json!({"attributes":attributes});
        let lean: Value = serde_json::from_str(&agent_text(&outcome)).unwrap();
        assert_eq!(
            lean["evidence"][0]["condition"]["target"]["attributes"],
            attributes
        );
    }

    #[test]
    fn failures_and_page_data_stay_whole() {
        let failed = json!({"status":"failed","commandId":"c","error":{"code":"waitConditionTimedOut","repair":{"action":"a"}},"evidence":[],"workflowId":"w"});
        assert_eq!(agent_text(&failed), failed.to_string());
        let read = json!({"status":"completed","commandId":"c","evidence":[{"kind":"javaScriptResult","value":{"ok":false,"missing":null,"items":[]}}]});
        let lean: Value = serde_json::from_str(&agent_text(&read)).unwrap();
        assert_eq!(
            lean["evidence"][0]["value"],
            json!({"ok":false,"missing":null,"items":[]})
        );
        for value in [json!([]), json!({}), Value::Null] {
            let read = json!({"status":"completed","evidence":[{"kind":"javaScriptResult","value":value}]});
            let lean: Value = serde_json::from_str(&agent_text(&read)).unwrap();
            assert_eq!(lean["evidence"][0].get("value"), Some(&value));
        }
    }

    #[test]
    fn truncation_retains_the_page_health_verdict_from_nested_steps() {
        let healthy = json!({"status":"completed","steps":[]});
        let unhealthy = json!({"status":"completed","steps":[{"result":[{"steps":[
            {"result":{"evidence":[{"kind":"pageHealth","entries":[],"dropped":1}]}}
        ]}]}]});
        for (outcome, expected) in [(healthy, false), (unhealthy, true)] {
            let mut reply = json!({"result":{"structuredContent":outcome,"content":[]}});
            for _ in 0..2 {
                limit_workflow(&mut reply, None, None);
                let result = &reply["result"]["structuredContent"];
                assert_eq!(result["steps"], json!([]));
                assert_eq!(result["pageErrorsObserved"], expected);
            }
        }
    }

    #[test]
    fn image_results_lead_with_one_text_item() {
        let outcome = json!({"status":"completed","commandId":"c","evidence":[]});
        let mut response = json!({"result":{"content":[{"type":"text","text":outcome.to_string()},{"type":"image","data":"AA==","mimeType":"image/png"}],"structuredContent":outcome}});
        apply_text(&mut response, Some(TextMode::Agent));
        let content = response["result"]["content"].as_array().unwrap();
        assert_eq!(content.len(), 2, "{content:?}");
        assert_eq!(
            content[0]["text"],
            r#"{"status":"completed","evidence":[]}"#
        );
        assert_eq!(content[1]["type"], "image");
    }
}
