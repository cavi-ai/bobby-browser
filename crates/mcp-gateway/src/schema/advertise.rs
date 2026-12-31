use std::collections::HashMap;
use std::sync::OnceLock;

use serde_json::{json, Map, Value};

use crate::workflow_handles::{workflow_scope_for_tool, WorkflowScope};

use super::{
    definitions, nullable, object, reachable_definitions_from, screenshot_modes, string,
    tool_argument_example, tool_requires_locator, tool_schema, wait_conditions,
    MAX_WORKFLOW_GOAL_SCALARS,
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
    apply_advertised_input_patches(patched);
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
    describe_parameters(name, &mut schema);
    schema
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
        ("runtime_info", "engine") => "Engine to inspect; default if omitted.",
        ("download_url", "url") => "URL to download.",
        ("download_url", "maxBytes") => "Largest download accepted, in bytes.",
        ("download_url", "saveAs") => "Absolute path to save the file to.",
        ("screenshot", "saveAs") => "Same rules as download_url saveAs.",
        ("workflow_start", "profile") => "Browser profile name.",
        ("workflow_start", "callerKey") => "Job key echoed in evidenceKey.",
        ("download_url", "expectedContentType") => "Content type the response must have.",
        ("intent_complete_form", "fields") => "Fields to fill in order. Field purpose defaults to name.",
        ("workflow_run", "workflow") => "Name in bobby://workflows.",
        ("workflow_run", "inputs") => "Its inputs.",
        ("workflow_run", "runId") => "File workflow only. Prior run on this connection.",
        ("workflow_run", "from") => "File step to resume after verifying earlier effects.",
        ("workflow_save", "name") => "File name without .json.",
        ("workflow_save", "description") => "One line for bobby://workflows.",
        ("workflow_save", "inputs") => "Input name to the value it stands for.",
        ("intent_enter_code", "code") => "The code. Spaces and dashes are ignored.",
        ("intent_enter_code", "hints") => "Names the code field; omit to use the one the page shows.",
        ("intent_enter_code", "submit") => "Press the step's submit control; default true.",
        ("intent_enter_code", "expectedState") => "Wait that proves the code was accepted; default is the page leaving the code step.",
        ("intent_extract", "fields") => "Named fields to read. Field purpose defaults to name.",
        ("intent_extract" | "extract_structured", "purpose") => "What to extract, in plain words.",
        ("extract_structured", "schema") => "JSON Schema the extracted value must match.",
        ("type_text", "value") => "Text.",
        ("press_key", "key") => "Named key or one character.",
        ("control_action", "action") => "Native control action, including its kind and value fields.",
        ("intent_follow", "purpose") => "Control label; hints.accessibleName is exact.",
        ("intent_follow", "targetWaitMs") => "Non-boundary target wait. Zero scans once. Omit for late controls.",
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
        properties["workflowHandle"]["description"] = json!("Omit sessionId/pageId/workflowId.");
    }

    let required = schema["required"]
        .as_array_mut()
        .expect("tool schemas have required arrays");
    required.retain(|field| field != "sessionId" && field != "pageId");

    schema["dependentSchemas"] = json!({"workflowHandle":{"properties":{
        "sessionId":false,"pageId":false,"workflowId":false
    }}});
    match scope {
        WorkflowScope::SessionPage => {
            schema["dependentRequired"] = json!({
                "sessionId":["pageId"],
                "pageId":["sessionId"]
            });
            if schema["properties"].get("workflowId").is_some() {
                schema["dependentRequired"]["workflowId"] = json!(["sessionId", "pageId"]);
            }
        }
        WorkflowScope::SessionPageWorkflow => {
            schema["dependentRequired"] = json!({
                "sessionId":["pageId","workflowId"],
                "pageId":["sessionId","workflowId"],
                "workflowId":["sessionId","pageId"]
            });
        }
        // The tool's own dispatch requires exactly one of its explicit ids.
        WorkflowScope::Workflow => {}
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
                "allowBestMatch":{"type":"boolean"},
                "snapshotRef":nullable(string(1, 32))
            }),
            &[],
        ),
    );
    patched.insert("WaitCondition".to_owned(), advertised_wait_condition());
    patched.insert(
        "TargetSpec".to_owned(),
        json!({
            "type":"object",
            "description":"{css}, {role,accessibleName}, or {snapshotRef} from a11y_snapshot."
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
            "description":"{snapshotRef} from a11y_snapshot, or role+accessibleName."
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
pub(super) fn advertised_wait_condition() -> Value {
    let variants = wait_conditions();
    let mut requirements = Vec::new();
    for variant in &variants {
        let properties = &variant["properties"];
        let kind = properties["kind"]["const"].as_str().unwrap();
        let required: Vec<String> = variant["required"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .filter(|key| *key != "kind")
            .map(|key| {
                if let Some(values) = properties[key]["enum"].as_array() {
                    let values: Vec<&str> = values.iter().filter_map(Value::as_str).collect();
                    format!("{key}={}", values.join("|"))
                } else {
                    key.to_owned()
                }
            })
            .collect();
        requirements.push(format!("{kind}:{}", required.join(",")));
    }
    json!({"type":"object","required":["kind"],
        "description":format!("Required per kind: {}; matcher={{kind:exact|contains|regex,value:string}}.", requirements.join("; "))})
}
