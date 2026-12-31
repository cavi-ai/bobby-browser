//! `workflow_save`: the completed actions and waits a session ran on this
//! connection, written as a workflow file that `workflow_run` replays.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::sync::Mutex;

use serde_json::{json, Map, Value};

/// Tools a saved workflow replays; reads and failed calls are not kept.
const REPLAYED: &[&str] = &[
    "click",
    "control_action",
    "intent_complete_form",
    "intent_dismiss_obstruction",
    "intent_enter_code",
    "intent_fill",
    "intent_follow",
    "intent_submit_and_verify",
    "intent_wait_for_state",
    "navigate",
    "press_key",
    "type_text",
    "upload_files",
    "wait_for",
];
/// Arguments the run supplies, that pin one call, or that only shape the reply.
const DROPPED_ARGS: &[&str] = &[
    "sessionId",
    "pageId",
    "workflowId",
    "workflowHandle",
    "commandId",
    "attemptId",
    "includePostState",
    "evidenceDetail",
    "callerKey",
    "screenshot",
];
const MAX_SESSIONS: usize = 64;
/// A workflow file holds at most this many steps.
const MAX_STEPS: usize = 32;

/// Whether to record from the dispatch result. Complete form records its raw
/// evidence before the successful result is compacted.
pub(crate) fn records(tool: &str) -> bool {
    tool == "workflow_start" || (tool != "intent_complete_form" && REPLAYED.contains(&tool))
}

#[derive(Clone, Debug)]
pub(crate) struct Recorded {
    tool: String,
    args: Value,
    unresolved_ref: bool,
    sensitive_target: bool,
    sensitive_fields: Vec<bool>,
}

/// Completed replayable calls per session, oldest session evicted first.
#[derive(Default)]
pub(crate) struct Recorder {
    sessions: Mutex<VecDeque<(String, Vec<Recorded>)>>,
}

impl Recorder {
    /// A `workflow_start` with a `url` is kept as the navigate it ran.
    pub(crate) fn record(&self, tool: &str, args: &Value, result: &Value) {
        if result["status"] != "completed" {
            return;
        }
        let (session, step) = if tool == "workflow_start" {
            let (Some(session), Some(url)) = (result["sessionId"].as_str(), args["url"].as_str())
            else {
                return;
            };
            let step = Recorded {
                tool: "navigate".to_owned(),
                args: json!({"url": url}),
                unresolved_ref: false,
                sensitive_target: false,
                sensitive_fields: Vec::new(),
            };
            (session, step)
        } else if REPLAYED.contains(&tool) {
            let Some(session) = args["sessionId"].as_str() else {
                return;
            };
            let evidence = result["evidence"].as_array().map_or(&[][..], Vec::as_slice);
            let mut args = args.clone();
            let unresolved_ref = !retarget(&mut args, evidence);
            let sensitive_target = evidence.iter().any(sensitive_evidence)
                || (tool == "type_text"
                    && !evidence.iter().any(|item| {
                        item["kind"] == "resolution"
                            && item["fingerprint"]["stableAttributes"]["type"].is_string()
                    }));
            let sensitive_fields = if tool == "intent_complete_form" {
                evidence
                    .split(|item| {
                        item["kind"] == "configuration" && item["name"] == "completeFormField"
                    })
                    .skip(1)
                    .map(|items| items.iter().any(sensitive_evidence))
                    .collect()
            } else {
                Vec::new()
            };
            let step = Recorded {
                tool: tool.to_owned(),
                args,
                unresolved_ref,
                sensitive_target,
                sensitive_fields,
            };
            (session, step)
        } else {
            return;
        };
        let Ok(mut sessions) = self.sessions.lock() else {
            return;
        };
        let index = match sessions.iter().position(|(id, _)| id == session) {
            Some(index) => index,
            None => {
                if sessions.len() == MAX_SESSIONS {
                    sessions.pop_front();
                }
                sessions.push_back((session.to_owned(), Vec::new()));
                sessions.len() - 1
            }
        };
        // One past the limit is kept so a save refuses instead of truncating.
        let steps = &mut sessions[index].1;
        if steps.len() <= MAX_STEPS {
            steps.push(step);
        }
    }

