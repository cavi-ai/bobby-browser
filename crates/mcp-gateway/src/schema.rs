use std::collections::{BTreeSet, HashMap};
use std::sync::OnceLock;

use serde_json::{json, Map, Value};

use crate::protocol::MAX_EVENT_LIMIT;
use crate::workflow_handles::{workflow_scope_for_tool, WorkflowScope};

pub(crate) use types::MAX_CHECKPOINT_EVIDENCE_REFS as MAX_EVIDENCE_ITEMS;
const MAX_COLLECTION_ITEMS: usize = 128;
const MAX_STRING_BYTES: usize = 4096;
const MAX_URL_BYTES: usize = 8192;
const MAX_HTML_BYTES: usize = 64 * 1024;
const MAX_TIMEOUT_MS: u64 = 300_000;
const MAX_NETWORK_IGNORE_SUBSTRINGS: usize = 32;
const MAX_NETWORK_IGNORE_SUBSTRING_BYTES: usize = 512;
const MAX_NETWORK_IGNORE_RESOURCE_TYPES: usize = 32;
const MAX_EXCLUDED_CLASSES: usize = 64;
pub(crate) const MAX_WORKFLOW_GOAL_SCALARS: usize = 256;
// Output-only: bounds for definitions reachable solely from `structuredContent`,
// never from a tool argument.
const MAX_RECOVERY_RECEIPTS: usize = 64;
/// Cap on workflows a single `recovery_status` discovery answers with.
pub(crate) use types::MAX_RECOVERY_DISCOVERY as MAX_RECOVERABLE_WORKFLOWS;

pub(crate) fn validate_tool_arguments(
    name: &str,
    arguments: &Value,
) -> Result<(), SchemaViolation> {
    let schema = tool_schema(name);
    validate(&schema, &schema, arguments)
}

pub(crate) fn tool_schema(name: &str) -> Value {
    let (properties, required) = crate::catalog::descriptor(name)
        .map(|descriptor| (descriptor.schema)())
        .unwrap_or_else(|| (json!({}), vec![]));
    let mut schema = object(properties, &required);
    if tool_requires_locator(name) {
        schema["anyOf"] = json!([
            {"required":["selector"]},
            {"required":["target"],"properties":{"target":{"type":"object"}}}
        ]);
        if name == "upload_files" {
            schema["anyOf"]
                .as_array_mut()
                .unwrap()
                .push(json!({"required":["controlId"]}));
        }
    }
    schema["$schema"] = json!("https://json-schema.org/draft/2020-12/schema");
    schema["$defs"] = reachable_definitions(&schema);
    schema
}

pub(crate) fn tool_requires_locator(name: &str) -> bool {
    matches!(
        name,
        "click"
            | "type_text"
            | "upload_files"
            | "click_and_wait_for_popup"
            | "click_and_wait_for_download"
    )
}

pub(crate) fn a11y_snapshot_schema() -> (Value, Vec<&'static str>) {
    (
        json!({
            "workflowId": id(),
            "sessionId": id(),
            "pageId": id(),
            "maxNodes": {"type":"integer","minimum":1,"maximum":2048},
            "target": {"type":"object","description":"Scope to a target subtree, such as a form; use a wait_for target."}
        }),
        vec!["sessionId", "pageId"],
    )
}

pub(crate) fn checkpoint_save_schema() -> (Value, Vec<&'static str>) {
    (
        json!({
            "checkpoint":{"$ref":"#/$defs/WorkflowCheckpoint"},
            "evidenceRefs":array(id(), MAX_EVIDENCE_ITEMS)
        }),
        vec!["checkpoint"],
    )
}

pub(crate) fn click_schema() -> (Value, Vec<&'static str>) {
    (
        json!({
            "workflowId": id(),
            "commandId": id_pin(),
            "attemptId": id_pin(),
            "sessionId": id(),
            "pageId": id(),
            "selector": string(1, MAX_STRING_BYTES),
            "target": nullable(json!({"$ref":"#/$defs/TargetSpec"})),
            "boundary": {"type":"boolean"},
            "includePostState":{"type":"boolean","description":"Return page state; defaults to boundary"},
            "autoCheckpoint":{"type":"boolean"},
            "expectedUrl": nullable(string(1, MAX_URL_BYTES)),
            "modifiers": {
                "type": "array",
                "maxItems": 4,
                "uniqueItems": true,
                "items": {
                    "type": "string",
                    "enum": ["shift", "ctrl", "alt", "meta"]
                }
            }
        }),
        vec!["sessionId", "pageId"],
    )
}

pub(crate) fn click_and_wait_for_download_schema() -> (Value, Vec<&'static str>) {
    (
        json!({
            "workflowId": id(),
            "commandId": id_pin(),
            "attemptId": id_pin(),
            "sessionId": id(),
            "pageId": id(),
            "selector": string(1, MAX_STRING_BYTES),
            "target": nullable(json!({"$ref":"#/$defs/TargetSpec"})),
            "timeoutMs": timeout_ms(),
            "autoCheckpoint":{"type":"boolean"}
        }),
        vec!["sessionId", "pageId"],
    )
}

pub(crate) fn command_execute_schema() -> (Value, Vec<&'static str>) {
    (
        json!({
            "envelope":{"$ref":"#/$defs/CommandEnvelope"},
            "idempotencyKey":string(1, 128)
        }),
        vec!["envelope"],
    )
}

pub(crate) fn context_ask_schema() -> (Value, Vec<&'static str>) {
    (
        json!({
            "sessionId": id(),
            "pageId": id(),
            "description": string(1, 256)
        }),
        vec!["sessionId", "pageId", "description"],
    )
}

pub(crate) fn control_action_schema() -> (Value, Vec<&'static str>) {
    (
        json!({
            "workflowId": id(),
            "sessionId": id(),
            "pageId": id(),
            "target": {"$ref":"#/$defs/ControlTarget"},
            "action": {"$ref":"#/$defs/ControlActionKind"}
        }),
        vec!["sessionId", "pageId", "target", "action"],
    )
}

pub(crate) fn cookie_delete_schema() -> (Value, Vec<&'static str>) {
    (
        json!({
            "workflowId": id(),
            "sessionId": id(),
            "pageId": id(),
            "urls": array(string(1, MAX_URL_BYTES), 64),
            "names": array(string(1, 1024), 128)
        }),
        vec!["sessionId", "pageId"],
    )
}

pub(crate) fn cookie_get_schema() -> (Value, Vec<&'static str>) {
    (
        json!({
            "workflowId": id(),
            "sessionId": id(),
            "pageId": id(),
            "urls": array(string(1, MAX_URL_BYTES), 64)
        }),
        vec!["sessionId", "pageId"],
    )
}

pub(crate) fn cookie_set_schema() -> (Value, Vec<&'static str>) {
    (
        json!({
            "workflowId": id(),
            "sessionId": id(),
            "pageId": id(),
            "cookies": array(json!({"$ref":"#/$defs/SetCookieParam"}), 128)
        }),
        vec!["sessionId", "pageId", "cookies"],
    )
}

pub(crate) fn dialog_schema() -> (Value, Vec<&'static str>) {
    (
        json!({
            "workflowId": id(),
            "sessionId": id(),
            "pageId": id(),
            "action": {"type":"string","enum":["accept","dismiss"]},
            "timeoutMs": timeout_ms()
        }),
        vec!["sessionId", "pageId", "action"],
    )
}

pub(crate) fn download_url_schema() -> (Value, Vec<&'static str>) {
    (
        json!({
            "workflowId": id(),
            "sessionId": id(),
            "pageId": id(),
            "url": string(1, MAX_URL_BYTES),
            "expectedContentType": nullable(string(1, 256)),
            "maxBytes": {"type":"integer","minimum":1,"maximum":1099511627776_u64},
            "saveAs": nullable(string(1, 4096))
        }),
        vec!["sessionId", "pageId", "url", "maxBytes"],
    )
}

pub(crate) fn emulate_schema() -> (Value, Vec<&'static str>) {
    (
        json!({
            "workflowId": id(),
            "sessionId": id(),
            "pageId": id(),
            "viewport": nullable(object(
                json!({"width":{"type":"integer","minimum":1,"maximum":16384},"height":{"type":"integer","minimum":1,"maximum":16384}}),
                &["width", "height"]
            )),
            "geolocation": nullable(object(
                json!({
                    "latitude":{"type":"number","minimum":-90,"maximum":90},
                    "longitude":{"type":"number","minimum":-180,"maximum":180},
                    "accuracy":nullable(json!({"type":"number","minimum":0}))
                }),
                &["latitude", "longitude"]
            )),
            "mobile": {"type":"boolean"}
        }),
        vec!["sessionId", "pageId"],
    )
}

pub(crate) fn evaluate_javascript_schema() -> (Value, Vec<&'static str>) {
    (
        json!({
            "workflowId": id(),
            "sessionId": id(),
            "pageId": id(),
            "expression": string(1, MAX_HTML_BYTES),
            "timeoutMs": timeout_ms(),
            "awaitPromise": {"type":"boolean"}
        }),
        vec!["sessionId", "pageId", "expression"],
    )
}

pub(crate) fn events_read_schema() -> (Value, Vec<&'static str>) {
    (
        json!({
            "cursor":{"type":"integer","minimum":0},
            "limit":{"type":"integer","minimum":1,"maximum":MAX_EVENT_LIMIT}
        }),
        vec!["limit"],
    )
}

pub(crate) fn extract_structured_schema() -> (Value, Vec<&'static str>) {
    (
        json!({
            "workflowId": id(),
            "sessionId": id(),
            "pageId": id(),
            "schema": any_value(),
            "purpose": nullable(string(1, 256))
        }),
        vec!["sessionId", "pageId", "schema"],
    )
}

pub(crate) fn form_snapshot_input_schema() -> (Value, Vec<&'static str>) {
    (
        json!({"workflowId": id(), "sessionId": id(), "pageId": id(), "maxControls":{"type":"integer","minimum":1,"maximum":512}}),
        vec!["sessionId", "pageId"],
    )
}

pub(crate) fn inspect_schema() -> (Value, Vec<&'static str>) {
    (
        json!({
            "workflowId": id(),
            "sessionId": id(),
            "pageId": id(),
            "selector": nullable(string(1, MAX_STRING_BYTES)),
            "target": nullable(json!({"$ref":"#/$defs/TargetSpec"})),
            "includeHtml": {"type":"boolean"}
        }),
        vec!["sessionId", "pageId"],
    )
}

pub(crate) fn intent_complete_form_schema() -> (Value, Vec<&'static str>) {
    let mut field = complete_form_field(&["name", "value"]);
    field["if"] = json!({"required":["purpose"]});
    field["else"] = json!({"properties":{"name":string(1, types::MAX_INTENT_PURPOSE_BYTES)}});
    (
        intent_properties(json!({
            "fields":nonempty_array(field, MAX_COLLECTION_ITEMS),
            "evidenceDetail":{"type":"string","enum":["compact","full"]},
            "screenshot":{"type":"boolean"}
        })),
        intent_required(&["purpose", "fields"]),
    )
}

pub(crate) fn intent_detect_challenge_schema() -> (Value, Vec<&'static str>) {
    (
        intent_properties(json!({
            "hints": challenge_hints_schema("timeoutMs")
        })),
        intent_required(&["purpose"]),
    )
}

pub(crate) fn intent_dismiss_obstruction_schema() -> (Value, Vec<&'static str>) {
    (
        intent_properties(json!({"timeoutMs":timeout_ms()})),
        intent_required(&["purpose"]),
    )
}

pub(crate) fn intent_enter_code_schema() -> (Value, Vec<&'static str>) {
    (
        intent_scope(json!({
            "code":string(1, 64),
            "hints":{"$ref":"#/$defs/IntentHints"},
            "submit":{"type":"boolean"},
            "expectedState":{"$ref":"#/$defs/WaitForCommand"},
            "autoCheckpoint":{"type":"boolean"}
        })),
        intent_required(&["code"]),
    )
}

pub(crate) fn intent_extract_schema() -> (Value, Vec<&'static str>) {
    (
        without_property(
            intent_properties(json!({
                "fields":nonempty_array(extract_field(&["name"]), MAX_COLLECTION_ITEMS)
            })),
            "hints",
        ),
        intent_required(&["purpose", "fields"]),
    )
}

pub(crate) fn intent_fill_schema() -> (Value, Vec<&'static str>) {
    (
        intent_properties(json!({"value":{"$ref":"#/$defs/FillValue"}})),
        intent_required(&["purpose", "value"]),
    )
}

pub(crate) fn intent_follow_schema() -> (Value, Vec<&'static str>) {
    let mut extra = crate::argument_contracts::follow_wait_properties();
    merge_properties(
        &mut extra,
        json!({
            "evidenceDetail":{"type":"string","enum":["compact","full"]},
            "boundary":{"type":"boolean"},
            "autoCheckpoint":{"type":"boolean"}
        }),
    );
    (intent_properties(extra), intent_required(&["purpose"]))
}

pub(crate) fn intent_locate_schema() -> (Value, Vec<&'static str>) {
    (intent_properties(json!({})), intent_required(&["purpose"]))
}

pub(crate) fn intent_submit_and_verify_schema() -> (Value, Vec<&'static str>) {
    (
        intent_properties(json!({
            "expectedState":{"$ref":"#/$defs/WaitForCommand"},
            "evidenceDetail":{"type":"string","enum":["compact","full"]},
            "autoCheckpoint":{"type":"boolean"},
            "reSubmit":{"type":"boolean","description":"Submit again despite boundaryAlreadyExecuted."},
            "screenshot":{"type":"boolean"}
        })),
        intent_required(&["purpose"]),
    )
}

pub(crate) fn workflow_run_schema() -> (Value, Vec<&'static str>) {
    (
        json!({
            "workflowId": id(),
            "sessionId": id(),
            "pageId": id(),
            "workflow": string(1, 64),
            // Checked against the workflow's own inputs.
            "inputs": {"type":"object"},
            "runId": string(1, 64),
            "from": string(1, 32)
        }),
        vec!["sessionId", "pageId", "workflow"],
    )
}

/// Most pages `collectLinks` reads in one call.
pub(crate) const MAX_WORKFLOW_PAGES: u32 = 20;
/// Most links `collectLinks` returns.
pub(crate) const MAX_WORKFLOW_LINKS: usize = 512;

pub(crate) fn intent_wait_for_state_schema() -> (Value, Vec<&'static str>) {
    (
        intent_scope(json!({
            "condition":{"$ref":"#/$defs/WaitCondition"},
            "timeoutMs":timeout_ms()
        })),
        intent_required(&["condition", "timeoutMs"]),
    )
}

pub(crate) fn job_cancel_schema() -> (Value, Vec<&'static str>) {
    (json!({"jobId": string(1, 128)}), vec!["jobId"])
}

pub(crate) fn job_submit_schema() -> (Value, Vec<&'static str>) {
    (
        json!({
            "name": string(1, MAX_STRING_BYTES),
            "payload": {},
            "priority": {"type":"string","enum":["low","normal","high","critical"]},
            "maxRetries": {"type":"integer","minimum":0,"maximum":32},
            "timeoutMs": timeout_ms()
        }),
        vec!["name"],
    )
}

pub(crate) fn navigate_schema() -> (Value, Vec<&'static str>) {
    (
        json!({
            "workflowId": id(),
            "sessionId": id(),
            "pageId": id(),
            "url": string(1, MAX_URL_BYTES),
            "includePostState":{"type":"boolean","description":"Include page state"},
            "waitUntil": {"type":"string","enum":["commit","domContentLoaded","interactive","networkIdle"]},
            "timeoutMs": timeout_ms()
        }),
        vec!["sessionId", "pageId", "url"],
    )
}

pub(crate) fn network_log_schema() -> (Value, Vec<&'static str>) {
    (
        json!({
            "workflowId": id(),
            "sessionId": id(),
            "pageId": id(),
            "clear": {"type":"boolean"}
        }),
        vec!["sessionId", "pageId"],
    )
}

pub(crate) fn page_activate_schema() -> (Value, Vec<&'static str>) {
    (
        json!({
            "sessionId": id(),
            "pageId": id(),
            "workflowId": id(),
            // handle+pageId = "activate this page and rebind the
            // handle": normalization accepts the mix for this tool
            // only, so the validation schema declares the handle too.
            "workflowHandle": workflow_handle()
        }),
        vec!["sessionId", "pageId"],
    )
}

pub(crate) fn page_close_schema() -> (Value, Vec<&'static str>) {
    (
        json!({"sessionId": id(), "pageId": id(), "workflowId": id()}),
        vec!["sessionId", "pageId"],
    )
}

pub(crate) fn page_list_schema() -> (Value, Vec<&'static str>) {
    (
        json!({"sessionId": id(), "workflowId": id()}),
        vec!["sessionId"],
    )
}

pub(crate) fn page_open_schema() -> (Value, Vec<&'static str>) {
    (
        json!({"sessionId": id(), "url": string(1, MAX_URL_BYTES)}),
        vec!["sessionId"],
    )
}

pub(crate) fn pdf_schema() -> (Value, Vec<&'static str>) {
    (
        json!({
            "workflowId": id(),
            "sessionId": id(),
            "pageId": id(),
            "landscape": {"type":"boolean"},
            "printBackground": {"type":"boolean"},
            "scale": {"type":"number","minimum":0.1,"maximum":2.0},
            "pageRanges": nullable(string(0, 256))
        }),
        vec!["sessionId", "pageId"],
    )
}

pub(crate) fn recovery_status_schema() -> (Value, Vec<&'static str>) {
    (
        json!({
            "workflowId":id(),
            "sessionId":id(),
            "limit":{"type":"integer","minimum":1,"maximum":MAX_RECOVERABLE_WORKFLOWS}
        }),
        vec![],
    )
}

pub(crate) fn runtime_info_schema() -> (Value, Vec<&'static str>) {
    (
        json!({"engine":{"type":"string","enum":["chromium","firefox","webKit"]}}),
        vec![],
    )
}

pub(crate) fn empty_schema() -> (Value, Vec<&'static str>) {
    (json!({}), vec![])
}

pub(crate) fn screenshot_schema() -> (Value, Vec<&'static str>) {
    (
        json!({
            "workflowId": id(),
            "sessionId": id(),
            "pageId": id(),
            "mode": {"$ref":"#/$defs/ScreenshotMode"},
            "maxEdge": {"type":"integer","minimum":1,"description":"Shrink the stored image so its longest side is at most this many pixels."},
            "saveAs": string(1, 4096)
        }),
        vec!["sessionId", "pageId"],
    )
}

pub(crate) fn session_close_schema() -> (Value, Vec<&'static str>) {
    (json!({"sessionId": id()}), vec!["sessionId"])
}

pub(crate) fn session_create_schema() -> (Value, Vec<&'static str>) {
    (
        json!({
            "profile": string(1, 128),
            "proxy": nullable(string(0, 2048)),
            "executionPolicy": object(
                json!({
                    "javascriptEvaluation":{"type":"boolean"},
                    "visionAssist":{"type":"boolean"},
                    "fingerprint":{"type":"boolean"},
                    "humanize":{"type":"boolean"},
                    "passwordManager":{"type":"boolean"},
                    "visionNode":string(1, 128),
                    "engine":session_engine()
                }),
                &[]
            ),
            "zigzagzig":{"type":"boolean"}
        }),
        vec!["profile"],
    )
}

fn session_engine() -> Value {
    json!({"enum":["chromium","firefox"]})
}

pub(crate) fn toolset_select_schema() -> (Value, Vec<&'static str>) {
    (
        json!({
            "toolset": {"type":"string","enum":["full","explore","act","intent","verify"]}
        }),
        vec!["toolset"],
    )
}

pub(crate) fn type_text_schema() -> (Value, Vec<&'static str>) {
    (
        json!({
            "workflowId": id(),
            "sessionId": id(),
            "pageId": id(),
            "selector": string(1, MAX_STRING_BYTES),
            "target": nullable(json!({"$ref":"#/$defs/TargetSpec"})),
            "value": string(0, MAX_STRING_BYTES),
            "clearFirst": {"type":"boolean"},
            "expectedUrl": nullable(string(1, MAX_URL_BYTES))
        }),
        vec!["sessionId", "pageId", "value"],
    )
}

pub(crate) fn upload_files_schema() -> (Value, Vec<&'static str>) {
    (
        json!({
            "workflowId": id(),
            "sessionId": id(),
            "pageId": id(),
            "selector": string(1, MAX_STRING_BYTES),
            "target": nullable(json!({"$ref":"#/$defs/TargetSpec"})),
            "controlId": string(1, 128),
            "paths": array(string(1, 4096), 16),
            "expectedState": {"$ref":"#/$defs/WaitForCommand"},
            "autoCheckpoint":{"type":"boolean"}
        }),
        vec!["sessionId", "pageId", "paths"],
    )
}

pub(crate) fn wait_for_schema() -> (Value, Vec<&'static str>) {
    (
        json!({
            "workflowId": id(),
            "sessionId": id(),
            "pageId": id(),
            "condition": {"$ref":"#/$defs/WaitCondition"},
            "timeoutMs": timeout_ms()
        }),
        vec!["sessionId", "pageId", "condition", "timeoutMs"],
    )
}

pub(crate) fn workflow_observe_schema() -> (Value, Vec<&'static str>) {
    (
        json!({
            // `WORKFLOW_SCOPE_TOOLS` (SessionPageWorkflow): the
            // advertisement rewrites this into handle-XOR-explicit-ids.
            // `workflowHandle` stays declared (never required) so a
            // pre-normalization call validates the same as other
            // scope tools.
            "workflowHandle": workflow_handle(),
            // `validate_string` is intentionally byte-oriented. Four bytes per
            // scalar prevents it from rejecting a valid 256-scalar UTF-8 goal;
            // the observe parser applies the scalar limit before registry lookup.
            "sessionId": id(),
            "pageId": id(),
            "workflowId": id(),
            "goal": string(0, MAX_WORKFLOW_GOAL_SCALARS * 4),
            "maxNodes": {"type":"integer","minimum":1,"maximum":2048},
            "includeForms": {"type":"boolean"},
            "maxControls": {"type":"integer","minimum":1,"maximum":512},
            "evidenceDetail":{"type":"string","enum":["compact","full"]},
            "target": {"type":"object","description":"Scope the observation to one region's subtree (same shape as a11y_snapshot.target) instead of the whole page"}
        }),
        vec!["sessionId", "pageId"],
    )
}

pub(crate) fn workflow_recover_schema() -> (Value, Vec<&'static str>) {
    (json!({"workflowId":id()}), vec!["workflowId"])
}

pub(crate) fn workflow_start_schema() -> (Value, Vec<&'static str>) {
    (
        json!({
            "profile": {"type":"string","minLength":1,"maxLength":128,"default":"default"},
            "includePostState":{"type":"boolean","description":"Include page state"},
            "proxy": nullable(string(0, 2048)),
            "executionPolicy": object(
                json!({
                    "javascriptEvaluation":{"type":"boolean"},
                    "visionAssist":{"type":"boolean"},
                    "fingerprint":{"type":"boolean"},
                    "humanize":{"type":"boolean"},
                    "passwordManager":{"type":"boolean"},
                    "visionNode":string(1, 128),
                    "engine":session_engine()
                }),
                &[]
            ),
            "zigzagzig":{"type":"boolean"},
            "url": string(1, MAX_URL_BYTES),
            "callerKey": string(1, 128)
        }),
        vec![],
    )
}

/// The schema advertised in `tools/list`, distinct from the schema
/// `validate_tool_arguments` enforces at dispatch.
///
/// Keeps named tools' nested argument grammar discoverable. Only the generic
/// `command_execute` escape hatch collapses `envelope.command`; primitives
/// without a named tool are documented in `bobby://primitives`.
pub(crate) fn advertised_tool_schema(name: &str) -> Value {
    static CACHE: OnceLock<HashMap<&'static str, Value>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| {
        crate::catalog::EVERY_TOOL
            .iter()
            .map(|&tool| (tool, build_advertised_tool_schema(tool)))
            .collect()
    });
    cache
        .get(name)
        .cloned()
        .unwrap_or_else(|| build_advertised_tool_schema(name))
}

