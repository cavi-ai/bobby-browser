use serde_json::{json, Value};

use crate::protocol::MAX_EVENT_LIMIT;

use super::{
    array, challenge_hints_schema, complete_form_field, extract_field, id, id_pin,
    intent_properties, intent_required, intent_scope, json_schema_value, merge_properties,
    nonempty_array, nullable, object, string, timeout_ms, without_property, workflow_handle,
    MAX_COLLECTION_ITEMS, MAX_EVIDENCE_ITEMS, MAX_HTML_BYTES, MAX_RECOVERABLE_WORKFLOWS,
    MAX_STRING_BYTES, MAX_URL_BYTES, MAX_WORKFLOW_GOAL_SCALARS,
};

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
            "schema": json_schema_value(),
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
            "screenshot":{"type":"boolean"},
            "fileOnly":{"type":"boolean","description":"Screenshot links only."}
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
            "targetWaitMs": crate::argument_contracts::follow_target_wait_property(),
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
            "screenshot":{"type":"boolean"},
            "fileOnly":{"type":"boolean","description":"Screenshot links only."}
        })),
        intent_required(&["purpose"]),
    )
}

pub(crate) fn workflow_save_schema() -> (Value, Vec<&'static str>) {
    (
        json!({
            "workflowId": id(),
            "sessionId": id(),
            "pageId": id(),
            "name": string(1, 64),
            "description": string(1, 512),
            "inputs": {"type":"object","maxProperties":24}
        }),
        vec!["sessionId", "name"],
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
            "payload": {"type":["object","array","string","number","boolean","null"]},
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

pub(crate) fn page_health_schema() -> (Value, Vec<&'static str>) {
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
            "limit":{"type":"integer","minimum":1,"maximum":MAX_RECOVERABLE_WORKFLOWS},
            "summary":{"type":"boolean","description":"Checkpoint and receipt status only."}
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
            "maxEdge": {"type":"integer","minimum":1,"description":"Maximum long edge in pixels."},
            "saveAs": string(1, 4096),
            "fileOnly":{"type":"boolean","description":"Screenshot links only."}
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
                    "extensionWindows":{"type":"boolean"},
                    "headless":{"type":"boolean","description":"Run this session's Chromium windowless."},"pageErrors":{"type":"boolean","description":"Record console errors on Chromium (detectable)."},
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

pub(super) fn session_engine() -> Value {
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

pub(crate) fn press_key_schema() -> (Value, Vec<&'static str>) {
    (
        json!({
            "workflowId": id(),
            "sessionId": id(),
            "pageId": id(),
            "key": string(1, 16),
            "modifiers": {
                "type": "array",
                "maxItems": 4,
                "uniqueItems": true,
                "items": {
                    "type": "string",
                    "enum": ["shift", "ctrl", "alt", "meta"]
                }
            },
            "target": nullable(json!({"$ref":"#/$defs/TargetSpec"}))
        }),
        vec!["sessionId", "pageId", "key"],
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
            "timeoutMs": timeout_ms(),
            "durationMs": {"type":"integer","minimum":1,"maximum":crate::server::MAX_MCP_WAIT_MS,"description":"Fixed delay in milliseconds. Omit condition and timeoutMs."}
        }),
        vec!["sessionId", "pageId"],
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
            "profile": string(1, 128),
            "includePostState":{"type":"boolean","description":"Include page state"},
            "proxy": nullable(string(0, 2048)),
            "executionPolicy": object(
                json!({
                    "javascriptEvaluation":{"type":"boolean"},
                    "visionAssist":{"type":"boolean"},
                    "fingerprint":{"type":"boolean"},
                    "humanize":{"type":"boolean"},
                    "passwordManager":{"type":"boolean"},
                    "extensionWindows":{"type":"boolean"},
                    "headless":{"type":"boolean","description":"Run this session's Chromium windowless."},"pageErrors":{"type":"boolean","description":"Record console errors on Chromium (detectable)."},
                    "visionNode":string(1, 128),
                    "engine":session_engine()
                }),
                &[]
            ),
            "zigzagzig":{"type":"boolean"},
            "url": string(1, MAX_URL_BYTES),
            "callerKey": string(1, 128)
        }),
        vec!["profile"],
    )
}