    pub(crate) fn forget(&self, session: &str) {
        if let Ok(mut sessions) = self.sessions.lock() {
            sessions.retain(|(id, _)| id != session);
        }
    }

    pub(crate) fn steps(&self, session: &str) -> Vec<Recorded> {
        self.sessions
            .lock()
            .ok()
            .and_then(|sessions| {
                sessions
                    .iter()
                    .find(|(id, _)| id == session)
                    .map(|(_, steps)| steps.clone())
            })
            .unwrap_or_default()
    }
}

fn resolution(item: &Value) -> Option<Value> {
    let (target, fingerprint) = match item["kind"].as_str()? {
        "resolution" => (&item["target"], &item["fingerprint"]),
        "controlAction" => (&item["action"]["target"], &Value::Null),
        _ => return None,
    };
    let named = |role: &Value, name: &Value| {
        let role = role.as_str().filter(|role| !role.is_empty())?;
        let name = name.as_str().filter(|name| !name.is_empty())?;
        Some(json!({"role": role, "accessibleName": name}))
    };
    if fingerprint["frame"].is_string()
        && !target["framePath"]
            .as_array()
            .is_some_and(|path| !path.is_empty())
    {
        return None;
    }
    let mut resolved = named(&target["role"], &target["accessibleName"])
        .or_else(|| named(&fingerprint["role"], &fingerprint["name"]))?;
    if let Some(ordinal) = target.get("ordinal").filter(|ordinal| !ordinal.is_null()) {
        resolved["ordinal"] = ordinal.clone();
    }
    for key in ["framePath", "shadowPath"] {
        if let Some(path) = target[key].as_array().filter(|path| !path.is_empty()) {
            resolved[key] = json!(path);
        }
    }
    Some(resolved)
}

pub(crate) struct Saved {
    pub(crate) definition: Value,
    /// Steps left out because a snapshot ref has no replayable target.
    pub(crate) skipped: Vec<Value>,
}

/// The workflow file for `recorded`. Values equal to a `named` input become
/// its ref, URLs on the first navigate's origin follow a `baseUrl` input, and
/// values typed into secret fields become inputs with no default.
pub(crate) fn build(
    name: &str,
    description: Option<&str>,
    named: &Map<String, Value>,
    recorded: &[Recorded],
) -> Result<Saved, String> {
    if recorded.len() > MAX_STEPS {
        return Err(format!(
            "a workflow file holds at most {MAX_STEPS} steps and this session ran more"
        ));
    }
    let base_url = recorded
        .iter()
        .find(|step| step.tool == "navigate")
        .and_then(|step| step.args["url"].as_str())
        .and_then(origin)
        .filter(|origin| !origin.contains('@'));
    let mut inputs: Map<String, Value> = named
        .iter()
        .map(|(name, value)| (name.clone(), json!({"type":json_type(value)})))
        .collect();
    let mut secrets = Vec::new();
    let mut skipped = Vec::new();
    let mut steps = Vec::new();
    for step in recorded {
        let mut args = step.args.clone();
        if step.unresolved_ref {
            hide_secrets(step, &mut args, named, &mut Map::new(), &mut secrets);
            skipped.push(json!({"tool": step.tool, "reason": "its snapshot ref could not be converted to a replayable target"}));
            continue;
        }
        if let Some(fields) = args.as_object_mut() {
            for key in DROPPED_ARGS {
                fields.remove(*key);
            }
        }
        hide_secrets(step, &mut args, named, &mut inputs, &mut secrets);
        steps.push((step.tool.clone(), args));
    }
    if steps.is_empty() {
        return Err("this session ran no completed actions to save".to_owned());
    }
    for (input, value) in named {
        let secret = types::identifier_names_a_secret(input)
            || value
                .as_str()
                .is_some_and(|text| secrets.iter().any(|secret| secret == text));
        if !secret {
            inputs[input]["default"] = value.clone();
        }
    }
    let base_url = base_url.filter(|_| !inputs.contains_key("baseUrl"));
    let mut rebased = false;
    let steps: Vec<Value> = steps
        .into_iter()
        .enumerate()
        .map(|(index, (tool, mut args))| {
            for (input, value) in named {
                replace_value(&mut args, value, input);
            }
            if let Some(base) = &base_url {
                rebased |= rebase(&mut args, base);
            }
            json!({"id": format!("{}{}", camel(&tool), index + 1), "tool": tool, "args": args})
        })
        .collect();
    if let (true, Some(base)) = (rebased, base_url) {
        inputs.insert(
            "baseUrl".to_owned(),
            json!({"type":"string","default":base}),
        );
    }
    let mut definition = json!({"name": name, "steps": steps});
    if let Some(description) = description {
        definition["description"] = json!(description);
    }
    if !inputs.is_empty() {
        definition["inputs"] = Value::Object(inputs);
    }
    Ok(Saved {
        definition,
        skipped,
    })
}