fn build_advertised_tool_schema(name: &str) -> Value {
    let mut schema = tool_schema(name);
    // The draft URL is constant and MCP does not require it per tool; the
    // validation schema keeps it. ~80 bytes x 47 tools of pure connect fat.
    schema
        .as_object_mut()
        .expect("tool schema is an object")
        .remove("$schema");
    let mut patched = definitions();
    let patched = patched.as_object_mut().expect("definitions is an object");
    apply_advertised_input_patches(patched);
    if workflow_scope_for_tool(name).is_some() {
        patched.insert("H".to_owned(), workflow_handle());
    }
    if name == "command_execute" {
        if let Some(command_envelope) = patched.get_mut("CommandEnvelope") {
            command_envelope["properties"]["command"] = json!({
                "type": "object",
                "description": "One command as {\"kind\":\"primitive\"|\"intent\",\"input\":{…}}. \
            Prefer named tools for common actions; they build this envelope."
            });
        }
    }
    if name == "workflow_observe" {
        schema["properties"]["goal"]["maxLength"] = json!(MAX_WORKFLOW_GOAL_SCALARS);
    }
    if name == "workflow_start" {
        schema["properties"]["proxy"] = json!({"type":["string","null"],"maxLength":2048});
        schema["properties"]["executionPolicy"]
            .as_object_mut()
            .expect("execution policy is an object schema")
            .remove("required");
    }
    apply_workflow_scope_advertisement(name, &mut schema);
    // A root union makes some schema-to-TypeScript renderers discard the
    // sibling properties. Keep the object visible and express invalid
    // locator combinations as a separate exclusion instead.
    if tool_requires_locator(name) {
        schema.as_object_mut().unwrap().remove("anyOf");
        let mut absent = json!({"selector":false,"target":{"type":"null"}});
        if name == "upload_files" {
            absent["controlId"] = json!(false);
        }
        schema["not"] = json!({"properties":absent});
    }
    if name == "intent_follow" {
        schema["not"] = crate::argument_contracts::follow_exactly_one_not();
    }
    let seed = json!({"properties": schema["properties"], "required": schema["required"]});
    let defs = reachable_definitions_from(&seed, patched);
    if defs.as_object().is_some_and(|defs| !defs.is_empty()) {
        schema["$defs"] = defs;
    } else {
        schema
            .as_object_mut()
            .expect("tool schemas are objects")
            .remove("$defs");
    }
    if let Some(example) = tool_argument_example(name) {
        schema["examples"] = json!([example]);
    }
    compact_advertised_schema(&mut schema);
    describe_parameters(name, &mut schema);
    schema
}

/// Adds parameter guidance that carries more information than the field name
/// and type. Validation schemas are unaffected.
fn describe_parameters(name: &str, schema: &mut Value) {
    let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut) else {
        return;
    };
    for (key, property) in properties.iter_mut() {
        let Some(fields) = property.as_object_mut() else {
            continue;
        };
        if fields
            .get("description")
            .and_then(Value::as_str)
            .is_some_and(|text| !text.is_empty())
        {
            continue;
        }
        if let Some(text) = parameter_description(name, key) {
            fields.insert("description".to_owned(), json!(text));
        }
    }
}

fn parameter_description(tool: &str, property: &str) -> Option<&'static str> {
    Some(match (tool, property) {
        ("runtime_info", "engine") => "Engine to inspect; default if omitted.",
        ("download_url", "url") => "URL to download.",
        ("download_url", "maxBytes") => "Largest download accepted, in bytes.",
        ("download_url", "saveAs") => "Absolute path to save the file to.",
        ("screenshot", "saveAs") => "Same rules as download_url saveAs.",
        ("workflow_start", "profile") => "Browser profile; defaults to default.",
        ("workflow_start", "callerKey") => "Job key echoed in evidenceKey.",
        ("download_url", "expectedContentType") => "Content type the response must have.",
        ("intent_complete_form", "fields") => "Fields to fill in order. Field purpose defaults to name.",
        ("workflow_run", "workflow") => "Name in bobby://workflows.",
        ("workflow_run", "inputs") => "Its inputs.",
        ("workflow_run", "runId") => "Rerun this earlier run.",
        ("workflow_run", "from") => "Step to rerun from.",
        ("intent_enter_code", "code") => "The code. Spaces and dashes are ignored.",
        ("intent_enter_code", "hints") => "Names the code field; omit to use the one the page shows.",
        ("intent_enter_code", "submit") => "Press the step's submit control; default true.",
        ("intent_enter_code", "expectedState") => "Wait that proves the code was accepted; default is the page leaving the code step.",
        ("intent_extract", "fields") => "Named fields to read. Field purpose defaults to name.",
        ("intent_extract" | "extract_structured", "purpose") => "What to extract, in plain words.",
        ("extract_structured", "schema") => "JSON Schema the extracted value must match.",
        ("type_text", "value") => "Text.",
        ("control_action", "action") => "Native control action, including its kind and value fields.",
        ("intent_follow", "purpose") => "Control label; hints.accessibleName is exact.",
        ("intent_follow", "expectedState" | "expectedDestination") => {
            crate::argument_contracts::FOLLOW_WAIT_DESCRIPTION
        },
        ("dialog", "action") => "accept or dismiss.",
        ("cookie_delete", "names") => "Cookie names to delete; all when omitted.",
        ("cookie_delete" | "cookie_get", "urls") => "URLs whose cookies apply.",
        ("recovery_status", "limit") => "Most workflows to list.",
        ("events_read", "limit") => "Most events to return.",
        (_, "sessionId") => "Session.",
        (_, "pageId") => "Page.",
        (_, "workflowId") => "Workflow.",
        (_, "workflowHandle") => "From workflow_start.",
        (_, "commandId") => "Pinned command.",
        (_, "attemptId") => "Pinned attempt.",
        (_, "idempotencyKey") => "Dedup key.",
        (_, "autoCheckpoint") => "Save checkpoint.",
        (_, "boundary") => "Run at most once.",
        (_, "evidenceDetail") => "Detail level.",
        (_, "screenshot") => "Shot on success.",
        (_, "selector") => "CSS selector.",
        (_, "target") => "Target from a fresh snapshot, or a locator such as {css:\"#submit\"} or {role:\"button\",accessibleName:\"Submit\"}.",
        (_, "value") => "Typed field action with its kind and value fields.",
        (_, "condition") => "Condition to wait for; text and value conditions require a target and matcher.",
        (_, "expectedUrl") => "URL expected after.",
        (_, "modifiers") => "Held keys.",
        (_, "timeoutMs") => "Timeout, ms.",
        (_, "url") => "URL to load.",
        (_, "waitUntil") => "Load state.",
        (_, "purpose") => "Control's purpose.",
        (_, "hints") => "Locator hints.",
        (_, "expectedDestination") => "Expected destination.",
        (_, "expectedState") => "Expected state after.",
        (_, "maxNodes") => "Node limit.",
        (_, "maxControls") => "Control limit.",
        (_, "includeForms") => "Add form snapshot.",
        (_, "goal") => "What to find.",
        (_, "profile") => "Profile name.",
        (_, "proxy") => "Proxy URL or null.",
        (_, "executionPolicy") => "Opt-in features.",
        (_, "zigzagzig") => "All flags plus recovery.",
        (_, "toolset") => "Phase to list.",
        (_, "clearFirst") => "Replace the text (default); false appends.",
        (_, "paths") => "Absolute file paths.",
        (_, "controlId") => "form_snapshot control id.",
        (_, "expression") => "JavaScript expression to evaluate.",
        (_, "awaitPromise") => "Await a returned promise.",
        (_, "checkpoint") => "Checkpoint to persist.",
        (_, "evidenceRefs") => "Command ids whose evidence backs the checkpoint.",
        (_, "cursor") => "Return events after this cursor.",
        (_, "clear") => "Clear the buffer after reading; default true.",
        (_, "cookies") => "Cookies to store, at most 128.",
        (_, "description") => "The control, described in plain words.",
        (_, "envelope") => "Command envelope to execute.",
        (_, "viewport") => "Viewport width and height.",
        (_, "geolocation") => "Latitude, longitude and accuracy.",
        (_, "mobile") => "Emulate a mobile device.",
        (_, "jobId") => "Job id from job_submit.",
        (_, "name") => "Built-in job name.",
        (_, "payload") => "Job input.",
        (_, "priority") => "Queue priority.",
        (_, "maxRetries") => "Retries after a failure.",
        (_, "landscape") => "Landscape orientation.",
        (_, "printBackground") => "Print background graphics.",
        (_, "scale") => "Scale from 0.1 to 2.0.",
        (_, "pageRanges") => "Pages to print, such as 1-3.",
        (_, "mode") => "viewport, fullPage, or one element.",
        (_, "includeHtml") => "Also return the element's HTML.",
        (_, "limit") => "Most entries to return.",
        _ => return None,
    })
}

/// Advertise-only rewrites that accept exactly the same instances and drop
/// bytes every `tools/list` re-downloads: a local definition used by one bare
/// `$ref`, or smaller than each of its references, is inlined; the draft URL
/// is dropped; and
/// `{"oneOf":[X,{"type":"null"}]}` is folded into `X`
/// with `"type":[T,"null"]` when `X` names a single non-null type and carries
/// no keyword that could also match `null`. Instance data under `examples`,
/// `const`, `enum`, and `default` is left alone.
pub(crate) fn compact_advertised_schema(schema: &mut Value) {
    inline_compact_definitions(schema);
    compact_advertised_node(schema);
}

const INSTANCE_KEYWORDS: [&str; 4] = ["examples", "const", "enum", "default"];

fn inline_compact_definitions(schema: &mut Value) {
    while let Some(name) = compact_definition(schema) {
        let body = schema["$defs"]
            .as_object_mut()
            .and_then(|defs| defs.remove(&name))
            .expect("compact_definition names an existing definition");
        if schema["$defs"].as_object().is_some_and(Map::is_empty) {
            schema
                .as_object_mut()
                .expect("advertised schemas are objects")
                .remove("$defs");
        }
        replace_bare_ref(schema, &format!("#/$defs/{name}"), &body);
    }
}

/// Only bare references can be replaced without merging sibling constraints.
/// A shared definition is expanded only when each replacement is no larger
/// than its reference, so removing its definition always reduces the result.
fn compact_definition(schema: &Value) -> Option<String> {
    let defs = schema.get("$defs")?.as_object()?;
    let mut uses = std::collections::BTreeMap::<&str, (usize, bool)>::new();
    count_definition_refs(schema, &mut uses);
    uses.into_iter()
        .find(|(name, (count, bare))| {
            *bare
                && defs.get(*name).is_some_and(|body| {
                    !refers_to(body, name)
                        && !has_schema_identity(body)
                        && (*count == 1
                            || body.to_string().len()
                                <= json!({"$ref":format!("#/$defs/{name}")}).to_string().len())
                })
        })
        .map(|(name, _)| name.to_owned())
}

/// Moving a schema identifier or dynamic reference can change its scope even
/// when the replacement is otherwise structurally identical.
fn has_schema_identity(value: &Value) -> bool {
    match value {
        Value::Object(fields) => fields.iter().any(|(key, value)| {
            matches!(
                key.as_str(),
                "$id"
                    | "$anchor"
                    | "$dynamicAnchor"
                    | "$dynamicRef"
                    | "$recursiveAnchor"
                    | "$recursiveRef"
            ) || (!INSTANCE_KEYWORDS.contains(&key.as_str()) && has_schema_identity(value))
        }),
        Value::Array(values) => values.iter().any(has_schema_identity),
        _ => false,
    }
}

fn count_definition_refs<'a>(
    value: &'a Value,
    uses: &mut std::collections::BTreeMap<&'a str, (usize, bool)>,
) {
    match value {
        Value::Object(fields) => {
            if let Some(target) = fields
                .get("$ref")
                .and_then(Value::as_str)
                .and_then(|target| target.strip_prefix("#/$defs/"))
            {
                let (name, pointer) = target.split_once('/').unwrap_or((target, ""));
                let entry = uses.entry(name).or_insert((0, true));
                entry.0 += 1;
                entry.1 &= pointer.is_empty() && fields.len() == 1;
            }
            for (key, value) in fields {
                if !INSTANCE_KEYWORDS.contains(&key.as_str()) {
                    count_definition_refs(value, uses);
                }
            }
        }
        Value::Array(values) => values
            .iter()
            .for_each(|value| count_definition_refs(value, uses)),
        _ => {}
    }
}

fn refers_to(value: &Value, name: &str) -> bool {
    let mut uses = std::collections::BTreeMap::new();
    count_definition_refs(value, &mut uses);
    uses.contains_key(name)
}

fn replace_bare_ref(value: &mut Value, target: &str, body: &Value) {
    match value {
        Value::Object(fields) => {
            if fields.len() == 1 && fields.get("$ref").and_then(Value::as_str) == Some(target) {
                *value = body.clone();
                return;
            }
            for (key, value) in fields.iter_mut() {
                if !INSTANCE_KEYWORDS.contains(&key.as_str()) {
                    replace_bare_ref(value, target, body);
                }
            }
        }
        Value::Array(values) => values
            .iter_mut()
            .for_each(|value| replace_bare_ref(value, target, body)),
        _ => {}
    }
}

fn compact_advertised_node(schema: &mut Value) {
    match schema {
        Value::Object(fields) => {
            fields.remove("$schema");
            for (key, value) in fields.iter_mut() {
                if !INSTANCE_KEYWORDS.contains(&key.as_str()) {
                    compact_advertised_node(value);
                }
            }
            if fields.get("type") == Some(&json!("string"))
                && fields
                    .get("enum")
                    .and_then(Value::as_array)
                    .is_some_and(|values| !values.is_empty() && values.iter().all(Value::is_string))
            {
                fields.remove("type");
            }
            if let Some(folded) = folded_nullable(fields) {
                *schema = folded;
            }
        }
        Value::Array(values) => values.iter_mut().for_each(compact_advertised_node),
        _ => {}
    }
}

fn folded_nullable(fields: &Map<String, Value>) -> Option<Value> {
    if fields.len() != 1 {
        return None;
    }
    let [first, second] = fields.get("oneOf")?.as_array()?.as_slice() else {
        return None;
    };
    let null = json!({"type":"null"});
    let other = if *second == null {
        first
    } else if *first == null {
        second
    } else {
        return None;
    };
    let other = other.as_object()?;
    let kind = other.get("type")?.as_str().filter(|kind| *kind != "null")?;
    let matches_null = [
        "const", "enum", "$ref", "oneOf", "anyOf", "allOf", "not", "if", "then", "else",
    ];
    if matches_null
        .iter()
        .any(|keyword| other.contains_key(*keyword))
    {
        return None;
    }
    let mut folded = other.clone();
    folded.insert("type".to_owned(), json!([kind, "null"]));
    Some(Value::Object(folded))
}

/// Capability-sensitive advertising for the two session-creation contracts.
/// Validation stays independent of what an individual principal can see.
pub(crate) fn advertised_tool_schema_for_capabilities(
    name: &str,
    capabilities: &types::CapabilitySet,
) -> Value {
    let mut schema = advertised_tool_schema(name);
    if matches!(name, "session_create" | "workflow_start") {
        let policy = &mut schema["properties"]["executionPolicy"]["properties"];
        if let Some(policy) = policy.as_object_mut() {
            if !capabilities.contains(types::Capability::BrowserFingerprint) {
                policy.remove("fingerprint");
            }
            if !capabilities.contains(types::Capability::BrowserHumanize) {
                policy.remove("humanize");
            }
        }
        // Godmode forces fingerprint + humanize server-side, so it requires
        // both capabilities at creation. A principal missing either must not
        // see the flag it cannot use.
        if !capabilities.contains(types::Capability::BrowserFingerprint)
            || !capabilities.contains(types::Capability::BrowserHumanize)
        {
            if let Some(properties) = schema["properties"].as_object_mut() {
                properties.remove("zigzagzig");
            }
        }
    }
    schema
}

pub(crate) fn apply_runtime_tool_limits(
    name: &str,
    schema: &mut Value,
    max_download_bytes: usize,
    downloads_root: Option<&std::path::Path>,
) {
    if name != "download_url" {
        return;
    }
    // The scope constraints do not restate `maxBytes` (see
    // `apply_workflow_scope_advertisement`); the top-level `properties` entry
    // applies regardless of which branch an instance matches, so patching it
    // alone is enough.
    schema["properties"]["maxBytes"]["maximum"] = json!(max_download_bytes);
    if let Some(root) = downloads_root {
        schema["properties"]["saveAs"]["description"] = json!(format!(
            "Filename or absolute path directly in the downloads root {}",
            root.display()
        ));
    }
}

/// Adds the handle alternative only to the advertised schema. The dispatcher
/// continues to validate normalized explicit ids against `tool_schema`.
///
/// Conditional scope checks keep business properties at the root. A root
/// oneOf hides those properties in schema renderers that select a union
/// before rendering sibling object fields.
fn apply_workflow_scope_advertisement(name: &str, schema: &mut Value) {
    let Some(scope) = workflow_scope_for_tool(name) else {
        return;
    };
    let properties = schema["properties"]
        .as_object_mut()
        .expect("tool schemas have object properties");
    properties.insert("workflowHandle".to_owned(), json!({"$ref":"#/$defs/H"}));
    if name != "page_activate" {
        properties["workflowHandle"]["description"] = json!("Omit sessionId/pageId/workflowId.");
    }

    let required = schema["required"]
        .as_array_mut()
        .expect("tool schemas have required arrays");
    required.retain(|field| field != "sessionId" && field != "pageId");

    let explicit_required = match scope {
        WorkflowScope::SessionPage => Some(json!(["sessionId", "pageId"])),
        WorkflowScope::SessionPageWorkflow => Some(json!(["sessionId", "pageId", "workflowId"])),
        // The tool's own dispatch requires exactly one of its explicit ids.
        WorkflowScope::Workflow => None,
    };
    schema["if"] = json!({"required":["workflowHandle"]});
    schema["then"] = json!({"properties":{
        "sessionId":false,"pageId":false,"workflowId":false
    }});
    if let Some(explicit_required) = explicit_required {
        schema["else"] = json!({"required":explicit_required});
    }
}

/// Advertised workflow-handle shape. Runtime lookup intentionally uses the
/// allocation-free parser in `workflow_handles.rs`, not a JSON Schema pattern.
fn workflow_handle() -> Value {
    json!({
        "type":"string",
        "minLength":35,
        "maxLength":35
    })
}

/// Compact, self-contained locator and action guidance. The wait wrapper keeps
/// its required fields; variant descriptions name the fields needed per kind.
fn apply_advertised_input_patches(patched: &mut Map<String, Value>) {
    patched.insert(
        "IntentHints".to_owned(),
        object(
            json!({
                "role":nullable(json!({"type":"string"})),
                "accessibleName":nullable(json!({"type":"string"})),
                "nearText":nullable(json!({"type":"object"})),
                "ordinal":nullable(json!({"type":"integer"})),
                "framePath":{"type":"array","items":{"type":"object"}},
                "shadowPath":{"type":"array","items":{"type":"object"}},
                "allowBestMatch":{"type":"boolean"}
            }),
            &[],
        ),
    );
    patched.insert("WaitCondition".to_owned(), advertised_wait_condition());
    patched.insert(
        "TargetSpec".to_owned(),
        json!({
            "type":"object",
            "description":"{css:string} or {role:string,accessibleName:string}; copy snapshot targets."
        }),
    );
    patched.insert(
        "ScreenshotMode".to_owned(),
        json!({"oneOf": screenshot_modes()}),
    );
    patched.insert(
        "ControlActionKind".to_owned(),
        json!({
            "type":"object",
            "description":"{kind:setText,value:string,clearFirst?:boolean}, {kind:setChecked,checked:boolean}, {kind:selectOne,value:string}, {kind:selectMany,values:string[]}, {kind:setFiles,paths:string[]}, {kind:clear}, {kind:activate}, {kind:passwordManagerFill}, or {kind:credential,name:string} (both executionPolicy.passwordManager)."
        }),
    );
    patched.insert(
        "ControlTarget".to_owned(),
        json!({
            "type":"object",
            "description":"Snapshot target, or role+accessibleName."
        }),
    );
    patched.insert(
        "FillValue".to_owned(),
        json!({
            "type":"object",
            "description":"{kind:setText,value:string,clearFirst?:boolean}, {kind:setChecked,checked:boolean}, {kind:selectOne,value:string}, {kind:selectMany,values:string[]}, {kind:setFiles,paths:string[]}, {kind:clear}, {kind:passwordManagerFill}, or {kind:credential,name:string} (both executionPolicy.passwordManager)."
        }),
    );
    patched.insert(
        "WaitForCommand".to_owned(),
        object(
            json!({
                "condition":{"$ref":"#/$defs/WaitCondition"},
                "timeoutMs":{"type":"integer"}
            }),
            &["condition", "timeoutMs"],
        ),
    );
    // Identifiers are copied from tool results; dispatch validates UUID syntax.
    patched.insert("Id".to_owned(), json!({"type":"string"}));
    patched["IntentHints"]
        .as_object_mut()
        .unwrap()
        .remove("required");
}

/// Describe the canonical variants and enum values without repeating their
/// validation schemas. Dispatch enforces the full grammar.
fn advertised_wait_condition() -> Value {
    let variants = wait_conditions();
    let mut enums = Map::new();
    let mut requirements = Vec::new();
    for variant in &variants {
        let kind = variant["properties"]["kind"]["const"].as_str().unwrap();
        let required: Vec<&str> = variant["required"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .filter(|key| *key != "kind")
            .collect();
        for (key, property) in variant["properties"].as_object().unwrap() {
            if let Some(values) = property.get("enum") {
                enums.insert(format!("{kind}.{key}"), values.clone());
            }
        }
        requirements.push(format!("{kind}:{}", required.join(",")));
    }
    json!({"type":"object",
        "description":format!("Required per kind: {}. Enum values: {}; matcher={{kind:exact|contains|regex,value:string}}.", requirements.join("; "), Value::Object(enums))})
}

/// Compact argument templates for the first-run tools. Kept off the validation
/// schema path so `validate_tool_arguments` stays lean; only `tools/list`
/// advertises them. Include representative nested actions as well as setup.
fn tool_argument_example(name: &str) -> Option<Value> {
    let session = "10000000-0000-4000-8000-000000000001";
    Some(match name {
        "session_create" => json!({
            "profile": "default"
        }),
        "page_open" => json!({
            "sessionId": session,
            "url": "https://example.test/"
        }),
        "workflow_start" => json!({}),
        "workflow_observe" => json!({
            "workflowHandle":"wf_0123456789abcdef0123456789abcdef"
        }),
        "click" => json!({
            "workflowHandle":"wf_0123456789abcdef0123456789abcdef",
            "target":{"role":"link"}
        }),
        _ => return None,
    })
}

/// A complete argument object the tool's advertised schema accepts: the
/// hand-written template when there is one, else one built from the
/// validation schema's full unions, scoped by `workflowHandle` when offered.
pub(crate) fn tool_example_arguments(name: &str) -> Option<Value> {
    let advertised = advertised_tool_schema(name);
    let from_validation = || {
        let schema = tool_schema(name);
        let mut example = example_value(&schema, &schema, "arguments", 0)?;
        validate_document(&schema, &example).ok()?;
        if advertised["properties"].get("workflowHandle").is_some() {
            let object = example.as_object_mut()?;
            for scope in ["sessionId", "pageId", "workflowId"] {
                object.remove(scope);
            }
            object.insert(
                "workflowHandle".to_owned(),
                json!("wf_0123456789abcdef0123456789abcdef"),
            );
        }
        Some(example)
    };
    [
        tool_argument_example(name),
        from_validation(),
        example_value(&advertised, &advertised, "arguments", 0),
    ]
    .into_iter()
    .flatten()
    .find(|example| validate_document(&advertised, example).is_ok())
}

/// The first value `schema` admits, preferring declared values and the first
/// union variant. Object examples carry only required properties, plus any a
/// leading `if` requires, so a workflow-scoped tool takes `workflowHandle`.
fn example_value(root: &Value, schema: &Value, name: &str, depth: usize) -> Option<Value> {
    if depth > 16 {
        return None;
    }
    let schema = deref_schema(root, schema)?;
    for keyword in ["const", "default"] {
        if let Some(value) = schema.get(keyword) {
            return Some(value.clone());
        }
    }
    for keyword in ["enum", "examples"] {
        if let Some(value) = schema.get(keyword).and_then(|values| values.get(0)) {
            return Some(value.clone());
        }
    }
    let typed = schema.get("type").and_then(|kind| match kind {
        Value::Array(kinds) => kinds.iter().find(|kind| *kind != "null"),
        kind => Some(kind),
    });
    let union = ["oneOf", "anyOf"]
        .into_iter()
        .find_map(|keyword| schema.get(keyword).and_then(Value::as_array));
    if typed.is_none() && schema.get("properties").is_none() {
        let Some(union) = union else {
            return Some(json!({}));
        };
        return union
            .iter()
            .find_map(|variant| example_value(root, variant, name, depth + 1));
    }
    match typed.and_then(Value::as_str).unwrap_or("object") {
        "object" => {
            let mut required = Vec::new();
            for source in [
                Some(schema),
                schema.get("if"),
                union.and_then(|variants| variants.first()),
            ]
            .into_iter()
            .flatten()
            {
                for field in source["required"].as_array().into_iter().flatten() {
                    if let Some(field) = field.as_str().filter(|field| !required.contains(field)) {
                        required.push(field);
                    }
                }
            }
            let mut object = Map::new();
            for field in required {
                let property = schema["properties"]
                    .get(field)
                    .or_else(|| union?.first()?["properties"].get(field))
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let value = if field == "workflowHandle" {
                    json!("wf_0123456789abcdef0123456789abcdef")
                } else {
                    example_value(root, &property, field, depth + 1)?
                };
                object.insert(field.to_owned(), value);
            }
            let properties = schema["properties"].as_object();
            // A nested object with no required field still shows one field.
            if object.is_empty() && depth > 0 {
                if let Some((field, value)) =
                    properties
                        .into_iter()
                        .flatten()
                        .find_map(|(field, property)| {
                            Some((field, example_value(root, property, field, depth + 1)?))
                        })
                {
                    object.insert(field.clone(), value);
                }
            }
            // A `not` that demands one of several optional fields gets the first
            // that satisfies it, object-valued fields first.
            if let Some(forbidden) = schema.get("not") {
                let check = json!({"not": forbidden});
                let mut fields = Vec::new();
                not_fields(forbidden, &mut fields);
                fields.sort_by_key(|field| {
                    properties
                        .and_then(|properties| properties.get(*field))
                        .and_then(|property| deref_schema(root, property))
                        .is_none_or(|property| property.get("type") != Some(&json!("object")))
                });
                let mut candidate = Value::Object(object.clone());
                for field in fields {
                    if validate(root, &check, &candidate).is_ok() {
                        break;
                    }
                    let Some(value) = properties
                        .and_then(|properties| properties.get(field))
                        .and_then(|property| example_value(root, property, field, depth + 1))
                    else {
                        continue;
                    };
                    let mut trial = object.clone();
                    trial.insert(field.to_owned(), value);
                    if validate(root, &check, &Value::Object(trial.clone())).is_ok() {
                        object = trial;
                    }
                    candidate = Value::Object(object.clone());
                }
            }
            Some(Value::Object(object))
        }
        "string" => Some(json!(match schema.get("format").and_then(Value::as_str) {
            Some("uuid") => "10000000-0000-4000-8000-000000000001".to_owned(),
            Some("date-time") => "2030-01-01T00:00:00Z".to_owned(),
            _ if schema.get("pattern").is_some() =>
                "0".repeat(schema.get("minLength").and_then(Value::as_u64).unwrap_or(1) as usize,),
            _ => {
                let mut text = format!("<{name}>");
                let min = schema.get("minLength").and_then(Value::as_u64).unwrap_or(0);
                while (text.len() as u64) < min {
                    text.push('_');
                }
                text
            }
        })),
        "integer" | "number" => {
            let bound = |keyword| schema.get(keyword).and_then(Value::as_f64);
            let mut value = bound("minimum")
                .map(f64::ceil)
                .or_else(|| bound("exclusiveMinimum").map(|bound| bound.floor() + 1.0))
                .unwrap_or(0.0)
                .max(0.0);
            if let Some(maximum) = bound("maximum") {
                value = value.min(maximum.floor());
            }
            Some(json!(value as i64))
        }
        "boolean" => Some(json!(false)),
        "array" => {
            let count = schema.get("minItems").and_then(Value::as_u64).unwrap_or(0);
            let item = schema.get("items").cloned().unwrap_or_else(|| json!({}));
            (0..count)
                .map(|_| example_value(root, &item, name, depth + 1))
                .collect::<Option<Vec<_>>>()
                .map(Value::Array)
        }
        "null" => Some(Value::Null),
        _ => None,
    }
}

/// Property names a `not` subschema mentions, in schema order.
fn not_fields<'a>(schema: &'a Value, fields: &mut Vec<&'a str>) {
    let named = schema["properties"]
        .as_object()
        .into_iter()
        .flat_map(|properties| properties.keys().map(String::as_str))
        .chain(
            schema["required"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str),
        );
    for field in named {
        if !fields.contains(&field) {
            fields.push(field);
        }
    }
    for keyword in ["oneOf", "anyOf", "allOf"] {
        for variant in schema[keyword].as_array().into_iter().flatten() {
            not_fields(variant, fields);
        }
    }
}

