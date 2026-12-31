use std::collections::HashMap;
use std::sync::OnceLock;

use serde_json::{json, Map, Value};

use crate::workflow_handles::{workflow_scope_for_tool, WorkflowScope};

use super::{
    definitions, object, reachable_definitions_from, screenshot_modes, tool_argument_example,
    tool_requires_locator, tool_schema, wait_conditions, MAX_WORKFLOW_GOAL_SCALARS,
};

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
    apply_advertised_input_patches(patched, name);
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
        schema["not"] = crate::argument_contracts::invalid_follow_combinations();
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
    strip_redundant_advertised_bounds(&mut schema);
    if name == "workflow_start" {
        if let Some(policy) = schema["properties"]["executionPolicy"]["properties"].as_object_mut()
        {
            for (key, desc) in [("headless", "Headless."), ("pageErrors", "Console errs.")] {
                if let Some(prop) = policy.get_mut(key).and_then(Value::as_object_mut) {
                    prop.insert("description".to_owned(), json!(desc));
                }
            }
        }
    }
    if matches!(name, "wait_for" | "intent_wait_for_state") {
        schema["properties"]["condition"]["examples"] =
            json!([{"kind":"document","ready":"interactive"}]);
        schema["properties"]["timeoutMs"]["examples"] = json!([1000]);
    }
    if name == "wait_for" {
        let dependent_required = schema["dependentRequired"]
            .as_object_mut()
            .expect("wait_for has dependentRequired");
        dependent_required.insert("condition".to_owned(), json!(["timeoutMs"]));
        dependent_required.insert("timeoutMs".to_owned(), json!(["condition"]));
        let dependent_schemas = schema["dependentSchemas"]
            .as_object_mut()
            .expect("wait_for has dependentSchemas");
        dependent_schemas.insert(
            "durationMs".to_owned(),
            json!({"properties": {"condition": false, "timeoutMs": false}}),
        );
        dependent_schemas.insert(
            "condition".to_owned(),
            json!({"properties": {"durationMs": false}}),
        );
        schema["not"] = json!({"properties": {"condition": false, "durationMs": false}});
    }
    if name == "recovery_status" {
        let dependent_schemas = schema["dependentSchemas"]
            .as_object_mut()
            .expect("recovery_status has dependentSchemas");
        dependent_schemas.insert(
            "sessionId".to_owned(),
            json!({"properties": {"workflowId": false, "workflowHandle": false}}),
        );
        dependent_schemas.insert(
            "workflowId".to_owned(),
            json!({"properties": {"sessionId": false, "workflowHandle": false}}),
        );
    }
    if requires_session_uuid(name) {
        restore_advertised_session_id(&mut schema);
    }
    if name == "intent_complete_form" {
        if let Some(fields) = schema["properties"]["fields"]["items"].as_object_mut() {
            fields.remove("if");
            fields.remove("else");
            if let Some(name_prop) = fields["properties"]["name"].as_object_mut() {
                name_prop.insert("description".to_owned(), json!("<=256B if no purpose."));
            }
            if let Some(rev) = fields["properties"]["revealedBy"].as_object_mut() {
                rev.insert("description".to_owned(), json!("Activate first."));
            }
        }
    }
    if let Some(props) = schema["properties"].as_object_mut() {
        for (key, desc) in [
            ("includePostState", "State."),
            ("fileOnly", "Links."),
            (
                "reSubmit",
                "Bypass boundaryAlreadyExecuted (may duplicate submit).",
            ),
        ] {
            if let Some(prop) = props.get_mut(key).and_then(Value::as_object_mut) {
                prop.insert("description".to_owned(), json!(desc));
            }
        }
        if matches!(name, "a11y_snapshot" | "workflow_observe") {
            if let Some(prop) = props.get_mut("target").and_then(Value::as_object_mut) {
                prop.insert("description".to_owned(), json!("Subtree target."));
            }
        }
    }
    describe_parameters(name, &mut schema);
    schema
}

