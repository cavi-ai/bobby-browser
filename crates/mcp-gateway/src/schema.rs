mod advertise;
mod input;
mod output;

use advertise::workflow_handle;
pub(crate) use advertise::{
    advertised_tool_schema, advertised_tool_schema_for_capabilities, apply_runtime_tool_limits,
    bind_eval_fixture_session_id, compact_advertised_schema, requires_session_uuid,
};
#[cfg(test)]
use advertise::{advertised_wait_condition, compact_advertised_node};
use input::session_engine;
pub(crate) use input::*;
pub(crate) use output::{advertised_tool_output_schema, tool_output_schema};
use std::collections::{BTreeSet, HashMap};
use std::sync::OnceLock;

use serde_json::{json, Map, Value};

use crate::protocol::MAX_EVENT_LIMIT;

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
        "workflow_start" => json!({"profile":"default"}),
        "wait_for" => {
            json!({"workflowHandle":"wf_0123456789abcdef0123456789abcdef","durationMs":100})
        }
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
/// union variant. Object examples carry only required properties. When a
/// handle property is present, a workflow-scoped tool takes `workflowHandle`.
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
        "ControlTarget": control_target_input(json!({
            "attributes":{"type":"object","maxProperties":32,"propertyNames":string(1,128),"additionalProperties":string(0,2048)},
            "role":string(1,128),
            "accessibleName":string(0,2048),
            "ordinal":{"type":["integer","null"],"minimum":0,"maximum":2047},
            "framePath":array(any_value(),8),
            "shadowPath":array(any_value(),8),
            "snapshotRef":nullable(string(1, 32))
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
            "allowBestMatch":{"type":"boolean"},
            "snapshotRef":nullable(string(1, 32))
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
                    "target": control_target_input(json!({
                        "role":string(1,128),
                        "accessibleName":string(1,2048),
                        "ordinal":{"type":["integer","null"],"minimum":0,"maximum":2047},
                        "framePath":array(any_value(),8),
                        "shadowPath":array(any_value(),8),
                        "snapshotRef":nullable(string(1, 32))
                    }), &["role","accessibleName","ordinal","framePath","shadowPath"]),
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
            "pageHealth",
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
                json!({"schema":json_schema_value(),"purpose":nullable(string(1, 256))}),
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
            "pressKey",
            object(
                json!({
                    "key":string(1, 16),
                    "modifiers":{
                        "type":"array", "maxItems":4, "uniqueItems":true,
                        "items":{"type":"string","enum":["shift","ctrl","alt","meta"]}
                    },
                    "target":nullable(json!({"$ref":"#/$defs/TargetSpec"}))
                }),
                &["key"],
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
            "allowBestMatch":{"type":"boolean"},
            "snapshotRef":nullable(string(1, 32))
        }),
        &[],
    )
}