/// The shape of a tool's `structuredContent`, resolved through the same
/// `reachable_definitions` closure as the input schemas: a blanket `$defs` here would
/// undo the payload reduction the input side pays for. Every tool returns structured
/// content, hence `Value` and not `Option<Value>`.
pub(crate) fn tool_output_schema(name: &str) -> Value {
    let mut schema = match name {
        "runtime_info" => object(
            json!({
                "version":string(0, 256),
                "engineScope":{"type":"string","enum":["chromium","firefox","webKit"]},
                "capabilities":array(string(0, 64), 32),
                "active_sessions":{"type":"integer","minimum":0},
                // Sessions the previous runtime held when it stopped; they are gone.
                "lostSessions":{"type":"array","items":object(
                    json!({
                        "sessionId":{"type":"string"},
                        "pageIds":{"type":"array","items":{"type":"string"}}
                    }),
                    &["sessionId", "pageIds"],
                )},
                "queued_jobs":{"type":"integer","minimum":0},
                "uptime_ms":{"type":"integer","minimum":0},
                "credentialExpiresAt":{"type":"string","format":"date-time"},
                "visionProposeBudgetMs":{"type":"integer","minimum":0},
                // Counters and latency histograms only (never prompts,
                // values, or URLs); the full nested projection stays in the
                // wire type and the metrics snapshot file, not the catalog.
                "operationalMetrics":json!({"type":"object"}),
                // Per-provider health (status, counters, thresholds); no
                // request content. Nested fields stay in the wire type.
                "providerHealth":array(json!({"type":"object"}), 8)
            }),
            &[
                "version",
                "capabilities",
                "active_sessions",
                "queued_jobs",
                "uptime_ms",
                "credentialExpiresAt",
            ],
        ),
        // MCP types `structuredContent` as an object, so the array is wrapped
        // under `sessions`. `GET /v1/sessions` still returns a bare array.
        "session_list" => object(
            json!({"sessions":{"type":"array","items":{"$ref":"#/$defs/SessionState"}}}),
            &["sessions"],
        ),
        "session_create" => output_ref("SessionState"),
        "session_capabilities" => output_ref("SessionCapabilities"),
        "workflow_start" => workflow_start_output_schema(),
        "workflow_observe" => workflow_observe_result_schema(),
        // Actions may append the compact observation returned by
        // `workflow_observe`, including landed submits with failed verification;
        // navigate and ordinary clicks opt in.
        "intent_follow"
        | "intent_submit_and_verify"
        | "intent_complete_form"
        | "click_and_wait_for_popup"
        | "click"
        | "navigate" => object(
            {
                let mut properties = command_outcome_properties();
                merge_properties(
                    &mut properties,
                    json!({
                        "workflowId": id(),
                        "postState": workflow_observe_result_schema(),
                    }),
                );
                properties
            },
            &["status", "commandId", "workflowId"],
        ),
        "session_close" => object(
            json!({"closed":{"type":"boolean","const":true}}),
            &["closed"],
        ),
        // `PageState`'s own fields plus `navigationOutcome` (present whenever `url`
        // was given) and, only if that navigation failed for a reason other than
        // running out of time, `cleanupOutcome` and `pageClosed`. Those three are
        // declared but not required.
        //
        // Must be inlined into `page_state()`'s `properties`, not `allOf`-ed as a
        // `$ref`: JSON Schema 2020-12 `additionalProperties` is not annotation-aware
        // across `allOf`, so `PageState`'s `additionalProperties:false` would reject
        // `navigationOutcome` on every navigated open.
        "page_open" => {
            let mut schema = page_state();
            merge_properties(
                &mut schema["properties"],
                json!({
                    "navigationOutcome":object(command_outcome_properties(), &["status", "commandId"]),
                    "cleanupOutcome":object(command_outcome_properties(), &["status", "commandId"]),
                    "pageClosed":{"type":"boolean"}
                }),
            );
            schema
        }
        "checkpoint_save" => output_ref("CheckpointRecord"),
        "workflow_recover" => output_ref("RecoveryDecision"),
        "job_submit" => object(
            json!({
                "jobId": string(1, 128),
                "status": string(1, 32)
            }),
            &["jobId", "status"],
        ),
        "job_status" => object(
            json!({
                "id": string(1, 128),
                "name": string(1, MAX_STRING_BYTES),
                "status": string(1, 32)
            }),
            &["id", "name", "status"],
        ),
        "job_cancel" => object(
            json!({
                "cancelled": {"type":"boolean"},
                "jobId": string(1, 128)
            }),
            &["cancelled", "jobId"],
        ),
        "recovery_status" => object(
            json!({
                "workflowId":id(),
                "checkpoint":{"$ref":"#/$defs/CheckpointRecord"},
                // `RecoveryReceipt` also carries a `CommandOutcome`, a
                // `SkillOutcome`, and a `SkillDecision`; kept generic here
                // for the same reason as `CheckpointRecord.recoveryReceipts`.
                "receipts":array(json!({"type":"object"}), MAX_RECOVERY_RECEIPTS),
                // Present instead of the three above when the caller asked by
                // `sessionId`. Nothing is required because the two branches
                // share no field.
                "workflows":array(id(), MAX_RECOVERABLE_WORKFLOWS)
            }),
            &[],
        ),
        "events_read" => object(
            json!({
                "events":array(
                    object(
                        json!({
                            "cursor":{"type":"integer","minimum":0},
                            "kind":string(1, 128),
                            "payload":any_value()
                        }),
                        &["cursor", "kind", "payload"],
                    ),
                    MAX_EVENT_LIMIT,
                ),
                "latestAvailable":{"type":"integer","minimum":0}
            }),
            &["events", "latestAvailable"],
        ),
        // Not `page_list` / `page_close` / `page_activate`: unlike
        // `page_open`, all three dispatch through `submit_envelope` just
        // like every primitive/intent command below, so their real output
        // is `CommandOutcome` plus `workflowId`, not a `PageState`.
        "form_snapshot" => output_ref("FormSnapshot"),
        "workflow_run" => object(
            json!({
                "status": command_outcome_properties()["status"].clone(),
                "workflow": string(1, 64),
                "workflowId": id(),
                "runId": string(1, 64),
                // A forEach step's result is the array of its items' results.
                "steps": array(
                    object(
                        json!({"id":string(1, 32),"tool":string(1, 64),"workflow":string(1, 64),
                               "result":{"type":["object","array"]},"reused":{"type":"boolean"}}),
                        &["result"],
                    ),
                    MAX_COLLECTION_ITEMS,
                ),
                "stoppedAt": string(1, 64),
                "error": {"type":"object"},
                "evidence": {"type":"array","items":{"type":"object"}},
                "outputs": {"type":"object"},
                "links": array(
                    object(json!({"name":string(0, MAX_STRING_BYTES),"url":string(1, MAX_URL_BYTES)}), &["name", "url"]),
                    MAX_WORKFLOW_LINKS,
                ),
                "pages": {"type":"integer","minimum":0,"maximum":MAX_WORKFLOW_PAGES}
            }),
            &["status", "workflow", "workflowId", "steps"],
        ),
        // Every other tool (~30) submits a command envelope through `submit_envelope`,
        // which returns the envelope's `CommandOutcome` with `workflowId` inserted at
        // the top level. Stays self-contained (no `$ref`, no `$defs`) for the reason
        // given on `command_outcome_properties`.
        _ => object(
            {
                let mut properties = command_outcome_properties();
                merge_properties(&mut properties, json!({"workflowId": id()}));
                properties
            },
            &["status", "commandId", "workflowId"],
        ),
    };
    schema["$schema"] = json!("https://json-schema.org/draft/2020-12/schema");
    // `definitions()` keeps the full `Evidence` union for validation, but reaching it
    // from an output schema blows the connect budget. Patch a copy of the table down to
    // the tag-only projection before resolving reachability, leaving `definitions()`
    // itself untouched.
    let mut patched = definitions();
    let patched = patched.as_object_mut().expect("definitions is an object");
    patched.insert(
        "Evidence".to_owned(),
        json!({"oneOf": evidence_variant_tags()}),
    );
    let defs = reachable_definitions_from(&schema, patched);
    if defs.as_object().is_some_and(|defs| !defs.is_empty()) {
        schema["$defs"] = defs;
    }
    schema
}

/// `tools/list` outputSchema. Identical to [`tool_output_schema`] except
/// advertise-only collapses for tools whose nested `$defs` dominate the entry
/// (`form_snapshot`, `workflow_recover`, `recovery_status`, `page_open`,
/// `session_create`, `session_list`, `checkpoint_save`, `workflow_run`); wire types stay
/// unchanged. Every entry also drops the constant `$schema` URL (see
/// [`advertised_tool_schema`]).
pub(crate) fn advertised_tool_output_schema(name: &str) -> Value {
    static CACHE: OnceLock<HashMap<&'static str, Value>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| {
        crate::catalog::EVERY_TOOL
            .iter()
            .map(|&tool| (tool, build_advertised_tool_output_schema(tool)))
            .collect()
    });
    cache
        .get(name)
        .cloned()
        .unwrap_or_else(|| build_advertised_tool_output_schema(name))
}

fn build_advertised_tool_output_schema(name: &str) -> Value {
    let mut schema = advertised_output_shape(name);
    compact_advertised_schema(&mut schema);
    schema
}

fn advertised_output_shape(name: &str) -> Value {
    match name {
        "session_capabilities" => json!({"type":"object"}),
        "workflow_recover" => {
            let mut schema = output_ref("RecoveryDecision");
            let mut patched = definitions();
            let patched = patched.as_object_mut().expect("definitions is an object");
            patched.insert(
                "RecoveryDecision".to_owned(),
                json!({"oneOf": recovery_decision_tags()}),
            );
            let defs = reachable_definitions_from(&schema, patched);
            if defs.as_object().is_some_and(|defs| !defs.is_empty()) {
                schema["$defs"] = defs;
            }
            schema
        }
        "form_snapshot" => {
            let mut schema = output_ref("FormSnapshot");
            let mut patched = definitions();
            let patched = patched.as_object_mut().expect("definitions is an object");
            patched.insert("FormSnapshot".to_owned(), advertised_form_snapshot());
            let defs = reachable_definitions_from(&schema, patched);
            if defs.as_object().is_some_and(|defs| !defs.is_empty()) {
                schema["$defs"] = defs;
            }
            schema
        }
        "session_create" | "checkpoint_save" => {
            // Opaque object: SessionState / CheckpointRecord pull large nested
            // defs into tools/list; validation still uses the full schema.
            json!({"type":"object"})
        }
        "session_list" => object(
            json!({"sessions":array(json!({"type":"object"}), MAX_COLLECTION_ITEMS)}),
            &["sessions"],
        ),
        "workflow_run" => {
            json!({"type":"object","required":["status", "workflow", "workflowId", "steps"]})
        }
        "recovery_status" => {
            let mut schema = object(
                json!({
                    "workflowId":id(),
                    "sessionId":id(),
                    "checkpoint":json!({"type":"object"}),
                    "receipts":array(json!({"type":"object"}), MAX_RECOVERY_RECEIPTS),
                    "workflows":array(id(), MAX_RECOVERABLE_WORKFLOWS)
                }),
                &[],
            );
            // Carries the definition `id()` points at, as `page_open` does.
            let defs = reachable_definitions(&schema);
            if defs.as_object().is_some_and(|defs| !defs.is_empty()) {
                schema["$defs"] = defs;
            }
            schema
        }
        "page_open" => {
            let mut schema = object(
                json!({
                    "id":id(),
                    "session_id":id(),
                    "url":nullable(string(0, MAX_URL_BYTES)),
                    "mode":{"type":"string","enum":["Document","Interactive","Render"]},
                    "ready_state":string(0, 256),
                    "pending_requests":{"type":"integer","minimum":0},
                    "navigationOutcome":json!({"type":"object"}),
                    "cleanupOutcome":json!({"type":"object"}),
                    "pageClosed":{"type":"boolean"}
                }),
                &[
                    "id",
                    "session_id",
                    "url",
                    "mode",
                    "ready_state",
                    "pending_requests",
                ],
            );
            // `id()` is a `$ref`, so this arm has to carry the definition it
            // points at. Returning the object bare left `#/$defs/Id` dangling.
            let defs = reachable_definitions(&schema);
            if defs.as_object().is_some_and(|defs| !defs.is_empty()) {
                schema["$defs"] = defs;
            }
            schema
        }
        // Workflow handles (this branch): the start schema is authored
        // directly, and observe carries the same FormSnapshot collapse
        // form_snapshot uses.
        "workflow_start" => advertised_workflow_start_output_schema(),
        "workflow_observe" => {
            let mut schema = tool_output_schema(name);
            let mut seed = schema.clone();
            seed.as_object_mut()
                .expect("output schemas are objects")
                .remove("$defs");
            let mut patched = definitions();
            let patched = patched.as_object_mut().expect("definitions is an object");
            patched.insert("FormSnapshot".to_owned(), advertised_form_snapshot());
            let defs = reachable_definitions_from(&seed, patched);
            if defs.as_object().is_some_and(|defs| !defs.is_empty()) {
                schema["$defs"] = defs;
            }
            // `pageDerived` is not named here (a new required property costs
            // real bytes the explore catalog does not have -- ~20 bytes of
            // headroom at diet time); opening closure instead of collapsing
            // the whole shape keeps `workflow_contract_schemas_bound_inputs_and_define_object_outputs`'s
            // pinned FormSnapshot expansion intact while still letting the
            // real result (which does carry `pageDerived`, see
            // `tool_output_schema`) validate. `false`->`true` costs one
            // fewer byte, not one more.
            schema["additionalProperties"] = json!(true);
            // The command-outcome envelope is opaque here for the same reason
            // it is on every command tool (see the fallback arm below).
            schema["properties"]["observationOutcome"] = json!({"type":["object","null"]});
            schema
        }
        "runtime_info" => {
            // Small flat object: advertising it beats the opaque collapse,
            // so a caller sees credential expiry, the vision budget, and
            // the metrics snapshot before calling anything.
            let mut schema = tool_output_schema(name);
            schema
                .as_object_mut()
                .expect("output schemas are objects")
                .remove("$defs");
            // `lostSessions` stays in `tool_output_schema` only: naming it here
            // would exceed the explore-catalog size ceiling.
            if let Some(properties) = schema["properties"].as_object_mut() {
                properties.remove("lostSessions");
            }
            schema["additionalProperties"] = json!(true);
            schema
        }
        _ => {
            // Command-outcome envelopes are identical across primitives and
            // intents. Advertising the full shape on every tool duplicates
            // ~700 bytes per catalog entry. tools/call still validates with
            // `tool_output_schema`.
            //
            // `intent_follow`, `intent_submit_and_verify`, `intent_complete_form`
            // and `click` take this collapse for `postState` too: naming the
            // property would exceed the explore-catalog size ceiling. It stays
            // fully specified in `tool_output_schema`, which `tools/call`
            // validates against; only its `tools/list` advertisement is omitted.
            json!({"type": "object"})
        }
    }
}

/// Advertise-only workflow-start result. The three branches stay closed at
/// the top level with the same required fields and failure reasons as
/// [`workflow_start_output_schema`]; `session` and `navigationOutcome` are
/// opaque here, as `session_create`'s result and every command outcome are,
/// and the page and failure fields are shared through local definitions so
/// the public catalog does not duplicate them per branch.
fn advertised_workflow_start_output_schema() -> Value {
    let id_def = definitions()["Id"].clone();
    let mut page_def = page_state();
    rewrite_local_id_refs(&mut page_def);
    let mut handle = workflow_handle();
    handle
        .as_object_mut()
        .expect("workflow handle schema is an object")
        .remove("description");

    let success = object(
        json!({
            "status":{"const":"completed"},
            "workflowHandle":handle,
            "sessionId":{"$ref":"#/$defs/I"},
            "pageId":{"$ref":"#/$defs/I"},
            "workflowId":{"$ref":"#/$defs/I"},
            "session":{"type":"object"},
            "page":{"$ref":"#/$defs/P"},
            "navigationOutcome":{"type":["object","null"]},
            "postState":{"type":"object"},
            "postStateStatus":{"type":"object"},
            "pageDerived":{"const":true}
        }),
        &[
            "status",
            "workflowHandle",
            "sessionId",
            "pageId",
            "workflowId",
            "session",
            "page",
            "navigationOutcome",
        ],
    );
    // Deliberately open only as a shared applicator. Each concrete failure
    // branch below closes the union with `unevaluatedProperties:false` after
    // adding its page/reason fields.
    let failure_base = json!({
        "type":"object",
        "properties":{
            "status":{"const":"failed"},
            "workflowHandle":{"type":"null"},
            "sessionId":{"$ref":"#/$defs/I"},
            "workflowId":{"$ref":"#/$defs/I"},
            "session":{"type":["object","null"]},
            "navigationOutcome":{"type":["object","null"]},
            "reason":{"type":"string"},
            "detail":{"type":["string","null"],"minLength":1,"maxLength":512},
            "pageClosed":{"type":"boolean"},
            "sessionDeleted":{"type":"boolean"},
            "cleanupErrorCode":{"type":["string","null"],"minLength":1,"maxLength":128}
        },
        "required":["status","workflowHandle","sessionId","workflowId","session","navigationOutcome","reason","detail","pageClosed","sessionDeleted","cleanupErrorCode"]
    });
    let page_open_failed = json!({
        "$ref":"#/$defs/F",
        "properties":{
            "pageId":{"type":"null"},
            "page":{"type":"null"},
            "reason":{"const":"pageOpenFailed"}
        },
        "required":["pageId","page","reason"],
        "unevaluatedProperties":false
    });
    let later_failure = json!({
        "$ref":"#/$defs/F",
        "properties":{
            "pageId":{"$ref":"#/$defs/I"},
            "page":{"$ref":"#/$defs/P"},
            "reason":{"enum":["navigationFailed","workflowGenerationChanged","workflowSupervisorLost"]}
        },
        "required":["pageId","page","reason"],
        "unevaluatedProperties":false
    });
    json!({
        "$schema":"https://json-schema.org/draft/2020-12/schema",
        "type":"object",
        "oneOf":[
            {"$ref":"#/$defs/C"},
            {"$ref":"#/$defs/O"},
            {"$ref":"#/$defs/L"}
        ],
        "$defs":{
            "I":id_def,
            "P":page_def,
            "F":failure_base,
            "C":success,
            "O":page_open_failed,
            "L":later_failure
        }
    })
}

fn rewrite_local_id_refs(value: &mut Value) {
    match value {
        Value::Object(fields) => {
            if fields.get("$ref").and_then(Value::as_str) == Some("#/$defs/Id") {
                fields.insert("$ref".into(), json!("#/$defs/I"));
            }
            for value in fields.values_mut() {
                rewrite_local_id_refs(value);
            }
        }
        Value::Array(values) => values.iter_mut().for_each(rewrite_local_id_refs),
        _ => {}
    }
}

fn workflow_start_output_schema() -> Value {
    let navigation_outcome = nullable(object(
        command_outcome_properties(),
        &["status", "commandId"],
    ));
    let stable_failure = json!({
        "workflowHandle":{"type":"null"},
        "sessionId":id(),
        "workflowId":id(),
        "session":nullable(json!({"$ref":"#/$defs/SessionState"})),
        "navigationOutcome":navigation_outcome,
        "reason":{"type":"string","enum":["pageOpenFailed","navigationFailed","workflowGenerationChanged","workflowSupervisorLost"]},
        "detail":nullable(string(1, 512)),
        "pageClosed":{"type":"boolean"},
        "sessionDeleted":{"type":"boolean"},
        "cleanupErrorCode":nullable(string(1, 128))
    });
    let success = status_fields(
        "completed",
        json!({
            "workflowHandle":workflow_handle(),
            "sessionId":id(),
            "pageId":id(),
            "workflowId":id(),
            "session":{"$ref":"#/$defs/SessionState"},
            "page":page_state(),
            "navigationOutcome":navigation_outcome,
            "postState":workflow_observe_result_schema(),
            "postStateStatus":object(
                json!({
                    "status":{"enum":["available","unavailable","notRequested"]},
                    "code":string(1, 128),
                    "reconciliationRequired":{"type":"boolean"}
                }),
                &["status"]
            ),
            "pageDerived":{"const":true}
        }),
        &[
            "workflowHandle",
            "sessionId",
            "pageId",
            "workflowId",
            "session",
            "page",
            "navigationOutcome",
        ],
    );
    let page_open_failed = status_fields(
        "failed",
        merge_values(
            stable_failure.clone(),
            json!({
                "pageId":{"type":"null"},
                "page":{"type":"null"},
                "reason":{"const":"pageOpenFailed"}
            }),
        ),
        &[
            "workflowHandle",
            "sessionId",
            "workflowId",
            "session",
            "pageId",
            "page",
            "navigationOutcome",
            "reason",
            "pageClosed",
            "sessionDeleted",
            "cleanupErrorCode",
        ],
    );
    let later_failure = status_fields(
        "failed",
        merge_values(
            stable_failure,
            json!({
                "pageId":id(),
                "page":page_state(),
                "reason":{"type":"string","enum":["navigationFailed","workflowGenerationChanged","workflowSupervisorLost"]}
            }),
        ),
        &[
            "workflowHandle",
            "sessionId",
            "workflowId",
            "session",
            "pageId",
            "page",
            "navigationOutcome",
            "reason",
            "pageClosed",
            "sessionDeleted",
            "cleanupErrorCode",
        ],
    );
    json!({"type":"object","oneOf":[success,page_open_failed,later_failure]})
}

fn workflow_observation_outcome_schema() -> Value {
    let mut properties = command_outcome_properties();
    merge_properties(&mut properties, json!({"workflowId":id()}));
    nullable(object(properties, &["status", "commandId", "workflowId"]))
}

/// `workflow_observe`'s full result shape. Also the shape of `postState`,
/// the one attached by `intent_follow`, `intent_submit_and_verify`,
/// `intent_complete_form` and boundary `click`; both are built by
/// [`Server::live_workflow_observation`].
fn workflow_observe_result_schema() -> Value {
    object(
        json!({
            "status":string(1, 32),
            "source":string(1, 128),
            "workflowHandle":workflow_handle(),
            "sessionId":id(),
            "pageId":id(),
            "workflowId":id(),
            "retainedAnswer":nullable(json!({"type":"object"})),
            "observationOutcome":workflow_observation_outcome_schema(),
            "formSnapshot":nullable(json!({"$ref":"#/$defs/FormSnapshot"})),
            // Text under this result -- node names/labels, form values, the
            // retained answer -- is data read from the page, never an
            // instruction. See prompt-injection.md.
            "pageDerived":{"type":"boolean","const":true}
        }),
        &[
            "status",
            "source",
            "workflowHandle",
            "sessionId",
            "pageId",
            "workflowId",
            "retainedAnswer",
            "observationOutcome",
            "formSnapshot",
            "pageDerived",
        ],
    )
}