/// Use the observed target or wait condition with its original scope. Refuse
/// other refs rather than matching them to unrelated evidence.
fn retarget(args: &mut Value, evidence: &[Value]) -> bool {
    if let Some(target) = args
        .get_mut("target")
        .filter(|target| target["snapshotRef"].is_string())
    {
        let Some(resolved) = evidence.iter().find_map(resolution) else {
            return false;
        };
        *target = resolved;
    }
    if let Some(condition) = args
        .get_mut("condition")
        .filter(|value| has_snapshot_ref(value))
    {
        let Some(observed) = evidence.iter().find(|item| item["kind"] == "wait") else {
            return false;
        };
        if !observed["condition"].is_object() {
            return false;
        }
        *condition = observed["condition"].clone();
    }
    !has_snapshot_ref(args)
}

fn has_snapshot_ref(value: &Value) -> bool {
    match value {
        Value::Object(fields) => {
            fields.get("snapshotRef").is_some_and(Value::is_string)
                || fields.values().any(has_snapshot_ref)
        }
        Value::Array(items) => items.iter().any(has_snapshot_ref),
        _ => false,
    }
}

fn sensitive_evidence(item: &Value) -> bool {
    match item["kind"].as_str() {
        Some("resolution") => {
            sensitive_metadata(&item["target"])
                || types::identifier_names_a_secret(
                    item["fingerprint"]["name"].as_str().unwrap_or_default(),
                )
                || sensitive_attributes(&item["fingerprint"]["stableAttributes"])
        }
        Some("controlAction") => {
            item["action"]["state"]["kind"] == "redacted"
                || sensitive_metadata(&item["action"]["target"])
        }
        _ => false,
    }
}

fn hide_secrets(
    step: &Recorded,
    args: &mut Value,
    named: &Map<String, Value>,
    inputs: &mut Map<String, Value>,
    secrets: &mut Vec<String>,
) {
    if step.tool == "intent_enter_code" {
        if let Some(code) = args.get_mut("code") {
            hide(code, "code", TYPED_SECRET, named, inputs, secrets);
        }
    }
    let targets = [args.get("target"), args.get("hints")];
    let label = targets
        .into_iter()
        .flatten()
        .map(labels)
        .chain(
            args.get("purpose")
                .and_then(Value::as_str)
                .map(str::to_owned),
        )
        .collect::<Vec<_>>()
        .join(" ");
    let sensitive = step.sensitive_target
        || types::identifier_names_a_secret(&label)
        || targets.into_iter().flatten().any(sensitive_metadata)
        || args["selector"]
            .as_str()
            .is_some_and(types::identifier_names_a_secret);
    if sensitive {
        let key = if step.tool == "control_action" {
            "action"
        } else {
            "value"
        };
        if let Some(value) = args.get_mut(key) {
            let label = if label.is_empty() {
                "typed value"
            } else {
                &label
            };
            hide(value, label, TYPED_SECRET, named, inputs, secrets);
        }
    }
    let shared_hints = args["hints"].clone();
    for (index, field) in args
        .get_mut("fields")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
        .enumerate()
    {
        let label = labels(field);
        if sensitive_metadata(field)
            || sensitive_metadata(&field["hints"])
            || sensitive_metadata(&shared_hints)
            || step.sensitive_fields.get(index) == Some(&true)
        {
            if let Some(value) = field.get_mut("value") {
                hide(value, &label, TYPED_SECRET, named, inputs, secrets);
            }
        }
    }
    walk(args, &mut |value| {
        if !value.as_str().is_some_and(credential_url) {
            return false;
        }
        hide(value, "url", URL_SECRET, named, inputs, secrets);
        true
    });
}