/// Drops advertise-only length/item/numeric bounds on generic input properties
/// whose exact limits remain enforced by `tool_schema` at dispatch. Preserves
/// pinned contracts (`commandId`/`attemptId` UUID format, `fields` `minItems`,
/// `workflowHandle`, `targetWaitMs`, `maxBytes`, `modifiers`, `goal`, and
/// session UUIDs restored afterward).
fn strip_redundant_advertised_bounds(schema: &mut Value) {
    let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut) else {
        return;
    };
    const STRIP_PROPERTIES: &[&str] = &[
        "idempotencyKey",
        "purpose",
        "selector",
        "url",
        "profile",
        "proxy",
        "callerKey",
        "controlId",
        "paths",
        "text",
        "value",
        "maxNodes",
        "key",
        "name",
        "description",
    ];
    for key in STRIP_PROPERTIES {
        if let Some(prop) = properties.get_mut(*key).and_then(Value::as_object_mut) {
            for kw in [
                "minLength",
                "maxLength",
                "minItems",
                "maxItems",
                "minimum",
                "maximum",
            ] {
                prop.remove(kw);
            }
        }
    }
    if let Some(fields) = properties.get_mut("fields").and_then(Value::as_object_mut) {
        fields.remove("maxItems");
    }
    if let Some(node) = properties
        .get_mut("executionPolicy")
        .and_then(|v| v.get_mut("properties"))
        .and_then(|v| v.get_mut("visionNode"))
        .and_then(Value::as_object_mut)
    {
        node.remove("minLength");
        node.remove("maxLength");
    }
    if let Some(fields) = properties
        .get_mut("fields")
        .and_then(|v| v.get_mut("items"))
        .and_then(|v| v.get_mut("properties"))
        .and_then(Value::as_object_mut)
    {
        for key in ["name", "purpose"] {
            if let Some(prop) = fields.get_mut(key).and_then(Value::as_object_mut) {
                prop.remove("minLength");
                prop.remove("maxLength");
            }
        }
    }
}

/// Read-only tools that take a session UUID.
pub(crate) fn requires_session_uuid(name: &str) -> bool {
    matches!(
        name,
        "session_capabilities" | "page_list" | "recovery_status"
    )
}

/// Names the live eval-fixture session on the session-id tools so a
/// schema-built read-only call inspects that session instead of a nil UUID.
pub(crate) fn bind_eval_fixture_session_id(schema: &mut Value, session: &types::SessionId) {
    let Some(property) = schema
        .get_mut("properties")
        .and_then(Value::as_object_mut)
        .and_then(|properties| properties.get_mut("sessionId"))
        .and_then(Value::as_object_mut)
    else {
        return;
    };
    let id = session.0.to_string();
    property.insert("default".to_owned(), json!(id.clone()));
    property.insert("examples".to_owned(), json!([id]));
}