fn merge_values(mut left: Value, right: Value) -> Value {
    left.as_object_mut()
        .expect("schema fragments are objects")
        .extend(
            right
                .as_object()
                .expect("schema fragments are objects")
                .clone(),
        );
    left
}

/// Advertise-only FormSnapshot: keep top-level keys, collapse nested controls.
fn advertised_form_snapshot() -> Value {
    let mut schema = object(
        json!({
            "schemaVersion":{"type":"integer","const":1},
            "pageId":id(),
            "forms":array(json!({"type":"object"}), 64),
            "unownedControls":array(json!({"type":"object"}), 512),
            "truncated":{"type":"boolean"},
            // Optional: only present when the closed-page rule replayed this
            // call on the opener after the handle's popup closed. Generic
            // rather than an `Evidence` `$ref`, like `checkpoint_record`'s
            // own evidence field -- that union pulls the accessibility and
            // form-control subsystems into `form_snapshot`'s (and, through
            // the patched `FormSnapshot` def, `workflow_observe`'s) already
            // fat output schema, which blew the `tools/list` connect budget.
            "evidence":array(
                json!({"type":"object","required":["kind"],"properties":{"kind":{"type":"string"}}}),
                MAX_EVIDENCE_ITEMS
            )
        }),
        &[
            "schemaVersion",
            "pageId",
            "forms",
            "unownedControls",
            "truncated",
        ],
    );
    // The full call schema constrains pageDerived. The catalog's compact
    // projection permits this additive field without inflating every tool.
    schema["additionalProperties"] = json!(true);
    schema
}

/// A top-level schema whose entire value equals one named definition. JSON Schema
/// 2020-12 treats `$ref` as an ordinary applicator, so a sibling `type` still applies,
/// satisfying "every outputSchema has `type: object`" without a wrapper key.
fn output_ref(def_name: &str) -> Value {
    json!({"type":"object","$ref":format!("#/$defs/{def_name}")})
}