/// Whether an absolute URL holds userinfo in its authority or discloses a
/// secret in its path, query or fragment.
fn credential_url(text: &str) -> bool {
    // The browser removes these characters before parsing the scheme and authority.
    let trimmed = text.trim_matches(|c| c <= '\u{20}');
    let normalized = if trimmed.contains(['\t', '\r', '\n']) {
        Cow::Owned(trimmed.replace(['\t', '\r', '\n'], ""))
    } else {
        Cow::Borrowed(trimmed)
    };
    let Some((scheme, rest)) = normalized.split_once("://") else {
        return false;
    };
    if scheme.is_empty() || !scheme.chars().all(|c| c.is_ascii_alphanumeric()) {
        return false;
    }
    let has_userinfo = if scheme.eq_ignore_ascii_case("file") {
        false
    } else {
        let special = matches!(
            scheme.to_ascii_lowercase().as_str(),
            "http" | "https" | "ws" | "wss" | "ftp"
        );
        let authority = if special {
            let rest = rest.trim_start_matches(['/', '\\']);
            &rest[..rest.find(['/', '\\', '?', '#']).unwrap_or(rest.len())]
        } else {
            &rest[..rest.find(['/', '?', '#']).unwrap_or(rest.len())]
        };
        authority
            .rsplit_once('@')
            .is_some_and(|(userinfo, _)| !userinfo.is_empty())
    };
    let contains_secret = worker_pool::secret_material::contains_secret_material;
    has_userinfo
        || contains_secret(text)
        || (text.contains('%')
            && contains_secret(&percent_encoding::percent_decode_str(text).decode_utf8_lossy()))
}

/// The names a target, hints or form field gives its control.
fn labels(value: &Value) -> String {
    [
        "accessibleName",
        "label",
        "name",
        "purpose",
        "testId",
        "css",
    ]
    .iter()
    .filter_map(|key| value.get(*key).and_then(Value::as_str))
    .collect::<Vec<_>>()
    .join(" ")
}

fn sensitive_metadata(value: &Value) -> bool {
    types::identifier_names_a_secret(&labels(value)) || sensitive_attributes(&value["attributes"])
}

fn sensitive_attributes(attributes: &Value) -> bool {
    ["type", "id", "name", "placeholder", "aria-label"]
        .into_iter()
        .filter_map(|key| attributes[key].as_str())
        .any(types::identifier_names_a_secret)
        || attributes["autocomplete"].as_str().is_some_and(|value| {
            value.split_ascii_whitespace().any(|token| {
                let token = token.to_ascii_lowercase();
                token.starts_with("cc-") || types::identifier_names_a_secret(&token)
            })
        })
}

const TYPED_SECRET: &str = "Typed into a secret field; never saved.";
const URL_SECRET: &str = "A URL that carries a credential; never saved.";

/// Replaces a secret string, or the `value` of a form field value object,
/// with an input that has no default and carries `description`.
fn hide(
    value: &mut Value,
    label: &str,
    description: &str,
    named: &Map<String, Value>,
    inputs: &mut Map<String, Value>,
    secrets: &mut Vec<String>,
) {
    let value = match value {
        Value::Object(fields) => match fields.get_mut("value") {
            Some(inner) => inner,
            None => return,
        },
        value => value,
    };
    let Some(text) = value.as_str().filter(|text| !text.is_empty()) else {
        return;
    };
    secrets.push(text.to_owned());
    let name = named
        .iter()
        .find(|(_, value)| value.as_str() == Some(text))
        .map_or_else(|| input_name(label, inputs), |(name, _)| name.clone());
    inputs.insert(
        name.clone(),
        json!({"type":"string","description":description}),
    );
    *value = json!({"$input": name});
}

