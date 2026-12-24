//! `workflow_save`: the completed actions and waits a session ran on this
//! connection, written as a workflow file that `workflow_run` replays.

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

/// Whether a call of `tool` can become a saved step.
pub(crate) fn records(tool: &str) -> bool {
    tool == "workflow_start" || REPLAYED.contains(&tool)
}

#[derive(Clone, Debug)]
pub(crate) struct Recorded {
    tool: String,
    args: Value,
    /// The role, accessible name and ordinal the call's target resolved to.
    resolved: Option<Value>,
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
                resolved: None,
            };
            (session, step)
        } else if REPLAYED.contains(&tool) {
            let Some(session) = args["sessionId"].as_str() else {
                return;
            };
            let step = Recorded {
                tool: tool.to_owned(),
                args: args.clone(),
                resolved: resolution(result),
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

fn resolution(value: &Value) -> Option<Value> {
    match value {
        Value::Object(fields) if fields.get("kind") == Some(&json!("resolution")) => {
            let named = |role: &Value, name: &Value| {
                let role = role.as_str().filter(|role| !role.is_empty())?;
                let name = name.as_str().filter(|name| !name.is_empty())?;
                Some(json!({"role": role, "accessibleName": name}))
            };
            let target = fields.get("target").unwrap_or(&Value::Null);
            let fingerprint = fields.get("fingerprint").unwrap_or(&Value::Null);
            let mut resolved = named(&target["role"], &target["accessibleName"])
                .or_else(|| named(&fingerprint["role"], &fingerprint["name"]))?;
            if let Some(ordinal) = target.get("ordinal").filter(|ordinal| !ordinal.is_null()) {
                resolved["ordinal"] = ordinal.clone();
            }
            Some(resolved)
        }
        Value::Object(fields) => fields.values().find_map(resolution),
        Value::Array(items) => items.iter().find_map(resolution),
        _ => None,
    }
}

pub(crate) struct Saved {
    pub(crate) definition: Value,
    /// Steps left out because their target has no role and name to replay.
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
        .and_then(origin);
    let mut inputs = Map::new();
    let mut secrets = Vec::new();
    let mut skipped = Vec::new();
    let mut steps = Vec::new();
    for step in recorded {
        let mut args = step.args.clone();
        if let Some(fields) = args.as_object_mut() {
            for key in DROPPED_ARGS {
                fields.remove(*key);
            }
        }
        if !retarget(&mut args, step.resolved.as_ref()) {
            skipped.push(json!({"tool": step.tool, "reason": "its snapshot ref resolved to no role and accessible name"}));
            continue;
        }
        hide_secrets(&step.tool, &mut args, &mut inputs, &mut secrets);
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
        let mut declared = json!({"type": json_type(value)});
        if !secret {
            declared["default"] = value.clone();
        }
        inputs.insert(input.clone(), declared);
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

/// A snapshot ref names an element of one snapshot, so it becomes the role,
/// name and ordinal it resolved to; false when there is none. Selectors the
/// caller wrote are kept as written.
fn retarget(args: &mut Value, resolved: Option<&Value>) -> bool {
    let Some(target) = args.get_mut("target") else {
        return true;
    };
    if target.get("snapshotRef").is_none_or(Value::is_null) {
        return true;
    }
    let Some(resolved) = resolved else {
        return false;
    };
    *target = resolved.clone();
    true
}

fn hide_secrets(
    tool: &str,
    args: &mut Value,
    inputs: &mut Map<String, Value>,
    secrets: &mut Vec<String>,
) {
    if tool == "intent_enter_code" {
        if let Some(code) = args.get_mut("code") {
            hide(code, "code", inputs, secrets);
        }
    }
    let label = [args.get("target"), args.get("hints")]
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
    if types::identifier_names_a_secret(&label) {
        if let Some(value) = args.get_mut("value") {
            hide(value, &label, inputs, secrets);
        }
    }
    for field in args
        .get_mut("fields")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
    {
        let label = labels(field);
        if types::identifier_names_a_secret(&label) {
            if let Some(value) = field.get_mut("value") {
                hide(value, &label, inputs, secrets);
            }
        }
    }
}

/// The names a target, hints or form field gives its control.
fn labels(value: &Value) -> String {
    ["accessibleName", "label", "name", "purpose", "testId"]
        .iter()
        .filter_map(|key| value.get(*key).and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Replaces a secret string, or the `value` of a form field value object.
fn hide(
    value: &mut Value,
    label: &str,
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
    let name = input_name(label, inputs);
    inputs.insert(
        name.clone(),
        json!({"type":"string","description":"Typed into a secret field; never saved."}),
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
                json!({"tool":"control_action","reason":"its snapshot ref resolved to no role and accessible name"})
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
}