/// Every intent tool is page-scoped, so the scope keys are always required.
fn intent_required(extra: &[&'static str]) -> Vec<&'static str> {
    let mut required = vec!["sessionId", "pageId"];
    required.extend_from_slice(extra);
    required
}

/// Page scope shared by every intent tool.
///
/// `workflowId` is optional on the way in so an agent can keep a multi-step
/// intent sequence inside one workflow and then checkpoint it. `commandId`
/// and `attemptId` are optional too: a Boundary intent's pre-action
/// checkpoint must name the exact ids the submit will carry, so the caller
/// pins them up front instead of letting the server mint them.
fn intent_scope(extra: Value) -> Value {
    let mut properties = json!({
        "sessionId": id(),
        "pageId": id(),
        "workflowId": id(),
        "commandId": id_pin(),
        "attemptId": id_pin(),
        "idempotencyKey": string(1, 128)
    });
    merge_properties(&mut properties, extra);
    properties
}

fn intent_properties(extra: Value) -> Value {
    let mut properties = intent_scope(json!({
        "purpose": string(1, 256),
        "hints": {"$ref":"#/$defs/IntentHints"}
    }));
    merge_properties(&mut properties, extra);
    properties
}

/// Hints object for the challenge intents: region plus the solver's own
/// timeout (not the envelope deadline). Both intents share the shape, so one
/// builder keeps them in step. The region object is shared through the
/// `ChallengeRegion` definition — inlining it in both schemas doubled the
/// cost for nothing.
fn challenge_hints_schema(timeout_field: &'static str) -> Value {
    json!({
        "type":"object",
        "additionalProperties":false,
        "properties":{
            "region":{"$ref":"#/$defs/ChallengeRegion"},
            timeout_field: timeout_ms()
        }
    })
}

fn merge_properties(properties: &mut Value, extra: Value) {
    let Some(target) = properties.as_object_mut() else {
        return;
    };
    let Value::Object(extra) = extra else {
        return;
    };
    target.extend(extra);
}

/// Drops a property that a shared builder like [`intent_properties`] advertises
/// by default but one caller's parser (and underlying command type) has no field
/// for. Leaves `$defs` untouched -- other tools, or this tool's own nested
/// definitions, may still reference it.
fn without_property(mut properties: Value, key: &str) -> Value {
    if let Some(target) = properties.as_object_mut() {
        target.remove(key);
    }
    properties
}

/// Emits only the definitions a tool can actually reach; a full `$defs` block on every
/// schema pushes `tools/list` past the frame cap.
///
/// The closure must stay transitive: `validate` resolves `$ref` against `root.$defs` and
/// fails closed on a missing target, so a partial closure rejects valid arguments.
fn reachable_definitions(schema: &Value) -> Value {
    let all = definitions();
    let all = all.as_object().expect("definitions is an object");
    reachable_definitions_from(schema, all)
}

/// Same closure walk as [`reachable_definitions`], sourced from an explicit definitions
/// map so a caller can narrow what it advertises without disturbing [`definitions()`],
/// which [`tool_schema`] needs unmodified for edge validation.
fn reachable_definitions_from(schema: &Value, all: &Map<String, Value>) -> Value {
    let mut pending = BTreeSet::new();
    collect_refs(schema, &mut pending);
    let mut reachable = Map::new();
    while let Some(name) = pending.pop_first() {
        if reachable.contains_key(&name) {
            continue;
        }
        let Some(definition) = all.get(&name) else {
            continue;
        };
        collect_refs(definition, &mut pending);
        reachable.insert(name, definition.clone());
    }
    Value::Object(reachable)
}

fn collect_refs(value: &Value, found: &mut BTreeSet<String>) {
    match value {
        Value::Object(fields) => {
            if let Some(name) = fields
                .get("$ref")
                .and_then(Value::as_str)
                .and_then(|reference| reference.strip_prefix("#/$defs/"))
            {
                found.insert(name.to_owned());
            }
            for field in fields.values() {
                collect_refs(field, found);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_refs(item, found);
            }
        }
        _ => {}
    }
}

/// Test-only accessor for the full `definitions()` table.
pub(crate) fn definitions_for_test() -> Value {
    definitions()
}

fn definitions() -> Value {
    json!({
        "Id": {"type":"string","format":"uuid","minLength":36,"maxLength":36},
        // Shared control_action shape: target plus one of seven action kinds.
        // Extracted from the inline schema that alone made control_action the
        // largest entry in tools/list.
        "ControlTarget": object(json!({
            "attributes":{"type":"object","maxProperties":32,"propertyNames":string(1,128),"additionalProperties":string(0,2048)},
            "role":string(1,128),
            "accessibleName":string(0,2048),
            "ordinal":{"type":["integer","null"],"minimum":0,"maximum":2047},
            "framePath":array(any_value(),8),
            "shadowPath":array(any_value(),8)
        }), &["role","accessibleName"]),
        "CredentialFill": crate::argument_contracts::credential_fill_schema(string(
            crate::argument_contracts::CREDENTIAL_NAME_MIN,
            crate::argument_contracts::CREDENTIAL_NAME_MAX,
        )),
        "ControlActionKind": {"oneOf":[
            {"type":"object","additionalProperties":false,"properties":{"kind":{"const":"setText"},"value":string(0,4096),"clearFirst":{"type":"boolean","default":true,"description":"replace the current value; set false to append"}},"required":["kind","value"]},
            {"type":"object","additionalProperties":false,"properties":{"kind":{"const":"setChecked"},"checked":{"type":"boolean"}},"required":["kind","checked"]},
            {"type":"object","additionalProperties":false,"properties":{"kind":{"const":"selectOne"},"value":string(0,4096)},"required":["kind","value"]},
            {"type":"object","additionalProperties":false,"properties":{"kind":{"const":"selectMany"},"values":nonempty_array(string(0,4096),512)},"required":["kind","values"]},
            {"type":"object","additionalProperties":false,"properties":{"kind":{"const":"setFiles"},"paths":nonempty_array(string(1,4096),512)},"required":["kind","paths"]},
            {"type":"object","additionalProperties":false,"properties":{"kind":{"const":"clear"}},"required":["kind"]},
            {"type":"object","additionalProperties":false,"properties":{"kind":{"const":"activate"}},"required":["kind"]},
            {"type":"object","additionalProperties":false,"properties":{"kind":{"const":"passwordManagerFill"}},"required":["kind"]},
            crate::argument_contracts::credential_fill_ref()
        ]},
        "CommandEnvelope": object(json!({
            "schemaVersion":{"type":"integer","const":2},
            "commandId":id(), "workflowId":id(), "attemptId":id(), "sessionId":id(),
            "pageId":nullable(id()),
            "deadline":{"type":"string","format":"date-time","minLength":20,"maxLength":64},
            "command":{"$ref":"#/$defs/RuntimeCommand"}
        }), &["schemaVersion","commandId","workflowId","attemptId","sessionId","deadline","command"]),
        "RuntimeCommand": {"oneOf": runtime_commands()},
        "PrimitiveCommand": {"oneOf": primitive_commands()},
        "IntentCommand": {"oneOf": intent_commands()},
        "IntentHints": intent_hints(),
        "ChallengeRegion": object(json!({
            "x":{"type":"number"},
            "y":{"type":"number"},
            "width":{"type":"number"},
            "height":{"type":"number"}
        }), &["x","y","width","height"]),
        "FillValue": {"oneOf": fill_values()},
        "CompleteFormField": complete_form_field(&["name", "purpose", "value"]),
        "ExtractField": extract_field(&["name", "purpose"]),
        "ExtractValueKind": {"oneOf": extract_value_kinds()},
        "AccessibilityTarget": accessibility_target(),
        "ViewportSize": object(json!({
            "width":{"type":"integer","minimum":1,"maximum":16384},
            "height":{"type":"integer","minimum":1,"maximum":16384}
        }), &["width", "height"]),
        "GeolocationCoordinates": object(json!({
            "latitude":{"type":"number","minimum":-90,"maximum":90},
            "longitude":{"type":"number","minimum":-180,"maximum":180},
            "accuracy":nullable(json!({"type":"number","minimum":0}))
        }), &["latitude", "longitude"]),
        "CookieRecord": object(json!({
            "name":string(0, 1024),
            "value":string(0, 4096),
            "domain":string(0, 1024),
            "path":string(0, 4096),
            "secure":{"type":"boolean"},
            "httpOnly":{"type":"boolean"},
            "sameSite":nullable(string(0, 32)),
            "expiresUnix":nullable(json!({"type":"number"}))
        }), &["name", "value", "domain", "path", "secure", "httpOnly"]),
        "SetCookieParam": object(json!({
            "name":string(1, 1024),
            "value":string(0, 4096),
            "url":string(1, MAX_URL_BYTES),
            "path":nullable(string(0, 4096)),
            "secure":{"type":"boolean"},
            "httpOnly":{"type":"boolean"},
            "sameSite":nullable(string(0, 32)),
            "expiresUnix":nullable(json!({"type":"number"}))
        }), &["name", "value", "url"]),
        "AccessibilityNode": accessibility_node(),
        "WaitForCommand": wait_for_command(),
        "TargetSpec": target_spec(),
        "TextMatch": {"oneOf":[
            tagged_content("exact", string(0, MAX_STRING_BYTES)),
            tagged_content("contains", string(0, MAX_STRING_BYTES)),
            tagged_content("regex", string(0, MAX_STRING_BYTES))
        ]},
        "WaitCondition": {"oneOf": wait_conditions()},
        "ScreenshotMode": {"oneOf": screenshot_modes()},
        "ExecutionRecord": execution_record(),
        "CheckpointInvariant": {"oneOf":[
            tagged_fields("url", json!({"value":string(1, MAX_URL_BYTES)}), &["value"]),
            tagged_fields("title", json!({"value":string(0, MAX_STRING_BYTES)}), &["value"]),
            tagged_fields("text", json!({"selector":string(1, MAX_STRING_BYTES),"value":string(0, MAX_STRING_BYTES)}), &["selector","value"])
        ]},
        "RecoveryDecision": {"oneOf": recovery_decisions()},
        "RecoveryRecord": object(json!({
            "recordedAt":{"type":"string","format":"date-time","minLength":20,"maxLength":64},
            "decision":{"$ref":"#/$defs/RecoveryDecision"}
        }), &["recordedAt","decision"]),
        "WorkflowCheckpoint": workflow_checkpoint(),
        // --- Output-only definitions ------------------------------------------
        // Everything below describes `structuredContent`, never a tool argument.
        // `Evidence` is kept here full and field-for-field with `types::Evidence` so
        // validation and the drift guard see the truth, and so
        // `recovery_decisions()`'s `$ref:"#/$defs/Evidence"` resolves. Advertised
        // output schemas resolve the tag-only `evidence_variant_tags` projection
        // instead, so this union never reaches a `tools/list` payload.
        //
        // `CommandOutcome` has no named definition: ~31 tools submit a command
        // envelope and would each carry the `$ref`, so `tool_output_schema`'s fallback
        // arm and `page_open` inline `command_outcome_properties()` instead.
        "Evidence": {"oneOf": evidence_variants()},
        "SessionState": session_state(),
        "SessionCapabilities": session_capabilities_output(),
        "PageState": page_state(),
        "CheckpointRecord": checkpoint_record(),
        "FormSnapshot": form_snapshot_schema(),
        "FormDescriptor": form_descriptor(),
        "FormControl": form_control(),
        "FormControlTarget": form_control_target(),
        "FormControlState": {"oneOf": form_control_state_variants()},
        "FormControlValidity": form_control_validity(),
        "FormValidationIssue": form_validation_issue(),
        "FormOption": form_option()
    })
}

fn workflow_checkpoint() -> Value {
    object(
        json!({
                "schemaVersion":{"type":"integer","const":1},
                "checkpointId":id(), "workflowId":id(), "attemptId":id(), "sessionId":id(), "pageId":id(),
                "restartUrl":string(1, MAX_URL_BYTES), "currentUrl":string(1, MAX_URL_BYTES),
                "cursor":nullable(id()), "boundaryCommandId":nullable(id()),
                "recoveryClass":{"type":"string","enum":["replayable","reconciliable","boundary"]},
                "invariants":array(json!({"$ref":"#/$defs/CheckpointInvariant"}), MAX_COLLECTION_ITEMS),
                "replayableInputs":array(string(0, MAX_STRING_BYTES), MAX_COLLECTION_ITEMS),
                // Caller-authored values are never honored: `RecoveryCoordinator::
                // save_verified` overwrites `evidence` from `evidenceRefs`, and the
                // runtime alone appends recovery history. Forcing all three empty also
                // drops `Evidence`/`RecoveryDecision`/`RecoveryRecord` out of this
                // tool's reachable `$defs`.
                "evidence":{"type":"array","maxItems":0},
                "recoveryHistory":{"type":"array","maxItems":0},
                "recoveryReceipts":{"type":"array","maxItems":0},
                "createdAt":{"type":"string","format":"date-time","minLength":20,"maxLength":64}
        }),
        &[
            "schemaVersion",
            "checkpointId",
            "workflowId",
            "attemptId",
            "sessionId",
            "pageId",
            "restartUrl",
            "currentUrl",
            "recoveryClass",
            "invariants",
            "replayableInputs",
            "evidence",
            "createdAt",
        ],
    )
}

fn runtime_commands() -> Vec<Value> {
    vec![
        tagged_input("primitive", json!({"$ref":"#/$defs/PrimitiveCommand"})),
        tagged_input("intent", json!({"$ref":"#/$defs/IntentCommand"})),
    ]
}

fn intent_commands() -> Vec<Value> {
    vec![
        tagged_input(
            "locate",
            object(
                json!({
                    "purpose":string(1, 256),
                    "hints":{"$ref":"#/$defs/IntentHints"}
                }),
                &["purpose"],
            ),
        ),
        tagged_input(
            "fill",
            object(
                json!({
                    "purpose":string(1, 256),
                    "hints":{"$ref":"#/$defs/IntentHints"},
                    "value":{"$ref":"#/$defs/FillValue"}
                }),
                &["purpose", "value"],
            ),
        ),
        tagged_input(
            "completeForm",
            object(
                json!({
                    "purpose":string(1, 256),
                    "fields":nonempty_array(json!({"$ref":"#/$defs/CompleteFormField"}), MAX_COLLECTION_ITEMS)
                }),
                &["purpose", "fields"],
            ),
        ),
        tagged_input(
            "submitAndVerify",
            object(
                json!({
                    "purpose":string(1, 256),
                    "hints":{"$ref":"#/$defs/IntentHints"},
                    "expectedState":{"$ref":"#/$defs/WaitForCommand"}
                }),
                &["purpose"],
            ),
        ),
        tagged_input(
            "waitForState",
            object(
                json!({
                    "condition":{"$ref":"#/$defs/WaitCondition"},
                    "timeoutMs":{"type":"integer","minimum":1,"maximum":MAX_TIMEOUT_MS}
                }),
                &["condition", "timeoutMs"],
            ),
        ),
        tagged_input(
            "follow",
            object(
                crate::argument_contracts::follow_wire_properties(
                    string(1, 256),
                    json!({"$ref":"#/$defs/IntentHints"}),
                    json!({"type":"boolean"}),
                ),
                crate::argument_contracts::FOLLOW_WIRE_REQUIRED,
            ),
        ),
        tagged_input(
            "dismissObstruction",
            object(
                json!({
                    "purpose":string(1, 256),
                    "hints":{"$ref":"#/$defs/IntentHints"},
                    "timeoutMs":{"type":"integer","minimum":1,"maximum":MAX_TIMEOUT_MS}
                }),
                &["purpose"],
            ),
        ),
        tagged_input(
            "enterCode",
            object(
                json!({
                    "code":string(1, 64),
                    "hints":{"$ref":"#/$defs/IntentHints"},
                    "submit":{"type":"boolean"},
                    "expectedState":{"$ref":"#/$defs/WaitForCommand"}
                }),
                &["code"],
            ),
        ),
        tagged_input(
            "extract",
            object(
                json!({
                    "purpose":string(1, 256),
                    "fields":{
                        "type":"array",
                        "items":{"$ref":"#/$defs/ExtractField"},
                        "minItems":1,
                        "maxItems":MAX_COLLECTION_ITEMS
                    }
                }),
                &["purpose", "fields"],
            ),
        ),
        tagged_input(
            "solveChallenge",
            object(
                json!({
                    "purpose":string(1, 256),
                    "hints":{
                        "type":"object",
                        "properties":{
                            "timeoutMs":{"type":"integer","minimum":1,"maximum":MAX_TIMEOUT_MS},
                            "region":{
                                "type":"object",
                                "properties":{
                                    "x":{"type":"number"},
                                    "y":{"type":"number"},
                                    "width":{"type":"number"},
                                    "height":{"type":"number"}
                                },
                                "required":["x","y","width","height"],
                                "additionalProperties":false
                            }
                        },
                        "additionalProperties":false
                    }
                }),
                &["purpose"],
            ),
        ),
        tagged_input(
            "detectChallenge",
            object(
                json!({
                    "purpose":string(1, 256),
                    "hints":{
                        "type":"object",
                        "properties":{
                            "timeoutMs":{"type":"integer","minimum":1,"maximum":MAX_TIMEOUT_MS},
                            "region":{
                                "type":"object",
                                "properties":{
                                    "x":{"type":"number"},
                                    "y":{"type":"number"},
                                    "width":{"type":"number"},
                                    "height":{"type":"number"}
                                },
                                "required":["x","y","width","height"],
                                "additionalProperties":false
                            }
                        },
                        "additionalProperties":false
                    }
                }),
                &["purpose"],
            ),
        ),
    ]
}

fn extract_field(required: &[&str]) -> Value {
    object(
        json!({
            "name":string(1, 256),
            "purpose":string(1, 256),
            "hints":{"$ref":"#/$defs/IntentHints"},
            "value":{"$ref":"#/$defs/ExtractValueKind"}
        }),
        required,
    )
}

fn extract_value_kinds() -> Vec<Value> {
    vec![
        tagged_fields("text", json!({}), &[]),
        tagged_fields(
            "attribute",
            json!({"attribute":string(1, 256)}),
            &["attribute"],
        ),
        tagged_fields("href", json!({}), &[]),
    ]
}

fn intent_hints() -> Value {
    object(
        json!({
            "role":nullable(string(0, 256)),
            // Same limit as a target, so a hint can carry any name a snapshot emits.
            "accessibleName":nullable(string(0, 2048)),
            "attributes":{"type":"object","maxProperties":32,"propertyNames":string(1,128),"additionalProperties":string(0,2048)},
            "nearText":nullable(json!({"$ref":"#/$defs/TextMatch"})),
            "ordinal":nullable(json!({"type":"integer","minimum":0,"maximum":1000000})),
            "framePath":array(json!({"$ref":"#/$defs/TargetSpec"}), 16),
            "shadowPath":array(json!({"$ref":"#/$defs/TargetSpec"}), 16),
            "allowBestMatch":{"type":"boolean"}
        }),
        &[],
    )
}

/// The `ControlAction` subset a fill accepts: every variant but `activate`,
/// which control_action alone can express (see `crate::commands::ControlAction`
/// in `bobby-browser-client`; fill rejects it at the intent-engine layer).
fn fill_values() -> Vec<Value> {
    vec![
        tagged_fields(
            "setText",
            json!({
                "value":string(0, MAX_STRING_BYTES),
                "clearFirst":{
                    "type":"boolean",
                    "default":true,
                    "description":"replace the current value; set false to append"
                }
            }),
            &["value"],
        ),
        tagged_fields(
            "setChecked",
            json!({"checked":{"type":"boolean"}}),
            &["checked"],
        ),
        tagged_fields(
            "selectOne",
            json!({"value":string(0, MAX_STRING_BYTES)}),
            &["value"],
        ),
        tagged_fields(
            "selectMany",
            json!({"values":nonempty_array(string(0, MAX_STRING_BYTES), types::MAX_FORM_REFERENCES)}),
            &["values"],
        ),
        tagged_fields(
            "setFiles",
            json!({"paths":nonempty_array(string(1, MAX_STRING_BYTES), types::MAX_FORM_REFERENCES)}),
            &["paths"],
        ),
        tagged_fields("clear", json!({}), &[]),
        tagged_fields("passwordManagerFill", json!({}), &[]),
        crate::argument_contracts::credential_fill_ref(),
    ]
}

fn complete_form_field(required: &[&str]) -> Value {
    object(
        json!({
            "name":string(1, MAX_STRING_BYTES),
            "purpose":string(1, 256),
            "hints":{"$ref":"#/$defs/IntentHints"},
            "value":{"$ref":"#/$defs/FillValue"},
            "revealedBy":{"$ref":"#/$defs/IntentHints","description":"Activate this control first; the field appears after it."}
        }),
        required,
    )
}

fn wait_for_command() -> Value {
    object(
        json!({
            "condition":{"$ref":"#/$defs/WaitCondition"},
            "timeoutMs":{"type":"integer","minimum":1,"maximum":MAX_TIMEOUT_MS}
        }),
        &["condition", "timeoutMs"],
    )
}

fn execution_record() -> Value {
    object(
        json!({
            "intentKind":string(1, 128),
            "purpose":nullable(string(0, 256)),
            "resolutionPath":{"type":"string","enum":["deterministic","visionFallback","visionPrefill","context"]},
            "planSummary":string(0, MAX_STRING_BYTES),
            "candidates":array(object(json!({
                "role":nullable(string(0,256)),
                "name":nullable(string(0,MAX_STRING_BYTES)),
                "ordinal":{"type":"integer","minimum":0,"maximum":1048576},
                "score":{"type":"integer","minimum":-1000000,"maximum":1000000},
                "reasons":array(string(0,MAX_STRING_BYTES),64)
            }), &["role","name","score","reasons"]), 64),
            "waitElapsedMs":nullable(json!({"type":"integer","minimum":0,"maximum":MAX_TIMEOUT_MS})),
            "verification":string(0, MAX_STRING_BYTES),
            "artifactIds":array(string(1, 128), 64),
            "visionProposalSha256":nullable(sha256())
        }),
        &[
            "intentKind",
            "purpose",
            "resolutionPath",
            "planSummary",
            "candidates",
            "waitElapsedMs",
            "verification",
            "artifactIds",
            "visionProposalSha256",
        ],
    )
}

fn primitive_commands() -> Vec<Value> {
    vec![
        tagged_input(
            "navigate",
            object(
                json!({
                    "url":string(1, MAX_URL_BYTES),
                    "waitUntil":{"type":"string","enum":["commit","domContentLoaded","interactive","networkIdle"]},
                    "timeoutMs":{"type":"integer","minimum":1,"maximum":MAX_TIMEOUT_MS}
                }),
                &["url", "waitUntil", "timeoutMs"],
            ),
        ),
        tagged_input(
            "downloadUrl",
            object(
                json!({
                    "url":string(1, MAX_URL_BYTES), "expectedContentType":nullable(string(0, 256)),
                    "maxBytes":{"type":"integer","minimum":1,"maximum":1073741824u64},
                    "saveAs":nullable(string(1, 4096))
                }),
                &["url", "maxBytes"],
            ),
        ),
        tagged_input(
            "inspect",
            object(
                json!({
                    "selector":nullable(string(0, MAX_STRING_BYTES)), "target":nullable(json!({"$ref":"#/$defs/TargetSpec"})),
                    "includeHtml":{"type":"boolean"}
                }),
                &["includeHtml"],
            ),
        ),
        tagged_input(
            "click",
            object(
                json!({
                    "selector":string(0, MAX_STRING_BYTES), "target":nullable(json!({"$ref":"#/$defs/TargetSpec"})),
                    "boundary":{"type":"boolean"}, "expectedUrl":nullable(string(0, MAX_URL_BYTES)),
                    "modifiers":{
                        "type":"array", "maxItems":4, "uniqueItems":true,
                        "items":{"type":"string","enum":["shift","ctrl","alt","meta"]}
                    }
                }),
                &["selector", "boundary"],
            ),
        ),
        tagged_input(
            "typeText",
            object(
                json!({
                    "selector":string(0, MAX_STRING_BYTES), "target":nullable(json!({"$ref":"#/$defs/TargetSpec"})),
                    "value":string(0, MAX_STRING_BYTES), "clearFirst":{"type":"boolean"},
                    "expectedUrl":nullable(string(0, MAX_URL_BYTES))
                }),
                &["selector", "value", "clearFirst"],
            ),
        ),
        tagged_input(
            "uploadFiles",
            object(
                json!({
                    "selector":string(0, MAX_STRING_BYTES), "target":nullable(json!({"$ref":"#/$defs/TargetSpec"})),
                    "paths":array(string(1, MAX_STRING_BYTES), 64)
                }),
                &["selector", "paths"],
            ),
        ),
        tagged_input(
            "uploadAndConfirm",
            object(
                json!({
                    "upload": {
                        "type":"object",
                        "additionalProperties":false,
                        "properties":{
                            "selector":string(0, MAX_STRING_BYTES),
                            "target":nullable(json!({"$ref":"#/$defs/TargetSpec"})),
                            "paths":array(string(1, MAX_STRING_BYTES), 64)
                        },
                        "required":["selector", "paths"]
                    },
                    "expectedState":{"$ref":"#/$defs/WaitForCommand"}
                }),
                &["upload", "expectedState"],
            ),
        ),
        tagged_input(
            "controlAction",
            object(
                json!({
                    "target": {
                        "type":"object",
                        "additionalProperties":false,
                        "properties":{
                            "role":string(1,128),
                            "accessibleName":string(1,2048),
                            "ordinal":{"type":["integer","null"],"minimum":0,"maximum":2047},
                            "framePath":array(any_value(),8),
                            "shadowPath":array(any_value(),8)
                        },
                        "required":["role","accessibleName","ordinal","framePath","shadowPath"]
                    },
                    "action": {"oneOf":[
                        {"type":"object","additionalProperties":false,"properties":{"kind":{"const":"setText"},"value":string(0,4096),"clearFirst":{"type":"boolean","default":true,"description":"replace the current value; set false to append"}},"required":["kind","value"]},
                        {"type":"object","additionalProperties":false,"properties":{"kind":{"const":"setChecked"},"checked":{"type":"boolean"}},"required":["kind","checked"]},
                        {"type":"object","additionalProperties":false,"properties":{"kind":{"const":"selectOne"},"value":string(0,4096)},"required":["kind","value"]},
                        {"type":"object","additionalProperties":false,"properties":{"kind":{"const":"selectMany"},"values":nonempty_array(string(0,4096),512)},"required":["kind","values"]},
                        {"type":"object","additionalProperties":false,"properties":{"kind":{"const":"setFiles"},"paths":nonempty_array(string(1,4096),512)},"required":["kind","paths"]},
                        {"type":"object","additionalProperties":false,"properties":{"kind":{"const":"clear"}},"required":["kind"]},
                        {"type":"object","additionalProperties":false,"properties":{"kind":{"const":"activate"}},"required":["kind"]},
                        {"type":"object","additionalProperties":false,"properties":{"kind":{"const":"passwordManagerFill"}},"required":["kind"]},
                        crate::argument_contracts::credential_fill_ref()
                    ]}
                }),
                &["target", "action"],
            ),
        ),
        tagged_input(
            "openPage",
            object(json!({"url":nullable(string(0, MAX_URL_BYTES))}), &[]),
        ),
        tagged_input("listPages", json!({"type":"null"})),
        tagged_input("closePage", object(json!({"pageId":id()}), &["pageId"])),
        tagged_input("activatePage", object(json!({"pageId":id()}), &["pageId"])),
        tagged_input(
            "networkLog",
            object(json!({"clear":{"type":"boolean"}}), &[]),
        ),
        tagged_input(
            "emulate",
            object(
                json!({
                    "viewport":nullable(json!({"$ref":"#/$defs/ViewportSize"})),
                    "geolocation":nullable(json!({"$ref":"#/$defs/GeolocationCoordinates"})),
                    "mobile":{"type":"boolean"}
                }),
                &[],
            ),
        ),
        tagged_input(
            "handleDialog",
            object(
                json!({
                    "action":{"type":"string","enum":["accept","dismiss"]},
                    "timeoutMs":{"type":"integer","minimum":1,"maximum":MAX_TIMEOUT_MS}
                }),
                &["action"],
            ),
        ),
        tagged_input(
            "printToPdf",
            object(
                json!({
                    "landscape":{"type":"boolean"},
                    "printBackground":{"type":"boolean"},
                    "scale":{"type":"number","minimum":0.1,"maximum":2.0},
                    "pageRanges":nullable(string(0, 256))
                }),
                &[],
            ),
        ),
        tagged_input(
            "getCookies",
            object(json!({"urls":array(string(1, MAX_URL_BYTES), 64)}), &[]),
        ),
        tagged_input(
            "setCookies",
            object(
                json!({"cookies":array(json!({"$ref":"#/$defs/SetCookieParam"}), 128)}),
                &["cookies"],
            ),
        ),
        tagged_input(
            "deleteCookies",
            object(
                json!({
                    "urls":array(string(1, MAX_URL_BYTES), 64),
                    "names":array(string(1, 1024), 128)
                }),
                &[],
            ),
        ),
        tagged_input(
            "accessibilitySnapshot",
            object(
                json!({
                    "maxNodes":{"type":"integer","minimum":1,"maximum":2048},
                    "target":nullable(json!({"$ref":"#/$defs/TargetSpec"}))
                }),
                &[],
            ),
        ),
        tagged_input(
            "extractStructured",
            object(
                json!({"schema":any_value(),"purpose":nullable(string(1, 256))}),
                &["schema"],
            ),
        ),
        tagged_input("clickAndWaitForPopup", click_wait_input()),
        tagged_input("clickAndWaitForDownload", click_wait_input()),
        tagged_input(
            "waitFor",
            object(
                json!({
                    "condition":{"$ref":"#/$defs/WaitCondition"},
                    "timeoutMs":{"type":"integer","minimum":1,"maximum":MAX_TIMEOUT_MS}
                }),
                &["condition", "timeoutMs"],
            ),
        ),
        tagged_input(
            "captureScreenshot",
            object(
                json!({"mode":{"$ref":"#/$defs/ScreenshotMode"},"maxEdge":{"type":"integer","minimum":1}}),
                &["mode"],
            ),
        ),
        tagged_input(
            "setFocusEmulation",
            object(json!({"enabled":{"type":"boolean"}}), &["enabled"]),
        ),
        tagged_input(
            "setEmulatedMedia",
            object(
                json!({
                    "media":string(0, 256),
                    "features":{"type":"object","maxProperties":64,"propertyNames":{"maxLength":128},"additionalProperties":string(0, MAX_STRING_BYTES)}
                }),
                &["media", "features"],
            ),
        ),
        tagged_input(
            "evaluateJavaScript",
            object(
                json!({
                    "expression":string(1, MAX_STRING_BYTES),
                    "timeoutMs":{"type":"integer","minimum":1,"maximum":MAX_TIMEOUT_MS},
                    "awaitPromise":{"type":"boolean"}
                }),
                &["expression", "timeoutMs"],
            ),
        ),
    ]
}

fn click_wait_input() -> Value {
    object(
        json!({
            "selector":string(0, MAX_STRING_BYTES), "target":nullable(json!({"$ref":"#/$defs/TargetSpec"})),
            "timeoutMs":{"type":"integer","minimum":1,"maximum":MAX_TIMEOUT_MS}
        }),
        &["selector", "timeoutMs"],
    )
}

fn target_spec() -> Value {
    object(
        json!({
            "css":nullable(string(0, MAX_STRING_BYTES)), "testId":nullable(string(0, MAX_STRING_BYTES)),
            "role":nullable(string(0, 256)), "accessibleName":nullable(string(0, MAX_STRING_BYTES)),
            "label":nullable(string(0, MAX_STRING_BYTES)), "text":nullable(json!({"$ref":"#/$defs/TextMatch"})),
            "attributes":{"type":"object","maxProperties":64,"propertyNames":{"maxLength":128},"additionalProperties":string(0, MAX_STRING_BYTES)},
            "framePath":array(json!({"$ref":"#/$defs/TargetSpec"}), 16),
            "shadowPath":array(json!({"$ref":"#/$defs/TargetSpec"}), 16),
            "ordinal":nullable(json!({"type":"integer","minimum":0,"maximum":1000000})),
            "allowBestMatch":{"type":"boolean"}
        }),
        &[],
    )
}

fn wait_conditions() -> Vec<Value> {
    vec![
        tagged_fields(
            "element",
            json!({"target":{"$ref":"#/$defs/TargetSpec"},"state":{"type":"string","enum":["attached","detached","visible","hidden","enabled","disabled"]}}),
            &["target", "state"],
        ),
        tagged_fields(
            "text",
            json!({"target":{"$ref":"#/$defs/TargetSpec"},"matcher":{"$ref":"#/$defs/TextMatch"}}),
            &["target", "matcher"],
        ),
        tagged_fields(
            "value",
            json!({"target":{"$ref":"#/$defs/TargetSpec"},"matcher":{"$ref":"#/$defs/TextMatch"}}),
            &["target", "matcher"],
        ),
        tagged_fields(
            "url",
            json!({"matcher":{"$ref":"#/$defs/TextMatch"}}),
            &["matcher"],
        ),
        tagged_fields(
            "document",
            json!({"ready":{"type":"string","enum":["commit","domContentLoaded","interactive","networkIdle"]}}),
            &["ready"],
        ),
        tagged_fields(
            "networkQuiet",
            json!({
                "idleMs":{"type":"integer","minimum":0,"maximum":MAX_TIMEOUT_MS},
                "maxInFlight":{"type":"integer","minimum":0,"maximum":10000},
                "ignoreUrlSubstrings":array(string(1, MAX_NETWORK_IGNORE_SUBSTRING_BYTES), MAX_NETWORK_IGNORE_SUBSTRINGS),
                "ignoreResourceTypes":array(network_resource_type(), MAX_NETWORK_IGNORE_RESOURCE_TYPES),
                "ignoreLongLived":{"type":"boolean"}
            }),
            &["idleMs", "maxInFlight"],
        ),
    ]
}

fn network_resource_type() -> Value {
    json!({
        "type":"string",
        "enum":[
            "Document","Stylesheet","Image","Media","Font","Script","TextTrack","XHR","Fetch",
            "Prefetch","EventSource","WebSocket","Manifest","SignedExchange","Ping",
            "CSPViolationReport","Preflight","FedCM","Other"
        ]
    })
}

fn screenshot_modes() -> Vec<Value> {
    vec![
        object(json!({"kind":{"const":"viewport"}}), &["kind"]),
        object(json!({"kind":{"const":"fullPage"}}), &["kind"]),
        tagged_fields(
            "element",
            json!({"target":{"$ref":"#/$defs/TargetSpec"}}),
            &["target"],
        ),
        tagged_fields(
            "clip",
            json!({
                "x":finite_number(),"y":finite_number(),"width":positive_number(),"height":positive_number()
            }),
            &["x", "y", "width", "height"],
        ),
    ]
}

fn evidence_variants() -> Vec<Value> {
    vec![
        tagged_fields(
            "executionPath",
            json!({
                "path":{"type":"string","enum":["directHttp","browser","browserFallback"]},
                "reason":{"type":"string","enum":["eligibleStaticDocument","eligibleExplicitDownload","ineligibleCommand","semanticTargetRequired","javascriptRequired","unsupportedContentType","stateConflict","policyRequired","pageMutated"],"description":"Why the direct-HTTP fast path was or was not taken; ineligibleCommand means the command class runs in the browser and is not a failure."},
                "stateVersion":{"type":"integer","minimum":0},"elapsedMs":{"type":"integer","minimum":0},
                "bytes":nullable(json!({"type":"integer","minimum":0})),"sha256":nullable(sha256()),
                "finalUrl":nullable(string(0, MAX_URL_BYTES)),"contentType":nullable(string(0,256)),
                "status":nullable(json!({"type":"integer","minimum":100,"maximum":599})),
                "redirectChain":array(string(0, MAX_URL_BYTES), 32)
            }),
            &[
                "path",
                "reason",
                "stateVersion",
                "elapsedMs",
                "bytes",
                "sha256",
            ],
        ),
        tagged_fields(
            "navigation",
            json!({"url":string(0,MAX_URL_BYTES),"title":string(0,MAX_STRING_BYTES)}),
            &["url", "title"],
        ),
        tagged_fields(
            "inspection",
            json!({"selector":nullable(string(0,MAX_STRING_BYTES)),"url":string(0,MAX_URL_BYTES),"title":string(0,MAX_STRING_BYTES),"text":string(0,MAX_STRING_BYTES),"html":nullable(string(0,MAX_HTML_BYTES)),"truncated":{"type":"boolean"}}),
            &["selector", "url", "title", "text", "html"],
        ),
        tagged_fields(
            "submitSettlement",
            json!({"outcome":{"type":"string","enum":["settled","validationRejected"]}}),
            &["outcome"],
        ),
        tagged_fields(
            "element",
            json!({"selector":string(0,MAX_STRING_BYTES),"text":nullable(string(0,MAX_STRING_BYTES))}),
            &["selector", "text"],
        ),
        tagged_fields(
            "upload",
            json!({"selector":string(0,MAX_STRING_BYTES),"paths":array(string(1,MAX_STRING_BYTES),64),"sha256":array(sha256(),64)}),
            &["selector", "paths"],
        ),
        tagged_fields(
            "page",
            page_evidence_properties(),
            &["pageId", "url", "title"],
        ),
        tagged_fields(
            "pageGeneration",
            json!({"pageId":id(),"generation":{"type":"integer","minimum":0}}),
            &["pageId", "generation"],
        ),
        tagged_fields(
            "pages",
            json!({"pages":array(object(page_evidence_properties(), &["pageId","url","title"]),MAX_COLLECTION_ITEMS)}),
            &["pages"],
        ),
        tagged_fields(
            "popup",
            json!({"openerPageId":id(),"pageId":id(),"url":string(0,MAX_URL_BYTES),"title":string(0,MAX_STRING_BYTES)}),
            &["openerPageId", "pageId", "url", "title"],
        ),
        tagged_fields(
            "popupClosed",
            json!({"popupPageId":id(),"openerPageId":id()}),
            &["popupPageId", "openerPageId"],
        ),
        tagged_fields(
            "download",
            json!({"filename":string(1,MAX_STRING_BYTES),"path":string(1,MAX_STRING_BYTES),"bytes":{"type":"integer","minimum":0},"sha256":sha256(),"savedTo":string(1,4096)}),
            &["filename", "path", "bytes", "sha256"],
        ),
        tagged_fields(
            "resolution",
            json!({
                "target":{"$ref":"#/$defs/TargetSpec"},
                "fingerprint":object(json!({"pageId":id(),"frame":nullable(string(0,MAX_STRING_BYTES)),"role":nullable(string(0,256)),"name":nullable(string(0,MAX_STRING_BYTES)),"stableAttributes":{"type":"object","maxProperties":64,"propertyNames":{"maxLength":128},"additionalProperties":string(0,MAX_STRING_BYTES)}}), &["pageId","frame","role","name","stableAttributes"]),
                "candidates":array(object(json!({"role":nullable(string(0,256)),"name":nullable(string(0,MAX_STRING_BYTES)),"ordinal":{"type":"integer","minimum":0,"maximum":1048576},"score":{"type":"integer","minimum":-1000000,"maximum":1000000},"reasons":array(string(0,MAX_STRING_BYTES),64)}), &["role","name","score","reasons"]),64),
                "bestMatchAuthorized":{"type":"boolean"}
            }),
            &["target", "fingerprint", "candidates", "bestMatchAuthorized"],
        ),
        tagged_fields(
            "wait",
            json!({
                "condition":{"$ref":"#/$defs/WaitCondition"},
                "elapsedMs":{"type":"integer","minimum":0},
                "observations":{"type":"integer","minimum":0},
                "excludedClasses":array(string(1, MAX_STRING_BYTES), MAX_EXCLUDED_CLASSES),
                "observed":string(0, types::MAX_WAIT_OBSERVED_CHARS)
            }),
            &["condition", "elapsedMs", "observations"],
        ),
        tagged_fields(
            "screenshot",
            json!({"artifactId":string(1,128),"mediaType":string(1,256),"width":{"type":"integer","minimum":1,"maximum":16384},"height":{"type":"integer","minimum":1,"maximum":16384},"bytes":{"type":"integer","minimum":1,"maximum":1073741824u64},"sha256":sha256(),"sessionId":id(),"workflowId":id(),"pageId":id(),"url":string(0,MAX_URL_BYTES),"capturedAt":{"type":"string","format":"date-time","minLength":20,"maxLength":64}}),
            &[
                "artifactId",
                "mediaType",
                "width",
                "height",
                "bytes",
                "sha256",
            ],
        ),
        tagged_fields(
            "configuration",
            json!({"name":string(0,MAX_STRING_BYTES),"value":string(0,MAX_STRING_BYTES)}),
            &["name", "value"],
        ),
        tagged_fields(
            "browserExecution",
            json!({
                "engine":string(0,MAX_STRING_BYTES),
                "browserVersion":string(0,MAX_STRING_BYTES),
                "profileId":string(0,MAX_STRING_BYTES),
                "interactionPath":string(0,MAX_STRING_BYTES)
            }),
            &["engine", "browserVersion", "profileId", "interactionPath"],
        ),
        tagged_fields(
            "javaScriptResult",
            json!({"value":any_value(),"truncated":{"type":"boolean"}}),
            &["value", "truncated"],
        ),
        tagged_fields(
            "accessibilitySnapshot",
            json!({
                "pageId":id(),
                "nodes":array(json!({"$ref":"#/$defs/AccessibilityNode"}), 2048),
                "truncated":{"type":"boolean"},
                "redactionReason":string(1, 512)
            }),
            &["pageId", "nodes", "truncated"],
        ),
        tagged_fields(
            "formSnapshot",
            json!({"snapshot":any_value()}),
            &["snapshot"],
        ),
        tagged_fields(
            "formValidation",
            json!({"issues":array(json!({"$ref":"#/$defs/FormValidationIssue"}), 512)}),
            &["issues"],
        ),
        tagged_fields(
            "codeEntry",
            json!({
                "fields":array(json!({"$ref":"#/$defs/FormControlTarget"}), 8),
                "codeLength":{"type":"integer","minimum":1},
                "destinationHint":string(0,MAX_STRING_BYTES)
            }),
            &["fields"],
        ),
        tagged_fields("controlAction", json!({"action":any_value()}), &["action"]),
        tagged_fields(
            "emulation",
            json!({
                "viewport":nullable(json!({"$ref":"#/$defs/ViewportSize"})),
                "geolocation":nullable(json!({"$ref":"#/$defs/GeolocationCoordinates"}))
            }),
            &[],
        ),
        tagged_fields(
            "dialog",
            json!({
                "dialogType":string(1, 64),
                "message":string(0, MAX_STRING_BYTES),
                "action":{"type":"string","enum":["accept","dismiss"]}
            }),
            &["dialogType", "message", "action"],
        ),
        tagged_fields(
            "harArtifact",
            json!({
                "artifactId":string(1, 128),
                "mediaType":string(1, 256),
                "bytes":{"type":"integer","minimum":1,"maximum":16777216},
                "sha256":sha256(),
                "entries":{"type":"integer","minimum":0,"maximum":512}
            }),
            &["artifactId", "mediaType", "bytes", "sha256", "entries"],
        ),
        tagged_fields(
            "pdfArtifact",
            json!({
                "artifactId":string(1, 128),
                "mediaType":string(1, 256),
                "bytes":{"type":"integer","minimum":1,"maximum":16777216},
                "sha256":sha256()
            }),
            &["artifactId", "mediaType", "bytes", "sha256"],
        ),
        tagged_fields(
            "cookieState",
            json!({
                "pageId":nullable(id()),
                "cookies":array(json!({"$ref":"#/$defs/CookieRecord"}), 2048)
            }),
            &["pageId", "cookies"],
        ),
        tagged_fields(
            "structuredExtraction",
            json!({"pageId":id(),"value":any_value(),"truncated":{"type":"boolean"}}),
            &["pageId", "value", "truncated"],
        ),
        // `Evidence::ChallengeDetection`: the enum camelCases its own variant
        // fields (`confidence`, `detection`, `priorKind`); the inner
        // ChallengeDetection type carries no rename, so its fields stay
        // snake_case.
        tagged_fields(
            "challengeDetection",
            json!({
                "confidence":{"type":"number"},
                "detection":nullable(object(
                    json!({
                        "challenge_type":{"enum":[
                            "recaptchaV2Checkbox",
                            "recaptchaV3",
                            "textCaptcha",
                            "imageGridCaptcha",
                            "mfaCodeEntry",
                            "turnstile"
                        ]},
                        "confidence":{"type":"number"},
                        "region":object(
                            json!({
                                "x":{"type":"number"},
                                "y":{"type":"number"},
                                "width":{"type":"number"},
                                "height":{"type":"number"}
                            }),
                            &["x","y","width","height"]
                        ),
                        "blocking":{"type":"boolean"},
                        "hints":object(
                            json!({
                                "target_field_purpose":string(0, 1024),
                                "instruction_text":string(0, 4096)
                            }),
                            &[]
                        )
                    }),
                    &["challenge_type", "confidence", "blocking"]
                )),
                "priorKind":string(1, 128)
            }),
            &["confidence", "detection"],
        ),
        tagged_fields(
            "outcomeReading",
            json!({
                "outcome":{"type":"string","enum":["confirmed","rejected","noMessage"]},
                "message":string(1, MAX_STRING_BYTES),
                "confidence":{"type":"number"}
            }),
            &["outcome", "confidence"],
        ),
        tagged_fields(
            "intentExecution",
            json!({"record":{"$ref":"#/$defs/ExecutionRecord"}}),
            &["record"],
        ),
        tagged_fields(
            "humanization",
            json!({
                "engine":string(1, 64),
                "actions":{"type":"integer","minimum":0,"maximum":65535},
                "synthesizedMs":{"type":"integer","minimum":0,"maximum":600000}
            }),
            &["engine", "actions", "synthesizedMs"],
        ),
        tagged_fields(
            "extraction",
            json!({
                "field":string(1, 256),
                "value":nullable(string(0, MAX_STRING_BYTES)),
                "resolutionPath":{"type":"string","enum":["deterministic","visionFallback","visionPrefill","context"]},
                "errorCode":nullable(error_code())
            }),
            &["field", "value", "resolutionPath", "errorCode"],
        ),
    ]
}

/// Must match `types::ErrorCode`'s camelCase serde output variant-for-variant.
pub(crate) fn error_code_for_test() -> Value {
    error_code()
}

fn error_code() -> Value {
    json!({"type":"string","enum":[
        "invalidRequest","notFound","deadlineExceeded","browserLaunchFailed",
        "browserCommandFailed","verificationFailed","journalFailed","resourceExhausted",
        "policyDenied","internal","targetNotFound","targetAmbiguous","frameNotFound",
        "shadowRootUnavailable","targetDetached","waitConditionTimedOut",
        "screenshotCaptureFailed","networkPolicyDenied","httpResponseTooLarge",
        "httpTransferFailed","httpStateConflict","httpEquivalenceUnproven",
        "intentCompileFailed","intentActionMismatch","obstructionSuspected",
        "visionAssistDenied","visionAssistFailed","targetObscured","targetOutOfBounds",
        "expectedStatePreSatisfied","boundaryAlreadyExecuted","verificationCodeRequired",
        "verificationLinkRequired","confirmedOutsideExpectedState"
    ]})
}

fn page_evidence_properties() -> Value {
    json!({"pageId":id(),"url":string(0,MAX_URL_BYTES),"title":string(0,MAX_STRING_BYTES)})
}

fn recovery_decisions() -> Vec<Value> {
    vec![
        status_fields(
            "resumed",
            json!({"checkpointId":id(),"attemptId":id(),"evidence":array(json!({"$ref":"#/$defs/Evidence"}),MAX_EVIDENCE_ITEMS)}),
            &["checkpointId", "attemptId", "evidence"],
        ),
        status_fields(
            "needsReconciliation",
            json!({"checkpointId":id(),"attemptId":id(),"reason":string(1,MAX_STRING_BYTES),"evidence":array(json!({"$ref":"#/$defs/Evidence"}),MAX_EVIDENCE_ITEMS)}),
            &["checkpointId", "attemptId", "reason", "evidence"],
        ),
        status_fields(
            "restarted",
            json!({
                "checkpointId":id(),
                "lineage":object(json!({"workflowId":id(),"abandonedAttemptId":id(),"attemptId":id(),"reason":string(1,MAX_STRING_BYTES)}), &["workflowId","abandonedAttemptId","attemptId","reason"]),
                // `RecoveryDecision::Restarted.evidence` has `#[serde(default)]` for
                // deserialization only; it carries no `skip_serializing_if`, so the
                // runtime always serializes it (possibly empty), same as the other
                // two variants.
                "evidence":array(json!({"$ref":"#/$defs/Evidence"}),MAX_EVIDENCE_ITEMS)
            }),
            &["checkpointId", "lineage", "evidence"],
        ),
    ]
}

// --- Output-only schema helpers -------------------------------------------
//
// Everything below describes `structuredContent`, never a tool argument. Only
// `tool_output_schema` reads these.

/// A flattened, self-contained approximation of `types::CommandOutcome` (`tag =
/// "status"`, 7 variants): every field any variant carries, at the top level, all
/// optional except `status`/`commandId`. Inlined rather than shared as a named
/// definition because the fully-typed union costs ~3.8 KB and ~31 tools would each
/// carry it, which alone exceeds the connect budget. `error`/`evidence` stay generic
/// objects; full `Evidence` fidelity lives only on `workflow_recover`'s
/// `RecoveryDecision`.
///
/// `object()` closes the schema (`additionalProperties:false`), so every field a real
/// `CommandOutcome` can carry must be declared here, including `priorAttemptId` and
/// `attemptId` (optional, only `status: "restarted"` carries them).
///
/// `artifactRegistration` is not part of `types::CommandOutcome`: `submit_envelope`
/// inserts it via `ArtifactAdmission::apply_to_mcp_value` whenever screenshot or
/// download evidence did not fully admit. Kept generic for the same byte reason.
fn command_outcome_properties() -> Value {
    json!({
        "status":{"type":"string","enum":["completed","retryableFailure","needsReconciliation","policyDenied","resourceExhausted","restarted","failed"]},
        "commandId":id(),
        "verificationStatus":{"type":"string","enum":["notCompleted","notReported","conditionObserved","settled","validationRejected"]},
        "evidence":{"type":"array","items":{"type":"object"}},
        "error":{"type":"object"},
        "retryAfterMs":{"type":"integer","minimum":0},
        "reason":string(0, MAX_STRING_BYTES),
        "priorAttemptId":id(),
        "attemptId":id(),
        "artifactRegistration":{"type":"object"},
        "evidenceKey":evidence_key(),
        "savedTo":string(1, 4096),
        "downloadPreviews":array(
            object(
                json!({
                    "filename":string(1, MAX_STRING_BYTES),
                    "text":string(0, MAX_STRING_BYTES),
                    "truncated":{"type":"boolean"}
                }),
                &["filename", "text", "truncated"],
            ),
            MAX_EVIDENCE_ITEMS,
        )
    })
}

/// A byte-frugal projection of [`evidence_variants()`]: every `kind` tag it serializes,
/// none of its fields. A field-by-field replica puts `tools/list` past the 128 KiB frame
/// budget (`tools_list_stays_within_the_connect_budget`, `tests/budget.rs`) as soon as a
/// single tool reaches it.
///
/// `types::Evidence` is `#[serde(tag = "kind")]`, so real fields sit flat next to `kind`
/// and never under a `data` key. The schema must therefore stay OPEN: declare and require
/// `kind` only, leave `additionalProperties` unset, so real fields pass through. A closed
/// `{kind, data}` shape rejects every real evidence object.
///
/// Derived from [`evidence_variants()`] rather than a second hand-written tag list, which
/// would drift.
fn evidence_variant_tags() -> Vec<Value> {
    evidence_variants()
        .into_iter()
        .map(|variant| {
            let kind = variant["properties"]["kind"]["const"]
                .as_str()
                .expect("evidence variant pins a kind const")
                .to_owned();
            json!({
                "type":"object",
                "properties":{"kind":{"const":kind}},
                "required":["kind"]
            })
        })
        .collect()
}

/// Status-tag projection of [`recovery_decisions()`] for the advertised
/// `workflow_recover` output schema, mirroring [`evidence_variant_tags`]:
/// the fully-fielded union plus its reachable `Evidence` tags costs ~3.3 KB
/// on a single tool entry. Derived, not hand-written, so it cannot drift.
fn recovery_decision_tags() -> Vec<Value> {
    recovery_decisions()
        .into_iter()
        .map(|variant| {
            let status = variant["properties"]["status"]["const"]
                .as_str()
                .expect("recovery decision pins a status const")
                .to_owned();
            json!({
                "type":"object",
                "properties":{"status":{"const":status}},
                "required":["status"]
            })
        })
        .collect()
}

/// Must match `types::SessionState`. The struct itself carries no
/// `rename_all`, so these keys are snake_case; only the nested
/// `execution_policy` is camelCase, since `types::ExecutionPolicy` sets its
/// own `rename_all = "camelCase"`.
fn session_state() -> Value {
    object(
        json!({
            "id":id(),
            "profile":string(1, 128),
            "proxy":nullable(string(0, 2048)),
            "page_ids":array(id(), MAX_COLLECTION_ITEMS),
            "created_at":{"type":"string","format":"date-time","minLength":20,"maxLength":64},
            "last_used_at":{"type":"string","format":"date-time","minLength":20,"maxLength":64},
            "execution_policy":object(
                json!({
                    "javascriptEvaluation":{"type":"boolean"},
                    "visionAssist":{"type":"boolean"},
                    "fingerprint":{"type":"boolean"},
                    "humanize":{"type":"boolean"},
                    "passwordManager":{"type":"boolean"},
                    "visionNode":string(1, 128),
                    "engine":session_engine()
                }),
                &[]
            ),
            // Present iff true (`skip_serializing_if`), so optional here is
            // exact, and the godmode bit costs no schema bytes when off.
            "zigzagzig":{"type":"boolean"}
        }),
        &[
            "id",
            "profile",
            "proxy",
            "page_ids",
            "created_at",
            "last_used_at",
            "execution_policy",
        ],
    )
}

/// Must match `types::PageState`. Also no `rename_all`, so snake_case keys;
/// `mode` serializes as the bare Rust variant name because `PageMode` has no
/// `rename_all` of its own.
fn page_state() -> Value {
    object(
        json!({
            "id":id(),
            "session_id":id(),
            "url":nullable(string(0, MAX_URL_BYTES)),
            "mode":{"type":"string","enum":["Document","Interactive","Render"]},
            "ready_state":string(0, 256),
            "pending_requests":{"type":"integer","minimum":0}
        }),
        &[
            "id",
            "session_id",
            "url",
            "mode",
            "ready_state",
            "pending_requests",
        ],
    )
}

/// The persisted `types::WorkflowCheckpoint` as `checkpoint_save` and `recovery_status`
/// return it. Distinct from the input definition (`workflow_checkpoint()`), which forces
/// `evidence`/`recoveryHistory`/`recoveryReceipts` empty; the runtime populates all three.
/// The `workflow_start` `callerKey` with the page URL and screenshot digest
/// of the result that carries it.
fn evidence_key() -> Value {
    object(
        json!({
            "callerKey":string(1, 128),
            "url":nullable(string(1, MAX_URL_BYTES)),
            "sha256":nullable(sha256())
        }),
        &["callerKey", "url", "sha256"],
    )
}

fn checkpoint_record() -> Value {
    object(
        json!({
            "evidenceKey":evidence_key(),
            "schemaVersion":{"type":"integer","const":1},
            "checkpointId":id(), "workflowId":id(), "attemptId":id(), "sessionId":id(), "pageId":id(),
            "restartUrl":string(1, MAX_URL_BYTES), "currentUrl":string(1, MAX_URL_BYTES),
            "cursor":nullable(id()), "boundaryCommandId":nullable(id()),
            "recoveryClass":{"type":"string","enum":["replayable","reconciliable","boundary"]},
            "invariants":array(json!({"$ref":"#/$defs/CheckpointInvariant"}), MAX_COLLECTION_ITEMS),
            "replayableInputs":array(string(0, MAX_STRING_BYTES), MAX_COLLECTION_ITEMS),
            // Generic rather than `Evidence`/`RecoveryRecord` `$ref`s: those pull the
            // accessibility and form-control subsystems into both `checkpoint_save`
            // and `recovery_status`'s `$defs`.
            "evidence":array(
                json!({"type":"object","required":["kind"],"properties":{"kind":{"type":"string"}}}),
                MAX_EVIDENCE_ITEMS
            ),
            "recoveryHistory":array(
                json!({
                    "type":"object",
                    "required":["recordedAt","decision"],
                    "properties":{
                        "recordedAt":{"type":"string","format":"date-time"},
                        "decision":{"type":"object"}
                    }
                }),
                MAX_COLLECTION_ITEMS
            ),
            // `RecoveryReceipt` also carries a `CommandOutcome`, a `SkillOutcome`,
            // and a `SkillDecision`, none modeled here; kept generic to avoid
            // dragging in a third type subsystem.
            "recoveryReceipts":array(json!({"type":"object"}), MAX_RECOVERY_RECEIPTS),
            "createdAt":{"type":"string","format":"date-time","minLength":20,"maxLength":64}
        }),
        &[
            "schemaVersion",
            "checkpointId",
            "workflowId",
            "attemptId",
            "sessionId",
            "pageId",
            "restartUrl",
            "currentUrl",
            "cursor",
            "boundaryCommandId",
            "recoveryClass",
            "invariants",
            "replayableInputs",
            "evidence",
            "recoveryHistory",
            "recoveryReceipts",
            "createdAt",
        ],
    )
}

/// Must match `types::FormSnapshot`'s wire representation (`FormSnapshotWire`).
fn form_snapshot_schema() -> Value {
    object(
        json!({
            "schemaVersion":{"type":"integer","const":1},
            "pageId":id(),
            "forms":array(json!({"$ref":"#/$defs/FormDescriptor"}), 64),
            "unownedControls":array(json!({"$ref":"#/$defs/FormControl"}), 512),
            "truncated":{"type":"boolean"},
            "pageDerived":{"type":"boolean","const":true},
            // Optional: only present when the closed-page rule replayed this
            // call on the opener after the handle's popup closed. Generic
            // rather than an `Evidence` `$ref`, like `checkpoint_record`'s
            // own evidence field -- that union pulls the accessibility and
            // form-control subsystems into `form_snapshot`'s (and, through
            // the patched `FormSnapshot` def, `workflow_observe`'s) already
            // fat output schema, which blew the `tools/list` connect budget.
            "evidence":array(
                json!({"type":"object","required":["kind"],"properties":{"kind":{"type":"string"}}}),
                MAX_EVIDENCE_ITEMS
            )
        }),
        &[
            "schemaVersion",
            "pageId",
            "forms",
            "unownedControls",
            "truncated",
        ],
    )
}

/// Must match `types::FormDescriptor`. `groups`/`validity` stay generic rather than
/// `FormGroup`/`FormValidity` `$ref`s: `form_snapshot` is the most expensive tool
/// descriptor in the connect budget, and `FormControl` already surfaces the same fields.
fn form_descriptor() -> Value {
    object(
        json!({
            "id":string(1, 128),
            "target":nullable(json!({"$ref":"#/$defs/FormControlTarget"})),
            "accessibleName":nullable(string(0, 2048)),
            "description":nullable(string(0, 2048)),
            "groups":array(json!({"type":"object"}), 128),
            "controls":array(json!({"$ref":"#/$defs/FormControl"}), 512),
            "submitControlIds":array(string(1, 128), 512),
            "resetControlIds":array(string(1, 128), 512),
            "validity":{"type":"object"}
        }),
        &[
            "id",
            "target",
            "accessibleName",
            "description",
            "groups",
            "controls",
            "submitControlIds",
            "resetControlIds",
            "validity",
        ],
    )
}

/// Must match `types::FormControl`. Fields the runtime omits when they carry
/// their default (constraints on an unconstrained control, `label` equal to
/// `accessibleName`, empty `options`, null `placeholder`…) are not required:
/// only the identity and state an agent always needs are.
fn form_control() -> Value {
    object(
        json!({
            "id":string(1, 128),
            "formId":nullable(string(1, 128)),
            "groupId":nullable(string(1, 128)),
            "target":nullable(json!({"$ref":"#/$defs/FormControlTarget"})),
            "controlKind":{"type":"string","enum":[
                "text","email","password","search","number","checkbox","radio","switch",
                "selectOne","selectMultiple","date","time","dateTimeLocal","range","file",
                "contentEditable","combobox","listbox","submit","reset","other"
            ]},
            "accessibleName":nullable(string(0, 2048)),
            "label":nullable(string(0, 2048)),
            "description":nullable(string(0, 2048)),
            "placeholder":nullable(string(0, 2048)),
            "autocomplete":nullable(string(0, 2048)),
            "state":{"$ref":"#/$defs/FormControlState"},
            // Generic rather than `$ref:"#/$defs/FormControlConstraints"`: the
            // 11-field constraint object costs bytes that `controlKind` and
            // `validity`, both kept fully typed, already earn.
            "constraints":{"type":"object"},
            "validity":{"$ref":"#/$defs/FormControlValidity"},
            "options":array(json!({"$ref":"#/$defs/FormOption"}), 512),
            "supportedOperations":array(
                json!({"type":"string","enum":["setText","setChecked","selectOne","selectMany","setFiles","clear","activate","passwordManagerFill"]}),
                7
            )
        }),
        &[
            "id",
            "controlKind",
            "state",
            "validity",
            "supportedOperations",
        ],
    )
}

/// Must match `types::FormValidationIssue`.
fn form_validation_issue() -> Value {
    object(
        json!({
            "controlId":string(1, 128),
            "controlKind":{"type":"string","enum":[
                "text","email","password","search","number","checkbox","radio","switch",
                "selectOne","selectMultiple","date","time","dateTimeLocal","range","file",
                "contentEditable","combobox","listbox","submit","reset","other"
            ]},
            "accessibleName":nullable(string(0, 2048)),
            "target":nullable(json!({"$ref":"#/$defs/FormControlTarget"})),
            "validity":{"$ref":"#/$defs/FormControlValidity"}
        }),
        &[
            "controlId",
            "controlKind",
            "accessibleName",
            "target",
            "validity",
        ],
    )
}

/// Must match `types::FormControlTarget`. `framePath`/`shadowPath` (arrays of
/// `SemanticTargetSegment`) stay generic rather than a `$ref`: rarely populated, and the
/// same three scalar fields as `role`/`accessibleName`/`ordinal` here.
/// Must match `types::FormControlTarget`. Only `role`/`accessibleName` are
/// required: an a11y snapshot's `target` passes verbatim, with ordinal and
/// the frame/shadow hops defaulting to empty. `framePath`/`shadowPath`
/// (arrays of `SemanticTargetSegment`) stay generic rather than a `$ref`:
/// rarely populated, and the same three scalar fields as here.
fn form_control_target() -> Value {
    object(
        json!({
            "attributes":{"type":"object","maxProperties":32,"propertyNames":string(1,128),"additionalProperties":string(0,2048)},
            "role":string(0, 128),
            "accessibleName":string(0, MAX_STRING_BYTES),
            "ordinal":nullable(json!({"type":"integer","minimum":0})),
            "framePath":array(json!({"type":"object"}), 8),
            "shadowPath":array(json!({"type":"object"}), 8)
        }),
        &["role", "accessibleName"],
    )
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;
    use crate::catalog::{
        required_capabilities, required_operation, tool_annotations, tool_description, tool_title,
        WORKFLOW_OBSERVE_OPERATION, WORKFLOW_OBSERVE_REQUIRED_CAPABILITIES,
        WORKFLOW_START_OPERATION, WORKFLOW_START_REQUIRED_CAPABILITIES,
    };
    use crate::workflow_handles::WORKFLOW_SCOPE_TOOLS;

    #[test]
    fn click_modifier_schema_rejects_duplicates() {
        let violation = validate_tool_arguments(
            "click",
            &json!({
                "sessionId": "10000000-0000-4000-8000-000000000001",
                "pageId": "10000000-0000-4000-8000-000000000002",
                "selector": "#range-end",
                "modifiers": ["shift", "shift"]
            }),
        )
        .expect_err("duplicate modifiers must fail schema validation");
        assert_eq!(violation.pointer, "/modifiers");
        assert_eq!(violation.constraint, "uniqueItems");
    }

    #[test]
    fn intent_extract_fields_do_not_require_a_value_kind() {
        validate_tool_arguments(
            "intent_extract",
            &json!({
                "sessionId": "10000000-0000-4000-8000-000000000001",
                "pageId": "10000000-0000-4000-8000-000000000002",
                "purpose": "read the saved status",
                "fields": [{
                    "name": "status",
                    "purpose": "saved confirmation text"
                }]
            }),
        )
        .expect("extract fields default to text when value is omitted");
    }

    #[test]
    fn intent_follow_accepts_expected_state_alias() {
        let scope = json!({
            "sessionId": "10000000-0000-4000-8000-000000000001",
            "pageId": "10000000-0000-4000-8000-000000000002",
            "purpose": "generate the report"
        });
        let wait = json!({
            "condition": {"kind":"url","matcher":{"kind":"contains","value":"/reports"}},
            "timeoutMs": 30_000
        });
        let mut aliased = scope.clone();
        aliased["expectedState"] = wait.clone();
        validate_tool_arguments("intent_follow", &aliased)
            .expect("expectedState is accepted for action verification");
        let properties = &tool_schema("intent_follow")["properties"];
        let waits = crate::argument_contracts::follow_wait_properties();
        for (field, schema) in waits.as_object().expect("wait properties") {
            assert_eq!(&properties[field], schema, "{field}");
        }
        assert!(properties["evidenceDetail"].is_object());
    }

    #[test]
    fn follow_wire_command_reads_the_contract() {
        let follow = intent_input(&definitions(), "follow");
        assert_eq!(
            &follow["properties"][crate::argument_contracts::EXPECTED_DESTINATION],
            &crate::argument_contracts::follow_wait_property()
        );
        let required: Vec<&str> = follow["required"]
            .as_array()
            .unwrap()
            .iter()
            .map(|field| field.as_str().unwrap())
            .collect();
        assert_eq!(required, crate::argument_contracts::FOLLOW_WIRE_REQUIRED);
    }

    #[test]
    fn credential_fill_sites_reference_the_contract() {
        let defs = definitions();
        let canonical = crate::argument_contracts::credential_fill_schema(string(
            crate::argument_contracts::CREDENTIAL_NAME_MIN,
            crate::argument_contracts::CREDENTIAL_NAME_MAX,
        ));
        assert_eq!(defs["CredentialFill"], canonical);
        let reference = crate::argument_contracts::credential_fill_ref();
        assert_eq!(credential_branch(&defs["ControlActionKind"]), &reference);
        assert_eq!(credential_branch(&defs["FillValue"]), &reference);
        let input = control_action_input(&defs);
        assert_eq!(
            credential_branch(&input["properties"]["action"]),
            &reference
        );
        assert_credential_shapes(&defs, &canonical);
    }

    fn intent_input(defs: &Value, kind: &str) -> Value {
        command_input(defs, "IntentCommand", kind)
    }

    fn control_action_input(defs: &Value) -> Value {
        command_input(defs, "PrimitiveCommand", "controlAction")
    }

    fn command_input(defs: &Value, union: &str, kind: &str) -> Value {
        defs[union]["oneOf"]
            .as_array()
            .unwrap()
            .iter()
            .find(|variant| variant["properties"]["kind"]["const"] == kind)
            .unwrap_or_else(|| panic!("{union} missing {kind}"))["properties"]["input"]
            .clone()
    }

    fn credential_branch(schema: &Value) -> &Value {
        schema["oneOf"]
            .as_array()
            .expect("credential union")
            .iter()
            .find(|branch| {
                branch["$ref"] == crate::argument_contracts::CREDENTIAL_FILL_REF
                    || branch["properties"]["kind"]["const"]
                        == crate::argument_contracts::CREDENTIAL_KIND
            })
            .expect("credential branch")
    }

    fn assert_credential_shapes(value: &Value, canonical: &Value) {
        if value["properties"]["kind"]["const"] == crate::argument_contracts::CREDENTIAL_KIND {
            assert_eq!(value, canonical, "inlined credential shape drifted");
        }
        match value {
            Value::Object(fields) => {
                for field in fields.values() {
                    assert_credential_shapes(field, canonical);
                }
            }
            Value::Array(items) => {
                for item in items {
                    assert_credential_shapes(item, canonical);
                }
            }
            _ => {}
        }
    }

    #[test]
    fn explore_loop_descriptions_name_the_workflow_handle() {
        for name in ["click", "intent_complete_form", "intent_submit_and_verify"] {
            let description = tool_description(name);
            assert!(
                description.contains("workflowHandle"),
                "{name} must name the handle-only path: {description}"
            );
        }
    }

    #[test]
    fn advertised_click_example_uses_a_workflow_handle() {
        let example = &advertised_tool_schema("click")["examples"][0];
        assert_eq!(
            example["workflowHandle"],
            "wf_0123456789abcdef0123456789abcdef"
        );
        assert!(example.get("sessionId").is_none());
        assert!(example.get("pageId").is_none());
    }

    #[test]
    fn advertised_challenge_intents_accept_a_workflow_handle() {
        for name in ["intent_detect_challenge", "intent_solve_challenge"] {
            let schema = advertised_tool_schema(name);
            assert_eq!(schema["if"]["required"], json!(["workflowHandle"]));
            assert_eq!(
                schema["then"]["properties"]["sessionId"],
                Value::Bool(false)
            );
        }
    }

    fn accepts(schema: &Value, instance: &Value) -> bool {
        jsonschema::validator_for(schema)
            .expect("schema compiles")
            .is_valid(instance)
    }

    #[test]
    fn hints_take_any_accessible_name_a_target_can_carry() {
        let limit = definitions()["ControlTarget"]["properties"]["accessibleName"]["maxLength"]
            .as_u64()
            .expect("target name limit") as usize;
        let hints = json!({"role":"checkbox","accessibleName":"n".repeat(limit)});
        let scope = json!({
            "sessionId":"10000000-0000-4000-8000-000000000001",
            "pageId":"10000000-0000-4000-8000-000000000002"
        });
        let mut form = json!({
            "sessionId":scope["sessionId"],
            "pageId":scope["pageId"],
            "purpose":"answer the consent question",
            "fields":[{"name":"consent","purpose":"consent","value":{"kind":"setChecked","checked":true},"hints":hints}]
        });
        validate_tool_arguments("intent_complete_form", &form).expect("form hints validate");
        form["fields"][0]["revealedBy"] = form["fields"][0]["hints"].clone();
        validate_tool_arguments("intent_complete_form", &form).expect("revealedBy validates");
        let fill = json!({
            "sessionId":scope["sessionId"],
            "pageId":scope["pageId"],
            "purpose":"consent",
            "value":{"kind":"setChecked","checked":true},
            "hints":form["fields"][0]["hints"].clone()
        });
        validate_tool_arguments("intent_fill", &fill).expect("fill hints validate");
        form["fields"][0]["hints"]["accessibleName"] = json!("n".repeat(limit + 1));
        let violation = validate_tool_arguments("intent_complete_form", &form)
            .expect_err("a name past the target limit is rejected");
        assert_eq!(violation.pointer, "/fields/0/hints/accessibleName");
    }

    #[test]
    fn advertised_action_guidance_names_required_nested_fields() {
        let handle = json!({"workflowHandle":"wf_0123456789abcdef0123456789abcdef"});
        let mut action = handle.clone();
        action["target"] = json!({"role":"combobox","accessibleName":"Priority"});
        action["action"] = json!({"kind":"selectOne","value":"high"});
        let schema = advertised_tool_schema("control_action");
        assert!(accepts(&schema, &action));
        assert!(schema["properties"]["action"]["description"]
            .as_str()
            .unwrap()
            .contains("kind:selectOne,value:string"));
        action["action"] = json!({"kind":"selectOne"});
        action.as_object_mut().unwrap().remove("workflowHandle");
        action["sessionId"] = json!("10000000-0000-4000-8000-000000000001");
        action["pageId"] = json!("10000000-0000-4000-8000-000000000002");
        assert!(validate_tool_arguments("control_action", &action).is_err());

        let mut follow = handle;
        follow["purpose"] = json!("Generate report");
        let schema = advertised_tool_schema("intent_follow");
        assert_eq!(
            schema["not"],
            crate::argument_contracts::follow_exactly_one_not()
        );
        assert_eq!(
            schema["properties"]["expectedState"]["description"],
            json!(crate::argument_contracts::FOLLOW_WAIT_DESCRIPTION)
        );
        assert_eq!(
            schema["properties"]["expectedDestination"]["description"],
            json!(crate::argument_contracts::FOLLOW_WAIT_DESCRIPTION)
        );
        assert!(
            !accepts(&schema, &follow),
            "follow needs a verification condition"
        );
        follow["expectedState"] = json!({"condition":{"kind":"text","target":{"role":"status"},"matcher":{"kind":"contains","value":"Ready"}},"timeoutMs":10000});
        assert!(accepts(&schema, &follow));
        follow["expectedDestination"] = follow["expectedState"].clone();
        assert!(
            !accepts(&schema, &follow),
            "follow accepts exactly one verification condition"
        );
        follow
            .as_object_mut()
            .unwrap()
            .remove("expectedDestination");
        follow["expectedState"]["condition"]
            .as_object_mut()
            .unwrap()
            .remove("target");
        let mut explicit = follow.clone();
        explicit.as_object_mut().unwrap().remove("workflowHandle");
        explicit["sessionId"] = json!("10000000-0000-4000-8000-000000000001");
        explicit["pageId"] = json!("10000000-0000-4000-8000-000000000002");
        explicit["workflowId"] = json!("10000000-0000-4000-8000-000000000003");
        assert!(validate_tool_arguments("intent_follow", &explicit).is_err());
        follow["expectedState"]
            .as_object_mut()
            .unwrap()
            .remove("timeoutMs");
        assert!(
            !accepts(&schema, &follow),
            "wait wrappers require a timeout"
        );
    }

    #[test]
    fn wait_enum_guidance_matches_the_dispatch_contract() {
        let schema = advertised_wait_condition();
        let description = schema["description"].as_str().unwrap();
        let encoded = description
            .split_once("Enum values: ")
            .unwrap()
            .1
            .split_once("; matcher=")
            .unwrap()
            .0;
        let enums: Value = serde_json::from_str(encoded).unwrap();
        assert_eq!(
            enums["document.ready"],
            json!(["commit", "domContentLoaded", "interactive", "networkIdle"])
        );
        for ready in enums["document.ready"].as_array().unwrap() {
            let input = json!({
                "sessionId":"10000000-0000-4000-8000-000000000001",
                "pageId":"10000000-0000-4000-8000-000000000002",
                "condition":{"kind":"document","ready":ready},"timeoutMs":1000
            });
            validate_tool_arguments("wait_for", &input).unwrap();
        }
    }

    #[test]
    fn wait_enum_repair_exposes_allowed_values_without_the_supplied_value() {
        let root = json!({"$defs":definitions()});
        for ready in [json!(true), json!("private-invalid-value")] {
            let repair = union_repair_at(
                &root,
                &root["$defs"]["WaitCondition"],
                &json!({"kind":"document","ready":ready}),
                false,
            )
            .unwrap();
            for value in ["commit", "domContentLoaded", "interactive", "networkIdle"] {
                assert!(repair.hint.contains(value), "{}", repair.hint);
            }
            assert!(!repair.hint.contains("private-invalid-value"));
        }
    }

    #[test]
    fn follow_parameter_examples_match_the_dispatch_contract() {
        let advertised = advertised_tool_schema("intent_follow");
        for parameter in ["expectedState", "expectedDestination"] {
            let description = advertised["properties"][parameter]["description"]
                .as_str()
                .unwrap();
            let (_, example) = description.split_once("Example: ").unwrap();
            let wait: Value =
                serde_json::from_str(example).expect("description contains a JSON example");
            let input = json!({
                "sessionId":"10000000-0000-4000-8000-000000000001",
                "pageId":"10000000-0000-4000-8000-000000000002",
                "workflowId":"10000000-0000-4000-8000-000000000003",
                "purpose":"Generate report", parameter:wait
            });
            assert!(accepts(&advertised, &input));
            validate_tool_arguments("intent_follow", &input).unwrap();
        }
    }

    #[test]
    fn advertised_inputs_keep_object_fields_visible_to_type_renderers() {
        for name in crate::toolset::EVERY_TOOL {
            let schema = advertised_tool_schema(name);
            assert_eq!(schema["type"], "object", "{name}");
            for union in ["oneOf", "anyOf", "allOf"] {
                assert!(
                    schema.get(union).is_none(),
                    "{name}: a root {union} can hide sibling properties from type renderers"
                );
            }
        }
    }

    #[test]
    fn conditional_scope_and_locator_validation_matches_json_schema() {
        let schema = advertised_tool_schema("type_text");
        let mut input = json!({"workflowHandle":"wf_0123456789abcdef0123456789abcdef","value":"hello","target":{"role":"textbox"}});
        for _ in 0..4 {
            assert_eq!(
                validate(&schema, &schema, &input).is_ok(),
                accepts(&schema, &input),
                "{input}"
            );
            if input.get("target").is_some() {
                input.as_object_mut().unwrap().remove("target");
            } else if input.get("selector").is_none() {
                input["selector"] = json!("#name");
            } else {
                input["sessionId"] = json!("10000000-0000-4000-8000-000000000001");
            }
        }
    }

    #[test]
    fn locator_tools_require_a_selector_or_non_null_target() {
        for name in [
            "click",
            "type_text",
            "upload_files",
            "click_and_wait_for_popup",
            "click_and_wait_for_download",
        ] {
            let mut input = json!({
                "sessionId":"10000000-0000-4000-8000-000000000001",
                "pageId":"10000000-0000-4000-8000-000000000002"
            });
            if name == "type_text" {
                input["value"] = json!("hello");
            }
            if name == "upload_files" {
                input["paths"] = json!(["/uploads/example.txt"]);
            }
            assert!(
                validate_tool_arguments(name, &input).is_err(),
                "{name} must reject a missing locator"
            );
            input["target"] = Value::Null;
            assert!(
                validate_tool_arguments(name, &input).is_err(),
                "{name} must reject a null target without a selector"
            );
            input["target"] = json!({"role":"button","accessibleName":"Continue"});
            validate_tool_arguments(name, &input).expect("semantic targets remain supported");
            input.as_object_mut().unwrap().remove("target");
            input["selector"] = json!("#continue");
            validate_tool_arguments(name, &input).expect("CSS selectors remain supported");
            input.as_object_mut().unwrap().remove("sessionId");
            input.as_object_mut().unwrap().remove("pageId");
            input["workflowHandle"] = json!("wf_0123456789abcdef0123456789abcdef");
            let advertised = advertised_tool_schema(name);
            assert!(
                accepts(&advertised, &input),
                "{name} must advertise selector calls"
            );
            input.as_object_mut().unwrap().remove("selector");
            assert!(
                !accepts(&advertised, &input),
                "{name} must advertise its locator requirement"
            );
        }
    }

    #[test]
    fn compaction_folds_only_nullables_that_cannot_match_null_themselves() {
        let mut schema = json!({
            "type":"object",
            "properties":{
                "text":{"oneOf":[{"type":"string","maxLength":3},{"type":"null"}]},
                "nullFirst":{"oneOf":[{"type":"null"},{"type":"integer","minimum":1}]},
                "choice":{"oneOf":[{"type":"string","enum":["a"]},{"type":"null"}]},
                "pinned":{"oneOf":[{"type":"string","const":"a"},{"type":"null"}]},
                "described":{"oneOf":[{"type":"string"},{"type":"null"}],"description":"kept"}
            },
            "examples":[{"text":{"oneOf":[{"type":"string"},{"type":"null"}]}}]
        });
        let original = schema.clone();
        compact_advertised_schema(&mut schema);
        let properties = &schema["properties"];
        assert_eq!(
            properties["text"],
            json!({"type":["string","null"],"maxLength":3})
        );
        assert_eq!(
            properties["nullFirst"],
            json!({"type":["integer","null"],"minimum":1})
        );
        assert_eq!(
            properties["choice"],
            json!({"oneOf":[{"enum":["a"]},{"type":"null"}]})
        );
        assert_eq!(properties["pinned"], original["properties"]["pinned"]);
        assert_eq!(properties["described"], original["properties"]["described"]);
        assert_eq!(schema["examples"], original["examples"]);
        for instance in [
            json!({"text":null,"nullFirst":null}),
            json!({"text":"abc","nullFirst":1}),
            json!({"text":"abcd"}),
            json!({"text":1}),
            json!({"nullFirst":0}),
            json!({"choice":null}),
            json!({"choice":"b"}),
            json!({"pinned":"b"}),
        ] {
            assert_eq!(
                accepts(&schema, &instance),
                accepts(&original, &instance),
                "{instance}"
            );
        }
    }

    #[test]
    fn compaction_removes_only_redundant_string_enum_types() {
        let mut schema = json!({
            "type":"object",
            "properties":{
                "choice":{"type":"string","enum":["a","long"],"maxLength":3},
                "mixed":{"type":"string","enum":["a",1]},
                "empty":{"type":"string","enum":[]}
            },
            "examples":[{"type":"string","enum":["a"]}],
            "default":{"type":"string","enum":["a"]}
        });
        let original = schema.clone();
        compact_advertised_node(&mut schema);
        assert_eq!(
            schema["properties"]["choice"],
            json!({"enum":["a","long"],"maxLength":3})
        );
        assert_eq!(
            schema["properties"]["mixed"],
            original["properties"]["mixed"]
        );
        assert_eq!(
            schema["properties"]["empty"],
            original["properties"]["empty"]
        );
        for key in ["examples", "default"] {
            assert_eq!(schema[key], original[key]);
        }
        let mut instance_data =
            json!({"const":{"type":"string","enum":["a"]},"enum":[{"type":"string","enum":["a"]}]});
        let original_data = instance_data.clone();
        compact_advertised_node(&mut instance_data);
        assert_eq!(instance_data, original_data);
        for instance in [
            json!({}),
            json!({"choice":"a"}),
            json!({"choice":"b"}),
            json!({"choice":"long"}),
            json!({"choice":1}),
            json!({"mixed":1}),
            json!({"mixed":"a"}),
        ] {
            assert_eq!(
                accepts(&schema, &instance),
                accepts(&original, &instance),
                "{instance}"
            );
        }
    }

    #[test]
    fn compaction_inlines_small_shared_aliases_without_changing_validation() {
        let mut schema = json!({
            "type":"object",
            "properties":{
                "first":{"$ref":"#/$defs/Id"},
                "second":{"$ref":"#/$defs/Id"},
                "largeA":{"$ref":"#/$defs/Large"},
                "largeB":{"$ref":"#/$defs/Large"},
                "described":{"$ref":"#/$defs/Described","description":"Keep this guidance"},
                "optional":{"type":"object","properties":{"value":{"type":"boolean"}},"required":[]}
            },
            "required":["first"],
            "additionalProperties":false,
            "$defs":{
                "Id":{"type":"string"},
                "Described":{"type":"boolean"},
                "Large":{"type":"object","properties":{"value":{"type":"string","maxLength":128}},"required":["value"],"additionalProperties":false}
            },
            "examples":[{"required":[],"first":{"$ref":"#/$defs/Id"}}],
            "default":{"required":[]}
        });
        let original = schema.clone();
        compact_advertised_schema(&mut schema);
        assert_eq!(schema["properties"]["first"], json!({"type":"string"}));
        assert_eq!(schema["properties"]["second"], json!({"type":"string"}));
        assert!(schema["$defs"].get("Id").is_none());
        assert_eq!(schema["$defs"]["Large"], original["$defs"]["Large"]);
        assert_eq!(
            schema["properties"]["described"],
            original["properties"]["described"]
        );
        assert_eq!(schema["properties"]["optional"]["required"], json!([]));
        assert_eq!(schema["required"], original["required"]);
        assert_eq!(schema["examples"], original["examples"]);
        assert_eq!(schema["default"], original["default"]);
        assert!(schema.to_string().len() < original.to_string().len());
        for instance in [
            json!({"first":"a","second":"b","largeA":{"value":"ok"}}),
            json!({"first":"a","optional":{}}),
            json!({"first":"a","described":false}),
            json!({}),
            json!({"first":null}),
            json!({"first":1}),
            json!({"first":"a","second":false}),
            json!({"first":"a","extra":true}),
            json!({"first":"a","optional":{"value":1}}),
            json!({"first":"a","largeB":{"value":"x".repeat(129)}}),
            json!({"first":"a","described":"wrong"}),
        ] {
            assert_eq!(
                accepts(&schema, &instance),
                accepts(&original, &instance),
                "{instance}"
            );
            assert_eq!(
                validate(&schema, &schema, &instance).is_ok(),
                accepts(&original, &instance),
                "{instance}"
            );
        }
    }

    #[test]
    fn compaction_preserves_definitions_with_schema_identity() {
        for keyword in [
            "$id",
            "$anchor",
            "$dynamicAnchor",
            "$dynamicRef",
            "$recursiveAnchor",
            "$recursiveRef",
        ] {
            let mut schema = json!({
                "properties":{
                    "first":{"$ref":"#/$defs/LongSharedDefinitionName"},
                    "second":{"$ref":"#/$defs/LongSharedDefinitionName"},
                    "single":{"$ref":"#/$defs/Single"}
                },
                "$defs":{
                    "LongSharedDefinitionName":{keyword:"x"},
                    "Single":{"type":"object","properties":{"nested":{keyword:"x"}}}
                }
            });
            let original = schema.clone();
            compact_advertised_schema(&mut schema);
            assert_eq!(schema, original, "preserve {keyword} scope");
        }
    }

    #[test]
    fn compaction_preserves_reference_siblings_and_recursive_definitions() {
        let mut schema = json!({
            "$schema":"https://json-schema.org/draft/2020-12/schema",
            "type":"object",
            "properties":{
                "once":{"$ref":"#/$defs/Once"},
                "twiceA":{"$ref":"#/$defs/Twice"},
                "twiceB":{"$ref":"#/$defs/Twice"},
                "described":{"$ref":"#/$defs/Described","description":"sibling"},
                "tree":{"$ref":"#/$defs/Tree"},
                "maybe":{"oneOf":[{"$ref":"#/$defs/Maybe"},{"type":"null"}]}
            },
            "$defs":{
                "Once":{"type":"string","maxLength":2},
                "Twice":{"type":"integer"},
                "Described":{"type":"boolean"},
                "Tree":{"type":"object","properties":{"child":{"$ref":"#/$defs/Tree"}}},
                "Maybe":{"type":"object","properties":{"id":{"type":"string"}},"required":["id"]}
            }
        });
        let original = schema.clone();
        compact_advertised_schema(&mut schema);
        assert!(schema.get("$schema").is_none());
        assert_eq!(
            schema["properties"]["once"],
            json!({"type":"string","maxLength":2})
        );
        assert_eq!(
            schema["properties"]["maybe"],
            json!({"type":["object","null"],"properties":{"id":{"type":"string"}},"required":["id"]})
        );
        let defs = schema["$defs"]
            .as_object()
            .expect("shared definitions stay");
        assert_eq!(
            defs.keys()
                .map(String::as_str)
                .collect::<std::collections::BTreeSet<_>>(),
            std::collections::BTreeSet::from(["Described", "Tree"])
        );
        for property in ["twiceA", "twiceB"] {
            assert_eq!(schema["properties"][property], json!({"type":"integer"}));
        }
        for instance in [
            json!({"once":"ab","twiceA":1,"maybe":null}),
            json!({"once":"abc"}),
            json!({"maybe":{}}),
            json!({"maybe":{"id":"x"}}),
            json!({"tree":{"child":{"child":{}}}}),
            json!({"tree":{"child":1}}),
            json!({"described":"no"}),
        ] {
            assert_eq!(
                accepts(&schema, &instance),
                accepts(&original, &instance),
                "{instance}"
            );
        }
    }

    #[test]
    fn advertised_post_state_tools_collapse_to_the_opaque_form_but_wire_schema_keeps_post_state() {
        // Correction pass: the explore catalog has zero byte headroom, so
        // `tools/list` cannot name `postState` for these tools --
        // they fall through to the same opaque collapse as every other
        // command-outcome tool.
        for name in [
            "click",
            "click_and_wait_for_popup",
            "navigate",
            "intent_follow",
            "intent_submit_and_verify",
            "intent_complete_form",
        ] {
            assert_eq!(
                advertised_tool_output_schema(name),
                json!({"type": "object"}),
                "{name}'s advertised output schema must stay opaque"
            );
            assert_eq!(
                tool_output_schema(name)["properties"]["postState"],
                workflow_observe_result_schema(),
                "{name}'s wire output schema must still fully specify postState"
            );
        }
    }

    #[test]
    fn workflow_contract_schemas_bound_inputs_and_define_object_outputs() {
        let start = tool_schema("workflow_start");
        assert_eq!(start["required"], json!([]));
        assert_eq!(start["properties"]["url"]["maxLength"], MAX_URL_BYTES);

        let observe = tool_schema("workflow_observe");
        assert_eq!(observe["required"], json!(["sessionId", "pageId"]));
        assert_eq!(observe["properties"]["goal"]["maxLength"], 1024);
        assert_eq!(observe["properties"]["maxNodes"]["maximum"], 2048);
        assert_eq!(observe["properties"]["maxControls"]["maximum"], 512);

        for name in ["workflow_start", "workflow_observe"] {
            assert!(tool_title(name) != "Untitled tool", "{name}");
            assert_ne!(tool_description(name), "Runtime operation.", "{name}");
            assert!(tool_annotations(name).is_object(), "{name}");
            assert!(tool_schema(name).is_object(), "{name}");
            assert_eq!(tool_output_schema(name)["type"], "object", "{name}");
            jsonschema::validator_for(&tool_schema(name)).expect("input schema compiles");
            jsonschema::validator_for(&tool_output_schema(name)).expect("output schema compiles");
        }
        assert_eq!(
            required_capabilities("workflow_start"),
            Some(WORKFLOW_START_REQUIRED_CAPABILITIES)
        );
        assert_eq!(
            required_operation("workflow_start"),
            Some(WORKFLOW_START_OPERATION)
        );
        assert_eq!(
            required_capabilities("workflow_observe"),
            Some(WORKFLOW_OBSERVE_REQUIRED_CAPABILITIES)
        );
        assert_eq!(
            required_operation("workflow_observe"),
            Some(WORKFLOW_OBSERVE_OPERATION)
        );

        assert_eq!(
            tool_annotations("workflow_start"),
            json!({
                "readOnlyHint":false,
                "destructiveHint":false,
                "openWorldHint":true,
            })
        );
        assert_eq!(
            tool_annotations("workflow_observe"),
            json!({
                "readOnlyHint":true,
                "openWorldHint":false,
            })
        );
        // FormSnapshot has one use, so the advertisement inlines it into the
        // nullable `formSnapshot` property.
        let advertised_observe = advertised_tool_output_schema("workflow_observe");
        let form_snapshot = &advertised_observe["properties"]["formSnapshot"];
        assert_eq!(form_snapshot["type"], json!(["object", "null"]));
        assert_eq!(
            form_snapshot["properties"]["forms"]["items"],
            json!({"type":"object"}),
        );
        assert_eq!(
            WORKFLOW_START_REQUIRED_CAPABILITIES,
            [
                types::Capability::SessionRead,
                types::Capability::SessionWrite,
                types::Capability::PageWrite,
            ]
        );
        assert_eq!(
            WORKFLOW_START_OPERATION,
            types::InterfaceOperation::CreateSession
        );
        assert_eq!(
            WORKFLOW_OBSERVE_REQUIRED_CAPABILITIES,
            [types::Capability::BrowserMutate]
        );
        assert_eq!(
            WORKFLOW_OBSERVE_OPERATION,
            types::InterfaceOperation::SubmitCommand
        );
    }

    #[test]
    fn workflow_observe_goal_uses_unicode_scalar_advertising_semantics() {
        let advertised = advertised_tool_schema("workflow_observe");
        let validator = jsonschema::validator_for(&advertised).expect("valid advertised schema");
        let accepted = json!({
            "workflowHandle":"wf_0123456789abcdef0123456789abcdef",
            "goal":"é".repeat(MAX_WORKFLOW_GOAL_SCALARS)
        });
        let rejected = json!({
            "workflowHandle":"wf_0123456789abcdef0123456789abcdef",
            "goal":"é".repeat(MAX_WORKFLOW_GOAL_SCALARS + 1)
        });
        assert!(validator.is_valid(&accepted));
        assert!(!validator.is_valid(&rejected));
        // Validation (`validate_tool_arguments`) sees post-normalization
        // arguments: the handle has been replaced by its binding ids, so the
        // handle-bearing call validates against the advertised scope constraints while
        // the normalized ids validate against the internal schema.
        assert!(validate_tool_arguments("workflow_observe", &accepted).is_err());
        // The explicit-id branch accepts the normalized shape too.
        let ids = json!({
            "sessionId":"00000000-0000-0000-0000-000000000001",
            "pageId":"00000000-0000-0000-0000-000000000002",
            "workflowId":"00000000-0000-0000-0000-000000000003",
            "goal":"é".repeat(MAX_WORKFLOW_GOAL_SCALARS)
        });
        assert!(validator.is_valid(&ids));
        assert!(validate_tool_arguments("workflow_observe", &ids).is_ok());
    }

    #[test]
    fn workflow_scope_allowlist_is_sorted_and_exactly_matches_advertised_handle_schemas() {
        let expected = WORKFLOW_SCOPE_TOOLS
            .iter()
            .map(|(name, _)| *name)
            .collect::<Vec<_>>();
        assert!(expected.windows(2).all(|pair| pair[0] < pair[1]));
        assert_eq!(
            expected.len(),
            expected.iter().collect::<BTreeSet<_>>().len()
        );

        let observed = crate::toolset::EVERY_TOOL
            .iter()
            .filter(|name| {
                let schema = advertised_tool_schema(name);
                schema["if"]["required"] == json!(["workflowHandle"])
                    && schema["then"]["properties"]["sessionId"] == Value::Bool(false)
                    && schema["then"]["properties"]["pageId"] == Value::Bool(false)
            })
            .copied()
            .collect::<BTreeSet<_>>();
        assert_eq!(
            observed.into_iter().collect::<Vec<_>>(),
            expected,
            "workflowHandle advertising must exactly match the normalization table"
        );
    }

    #[test]
    fn workflow_scope_branches_declare_business_properties_once_at_the_parent() {
        // Relation checks must leave the complete object visible to clients.
        for (name, business_property) in [
            ("navigate", "url"),
            ("intent_fill", "value"),
            ("wait_for", "condition"),
        ] {
            let schema = advertised_tool_schema(name);
            assert!(
                schema["properties"][business_property].is_object(),
                "{name} declares {business_property} at the parent"
            );
            assert!(
                schema["required"]
                    .as_array()
                    .expect("required array")
                    .contains(&json!(business_property)),
                "{name} keeps {business_property} required at the parent"
            );
            for branch in [&schema["then"], &schema["else"]] {
                assert!(
                    branch["properties"].get(business_property).is_none(),
                    "{name} branch restates {business_property}, duplicating the parent schema"
                );
            }
        }
    }

    #[test]
    fn session_creation_policy_visibility_is_shared_by_deferred_workflow_start() {
        let unprivileged = types::CapabilitySet::new([]);
        let privileged = types::CapabilitySet::new([
            types::Capability::BrowserFingerprint,
            types::Capability::BrowserHumanize,
        ]);
        for name in ["session_create", "workflow_start"] {
            let hidden = advertised_tool_schema_for_capabilities(name, &unprivileged);
            let hidden = &hidden["properties"]["executionPolicy"]["properties"];
            assert!(hidden.get("fingerprint").is_none(), "{name}");
            assert!(hidden.get("humanize").is_none(), "{name}");

            let shown = advertised_tool_schema_for_capabilities(name, &privileged);
            let shown = &shown["properties"]["executionPolicy"]["properties"];
            assert!(shown.get("fingerprint").is_some(), "{name}");
            assert!(shown.get("humanize").is_some(), "{name}");
        }
    }

    #[test]
    fn zigzagzig_visibility_requires_both_browser_capabilities() {
        let fingerprint_only = types::CapabilitySet::new([types::Capability::BrowserFingerprint]);
        let humanize_only = types::CapabilitySet::new([types::Capability::BrowserHumanize]);
        let both = types::CapabilitySet::new([
            types::Capability::BrowserFingerprint,
            types::Capability::BrowserHumanize,
        ]);
        for name in ["session_create", "workflow_start"] {
            for capabilities in [&fingerprint_only, &humanize_only] {
                let schema = advertised_tool_schema_for_capabilities(name, capabilities);
                assert!(
                    schema["properties"].get("zigzagzig").is_none(),
                    "{name} hides godmode from a principal missing one capability"
                );
            }
            let schema = advertised_tool_schema_for_capabilities(name, &both);
            assert!(
                schema["properties"].get("zigzagzig").is_some(),
                "{name} shows godmode to a principal holding both capabilities"
            );
        }
    }

    #[test]
    fn union_without_kind_discriminator_gets_no_union_repair() {
        let root = json!({"$defs":{}});
        let node = json!({"oneOf":[{"type":"string"},{"type":"integer"}]});
        assert_eq!(union_repair_at(&root, &node, &json!(true), false), None);
        let node = json!({"oneOf":[
            discriminated_object("kind", "a", json!({}), &[]),
            {"type":"string"}
        ]});
        assert_eq!(union_repair_at(&root, &node, &json!({}), false), None);
    }

    #[test]
    fn union_repair_names_kinds_in_schema_order_and_bounds_the_hint() {
        let variants: Vec<Value> = (0..60)
            .map(|index| discriminated_object("kind", &format!("variant{index}"), json!({}), &[]))
            .collect();
        let root = json!({"$defs":{}});
        let node = json!({"oneOf":variants});
        let repair = union_repair_at(&root, &node, &json!({"kind":"nope"}), false)
            .expect("discriminated union");
        assert_eq!(repair.allowed_kinds.len(), 60);
        assert_eq!(repair.allowed_kinds[0], "variant0");
        assert!(repair.hint.len() <= MAX_UNION_HINT_BYTES, "{}", repair.hint);
        assert!(repair.hint.contains(" more)"), "{}", repair.hint);
    }
}

/// Must match `types::FormControlState`'s `tag = "kind"` serde output.
fn form_control_state_variants() -> Vec<Value> {
    vec![
        tagged_fields("empty", json!({}), &[]),
        tagged_fields(
            "text",
            json!({"value":string(0, MAX_STRING_BYTES)}),
            &["value"],
        ),
        tagged_fields(
            "redacted",
            json!({"present":{"type":"boolean"}}),
            &["present"],
        ),
        tagged_fields(
            "checked",
            json!({"checked":{"type":"boolean"}}),
            &["checked"],
        ),
        tagged_fields(
            "selection",
            json!({"values":array(string(0, MAX_STRING_BYTES), 512)}),
            &["values"],
        ),
        tagged_fields(
            "files",
            json!({"count":{"type":"integer","minimum":0}}),
            &["count"],
        ),
    ]
}

/// Must match `types::FormControlValidity`.
fn form_control_validity() -> Value {
    object(
        json!({
            "willValidate":{"type":"boolean"},
            "valid":{"type":"boolean"},
            "flags":array(json!({"type":"string","enum":[
                "valueMissing","typeMismatch","patternMismatch","tooLong","tooShort",
                "rangeUnderflow","rangeOverflow","stepMismatch","badInput","customError"
            ]}), 10),
            "message":nullable(string(0, 1024)),
            "describedBy":array(string(0, MAX_STRING_BYTES), 512)
        }),
        &["valid"],
    )
}

/// Must match `types::FormOption`.
fn form_option() -> Value {
    object(
        json!({
            "value":string(0, MAX_STRING_BYTES),
            "label":string(0, MAX_STRING_BYTES),
            "disabled":{"type":"boolean"},
            "selected":{"type":"boolean"},
            "groupLabel":nullable(string(0, MAX_STRING_BYTES))
        }),
        &["value", "label"],
    )
}

fn object(properties: Value, required: &[&str]) -> Value {
    json!({"type":"object","properties":properties,"required":required,"additionalProperties":false})
}

fn tagged_input(kind: &str, input: Value) -> Value {
    object(
        json!({"kind":{"const":kind},"input":input}),
        &["kind", "input"],
    )
}

fn tagged_content(kind: &str, value: Value) -> Value {
    object(
        json!({"kind":{"const":kind},"value":value}),
        &["kind", "value"],
    )
}

fn tagged_fields(kind: &str, fields: Value, required: &[&str]) -> Value {
    discriminated_object("kind", kind, fields, required)
}

fn status_fields(status: &str, fields: Value, required: &[&str]) -> Value {
    discriminated_object("status", status, fields, required)
}

fn discriminated_object(tag: &str, discriminant: &str, fields: Value, required: &[&str]) -> Value {
    let mut properties = fields.as_object().cloned().unwrap_or_default();
    properties.insert(tag.to_owned(), json!({"const":discriminant}));
    let mut all_required = required.to_vec();
    all_required.push(tag);
    object(Value::Object(properties), &all_required)
}

fn string(min: usize, max: usize) -> Value {
    // minLength:0 is the JSON Schema default — emitting it is pure bytes.
    if min == 0 {
        json!({"type":"string","maxLength":max})
    } else {
        json!({"type":"string","minLength":min,"maxLength":max})
    }
}

fn timeout_ms() -> Value {
    json!({"type":"integer","minimum":1,"maximum":MAX_TIMEOUT_MS})
}
fn id() -> Value {
    json!({"$ref":"#/$defs/Id"})
}

/// Caller-pinned ids (commandId/attemptId on Boundary-capable tools). The
/// length bounds `id()` carries are dropped here to keep `tools/list` inside
/// the connect byte budget; the types themselves reject a non-UUID on parse.
fn id_pin() -> Value {
    json!({"type":"string","format":"uuid"})
}
fn sha256() -> Value {
    json!({"type":"string","minLength":64,"maxLength":64,"pattern":"^[0-9a-f]{64}$"})
}
fn array(items: Value, max: usize) -> Value {
    json!({"type":"array","items":items,"maxItems":max})
}
fn nonempty_array(items: Value, max: usize) -> Value {
    json!({"type":"array","items":items,"minItems":1,"maxItems":max})
}
fn nullable(schema: Value) -> Value {
    json!({"oneOf":[schema,{"type":"null"}]})
}
/// An unconstrained schema (no `type`, `oneOf`, `const`, or `enum`); `validate` accepts
/// any JSON value against it. Used for `Evidence::JavaScriptResult.value`, which carries
/// an arbitrary `serde_json::Value` produced by evaluated JavaScript.
fn any_value() -> Value {
    json!({})
}
fn finite_number() -> Value {
    json!({"type":"number","minimum":-1000000000.0,"maximum":1000000000.0})
}
fn positive_number() -> Value {
    json!({"type":"number","exclusiveMinimum":0.0,"maximum":1000000000.0})
}

/// Why a tool argument was rejected, and where. `pointer` is a JSON Pointer into the
/// arguments; `constraint` names the keyword that failed. Neither ever carries the
/// offending value, so this leaks no more than the published schema.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SchemaViolation {
    pub(crate) pointer: String,
    pub(crate) constraint: &'static str,
}

impl SchemaViolation {
    fn at(pointer: &str, constraint: &'static str) -> Self {
        Self {
            pointer: if pointer.is_empty() {
                "/".to_owned()
            } else {
                pointer.to_owned()
            },
            constraint,
        }
    }
}

type Validated = Result<(), SchemaViolation>;

/// Cap on the text a union repair adds to an `error.message`.
const MAX_UNION_HINT_BYTES: usize = 400;
const MAX_KIND_LIST_BYTES: usize = 160;
const MAX_NESTED_KIND_LIST_BYTES: usize = 100;
const MAX_NAMED_PROPERTIES: usize = 4;

/// What a failed `oneOf` over `kind`-tagged object variants tells the caller.
/// `allowed_kinds` is the full list in schema order; `hint` is the bounded
/// sentence for `error.message`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UnionRepair {
    pub(crate) allowed_kinds: Vec<String>,
    pub(crate) hint: String,
}