/// A free input name in camel case from `label`'s words.
fn input_name(label: &str, taken: &Map<String, Value>) -> String {
    let mut base = String::new();
    for word in label
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
    {
        if base.is_empty() {
            if word.starts_with(|c: char| c.is_ascii_alphabetic()) {
                base.push_str(&word.to_ascii_lowercase());
            }
        } else {
            let mut chars = word.chars();
            if let Some(first) = chars.next() {
                base.push(first.to_ascii_uppercase());
                base.extend(chars.map(|c| c.to_ascii_lowercase()));
            }
        }
    }
    base.truncate(28);
    if base.is_empty() {
        base.push_str("secret");
    }
    let mut name = base.clone();
    let mut next = 2;
    while taken.contains_key(&name) {
        name = format!("{base}{next}");
        next += 1;
    }
    name
}

fn walk(value: &mut Value, visit: &mut dyn FnMut(&mut Value) -> bool) {
    if visit(value) {
        return;
    }
    match value {
        Value::Object(fields) if !fields.contains_key("$input") => {
            for field in fields.values_mut() {
                walk(field, visit);
            }
        }
        Value::Array(items) => {
            for item in items {
                walk(item, visit);
            }
        }
        _ => {}
    }
}

fn replace_value(args: &mut Value, named: &Value, input: &str) {
    if named.is_null() || named.as_str() == Some("") {
        return;
    }
    walk(args, &mut |value| {
        if value == named {
            *value = json!({"$input": input});
            return true;
        }
        false
    });
}

/// URLs on `base` become the `baseUrl` input and their path; true when any did.
fn rebase(args: &mut Value, base: &str) -> bool {
    let mut rebased = false;
    walk(args, &mut |value| {
        let Some(rest) = value.as_str().and_then(|text| text.strip_prefix(base)) else {
            return false;
        };
        if !(rest.is_empty() || rest.starts_with(['/', '?', '#'])) {
            return false;
        }
        *value = if rest.is_empty() {
            json!({"$input":"baseUrl"})
        } else {
            json!({"$input":"baseUrl","suffix":rest})
        };
        rebased = true;
        true
    });
    rebased
}

fn origin(url: &str) -> Option<String> {
    let host = url.find("://")? + 3;
    let end = url[host..]
        .find(['/', '?', '#'])
        .map_or(url.len(), |index| host + index);
    (end > host).then(|| url[..end].to_owned())
}

fn camel(tool: &str) -> String {
    let mut name = String::new();
    for (index, word) in tool.split('_').enumerate() {
        let mut chars = word.chars();
        if let Some(first) = chars.next() {
            if index == 0 {
                name.push(first);
            } else {
                name.push(first.to_ascii_uppercase());
            }
            name.extend(chars);
        }
    }
    name
}