fn wait_conditions() -> Vec<Value> {
    let mut leaves = vec![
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
    ];
    let all = tagged_fields(
        "all",
        json!({"conditions":{"type":"array","minItems":1,"maxItems":types::MAX_WAIT_CONDITIONS,"items":{"oneOf":leaves.clone()}}}),
        &["conditions"],
    );
    leaves.push(all);
    leaves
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
            "networkActivity",
            json!({"requests":array(object(json!({"method":string(1,128),"url":string(1,MAX_URL_BYTES),"status":{"type":"integer","minimum":0,"maximum":65535},"pending":{"type":"boolean"}}), &["method", "pending"]),16),"pageDerived":{"const":true}}),
            &["requests"],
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
            "keyPress",
            json!({
                "key":string(1, 16),
                "pageDerived":{"type":"boolean","const":true},
                "modifiers":{
                    "type":"array", "maxItems":4,
                    "items":{"type":"string","enum":["shift","ctrl","alt","meta"]}
                },
                "focused":object(
                    json!({
                        "tag":string(1, MAX_STRING_BYTES),
                        "role":string(1, MAX_STRING_BYTES),
                        "name":string(1, MAX_STRING_BYTES)
                    }),
                    &["tag"]
                )
            }),
            &["key"],
        ),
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
            "pageHealth",
            json!({
                "entries":array(json!({
                    "type":"object","additionalProperties":false,
                    "properties":{
                        "kind":{"type":"string","enum":["consoleError","exception","requestFailed","httpError"]},
                        "message":string(0, 1216),
                        "source":string(0, 8196),
                        "count":{"type":"integer","minimum":1}
                    },
                    "required":["kind","message","count"]
                }), 64),
                "dropped":{"type":"integer","minimum":0},
                "pageDerived":{"type":"boolean","const":true}
            }),
            &["entries"],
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
                    "extensionWindows":{"type":"boolean"},
                    "headless":{"type":"boolean","description":"Run this session's Chromium windowless."},"pageErrors":{"type":"boolean","description":"Record console errors on Chromium (detectable)."},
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
            "shadowPath":array(json!({"type":"object"}), 8),
            "snapshotRef":nullable(string(1, 32))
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
    use crate::workflow_handles::{WorkflowScope, WORKFLOW_SCOPE_TOOLS};

    #[test]
    fn advertised_session_id_tools_require_a_uuid() {
        for name in ["session_capabilities", "page_list"] {
            let schema = advertised_tool_schema(name);
            assert_eq!(
                schema["properties"]["sessionId"]["format"], "uuid",
                "{name}"
            );
            assert_eq!(schema["properties"]["sessionId"]["minLength"], 36, "{name}");
            assert_eq!(schema["properties"]["sessionId"]["maxLength"], 36, "{name}");
        }
    }

    #[test]
    fn advertised_wait_tools_reject_an_empty_condition_and_show_a_valid_call() {
        for name in ["wait_for", "intent_wait_for_state"] {
            let schema = advertised_tool_schema(name);
            assert!(
                validate_document(&schema, &json!({"condition":{},"timeoutMs":1})).is_err(),
                "{name} advertises an empty condition"
            );
            let condition = &schema["properties"]["condition"]["examples"][0];
            let call = json!({"condition": condition, "timeoutMs": 1});
            validate_document(&schema, &call)
                .unwrap_or_else(|error| panic!("{name} example: {error:?}"));
            let mut scoped = call;
            scoped["sessionId"] = json!("10000000-0000-4000-8000-000000000001");
            scoped["pageId"] = json!("10000000-0000-4000-8000-000000000002");
            scoped["workflowId"] = json!("10000000-0000-4000-8000-000000000003");
            validate_tool_arguments(name, &scoped)
                .unwrap_or_else(|error| panic!("{name} rejects its example: {error:?}"));
        }
    }

    #[test]
    fn advertised_wait_for_requires_condition_with_timeout_or_duration_exclusively() {
        let wait_for = advertised_tool_schema("wait_for");
        assert_eq!(
            wait_for["properties"]["timeoutMs"]["examples"],
            json!([1000])
        );
        assert_eq!(wait_for["properties"]["timeoutMs"]["minimum"], json!(1));
        assert!(validate_document(
            &wait_for,
            &json!({
                "condition": {"kind": "document", "ready": "interactive"},
                "timeoutMs": 1000
            })
        )
        .is_ok());
        assert!(validate_document(&wait_for, &json!({"durationMs": 100})).is_ok());
        for rejected in [
            json!({}),
            json!({"condition": {"kind": "document", "ready": "interactive"}}),
            json!({"durationMs": 100, "timeoutMs": 1000}),
            json!({
                "condition": {"kind": "document", "ready": "interactive"},
                "timeoutMs": 1000,
                "durationMs": 100
            }),
        ] {
            assert!(
                validate_document(&wait_for, &rejected).is_err(),
                "wait_for advertised schema should reject {rejected}"
            );
        }

        let wait_for_state = advertised_tool_schema("intent_wait_for_state");
        assert_eq!(
            wait_for_state["properties"]["timeoutMs"]["examples"],
            json!([1000])
        );
        assert_eq!(
            wait_for_state["properties"]["timeoutMs"]["minimum"],
            json!(1)
        );
    }

    #[test]
    fn advertised_recovery_status_requires_one_scope_id_and_uuid_session_format() {
        let schema = advertised_tool_schema("recovery_status");
        assert_eq!(schema["properties"]["sessionId"]["format"], json!("uuid"));
        assert!(validate_document(
            &schema,
            &json!({"sessionId": "10000000-0000-4000-8000-000000000001"})
        )
        .is_ok());
        assert!(validate_document(
            &schema,
            &json!({"workflowId": "10000000-0000-4000-8000-000000000002"})
        )
        .is_ok());
        assert!(validate_document(
            &schema,
            &json!({"workflowHandle": "wf_0123456789abcdef0123456789abcdef"})
        )
        .is_ok());
        assert!(validate_document(&schema, &json!({})).is_ok());
        for rejected in [
            json!({
                "sessionId": "10000000-0000-4000-8000-000000000001",
                "workflowId": "10000000-0000-4000-8000-000000000002"
            }),
            json!({
                "workflowHandle": "wf_0123456789abcdef0123456789abcdef",
                "sessionId": "10000000-0000-4000-8000-000000000001"
            }),
        ] {
            assert!(
                validate_document(&schema, &rejected).is_err(),
                "recovery_status advertised schema should reject {rejected}"
            );
        }
    }

    #[test]
    fn job_submit_accepts_every_json_payload_type() {
        for payload in [
            json!({"ok": true}),
            json!([1, 2]),
            json!("message"),
            json!(1),
            json!(1.5),
            json!(false),
            Value::Null,
        ] {
            validate_tool_arguments("job_submit", &json!({"name":"echo","payload":payload}))
                .unwrap_or_else(|error| panic!("job_submit rejected {payload}: {error:?}"));
        }
    }

    #[test]
    fn extraction_tools_accept_object_and_boolean_json_schemas() {
        let session_id = types::SessionId::new();
        let page_id = types::PageId::new();
        for schema in [json!({"type":"object"}), json!(true), json!(false)] {
            validate_tool_arguments(
                "extract_structured",
                &json!({"sessionId":session_id,"pageId":page_id,"schema":schema}),
            )
            .unwrap_or_else(|error| panic!("extract_structured rejected {schema}: {error:?}"));
            validate_tool_arguments(
                "command_execute",
                &json!({"envelope":{
                    "schemaVersion":types::CommandEnvelope::SCHEMA_VERSION,
                    "commandId":types::CommandId::new(),
                    "workflowId":types::WorkflowId::new(),
                    "attemptId":types::AttemptId::new(),
                    "sessionId":session_id,
                    "pageId":page_id,
                    "deadline":"2030-01-01T00:00:00Z",
                    "command":{"kind":"primitive","input":{
                        "kind":"extractStructured","input":{"schema":schema}
                    }}
                }}),
            )
            .unwrap_or_else(|error| panic!("command_execute rejected {schema}: {error:?}"));
        }
    }

    #[test]
    fn click_accepts_a_snapshot_ref_target() {
        validate_tool_arguments(
            "click",
            &json!({
                "sessionId": "10000000-0000-4000-8000-000000000001",
                "pageId": "10000000-0000-4000-8000-000000000002",
                "target": {"snapshotRef": "e1"}
            }),
        )
        .expect("click must accept a snapshot ref from the latest accessibility snapshot");
    }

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
    fn advertised_workflow_handle_is_an_inline_bounded_string() {
        let schema = advertised_tool_schema("click");
        let handle = &schema["properties"]["workflowHandle"];
        assert_eq!(handle["type"], "string");
        assert_eq!(handle["minLength"], 35);
        assert_eq!(handle["maxLength"], 35);
        assert!(handle.get("$ref").is_none());
        assert!(schema.get("$defs").and_then(|defs| defs.get("H")).is_none());
    }

    #[test]
    fn advertised_challenge_intents_accept_a_workflow_handle() {
        for name in ["intent_detect_challenge", "intent_solve_challenge"] {
            let schema = advertised_tool_schema(name);
            assert_eq!(
                schema["dependentSchemas"]["workflowHandle"]["properties"]["sessionId"],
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
    fn intent_fill_snapshot_ref_matches_the_advertised_schema() {
        let mut input = json!({
            "sessionId":"10000000-0000-4000-8000-000000000001",
            "pageId":"10000000-0000-4000-8000-000000000002",
            "workflowId":"10000000-0000-4000-8000-000000000003",
            "purpose":"set priority",
            "value":{"kind":"setText","value":"high"},
            "hints":{"snapshotRef":"e1"}
        });
        let advertised = advertised_tool_schema("intent_fill");
        for (reference, valid) in [
            (json!("e1"), true),
            (Value::Null, true),
            (json!(""), false),
            (json!("e".repeat(33)), false),
            (json!(1), false),
        ] {
            input["hints"]["snapshotRef"] = reference;
            assert_eq!(accepts(&advertised, &input), valid, "{input}");
            assert_eq!(
                validate_tool_arguments("intent_fill", &input).is_ok(),
                valid,
                "{input}"
            );
        }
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
    fn follow_target_wait_is_optional_bounded_and_excludes_boundary_actions() {
        let schema = advertised_tool_schema("intent_follow");
        let mut follow = json!({
            "workflowHandle":"wf_0123456789abcdef0123456789abcdef",
            "purpose":"Details",
            "expectedState":{"condition":{"kind":"url","matcher":{"kind":"contains","value":"/details"}},"timeoutMs":10000}
        });
        for value in [0, 250, 5000] {
            follow["targetWaitMs"] = json!(value);
            assert!(accepts(&schema, &follow), "{follow}");
        }
        for value in [json!(-1), json!(0.5), json!(5001), json!(false)] {
            follow["targetWaitMs"] = value;
            assert!(!accepts(&schema, &follow), "{follow}");
        }
        follow["targetWaitMs"] = json!(0);
        follow["boundary"] = json!(true);
        assert!(!accepts(&schema, &follow));
        follow.as_object_mut().unwrap().remove("targetWaitMs");
        assert!(accepts(&schema, &follow));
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
            crate::argument_contracts::invalid_follow_combinations()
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
        let ready_values = description
            .split_once("document:ready=")
            .unwrap()
            .1
            .split_once("; ")
            .unwrap()
            .0;
        assert_eq!(
            ready_values,
            "commit|domContentLoaded|interactive|networkIdle"
        );
        for ready in ready_values.split('|') {
            let input = json!({
                "sessionId":"10000000-0000-4000-8000-000000000001",
                "pageId":"10000000-0000-4000-8000-000000000002",
                "condition":{"kind":"document","ready":ready},"timeoutMs":1000
            });
            validate_tool_arguments("wait_for", &input).unwrap();
        }
    }

    #[test]
    fn delays_are_standalone_waits_and_cannot_verify_code_entry() {
        let scope = json!({
            "sessionId":"10000000-0000-4000-8000-000000000001",
            "pageId":"10000000-0000-4000-8000-000000000002",
            "workflowId":"10000000-0000-4000-8000-000000000003"
        });
        let mut wait = scope.clone();
        wait["durationMs"] = json!(10);
        validate_tool_arguments("wait_for", &wait).unwrap();

        let mut verification = scope;
        verification["code"] = json!("123456");
        verification["expectedState"] =
            json!({"condition":{"kind":"delay","durationMs":10},"timeoutMs":10});
        assert!(validate_tool_arguments("intent_enter_code", &verification).is_err());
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
                output::workflow_observe_result_schema(),
                "{name}'s wire output schema must still fully specify postState"
            );
        }
    }

    #[test]
    fn workflow_contract_schemas_bound_inputs_and_define_object_outputs() {
        let start = tool_schema("workflow_start");
        assert_eq!(start["required"], json!(["profile"]));
        assert_eq!(start["properties"]["profile"]["maxLength"], 128);
        assert!(!accepts(&start, &json!({})));
        assert!(accepts(&start, &json!({"profile":"default"})));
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
            [types::Capability::PageRead]
        );
        assert_eq!(
            WORKFLOW_OBSERVE_OPERATION,
            types::InterfaceOperation::ReadPage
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
            .filter(|name| advertised_tool_schema(name)["properties"]["workflowHandle"].is_object())
            .copied()
            .collect::<BTreeSet<_>>();
        assert_eq!(
            observed.into_iter().collect::<Vec<_>>(),
            expected,
            "workflowHandle advertising must exactly match the normalization table"
        );

        let id = "10000000-0000-4000-8000-000000000001";
        let handle = "wf_0123456789abcdef0123456789abcdef";
        for &(name, scope) in WORKFLOW_SCOPE_TOOLS {
            let schema = advertised_tool_schema(name);
            let validator = jsonschema::validator_for(&schema).expect("scope schema compiles");
            let mut arguments = tool_example_arguments(name).expect("scoped arguments");
            arguments["workflowHandle"] = json!(handle);
            assert!(validator.is_valid(&arguments), "{name} accepts a handle");

            let explicit_ids: &[&str] = match scope {
                WorkflowScope::SessionPage => &["sessionId", "pageId"],
                WorkflowScope::SessionPageWorkflow => &["sessionId", "pageId", "workflowId"],
                WorkflowScope::Workflow => &["workflowId"],
            };
            for field in explicit_ids {
                arguments[field] = json!(id);
            }
            assert!(
                !validator.is_valid(&arguments),
                "{name} rejects mixed scope"
            );
            arguments.as_object_mut().unwrap().remove("workflowHandle");
            assert!(
                validator.is_valid(&arguments),
                "{name} accepts explicit IDs"
            );
        }
    }

    #[test]
    fn workflow_scope_branches_declare_business_properties_once_at_the_parent() {
        // Relation checks must leave the complete object visible to clients.
        for (name, business_property, required) in [
            ("navigate", "url", true),
            ("intent_fill", "value", true),
            ("wait_for", "condition", false),
            ("wait_for", "durationMs", false),
            ("wait_for", "timeoutMs", false),
        ] {
            let schema = advertised_tool_schema(name);
            assert!(
                schema["properties"][business_property].is_object(),
                "{name} declares {business_property} at the parent"
            );
            assert_eq!(
                schema["required"]
                    .as_array()
                    .expect("required array")
                    .contains(&json!(business_property)),
                required,
                "{name} has the expected parent requirement for {business_property}"
            );
            assert!(
                schema["dependentSchemas"]["workflowHandle"]["properties"]
                    .get(business_property)
                    .is_none(),
                "{name} branch restates {business_property}, duplicating the parent schema"
            );
        }
        let wait = advertised_tool_schema("wait_for");
        assert!(accepts(
            &wait,
            &json!({
                "workflowHandle":"wf_0123456789abcdef0123456789abcdef",
                "condition":{"kind":"document","ready":"interactive"},
                "timeoutMs":1000
            }),
        ));
        assert!(accepts(
            &wait,
            &json!({"workflowHandle":"wf_0123456789abcdef0123456789abcdef","durationMs":10}),
        ));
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

fn control_target_input(properties: Value, semantic_required: &[&str]) -> Value {
    let mut schema = object(properties, &[]);
    schema["if"] = json!({
        "required":["snapshotRef"],
        "properties":{"snapshotRef":{"type":"string"}},
        "maxProperties":1
    });
    schema["else"] = json!({"required":semantic_required});
    schema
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
fn json_schema_value() -> Value {
    json!({"type":["object","boolean"]})
}
fn finite_number() -> Value {
    json!({"type":"number","minimum":-1000000000.0,"maximum":1000000000.0})
}
fn positive_number() -> Value {
    json!({"type":"number","exclusiveMinimum":0.0,"maximum":1000000000.0})
}

/// The failed constraint and its location in the arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SchemaViolation {
    pub(crate) pointer: String,
    pub(crate) constraint: &'static str,
    redacted_pointer: Option<String>,
}

impl SchemaViolation {
    pub(crate) fn at(pointer: &str, constraint: &'static str) -> Self {
        Self {
            pointer: if pointer.is_empty() {
                "/".to_owned()
            } else {
                pointer.to_owned()
            },
            constraint,
            redacted_pointer: None,
        }
    }

    pub(crate) fn journal_pointer(&self) -> &str {
        self.redacted_pointer.as_deref().unwrap_or(&self.pointer)
    }

    fn redact_child_key(mut self, parent: &str) -> Self {
        let pointer = self
            .redacted_pointer
            .get_or_insert_with(|| self.pointer.clone());
        let start = parent.len() + 1;
        let end = pointer[start..]
            .find('/')
            .map_or(pointer.len(), |offset| start + offset);
        pointer.replace_range(start..end, "?");
        self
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
    if let (Some(dependents), Some(values)) = (
        schema.get("dependentSchemas").and_then(Value::as_object),
        value.as_object(),
    ) {
        for (key, subschema) in dependents {
            if values.contains_key(key) {
                validate_at(root, subschema, value, depth, pointer)?;
            }
        }
    }
    if let (Some(dependents), Some(values)) = (
        schema.get("dependentRequired").and_then(Value::as_object),
        value.as_object(),
    ) {
        for (key, required) in dependents {
            if !values.contains_key(key) {
                continue;
            }
            for field in required
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
            {
                if !values.contains_key(field) {
                    return Err(SchemaViolation::at(
                        &push_pointer(pointer, field),
                        "dependentRequired",
                    ));
                }
            }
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
                return Err(
                    SchemaViolation::at(&push_pointer(pointer, key), "propertyNames")
                        .redact_child_key(pointer),
                );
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
                    return Err(SchemaViolation::at(&child, "additionalProperties")
                        .redact_child_key(pointer));
                }
                Some(additional) if additional.is_object() => {
                    validate_at(root, additional, value, depth, &child)
                        .map_err(|violation| violation.redact_child_key(pointer))?;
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
            "optionsOmitted":{"type":"integer","minimum":1,"maximum":1048576},
            "snapshotRef":string(1, 32)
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