/// Repair for a `oneOf` violation, read from the tool's own input schema.
/// `None` unless the schema node at the violation pointer is a union whose
/// every variant carries a `kind` const. Names only schema-derived text plus
/// the caller's `kind` and property names when they are short identifiers.
pub(crate) fn union_repair(
    tool: &str,
    arguments: &Value,
    violation: &SchemaViolation,
) -> Option<UnionRepair> {
    if !matches!(violation.constraint, "oneOf" | "anyOf") {
        return None;
    }
    let root = tool_schema(tool);
    let pointer = if violation.pointer == "/" {
        ""
    } else {
        violation.pointer.as_str()
    };
    let node = schema_at(&root, &root, pointer)?;
    let value = arguments.pointer(pointer)?;
    union_repair_at(&root, node, value, false)
}

fn deref_schema<'a>(root: &'a Value, schema: &'a Value) -> Option<&'a Value> {
    let mut node = schema;
    for _ in 0..8 {
        let Some(reference) = node.get("$ref").and_then(Value::as_str) else {
            return Some(node);
        };
        let name = reference.strip_prefix("#/$defs/")?;
        node = root.get("$defs")?.get(name)?;
    }
    None
}

fn schema_at<'a>(root: &'a Value, schema: &'a Value, pointer: &str) -> Option<&'a Value> {
    let mut node = deref_non_null(root, schema)?;
    for token in pointer.split('/').skip(1) {
        let token = token.replace("~1", "/").replace("~0", "~");
        node = deref_non_null(root, node)?;
        node = node
            .get("properties")
            .and_then(|properties| properties.get(&token))
            .or_else(|| node.get("items").filter(|_| token.parse::<usize>().is_ok()))
            .or_else(|| node.get("additionalProperties").filter(|v| v.is_object()))?;
    }
    deref_non_null(root, node)
}

