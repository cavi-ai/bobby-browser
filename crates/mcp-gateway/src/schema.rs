mod advertise;
mod input;
mod output;
#[cfg(test)]
mod tests;

use advertise::workflow_handle;
pub(crate) use advertise::{
    advertised_tool_schema, advertised_tool_schema_for_capabilities, apply_runtime_tool_limits,
    bind_eval_fixture_argument, compact_advertised_schema, requires_session_uuid,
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
            // An exclusion that demands one of several optional fields gets the first
            // that satisfies it, object-valued fields first.
            let forbidden = if schema.get("then") == Some(&Value::Bool(false)) {
                schema.get("if")
            } else {
                schema.get("not")
            };
            if let Some(forbidden) = forbidden {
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
    if let Some(required) = schema.get("required").and_then(Value::as_array) {
        for key in required.iter().filter_map(Value::as_str) {
            if !values.contains_key(key) {
                return Err(SchemaViolation::at(&push_pointer(pointer, key), "required"));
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
        advertised["anyOf"][0]["properties"]["operationalMetrics"].is_object(),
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