/// Compaction collapses UUID ids to a bare string, which the session-id
/// tools would advertise and then reject.
fn restore_advertised_session_id(schema: &mut Value) {
    let Some(property) = schema
        .get_mut("properties")
        .and_then(Value::as_object_mut)
        .and_then(|properties| properties.get_mut("sessionId"))
        .and_then(Value::as_object_mut)
    else {
        return;
    };
    if property.get("type") == Some(&json!("string")) && property.get("format").is_none() {
        property.insert("format".to_owned(), json!("uuid"));
        property.insert("minLength".to_owned(), json!(36));
        property.insert("maxLength".to_owned(), json!(36));
    }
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
        ("runtime_info", "engine") => "Engine.",
        ("download_url", "url") => "URL.",
        ("download_url", "maxBytes") => "Max bytes.",
        ("download_url", "saveAs") => "Absolute path to save the file to.",
        ("screenshot", "saveAs") => "Same rules as download_url saveAs.",
        ("workflow_start", "profile") => "Name",
        ("workflow_start", "callerKey") => "Key",
        ("download_url", "expectedContentType") => "Content type.",
        ("intent_complete_form", "fields") => "Fields",
        ("workflow_run", "workflow") => "Name in bobby://workflows.",
        ("workflow_run", "inputs") => "Inputs.",
        ("workflow_run", "runId") => "File workflow only. Prior run on this connection.",
        ("workflow_run", "from") => "File step to resume after verifying earlier effects.",
        ("workflow_save", "name") => "File name without .json.",
        ("workflow_save", "description") => "Summary.",
        ("workflow_save", "inputs") => "Input map.",
        ("intent_enter_code", "code") => "One-time code.",
        ("intent_enter_code", "hints") => "Code field hints.",
        ("intent_enter_code", "submit") => "Submit step (default true).",
        ("intent_enter_code", "expectedState") => "Acceptance wait.",
        ("intent_extract", "fields") => "Fields; purpose defaults to name.",
        ("intent_extract" | "extract_structured", "purpose") => "Goal.",
        ("extract_structured", "schema") => "Output JSON Schema.",
        ("type_text", "value") => "Text",
        ("press_key", "key") => "Key",
        ("control_action", "action") => "Action",
        ("intent_follow", "purpose") => "Label",
        ("intent_follow", "targetWaitMs") => "ms",
        ("intent_follow", "expectedState" | "expectedDestination") => {
            crate::argument_contracts::FOLLOW_WAIT_DESCRIPTION
        }
        ("dialog", "action") => "accept|dismiss.",
        ("cookie_delete", "names") => "Names (omit=all).",
        ("cookie_delete" | "cookie_get", "urls") => "Filter URLs.",
        ("recovery_status", "limit") => "Max workflows.",
        ("events_read", "limit") => "Max events.",
        (_, "sessionId" | "pageId" | "workflowId") => "ID",
        (_, "workflowHandle") => "Handle",
        (_, "commandId") => "Cmd",
        (_, "attemptId") => "Att",
        (_, "idempotencyKey") => "Key",
        (_, "autoCheckpoint") => "Ckpt",
        (_, "boundary") => "Once",
        (_, "evidenceDetail") => "Det",
        (_, "screenshot") => "Shot",
        (_, "selector") => "CSS",
        (_, "target") => "{css}|{role,accessibleName}|{snapshotRef}",
        (_, "value") => "Field action",
        (_, "condition") => "Wait condition; text/value need target+matcher",
        (_, "expectedUrl") => "URL",
        (_, "modifiers") => "Held keys.",
        (_, "timeoutMs") => "ms",
        (_, "url") => "URL",
        (_, "waitUntil") => "Ready",
        (_, "purpose") => "Goal",
        (_, "hints") => "Hints",
        (_, "expectedDestination") => "Dest",
        (_, "expectedState") => "State",
        (_, "maxNodes") => "Cap",
        (_, "maxControls") => "Control limit.",
        (_, "includeForms") => "Forms",
        (_, "goal") => "Goal",
        (_, "profile") => "Profile",
        (_, "proxy") => "Proxy",
        (_, "executionPolicy") => "Opts",
        (_, "zigzagzig") => "Full+rec",
        (_, "toolset") => "Phase",
        (_, "clearFirst") => "Repl",
        (_, "paths") => "Paths",
        (_, "controlId") => "ID",
        (_, "expression") => "JS expression.",
        (_, "awaitPromise") => "Await promise.",
        (_, "checkpoint") => "Checkpoint.",
        (_, "evidenceRefs") => "Command ids.",
        (_, "cursor") => "After cursor.",
        (_, "clear") => "Clear (default true).",
        (_, "cookies") => "Cookies (<=128).",
        (_, "description") => "Goal.",
        (_, "envelope") => "Envelope.",
        (_, "viewport") => "Viewport.",
        (_, "geolocation") => "Coords.",
        (_, "mobile") => "Mobile.",
        (_, "jobId") => "Job id.",
        (_, "name") => "Job name.",
        (_, "payload") => "Input.",
        (_, "priority") => "Priority.",
        (_, "maxRetries") => "Retries.",
        (_, "landscape") => "Landscape.",
        (_, "printBackground") => "Background.",
        (_, "scale") => "0.1-2.0.",
        (_, "pageRanges") => "Ranges.",
        (_, "mode") => "viewport|fullPage|element.",
        (_, "includeHtml") => "HTML.",
        (_, "limit") => "Cap.",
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

pub(super) fn compact_advertised_node(schema: &mut Value) {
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
/// Scope checks keep business properties at the root. A root oneOf hides
/// those properties in schema renderers that select a union before rendering
/// sibling object fields. `dependentSchemas` keeps the same XOR without
/// `if`/`then`/`else`, which the readiness battery cannot synthesize.
/// A call that names no scope stays valid here so a single live handle can
/// default it; dispatch still rejects a scope-less call when that default
/// does not apply.
fn apply_workflow_scope_advertisement(name: &str, schema: &mut Value) {
    let Some(scope) = workflow_scope_for_tool(name) else {
        return;
    };
    let properties = schema["properties"]
        .as_object_mut()
        .expect("tool schemas have object properties");
    properties.insert("workflowHandle".to_owned(), workflow_handle());
    if name != "page_activate" {
        properties["workflowHandle"]["description"] = json!("Replaces IDs");
    }

    let required = schema["required"]
        .as_array_mut()
        .expect("tool schemas have required arrays");
    required.retain(|field| field != "sessionId" && field != "pageId");

    match scope {
        WorkflowScope::SessionPage => {
            schema["dependentSchemas"] =
                json!({"workflowHandle":{"properties":{"sessionId":false}}});
            schema["dependentRequired"] = json!({
                "sessionId":["pageId"],
                "pageId":["sessionId"]
            });
            if schema["properties"].get("workflowId").is_some() {
                schema["dependentRequired"]["workflowId"] = json!(["sessionId", "pageId"]);
            }
        }
        WorkflowScope::SessionPageWorkflow => {
            schema["dependentSchemas"] =
                json!({"workflowHandle":{"properties":{"sessionId":false}}});
            // Each ID requires the next, so providing any ID requires all three.
            schema["dependentRequired"] = json!({
                "sessionId":["pageId"],
                "pageId":["workflowId"],
                "workflowId":["sessionId"]
            });
        }
        // The tool's own dispatch requires exactly one of its explicit ids.
        WorkflowScope::Workflow => {
            schema["dependentSchemas"] = json!({"workflowHandle":{"properties":{
                "sessionId":false,"pageId":false,"workflowId":false
            }}});
        }
    }
}

/// Advertised workflow-handle shape. Runtime lookup intentionally uses the
/// allocation-free parser in `workflow_handles.rs`, not a JSON Schema pattern.
pub(super) fn workflow_handle() -> Value {
    json!({
        "type":"string",
        "minLength":35,
        "maxLength":35
    })
}

/// Compact, self-contained locator and action guidance. The wait wrapper keeps
/// its required fields; variant descriptions name the fields needed per kind.
fn apply_advertised_input_patches(patched: &mut Map<String, Value>, tool: &str) {
    patched.insert(
        "IntentHints".to_owned(),
        json!({
            "type":"object",
            "additionalProperties":false,
            "properties":{
                "role":{"type":["string","null"]},
                "accessibleName":{"type":["string","null"]},
                "nearText":{"type":["object","null"]},
                "ordinal":{"type":["integer","null"]},
                "framePath":{"type":"array","items":{"type":"object"}},
                "shadowPath":{"type":"array","items":{"type":"object"}},
                "allowBestMatch":{"type":"boolean"},
                "snapshotRef":{"type":["string","null"],"minLength":1,"maxLength":32}
            }
        }),
    );
    let wait_condition = match tool {
        "wait_for" | "intent_wait_for_state" => advertised_wait_condition(),
        "intent_follow" => json!({"type":"object","required":["kind"],
            "description":"Condition as in wait_for."}),
        _ => {
            let fields = wait_condition_fields(false).join(";");
            json!({"type":"object","required":["kind"],"description":format!("wait_for: {fields}")})
        }
    };
    patched.insert("WaitCondition".to_owned(), wait_condition);
    patched.insert(
        "TargetSpec".to_owned(),
        json!({
            "type":"object",
            "description":"{css}|{role,accessibleName}|{snapshotRef}"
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
            "description":"kind:setText,value,clearFirst?|setChecked,checked|kind:selectOne,value:string|selectMany,values|setFiles,paths|clear|activate|passwordManagerFill|credential,name(passwordManager)"
        }),
    );
    patched.insert(
        "ControlTarget".to_owned(),
        json!({
            "type":"object",
            "description":"{snapshotRef}|role+accessibleName"
        }),
    );
    patched.insert(
        "FillValue".to_owned(),
        json!({
            "type":"object",
            "description":"kind:setText,value,clearFirst?|setChecked,checked|selectOne,value|selectMany,values|setFiles,paths|clear|passwordManagerFill|credential,name(passwordManager)"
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
}

/// Describe the canonical variants and enum values without repeating their
/// validation schemas. Dispatch enforces the full grammar.
pub(super) fn advertised_wait_condition() -> Value {
    let fields = wait_condition_fields(true).join("; ");
    json!({"type":"object","required":["kind"],
        "description":format!("{fields};matcher={{kind:exact|contains|regex,value}}")})
}

fn wait_condition_fields(include_enum_values: bool) -> Vec<String> {
    let variants = wait_conditions();
    variants
        .iter()
        .map(|variant| {
            let properties = &variant["properties"];
            let kind = properties["kind"]["const"].as_str().unwrap();
            let required: Vec<String> = variant["required"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(Value::as_str)
                .filter(|key| *key != "kind")
                .map(|key| {
                    if let Some(values) = properties[key]["enum"]
                        .as_array()
                        .filter(|_| include_enum_values)
                    {
                        let values: Vec<&str> = values.iter().filter_map(Value::as_str).collect();
                        format!("{key}={}", values.join("|"))
                    } else {
                        key.to_owned()
                    }
                })
                .collect();
            format!("{kind}:{}", required.join(","))
        })
        .collect()
}