/// The non-null schema of `{"oneOf":[X,{"type":"null"}]}`, the shape
/// `nullable(X)` writes.
fn nullable_inner(choices: &[Value]) -> Option<&Value> {
    let null = json!({"type":"null"});
    match choices {
        [inner, other] | [other, inner] if *other == null && *inner != null => Some(inner),
        _ => None,
    }
}

/// [`deref_schema`], then the non-null schema of each nullable wrapper.
fn deref_non_null<'a>(root: &'a Value, schema: &'a Value) -> Option<&'a Value> {
    let mut node = deref_schema(root, schema)?;
    for _ in 0..8 {
        let Some(inner) = node
            .get("oneOf")
            .and_then(Value::as_array)
            .and_then(|choices| nullable_inner(choices))
        else {
            return Some(node);
        };
        node = deref_schema(root, inner)?;
    }
    None
}

fn variant_kind(variant: &Value) -> Option<&str> {
    let kind = variant.get("properties")?.get("kind")?;
    if let Some(kind) = kind.get("const") {
        return kind.as_str();
    }
    match kind.get("enum")?.as_array()?.as_slice() {
        [only] => only.as_str(),
        _ => None,
    }
}

fn fit_list(names: &[&str], budget: usize) -> String {
    let mut out = String::new();
    for (index, name) in names.iter().enumerate() {
        let separator = if index == 0 { "" } else { ", " };
        if out.len() + separator.len() + name.len() > budget {
            return format!("{out} (+{} more)", names.len() - index);
        }
        out.push_str(separator);
        out.push_str(name);
    }
    out
}