fn json_type(value: &Value) -> &'static str {
    match value {
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
        Value::String(_) | Value::Null => "string",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recorded(recorder: &Recorder) -> Vec<Recorded> {
        recorder.steps("s1")
    }

    #[test]
    fn a_session_saves_as_a_workflow_that_holds_no_selectors_or_secrets() {
        let recorder = Recorder::default();
        let ok = json!({"status":"completed","sessionId":"s1"});
        recorder.record(
            "workflow_start",
            &json!({"url":"http://127.0.0.1:4100/join?from=home"}),
            &ok,
        );
        recorder.record(
            "intent_complete_form",
            &json!({"sessionId":"s1","pageId":"p1","purpose":"join","fields":[
                {"name":"Name","value":{"kind":"setText","value":"Ada"}},
                {"name":"Password","value":{"kind":"setText","value":"hunter2-local"}}]}),
            &ok,
        );
        recorder.record(
            "click",
            &json!({"sessionId":"s1","pageId":"p1","selector":"#agree","commandId":"c1"}),
            &json!({"status":"completed","evidence":[{"kind":"resolution","target":{"css":"#agree"},
                "fingerprint":{"pageId":"p1","role":null,"name":null}}]}),
        );
        recorder.record(
            "control_action",
            &json!({"sessionId":"s1","target":{"snapshotRef":"e4","role":"","accessibleName":""},"action":{"kind":"activate"}}),
            &json!({"status":"completed","evidence":[{"kind":"resolution",
                "target":{"role":"button","accessibleName":"Join","ordinal":1,"css":null},
                "fingerprint":{"pageId":"p1","role":"button","name":"Join"}}]}),
        );
        recorder.record("page_health", &json!({"sessionId":"s1"}), &ok);
        recorder.record(
            "navigate",
            &json!({"sessionId":"s1","url":"http://127.0.0.1:4100/late"}),
            &json!({"status":"failed"}),
        );
        recorder.record(
            "control_action",
            &json!({"sessionId":"s1","target":{"snapshotRef":"e9","role":"","accessibleName":""},"action":"click"}),
            &ok,
        );
        recorder.record(
            "wait_for",
            &json!({"sessionId":"s1","condition":{"kind":"urlContains","value":"http://127.0.0.1:4100/welcome"}}),
            &ok,
        );

        let saved = build(
            "join",
            None,
            json!({"name":"Ada"}).as_object().unwrap(),
            &recorded(&recorder),
        )
        .unwrap();

        let text = saved.definition.to_string();
        assert!(
            !text.contains("hunter2-local") && !text.contains("snapshotRef"),
            "{text}"
        );
        assert_eq!(
            saved.skipped,
            [
                json!({"tool":"control_action","reason":"its snapshot ref could not be converted to a replayable target"})
            ]
        );
        assert_eq!(
            saved.definition,
            json!({"name":"join",
                "inputs":{
                    "password":{"type":"string","description":"Typed into a secret field; never saved."},
                    "name":{"type":"string","default":"Ada"},
                    "baseUrl":{"type":"string","default":"http://127.0.0.1:4100"}},
                "steps":[
                    {"id":"navigate1","tool":"navigate","args":{"url":{"$input":"baseUrl","suffix":"/join?from=home"}}},
                    {"id":"intentCompleteForm2","tool":"intent_complete_form","args":{"purpose":"join","fields":[
                        {"name":"Name","value":{"kind":"setText","value":{"$input":"name"}}},
                        {"name":"Password","value":{"kind":"setText","value":{"$input":"password"}}}]}},
                    {"id":"click3","tool":"click","args":{"selector":"#agree"}},
                    {"id":"controlAction4","tool":"control_action","args":{
                        "target":{"role":"button","accessibleName":"Join","ordinal":1},"action":{"kind":"activate"}}},
                    {"id":"waitFor5","tool":"wait_for","args":{"condition":{"kind":"urlContains",
                        "value":{"$input":"baseUrl","suffix":"/welcome"}}}}]})
        );
        crate::workflows::parse("join", saved.definition.to_string().as_bytes()).unwrap();
    }

    #[test]
    fn a_url_that_carries_a_credential_is_saved_as_an_input_with_no_default() {
        let recorder = Recorder::default();
        let ok = json!({"status":"completed","sessionId":"s1"});
        recorder.record(
            "workflow_start",
            &json!({"url":"http://127.0.0.1:4100/join?token=tok-4f9a2c71"}),
            &ok,
        );
        recorder.record(
            "navigate",
            &json!({"sessionId":"s1","url":"http://ada:hunter2-local@127.0.0.1:4100/files"}),
            &ok,
        );
        recorder.record(
            "navigate",
            &json!({"sessionId":"s1","url":"http://127.0.0.1:4100/home?tab=token"}),
            &ok,
        );
        recorder.record(
            "navigate",
            &json!({"sessionId":"s1","url":"http://127.0.0.1:4100/join?%74oken=sample-credential-42"}),
            &ok,
        );

        let saved = build("join", None, &Map::new(), &recorded(&recorder)).unwrap();

        let text = saved.definition.to_string();
        assert!(
            !text.contains("tok-4f9a2c71")
                && !text.contains("hunter2-local")
                && !text.contains("sample-credential-42"),
            "{text}"
        );
        assert_eq!(
            saved.definition,
            json!({"name":"join",
                "inputs":{
                    "url":{"type":"string","description":URL_SECRET},
                    "url2":{"type":"string","description":URL_SECRET},
                    "url3":{"type":"string","description":URL_SECRET},
                    "baseUrl":{"type":"string","default":"http://127.0.0.1:4100"}},
                "steps":[
                    {"id":"navigate1","tool":"navigate","args":{"url":{"$input":"url"}}},
                    {"id":"navigate2","tool":"navigate","args":{"url":{"$input":"url2"}}},
                    {"id":"navigate3","tool":"navigate","args":{"url":{"$input":"baseUrl","suffix":"/home?tab=token"}}},
                    {"id":"navigate4","tool":"navigate","args":{"url":{"$input":"url3"}}}]})
        );
        crate::workflows::parse("join", saved.definition.to_string().as_bytes()).unwrap();
    }

    #[test]
    fn a_url_with_username_only_authority_is_saved_as_an_input_with_no_default() {
        let recorder = Recorder::default();
        let ok = json!({"status":"completed","sessionId":"s1"});
        recorder.record(
            "workflow_start",
            &json!({"url":"https://my-api-token@127.0.0.1:4100/join"}),
            &ok,
        );

        let saved = build("join", None, &Map::new(), &recorded(&recorder)).unwrap();
        let text = saved.definition.to_string();
        assert!(!text.contains("my-api-token"), "{text}");
        assert_eq!(
            saved.definition,
            json!({"name":"join",
                "inputs":{
                    "url":{"type":"string","description":URL_SECRET}},
                "steps":[
                    {"id":"navigate1","tool":"navigate","args":{"url":{"$input":"url"}}}]})
        );
        assert!(saved.definition["inputs"]["url"].get("default").is_none());
        crate::workflows::parse("join", saved.definition.to_string().as_bytes()).unwrap();

        assert!(credential_url("http:///demo-user@127.0.0.1/join"));
        assert!(credential_url("http://\t/demo-user@127.0.0.1/join"));
        assert!(credential_url("sftp://alice:demo\\word@example.test/inbox"));
        assert!(!credential_url("http://127.0.0.1\\@alice"));
        assert!(!credential_url("file:///team@local/report.html"));
    }

    #[test]
    fn browser_normalized_url_userinfo_never_becomes_a_saved_default() {
        for url in [
            " https://demo-user@127.0.0.1:4100/join",
            "ht\ttps://demo-user@127.0.0.1:4100/join",
            "https:/\n/demo-user@127.0.0.1:4100/join",
        ] {
            let recorder = Recorder::default();
            recorder.record(
                "workflow_start",
                &json!({"url": url}),
                &json!({"status":"completed","sessionId":"s1"}),
            );
            let named = json!({"destination": url});
            let saved = build(
                "join",
                None,
                named.as_object().unwrap(),
                &recorded(&recorder),
            )
            .unwrap();
            assert_eq!(
                saved.definition["inputs"]["destination"],
                json!({"type":"string","description":URL_SECRET})
            );
            assert_eq!(
                saved.definition["steps"][0]["args"]["url"],
                json!({"$input":"destination"})
            );
        }
    }

    #[test]
    fn a_save_refuses_an_empty_or_overlong_session() {
        let recorder = Recorder::default();
        assert!(build("x", None, &Map::new(), &recorder.steps("s1")).is_err());
        for _ in 0..40 {
            recorder.record(
                "press_key",
                &json!({"sessionId":"s1","key":"Tab"}),
                &json!({"status":"completed"}),
            );
        }
        assert_eq!(recorder.steps("s1").len(), MAX_STEPS + 1);
        assert!(build("x", None, &Map::new(), &recorder.steps("s1")).is_err());
        recorder.forget("s1");
        assert!(recorder.steps("s1").is_empty());
    }

    #[test]
    fn a_save_requires_inputs_for_unclassified_typing_and_sensitive_form_controls() {
        let recorder = Recorder::default();
        recorder.record(
            "type_text",
            &json!({"sessionId":"s1","selector":"#field","value":"synthetic-password"}),
            &json!({"status":"completed","evidence":[{"kind":"resolution","target":{"css":"#field"}}]}),
        );
        recorder.record(
            "intent_complete_form",
            &json!({"sessionId":"s1","fields":[
                {"name":"Card number","value":{"kind":"setText","value":"synthetic-card"}},
                {"name":"Unlabeled","value":{"kind":"setText","value":"synthetic-code"}},
                {"name":"City","value":{"kind":"setText","value":"Paris"}}]}),
            &json!({"status":"completed","evidence":[
                {"kind":"configuration","name":"completeFormField","value":"Card number"},
                {"kind":"configuration","name":"completeFormField","value":"Unlabeled"},
                {"kind":"resolution","fingerprint":{"stableAttributes":{"autocomplete":"one-time-code"}}},
                {"kind":"configuration","name":"completeFormField","value":"City"}]}),
        );
        let named = json!({"card":"synthetic-card","typedValue":"Paris"});
        let saved = build(
            "pay",
            None,
            named.as_object().unwrap(),
            &recorded(&recorder),
        )
        .unwrap();
        let definition = saved.definition;
        assert_eq!(
            definition["steps"][0]["args"]["value"],
            json!({"$input":"typedValue2"})
        );
        assert_eq!(definition["inputs"]["typedValue"]["default"], "Paris");
        for name in ["typedValue2", "card", "unlabeled"] {
            assert_eq!(definition["inputs"][name]["type"], "string");
            assert!(definition["inputs"][name].get("default").is_none());
        }
        assert!(!definition.to_string().contains("synthetic-"));
        crate::workflows::parse("pay", definition.to_string().as_bytes()).unwrap();
    }

    #[test]
    fn snapshot_targets_keep_scope_and_waits_use_the_observed_condition() {
        let recorder = Recorder::default();
        let scope = json!([{"role":"iframe","accessibleName":"Payment","ordinal":0}]);
        let target = json!({"role":"button","accessibleName":"Continue","framePath":scope});
        recorder.record(
            "control_action",
            &json!({"sessionId":"s1","target":{"snapshotRef":"e1"},"action":{"kind":"activate"}}),
            &json!({"status":"completed","evidence":[{"kind":"controlAction","action":{"target":target}}]}),
        );
        let condition = json!({"kind":"all","conditions":[
            {"kind":"element","target":target,"state":"visible"},
            {"kind":"element","target":{"role":"textbox","accessibleName":"Email"},"state":"enabled"}]});
        recorder.record(
            "wait_for",
            &json!({"sessionId":"s1","condition":{"kind":"all","conditions":[
                {"kind":"element","target":{"snapshotRef":"e1"},"state":"visible"},
                {"kind":"element","target":{"snapshotRef":"e2"},"state":"enabled"}]},"timeoutMs":100}),
            &json!({"status":"completed","evidence":[{"kind":"wait","condition":condition}]}),
        );
        recorder.record(
            "intent_follow",
            &json!({"sessionId":"s1","hints":{"snapshotRef":"e1"}}),
            &json!({"status":"completed"}),
        );
        let saved = build("scoped", None, &Map::new(), &recorded(&recorder)).unwrap();
        assert_eq!(saved.definition["steps"][0]["args"]["target"], target);
        assert_eq!(saved.definition["steps"][1]["args"]["condition"], condition);
        assert_eq!(saved.skipped.len(), 1);
        assert!(!saved.definition.to_string().contains("snapshotRef"));
    }
}