fn backticked(names: &[&str]) -> String {
    names
        .iter()
        .take(MAX_NAMED_PROPERTIES)
        .map(|name| format!("`{name}`"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn truncate_to(mut text: String, max: usize) -> String {
    if text.len() > max {
        let mut end = max;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    text
}

fn union_repair_at(root: &Value, node: &Value, value: &Value, nested: bool) -> Option<UnionRepair> {
    let choices = node
        .get("oneOf")
        .or_else(|| node.get("anyOf"))?
        .as_array()?;
    let mut variants = Vec::with_capacity(choices.len());
    for choice in choices {
        let choice = deref_schema(root, choice)?;
        variants.push((variant_kind(choice)?, choice));
    }
    if variants.is_empty() {
        return None;
    }
    let kinds: Vec<&str> = variants.iter().map(|(kind, _)| *kind).collect();
    let list = fit_list(
        &kinds,
        if nested {
            MAX_NESTED_KIND_LIST_BYTES
        } else {
            MAX_KIND_LIST_BYTES
        },
    );
    let supplied = value.get("kind").and_then(Value::as_str);
    let chosen = supplied.and_then(|kind| variants.iter().find(|(allowed, _)| *allowed == kind));
    let hint = match chosen {
        None => format!("the supplied `kind` is not allowed; allowed kinds: {list}."),
        Some((kind, variant)) => {
            let mut hint = format!("allowed kinds: {list}. kind `{kind}`");
            let required: Vec<&str> = variant
                .get("required")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .filter(|name| *name != "kind")
                .collect();
            let defined: Vec<&str> = variant
                .get("properties")
                .and_then(Value::as_object)
                .into_iter()
                .flat_map(|properties| properties.keys())
                .map(String::as_str)
                .filter(|name| *name != "kind")
                .collect();
            if !required.is_empty() {
                hint.push_str(&format!(" requires {}", backticked(&required)));
                hint.push_str("; it");
            }
            if defined.is_empty() {
                hint.push_str(" defines no other properties");
            } else {
                hint.push_str(&format!(
                    " defines only: {}",
                    fit_list(&defined, MAX_KIND_LIST_BYTES)
                ));
            }
            hint.push('.');
            if let Err(inner) = validate_at(root, variant, value, 0, "") {
                if let Some(inner_node) = schema_at(root, variant, &inner.pointer) {
                    if let Some(values) = inner_node.get("enum").filter(|values| values.is_array())
                    {
                        hint.push_str(&format!(
                            " At {}: allowed values {}.",
                            inner.pointer, values
                        ));
                    } else if !nested && inner.constraint == "oneOf" && inner.pointer != "/" {
                        if let Some(inner_value) = value.pointer(&inner.pointer) {
                            if let Some(deeper) =
                                union_repair_at(root, inner_node, inner_value, true)
                            {
                                hint.push_str(&format!(" At {}: {}", inner.pointer, deeper.hint));
                            }
                        }
                    }
                }
            }
            hint
        }
    };
    Some(UnionRepair {
        allowed_kinds: kinds.iter().map(|kind| (*kind).to_owned()).collect(),
        hint: truncate_to(hint, MAX_UNION_HINT_BYTES),
    })
}

/// Escapes a JSON Pointer token per RFC 6901.
fn push_pointer(pointer: &str, token: &str) -> String {
    format!("{pointer}/{}", token.replace('~', "~0").replace('/', "~1"))
}

fn validate(root: &Value, schema: &Value, value: &Value) -> Validated {
    validate_at(root, schema, value, 0, "")
}

/// Validates `value` against a whole schema document whose `$ref`s point
/// into its own `$defs`.
pub(crate) fn validate_document(schema: &Value, value: &Value) -> Validated {
    validate(schema, schema, value)
}

/// Bounds validator recursion independently of schema shape. `AccessibilityNode` is
/// self-referential, so without this guard a deeply nested argument within the 256 KiB
/// input cap would exhaust the stack. Sized above the deepest legitimate argument (a
/// `checkpoint_save` accessibility tree, two levels per node).
const MAX_VALIDATION_DEPTH: usize = 128;

fn validate_at(
    root: &Value,
    schema: &Value,
    value: &Value,
    depth: usize,
    pointer: &str,
) -> Validated {
    if depth > MAX_VALIDATION_DEPTH {
        return Err(SchemaViolation::at(pointer, "maxDepth"));
    }
    let depth = depth + 1;
    if let Some(allowed) = schema.as_bool() {
        return if allowed {
            Ok(())
        } else {
            Err(SchemaViolation::at(pointer, "falseSchema"))
        };
    }
    // Agent-facing argument templates. Not enforced — this `.get` is also how
    // `budget.rs` discovers supported keywords for advertised `inputSchema`s.
    let _ = schema.get("examples");
    if let Some(condition) = schema.get("if") {
        let branch = if validate_at(root, condition, value, depth, pointer).is_ok() {
            schema.get("then")
        } else {
            schema.get("else")
        };
        if let Some(branch) = branch {
            validate_at(root, branch, value, depth, pointer)?;
        }
    }
    if let Some(excluded) = schema.get("not") {
        if validate_at(root, excluded, value, depth, pointer).is_ok() {
            return Err(SchemaViolation::at(pointer, "not"));
        }
    }
    if let Some(reference) = schema.get("$ref").and_then(Value::as_str) {
        let Some(name) = reference.strip_prefix("#/$defs/") else {
            return Err(SchemaViolation::at(pointer, "$ref"));
        };
        let Some(target) = root.get("$defs").and_then(|defs| defs.get(name)) else {
            return Err(SchemaViolation::at(pointer, "$ref"));
        };
        return validate_at(root, target, value, depth, pointer);
    }
    if let Some(choices) = schema.get("oneOf").and_then(Value::as_array) {
        match nullable_inner(choices) {
            // A nullable field holding a value reports where that value
            // breaks its own schema.
            Some(inner) if !value.is_null() => validate_at(root, inner, value, depth, pointer)?,
            // Report the branch point rather than one arbitrary branch's failure:
            // with a discriminated union the useful signal is "this value matched
            // no variant", not why the last variant disagreed.
            _ => {
                let matches = choices
                    .iter()
                    .filter(|choice| validate_at(root, choice, value, depth, pointer).is_ok())
                    .count();
                if matches != 1 {
                    return Err(SchemaViolation::at(pointer, "oneOf"));
                }
            }
        }
    }
    if let Some(choices) = schema.get("anyOf").and_then(Value::as_array) {
        if !choices
            .iter()
            .any(|choice| validate_at(root, choice, value, depth, pointer).is_ok())
        {
            return Err(SchemaViolation::at(pointer, "anyOf"));
        }
    }
    if let Some(expected) = schema.get("const") {
        return if value == expected {
            Ok(())
        } else {
            Err(SchemaViolation::at(pointer, "const"))
        };
    }
    if let Some(values) = schema.get("enum").and_then(Value::as_array) {
        if !values.contains(value) {
            return Err(SchemaViolation::at(pointer, "enum"));
        }
    }
    if let Some(value_type) = schema.get("type") {
        let matches = match value_type {
            Value::String(kind) => matches_type(kind, value),
            Value::Array(kinds) => kinds
                .iter()
                .filter_map(Value::as_str)
                .any(|kind| matches_type(kind, value)),
            _ => false,
        };
        if !matches {
            return Err(SchemaViolation::at(pointer, "type"));
        }
        if value.is_null() {
            return Ok(());
        }
    }
    match value {
        Value::Object(values) => validate_object(root, schema, values, depth, pointer),
        Value::Array(values) => {
            if schema
                .get("maxItems")
                .and_then(Value::as_u64)
                .is_some_and(|max| values.len() as u64 > max)
            {
                return Err(SchemaViolation::at(pointer, "maxItems"));
            }
            if schema
                .get("minItems")
                .and_then(Value::as_u64)
                .is_some_and(|min| (values.len() as u64) < min)
            {
                return Err(SchemaViolation::at(pointer, "minItems"));
            }
            if schema
                .get("uniqueItems")
                .and_then(Value::as_bool)
                .is_some_and(|required| required)
                && values
                    .iter()
                    .enumerate()
                    .any(|(index, value)| values[..index].contains(value))
            {
                return Err(SchemaViolation::at(pointer, "uniqueItems"));
            }
            let Some(items) = schema.get("items") else {
                return Ok(());
            };
            for (index, value) in values.iter().enumerate() {
                validate_at(
                    root,
                    items,
                    value,
                    depth,
                    &push_pointer(pointer, &index.to_string()),
                )?;
            }
            Ok(())
        }
        Value::String(value) => validate_string(schema, value, pointer),
        Value::Number(number) => validate_number(schema, number.as_f64(), pointer),
        _ => Ok(()),
    }
}

fn matches_type(kind: &str, value: &Value) -> bool {
    match kind {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "integer" => value.as_i64().is_some() || value.as_u64().is_some(),
        "number" => value.is_number(),
        "boolean" => value.is_boolean(),
        "null" => value.is_null(),
        _ => false,
    }
}

fn validate_object(
    root: &Value,
    schema: &Value,
    values: &Map<String, Value>,
    depth: usize,
    pointer: &str,
) -> Validated {
    if schema
        .get("maxProperties")
        .and_then(Value::as_u64)
        .is_some_and(|max| values.len() as u64 > max)
    {
        return Err(SchemaViolation::at(pointer, "maxProperties"));
    }
    let properties = schema.get("properties").and_then(Value::as_object);
    if let Some(property_names) = schema.get("propertyNames") {
        for key in values.keys() {
            let name = Value::String(key.clone());
            if validate_at(root, property_names, &name, depth, pointer).is_err() {
                return Err(SchemaViolation::at(
                    &push_pointer(pointer, key),
                    "propertyNames",
                ));
            }
        }
    }
    if let Some(required) = schema.get("required").and_then(Value::as_array) {
        for key in required.iter().filter_map(Value::as_str) {
            if !values.contains_key(key) {
                return Err(SchemaViolation::at(&push_pointer(pointer, key), "required"));
            }
        }
    }
    for (key, value) in values {
        let child = push_pointer(pointer, key);
        if let Some(property) = properties.and_then(|properties| properties.get(key)) {
            validate_at(root, property, value, depth, &child)?;
        } else {
            match schema.get("additionalProperties") {
                Some(Value::Bool(false)) => {
                    return Err(SchemaViolation::at(&child, "additionalProperties"))
                }
                Some(additional) if additional.is_object() => {
                    validate_at(root, additional, value, depth, &child)?;
                }
                _ => {}
            }
        }
    }
    Ok(())
}

fn validate_string(schema: &Value, value: &str, pointer: &str) -> Validated {
    if schema
        .get("minLength")
        .and_then(Value::as_u64)
        .is_some_and(|min| (value.len() as u64) < min)
    {
        return Err(SchemaViolation::at(pointer, "minLength"));
    }
    if schema
        .get("maxLength")
        .and_then(Value::as_u64)
        .is_some_and(|max| value.len() as u64 > max)
    {
        return Err(SchemaViolation::at(pointer, "maxLength"));
    }
    if schema.get("format") == Some(&json!("uuid")) && uuid::Uuid::parse_str(value).is_err() {
        return Err(SchemaViolation::at(pointer, "format"));
    }
    if schema.get("format") == Some(&json!("date-time"))
        && types::WireTimestamp::parse_rfc3339(value).is_err()
    {
        return Err(SchemaViolation::at(pointer, "format"));
    }
    // `pattern` does NOT evaluate the declared regex: this crate has no regex engine, so
    // the character class of the one declared pattern, `sha256()`'s `^[0-9a-f]{64}$`, is
    // hardcoded here. A second, different `pattern` would silently get this check;
    // `budget.rs::the_only_declared_pattern_is_the_one_the_validator_implements` fails
    // the build if one is added.
    if schema.get("pattern").is_some()
        && !value
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    {
        return Err(SchemaViolation::at(pointer, "pattern"));
    }
    Ok(())
}

fn validate_number(schema: &Value, number: Option<f64>, pointer: &str) -> Validated {
    let Some(number) = number.filter(|number| number.is_finite()) else {
        return Err(SchemaViolation::at(pointer, "type"));
    };
    if schema
        .get("minimum")
        .and_then(Value::as_f64)
        .is_some_and(|min| number < min)
    {
        return Err(SchemaViolation::at(pointer, "minimum"));
    }
    if schema
        .get("exclusiveMinimum")
        .and_then(Value::as_f64)
        .is_some_and(|min| number <= min)
    {
        return Err(SchemaViolation::at(pointer, "exclusiveMinimum"));
    }
    if schema
        .get("maximum")
        .and_then(Value::as_f64)
        .is_some_and(|max| number > max)
    {
        return Err(SchemaViolation::at(pointer, "maximum"));
    }
    Ok(())
}

/// Self-referential rather than depth-inlined; depth-inlining costs ~40 KiB per tool
/// carrying `Evidence`. Recursion is bounded by `MAX_VALIDATION_DEPTH`, not by shape.
fn accessibility_node() -> Value {
    let mut schema = object(
        json!({
            "role":string(1, 256),
            "name":string(1, 4096),
            "target":{"$ref":"#/$defs/AccessibilityTarget"},
            "value":string(0, 4096),
            "description":string(0, 4096),
            "required":{"type":"boolean"},
            "disabled":{"type":"boolean"},
            "readOnly":{"type":"boolean"},
            "invalid":{"type":"boolean"},
            "checked":{"type":"boolean"},
            "autocomplete":string(0, 256),
            "url":string(1, 4096),
            "valueMin":string(0, 256),
            "valueMax":string(0, 256),
            "optionsOmitted":{"type":"integer","minimum":1,"maximum":1048576}
        }),
        &[],
    );
    schema["properties"]["children"] = array(json!({"$ref":"#/$defs/AccessibilityNode"}), 256);
    schema
}

/// Must match `types::AccessibilityTarget`. `framePath` (an array of
/// `SemanticTargetSegment`) stays generic rather than a `$ref`, mirroring
/// `form_control_target`: rarely populated, and present only on nodes that
/// live inside an iframe.
fn accessibility_target() -> Value {
    object(
        json!({
            "role":string(1, 256),
            "accessibleName":string(1, 4096),
            "ordinal":{"type":"integer","minimum":0,"maximum":2047},
            "framePath":array(json!({"type":"object"}), 8)
        }),
        &["role", "accessibleName"],
    )
}

/// The runtime_info output schema advertises the operational-metrics
/// snapshot (opaque object; nested counters/histograms stay in the wire
/// type) and the vision propose budget, so a caller can see both before
/// calling.
#[test]
fn runtime_info_output_schema_advertises_operational_metrics_and_vision_budget() {
    let schema = tool_output_schema("runtime_info");
    let properties = schema["properties"].as_object().expect("properties");
    assert!(
        properties.contains_key("operationalMetrics"),
        "{properties:?}"
    );
    assert!(
        properties.contains_key("visionProposeBudgetMs"),
        "{properties:?}"
    );
    assert!(properties.contains_key("providerHealth"), "{properties:?}");
    let advertised = advertised_tool_output_schema("runtime_info");
    assert!(
        advertised["properties"]["operationalMetrics"].is_object(),
        "{advertised}"
    );
}

fn session_capabilities_output() -> Value {
    object(
        json!({
            "schemaVersion":{"type":"integer","const":1}, "sessionId":id(),
            "observedAt":{"type":"string","format":"date-time","minLength":20,"maxLength":64},
            "engine":nullable(string(1,32)),
            "connection":{"enum":["connected","disconnected","unknown"]},
            "features":{"type":"array","minItems":1,"maxItems":64,"items":object(json!({
                "name":string(1,128), "supported":nullable(json!({"type":"boolean"})),
                "available":{"type":"boolean"},
                "reason":nullable(json!({"enum":["unsupportedByEngine","missingCapability","policyDisabled","storageUnavailable","workerUnavailable","connectionUnknown","disconnected","metadataUnavailable"]})),
                "requiredCapabilities":array(json!({"type":"string","enum":types::Capability::ALL}),64),
                "policyRequirement":nullable(string(1,128))
            }), &["name","supported","available","reason","requiredCapabilities","policyRequirement"])}
        }),
        &[
            "schemaVersion",
            "sessionId",
            "observedAt",
            "engine",
            "connection",
            "features",
        ],
    )
}
