//! `workflow_run`: a built-in or file workflow that runs existing tools in a
//! fixed order inside one call. Each tool step goes through `call_tool`, so it
//! keeps that tool's authorization, validation, guards and evidence.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};

use interface_core::{canonical_sha256, IdempotencyReservation, InterfaceResult, RetainedOutcome};
use serde_json::Map;
use types::{
    InterfaceError, InterfaceErrorCode, InterfaceOperation, RequestContext, WireTimestamp,
};

use super::workflow_outcome::{Run, Stop};
use super::*;
use crate::schema::{MAX_WORKFLOW_LINKS, MAX_WORKFLOW_PAGES};
use crate::tool_args::{BuiltinInputs, NamedWorkflow, WorkflowRunArgs, WorkflowSaveArgs};
use crate::workflows::{self, Definition, LoadFailure};

/// File-workflow runs a connection keeps for `runId` reruns.
const MAX_STORED_RUNS: usize = 16;
const HISTORY_BYTES: usize = 8 * MAX_FRAME_BYTES;
const DETAILS_PREFIX: &str = "bobby://workflow-runs/";
const CHUNK_BYTES: usize = MAX_FRAME_BYTES / 8;

/// The settle wait `collectLinks` uses after opening the next page when
/// `next` names none.
fn next_page_settled() -> Value {
    json!({"condition":{"kind":"networkQuiet","idleMs":200,"maxInFlight":0},"timeoutMs":10000})
}

fn failed(code: &str, message: impl Into<String>) -> Value {
    json!({"status":"failed","error":{"code":code,"message":message.into()}})
}

/// A nested file is loaded once per enclosing step, so every iteration
/// executes the same definition whose digest is bound to its results.
type Dependencies = BTreeMap<String, Result<Arc<Definition>, Value>>;

#[derive(Clone)]
struct Binding {
    step: workflows::Fingerprint,
    skipped: bool,
    children: BTreeMap<String, Option<workflows::Fingerprint>>,
}

struct Resume {
    entries: Vec<Value>,
    bindings: Vec<Binding>,
}

struct FileRun {
    value: Value,
    bindings: Vec<Binding>,
    stopped_at: Option<usize>,
}

#[derive(Clone, serde::Serialize)]
pub(super) struct HttpWorkflowOutcome(Value);

impl RetainedOutcome for HttpWorkflowOutcome {
    fn releases_reservation(&self) -> bool {
        false
    }

    fn safety_relevant(&self) -> bool {
        self.uncertain()
    }

    fn uncertain(&self) -> bool {
        self.0["status"] == "needsReconciliation"
    }
}

pub(super) struct StoredRun {
    run_id: String,
    workflow: String,
    workflow_id: types::WorkflowId,
    session_id: types::SessionId,
    page_id: types::PageId,
    // HTTP runs are bound to the authenticated server, independent of MCP handshakes.
    pub(super) generation: Option<u64>,
    details_id: uuid::Uuid,
    replay_blocked: bool,
    // Store the serialized, redacted result once, both for detail reads and
    // reruns. In particular, do not keep an unbounded tree of cloned Values.
    content: Box<str>,
    bindings: Vec<Binding>,
    stopped_at: Option<usize>,
}

/// Every `{name, url}` pair on a link node, in document order.
fn links_in(value: &Value, out: &mut Vec<(String, String)>) {
    match value {
        Value::Object(map) => {
            if map.get("role").and_then(Value::as_str) == Some("link") {
                if let Some(url) = map.get("url").and_then(Value::as_str) {
                    let name = map
                        .get("name")
                        .or_else(|| map.get("target")?.get("accessibleName"))
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    out.push((name.to_owned(), url.to_owned()));
                }
            }
            map.values().for_each(|child| links_in(child, out));
        }
        Value::Array(items) => items.iter().for_each(|child| links_in(child, out)),
        _ => {}
    }
}

/// A built-in workflow's inputs, or why they do not fit it.
fn builtin_inputs(
    workflow: NamedWorkflow,
    inputs: &Map<String, Value>,
) -> Result<BuiltinInputs, String> {
    let inputs: BuiltinInputs = serde_json::from_value(Value::Object(inputs.clone()))
        .map_err(|error| format!("{} inputs: {error}", workflow.as_str()))?;
    let allowed: &[&str] = match workflow {
        NamedWorkflow::FillForm => &["url", "fields", "submit", "screenshot"],
        NamedWorkflow::ExtractPage => &["url", "fields"],
        NamedWorkflow::CollectLinks => &["url", "list", "next", "maxPages"],
    };
    let given = [
        ("url", inputs.url.is_some()),
        ("fields", inputs.fields.is_some()),
        ("submit", inputs.submit.is_some()),
        ("screenshot", inputs.screenshot.is_some()),
        ("list", inputs.list.is_some()),
        ("next", inputs.next.is_some()),
        ("maxPages", inputs.max_pages.is_some()),
    ];
    if let Some((name, _)) = given
        .iter()
        .find(|(name, set)| *set && !allowed.contains(name))
    {
        return Err(format!("`{name}` is not an input of {}", workflow.as_str()));
    }
    let required = match workflow {
        NamedWorkflow::FillForm | NamedWorkflow::ExtractPage => ("fields", inputs.fields.is_some()),
        NamedWorkflow::CollectLinks => ("list", inputs.list.is_some()),
    };
    if !required.1 {
        return Err(format!("input `{}` is required", required.0));
    }
    if inputs
        .max_pages
        .is_some_and(|pages| !(1..=MAX_WORKFLOW_PAGES).contains(&pages))
    {
        return Err(format!("maxPages is 1 to {MAX_WORKFLOW_PAGES}"));
    }
    Ok(inputs)
}

/// What a file-workflow run needs besides its definition.
struct Frame<'a> {
    id: &'a Value,
    scope: &'a Value,
    workflow_id: &'a types::WorkflowId,
    depth: usize,
    calls: &'a AtomicUsize,
}

type Boxed<'a> = Pin<Box<dyn Future<Output = Value> + Send + 'a>>;

impl Server {
    /// Run the same workflow as the MCP tool with the authenticated HTTP request's
    /// deadline. Its idempotency key identifies the whole run, not any one step.
    pub async fn run_http_workflow(
        &self,
        mut context: RequestContext,
        arguments: Value,
    ) -> InterfaceResult<Value> {
        let operation = InterfaceOperation::SubmitCommand;
        self.authorization.authorize(&context, operation)?;
        for capability in required_capabilities("workflow_run").expect("registered tool") {
            self.authorization
                .require_capability(&context, *capability)?;
        }
        let correlation_id = context.correlation_id.clone();
        let request_error = |code, message: &str| InterfaceError {
            code,
            layer: types::ErrorLayer::Interface,
            message: message.to_owned(),
            correlation_id: correlation_id.clone(),
            command_id: None,
            retryable: false,
            retry_after_ms: None,
            reconciliation_required: false,
            required_capability: None,
        };
        let permit = if let Some(key) = context.idempotency_key.take() {
            let digest = canonical_sha256(&arguments).map_err(|_| {
                request_error(
                    InterfaceErrorCode::InvalidRequest,
                    "invalid workflow arguments",
                )
            })?;
            match self
                .http_workflow_requests
                .reserve(
                    context.principal_id.clone(),
                    key,
                    operation,
                    digest,
                    WireTimestamp::now(),
                    context.deadline,
                    correlation_id.clone(),
                )
                .await?
            {
                IdempotencyReservation::Replay(outcome) => return Ok(outcome.0),
                IdempotencyReservation::Acquired(permit) => Some(permit),
            }
        } else {
            None
        };
        let params = json!({"name": "workflow_run", "arguments": arguments});
        let response = HTTP_WORKFLOW_CONTEXT
            .scope(
                context,
                self.call_tool(Value::Null, params, self.operational_metrics.as_ref(), None),
            )
            .await;
        if let Some(mut error) = response
            .pointer("/error/data/interfaceError")
            .and_then(|error| serde_json::from_value::<InterfaceError>(error.clone()).ok())
        {
            if let Some(permit) = permit {
                self.http_workflow_requests.abandon(permit).await;
            }
            error.correlation_id = correlation_id;
            return Err(error);
        }
        if let Some(error) = response.get("error") {
            if let Some(permit) = permit {
                self.http_workflow_requests.abandon(permit).await;
            }
            return Err(request_error(
                InterfaceErrorCode::InvalidRequest,
                error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("workflow run failed"),
            ));
        }
        let result = response
            .pointer("/result/structuredContent")
            .cloned()
            .ok_or_else(|| {
                request_error(InterfaceErrorCode::Internal, "workflow returned no result")
            })?;
        if result["reason"] == "schemaViolation" && result["status"] == "rejected" {
            if let Some(permit) = permit {
                self.http_workflow_requests.abandon(permit).await;
            }
            let pointer = result["pointer"].as_str().unwrap_or("/");
            let constraint = result["constraint"].as_str().unwrap_or("schemaViolation");
            return Err(request_error(
                InterfaceErrorCode::InvalidRequest,
                &format!("Invalid argument at {pointer}: {constraint}"),
            ));
        }
        if let Some(permit) = permit {
            self.http_workflow_requests
                .finish(
                    permit,
                    HttpWorkflowOutcome(result.clone()),
                    WireTimestamp::now(),
                )
                .await?;
        }
        Ok(result)
    }

    /// One tool call with the run's scope added where the tool takes it.
    async fn run_tool(&self, frame: &Frame<'_>, tool: &str, arguments: Value) -> Value {
        if frame.calls.fetch_add(1, Ordering::SeqCst) >= workflows::MAX_RUN_CALLS {
            return failed(
                "workflowTooLong",
                format!(
                    "a run makes at most {} tool calls",
                    workflows::MAX_RUN_CALLS
                ),
            );
        }
        let declared = crate::catalog::descriptor(tool).map(|descriptor| (descriptor.schema)().0);
        let mut merged = json!({});
        for key in ["sessionId", "pageId", "workflowId"] {
            if declared
                .as_ref()
                .is_some_and(|properties| properties.get(key).is_some())
            {
                merged[key] = frame.scope[key].clone();
            }
        }
        for (key, value) in arguments.as_object().into_iter().flatten() {
            merged[key] = value.clone();
        }
        let params = json!({"name":tool,"arguments":merged});
        Run::outcome(self.call_step(frame.id.clone(), params).await)
    }

    /// A named return type keeps the recursion through `call_tool` from
    /// making its future's `Send` depend on itself.
    fn call_step(&self, id: Value, params: Value) -> Boxed<'_> {
        Box::pin(self.call_tool(id, params, None, None))
    }

    async fn builtin_step(
        &self,
        frame: &Frame<'_>,
        run: &mut Run,
        tool: &str,
        arguments: Value,
    ) -> bool {
        let result = self.run_tool(frame, tool, arguments).await;
        run.record(tool, result);
        !run.failed()
    }

    fn run_builtin<'a>(
        &'a self,
        frame: &'a Frame<'a>,
        workflow: NamedWorkflow,
        input: BuiltinInputs,
    ) -> Boxed<'a> {
        Box::pin(async move {
            let mut run = Run::new(workflow.as_str(), frame.workflow_id.clone());
            let opened = match &input.url {
                Some(url) => {
                    self.builtin_step(frame, &mut run, "navigate", json!({"url":url}))
                        .await
                }
                None => true,
            };
            let mut collected = None;
            match workflow {
                NamedWorkflow::FillForm => {
                    let mut fill = json!({"purpose":"fill the form","fields":input.fields});
                    if let Some(screenshot) = input.screenshot {
                        fill["screenshot"] = json!(screenshot);
                    }
                    if opened
                        && self
                            .builtin_step(frame, &mut run, "intent_complete_form", fill)
                            .await
                    {
                        if let Some(mut submit) = input.submit {
                            if let Some(screenshot) = input.screenshot {
                                submit.insert("screenshot".to_owned(), json!(screenshot));
                            }
                            self.builtin_step(
                                frame,
                                &mut run,
                                "intent_submit_and_verify",
                                Value::Object(submit),
                            )
                            .await;
                        }
                    }
                }
                NamedWorkflow::ExtractPage => {
                    if opened {
                        let extract = json!({"purpose":"read the page","fields":input.fields});
                        self.builtin_step(frame, &mut run, "intent_extract", extract)
                            .await;
                    }
                }
                NamedWorkflow::CollectLinks => {
                    let list = Value::Object(input.list.unwrap_or_default());
                    let max_pages = input.max_pages.unwrap_or(1);
                    let mut links: Vec<(String, String)> = Vec::new();
                    let mut pages = 0;
                    while opened && pages < max_pages {
                        let snapshot = self
                            .run_tool(frame, "a11y_snapshot", json!({"target":list}))
                            .await;
                        if snapshot["status"] != "completed" {
                            run.record("a11y_snapshot", snapshot);
                            break;
                        }
                        let mut found = Vec::new();
                        links_in(&snapshot, &mut found);
                        let evidence: Vec<_> = snapshot["evidence"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter(|item| item["kind"] == "pageHealth")
                            .collect();
                        let mut result = json!({"status":"completed","links":found.len()});
                        if !evidence.is_empty() {
                            result["evidence"] = json!(evidence);
                        }
                        run.record("a11y_snapshot", result);
                        for link in found {
                            if links.len() < MAX_WORKFLOW_LINKS
                                && !links.iter().any(|known| known.1 == link.1)
                            {
                                links.push(link);
                            }
                        }
                        pages += 1;
                        let Some(next) = input.next.as_ref().filter(|_| pages < max_pages) else {
                            break;
                        };
                        let mut follow = next.clone();
                        follow
                            .entry("expectedState")
                            .or_insert_with(next_page_settled);
                        let followed = self
                            .run_tool(frame, "intent_follow", Value::Object(follow))
                            .await;
                        // No next control: the list ended.
                        let ended = followed["error"]["code"] == "targetNotFound";
                        run.record_with("intent_follow", followed, &["targetNotFound".to_owned()]);
                        if ended || run.failed() {
                            break;
                        }
                    }
                    let links: Vec<Value> = links
                        .into_iter()
                        .map(|(name, url)| json!({"name":name,"url":url}))
                        .collect();
                    collected = Some((links, pages));
                }
            }
            let mut value = run.into_value();
            if let Some((links, pages)) = collected {
                value["links"] = json!(links);
                value["pages"] = json!(pages);
            }
            value
        })
    }

    /// One invocation of a step: its tool, or the workflow it names.
    async fn run_unit(
        &self,
        frame: &Frame<'_>,
        step: &workflows::Step,
        args: Value,
        dependencies: &mut Dependencies,
    ) -> Value {
        if let Some(tool) = &step.tool {
            return self.run_tool(frame, tool, args).await;
        }
        let name = step.workflow.as_deref().unwrap_or_default();
        if frame.depth >= workflows::MAX_NESTING {
            return failed(
                "workflowTooDeep",
                format!("workflows nest at most {} levels", workflows::MAX_NESTING),
            );
        }
        let inputs = args.as_object().cloned().unwrap_or_default();
        let child = Frame {
            depth: frame.depth + 1,
            ..*frame
        };
        if let Some(builtin) = NamedWorkflow::parse(name) {
            return match builtin_inputs(builtin, &inputs) {
                Ok(input) => self.run_builtin(&child, builtin, input).await,
                Err(message) => failed("workflowInputs", message),
            };
        }
        let loaded = dependencies.entry(name.to_owned()).or_insert_with(|| {
            match workflows::load(&self.workflow_dirs, name) {
                Ok((_, definition)) => Ok(Arc::new(definition)),
                Err(LoadFailure::NotFound) => Err(failed(
                    "workflowNotFound",
                    format!("no workflow named `{name}`"),
                )),
                Err(LoadFailure::Invalid(_, error)) => {
                    Err(failed("workflowInvalid", error.to_string()))
                }
            }
        });
        let definition = match loaded {
            Ok(definition) => Arc::clone(definition),
            Err(reason) => return reason.clone(),
        };
        match workflows::resolve_inputs(&definition, &inputs) {
            Ok(inputs) => {
                self.run_file(&child, &definition, inputs, None, Some(dependencies))
                    .await
                    .value
            }
            Err(message) => failed("workflowInputs", message),
        }
    }

    /// Runs `definition` from the step `resume` names, reusing the entries
    /// before it; returns the run value and its stored form.
    fn run_file<'a>(
        &'a self,
        frame: &'a Frame<'a>,
        definition: &'a Definition,
        inputs: Map<String, Value>,
        resume: Option<Resume>,
        mut parent_dependencies: Option<&'a mut Dependencies>,
    ) -> Pin<Box<dyn Future<Output = FileRun> + Send + 'a>> {
        Box::pin(async move {
            let mut run = Run::new(&definition.name, frame.workflow_id.clone());
            let mut results: BTreeMap<String, Value> = BTreeMap::new();
            let mut stopped_at = None;
            let (mut bindings, mut reused) = resume
                .map(|resume| (resume.bindings, resume.entries.into_iter()))
                .unwrap_or_default();
            for (index, step) in definition.steps.iter().enumerate() {
                let mut entry = json!({"id":step.id});
                match (&step.tool, &step.workflow) {
                    (Some(tool), _) => entry["tool"] = json!(tool),
                    (None, Some(workflow)) => entry["workflow"] = json!(workflow),
                    (None, None) => {}
                }
                if let Some(mut entry) = reused.next() {
                    results.insert(step.id.clone(), entry["result"].take());
                    entry["reused"] = json!(true);
                    run.steps.push(entry);
                    continue;
                }
                let mut loaded = Dependencies::new();
                let dependencies = parent_dependencies.as_deref_mut().unwrap_or(&mut loaded);
                let runs = step.when.as_ref().is_none_or(|when| {
                    workflows::truthy(&workflows::resolve(when, &inputs, &results, None))
                });
                let (result, stop) = if !runs {
                    (json!({"status":"skipped"}), None)
                } else if let Some(for_each) = &step.for_each {
                    let items = workflows::resolve(for_each, &inputs, &results, None);
                    let items = items.as_array().cloned().unwrap_or_default();
                    if items.len() > workflows::MAX_FOR_EACH_ITEMS {
                        let result = failed(
                            "forEachTooLong",
                            format!(
                                "forEach runs at most {} items",
                                workflows::MAX_FOR_EACH_ITEMS
                            ),
                        );
                        let stop = Stop::classify(&result, &[], None);
                        (result, stop)
                    } else {
                        let mut each = Vec::new();
                        let mut stop = None;
                        for (index, item) in items.iter().enumerate() {
                            let args = workflows::resolve(
                                &Value::Object(step.args.clone()),
                                &inputs,
                                &results,
                                Some(item),
                            );
                            let result = self.run_unit(frame, step, args, dependencies).await;
                            stop = Stop::classify(&result, &step.continue_on, Some(index));
                            each.push(result);
                            if stop.is_some() {
                                break;
                            }
                        }
                        (Value::Array(each), stop)
                    }
                } else {
                    let args = workflows::resolve(
                        &Value::Object(step.args.clone()),
                        &inputs,
                        &results,
                        None,
                    );
                    let result = self.run_unit(frame, step, args, dependencies).await;
                    let stop = Stop::classify(&result, &step.continue_on, None);
                    (result, stop)
                };
                run.hoist_screenshots(&result);
                run.steps.push(entry);
                if frame.depth == 0 {
                    bindings.push(Binding {
                        step: step.fingerprint(&inputs, !runs),
                        skipped: !runs,
                        children: loaded
                            .into_iter()
                            .map(|(name, definition)| {
                                (name, definition.ok().map(|file| file.fingerprint()))
                            })
                            .collect(),
                    });
                }
                results.insert(step.id.clone(), result);
                if let Some(stop) = stop {
                    run.failure = Some((step.id.clone(), stop));
                    stopped_at = Some(index);
                    break;
                }
            }
            let outputs: Map<String, Value> = definition
                .outputs
                .iter()
                .map(|(name, output)| {
                    (
                        name.clone(),
                        workflows::resolve(output, &inputs, &results, None),
                    )
                })
                .collect();
            // References no longer need the results. Move them into their
            // final entries rather than holding a second full step tree.
            for entry in &mut run.steps {
                let id = entry["id"].as_str().expect("file step id");
                entry["result"] = results.remove(id).expect("file step result");
            }
            let mut value = run.into_value();
            value["outputs"] = Value::Object(outputs);
            FileRun {
                value,
                bindings,
                stopped_at,
            }
        })
    }

    pub(super) async fn dispatch_workflow_run(&self, id: Value, arguments: Value) -> Value {
        let input: WorkflowRunArgs = match bounded_parse(arguments) {
            Ok(input) => input,
            Err(()) => return invalid_params_reason(id, "malformedArguments"),
        };
        let generation = HTTP_WORKFLOW_CONTEXT
            .try_with(|_| ())
            .is_err()
            .then(|| self.workflow_handles.generation());
        let calls = AtomicUsize::new(0);
        let builtin = NamedWorkflow::parse(&input.workflow);
        let resume = match (&input.run_id, &input.from) {
            (None, None) => None,
            _ if builtin.is_some() => {
                return workflow_error(id, "workflowRun", "a built-in workflow runs from the start")
            }
            (Some(run_id), Some(from)) => match self.stored_run(&input, run_id, generation) {
                Ok(stored) => Some((stored, from)),
                Err(reason) => return workflow_error(id, "workflowRun", reason),
            },
            _ => return workflow_error(id, "workflowRun", "runId and from go together"),
        };
        let workflow_id = resume
            .as_ref()
            .map(|(stored, _)| stored.workflow_id.clone())
            .or(input.workflow_id.clone())
            .unwrap_or_default();
        let scope =
            json!({"sessionId":input.session_id,"pageId":input.page_id,"workflowId":workflow_id});
        let frame = Frame {
            id: &id,
            scope: &scope,
            workflow_id: &workflow_id,
            depth: 0,
            calls: &calls,
        };
        if let Some(builtin) = builtin {
            let value = match builtin_inputs(builtin, &input.inputs) {
                Ok(inputs) => self.run_builtin(&frame, builtin, inputs).await,
                Err(message) => return workflow_error(id, "workflowInputs", message),
            };
            return self
                .finish_workflow(
                    id,
                    &input,
                    workflow_id,
                    generation,
                    FileRun {
                        value,
                        bindings: Vec::new(),
                        stopped_at: None,
                    },
                )
                .await;
        }
        let definition = match workflows::load(&self.workflow_dirs, &input.workflow) {
            Ok((_, definition)) => definition,
            Err(LoadFailure::NotFound) => {
                return workflow_error(
                    id,
                    "workflowNotFound",
                    format!("no built-in or workflow file named `{}`", input.workflow),
                )
            }
            Err(LoadFailure::Invalid(path, error)) => {
                let mut response = workflow_error(id, "workflowInvalid", error.to_string());
                response["error"]["data"]["workflowError"] = error.to_value();
                response["error"]["data"]["path"] = json!(path.display().to_string());
                return response;
            }
        };
        let inputs = match workflows::resolve_inputs(&definition, &input.inputs) {
            Ok(inputs) => inputs,
            Err(message) => return workflow_error(id, "workflowInputs", message),
        };
        let resume = match resume {
            None => None,
            Some((stored, from)) => match self.resume_point(&definition, &inputs, &stored, from) {
                Ok(resume) => Some(resume),
                Err(message) => return workflow_error(id, "workflowRun", message),
            },
        };
        let file = self
            .run_file(&frame, &definition, inputs, resume, None)
            .await;
        self.finish_workflow(id, &input, workflow_id, generation, file)
            .await
    }

    pub(super) async fn dispatch_workflow_save(&self, id: Value, arguments: Value) -> Value {
        let input: WorkflowSaveArgs = match bounded_parse(arguments) {
            Ok(input) => input,
            Err(()) => return invalid_params_reason(id, "malformedArguments"),
        };
        if !workflows::valid_file_name(&input.name) {
            return workflow_error(
                id,
                "workflowSave",
                "name is lowercase letters, digits and hyphens, starting with a letter",
            );
        }
        let exists = || format!("a workflow named `{}` already exists", input.name);
        let Some(dir) = self.workflow_dirs.first() else {
            return workflow_error(id, "workflowSave", "no workflow directory is configured");
        };
        if !matches!(
            workflows::load(&self.workflow_dirs, &input.name),
            Err(LoadFailure::NotFound)
        ) {
            return workflow_error(id, "workflowExists", exists());
        }
        let recorded = self.workflow_recorder.steps(&input.session_id);
        let saved = match crate::workflow_save::build(
            &input.name,
            input.description.as_deref(),
            &input.inputs,
            &recorded,
        ) {
            Ok(saved) => saved,
            Err(message) => return workflow_error(id, "workflowSave", message),
        };
        let mut bytes =
            serde_json::to_vec_pretty(&saved.definition).expect("a JSON value serializes");
        bytes.push(b'\n');
        if let Err(error) = workflows::parse(&input.name, &bytes) {
            return workflow_error(id, "workflowInvalid", error.to_string());
        }
        let path = dir.join(format!("{}.json", input.name));
        let written = std::fs::create_dir_all(dir).and_then(|()| {
            use std::io::Write;
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)?
                .write_all(&bytes)
        });
        match written {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                return workflow_error(id, "workflowExists", exists())
            }
            Err(error) => {
                return workflow_error(id, "workflowSave", format!("{}: {error}", path.display()))
            }
        }
        let inputs: Vec<&String> = saved.definition["inputs"]
            .as_object()
            .map(|inputs| inputs.keys().collect())
            .unwrap_or_default();
        let steps = saved.definition["steps"].as_array().map_or(0, Vec::len);
        let value = json!({"status":"completed","workflow":input.name,
            "path":path.display().to_string(),"steps":steps,"inputs":inputs,"skipped":saved.skipped});
        self.tool_success(id, value).await
    }

    async fn finish_workflow(
        &self,
        id: Value,
        input: &WorkflowRunArgs,
        workflow_id: types::WorkflowId,
        generation: Option<u64>,
        run: FileRun,
    ) -> Value {
        let FileRun {
            mut value,
            bindings,
            stopped_at,
        } = run;
        let builtin = NamedWorkflow::parse(&input.workflow).is_some();
        let run_id = input
            .run_id
            .clone()
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        if !builtin {
            value["runId"] = json!(run_id);
        }
        let mut response = self.tool_success(id, value).await;
        let result = &response["result"]["structuredContent"];
        let Some(content) = crate::response_projection::limited_json(result, HISTORY_BYTES) else {
            // Never let a prior prefix remain available after a larger rerun.
            self.workflow_runs
                .lock()
                .expect("workflow runs lock")
                .retain(|run| run.run_id != run_id);
            crate::response_projection::limit_workflow(&mut response, None, None);
            return response;
        };
        // Built-ins are not resumable. Only retain a potentially large one.
        if !builtin || content.len() >= MAX_FRAME_BYTES / 4 {
            let details_id = uuid::Uuid::new_v4();
            let oversized = content.len() > MAX_FRAME_BYTES;
            let kept = self.store_run(StoredRun {
                run_id,
                workflow: input.workflow.clone(),
                workflow_id,
                session_id: input.session_id.clone(),
                page_id: input.page_id.clone(),
                generation,
                details_id,
                content: content.into_boxed_str(),
                replay_blocked: result["status"] == "needsReconciliation"
                    || result.get("stoppedItem").is_some(),
                bindings,
                stopped_at,
            });
            if oversized {
                let uri = kept.then(|| format!("{DETAILS_PREFIX}{details_id}/0"));
                crate::response_projection::limit_workflow(&mut response, uri, None);
            }
        }
        response
    }

    fn stored_run(
        &self,
        input: &WorkflowRunArgs,
        run_id: &str,
        generation: Option<u64>,
    ) -> Result<Arc<StoredRun>, String> {
        let runs = self.workflow_runs.lock().expect("workflow runs lock");
        let stored = runs
            .iter()
            .find(|run| run.run_id == run_id && run.workflow == input.workflow)
            .ok_or_else(|| {
                format!(
                    "no run `{run_id}` of `{}` in this connection",
                    input.workflow
                )
            })?;
        if stored.session_id != input.session_id
            || stored.page_id != input.page_id
            || stored.generation != generation
            || input
                .workflow_id
                .as_ref()
                .is_some_and(|id| id != &stored.workflow_id)
        {
            return Err("run belongs to another session, page or workflow".into());
        }
        if stored.replay_blocked {
            return Err("a stopped loop or uncertain action cannot be replayed. Check the destination and reconcile completed work first".into());
        }
        Ok(Arc::clone(stored))
    }

    fn resume_point(
        &self,
        definition: &Definition,
        inputs: &Map<String, Value>,
        stored: &StoredRun,
        from: &str,
    ) -> Result<Resume, String> {
        let index = definition
            .steps
            .iter()
            .position(|step| step.id == from)
            .ok_or_else(|| format!("`{from}` is not a step of `{}`", definition.name))?;
        if index > stored.stopped_at.unwrap_or(stored.bindings.len()) {
            return Err(format!(
                "the run did not complete the steps before `{from}`"
            ));
        }
        for (step, binding) in definition.steps[..index].iter().zip(&stored.bindings) {
            if step.fingerprint(inputs, binding.skipped) != binding.step {
                return Err(format!(
                    "step `{}` or its inputs changed before `{from}`",
                    step.id
                ));
            }
            for (name, digest) in &binding.children {
                if !workflows::load(&self.workflow_dirs, name)
                    .is_ok_and(|(_, definition)| Some(definition.fingerprint()) == *digest)
                {
                    return Err(format!("nested workflow `{name}` changed before `{from}`"));
                }
            }
        }
        #[derive(Deserialize)]
        struct Saved {
            steps: Vec<Value>,
        }
        let mut saved: Saved = serde_json::from_str(&stored.content)
            .map_err(|_| "stored workflow result could not be read")?;
        saved.steps.truncate(index);
        Ok(Resume {
            entries: saved.steps,
            bindings: stored.bindings[..index].to_vec(),
        })
    }

    fn store_run(&self, run: StoredRun) -> bool {
        let mut runs = self.workflow_runs.lock().expect("workflow runs lock");
        if run
            .generation
            .is_some_and(|generation| generation != self.workflow_handles.generation())
        {
            return false;
        }
        runs.retain(|stored| stored.run_id != run.run_id);
        let mut total =
            run.content.len() + runs.iter().map(|item| item.content.len()).sum::<usize>();
        while total > HISTORY_BYTES || runs.len() >= MAX_STORED_RUNS {
            total -= runs
                .pop_front()
                .expect("nonempty run history")
                .content
                .len();
        }
        runs.push_back(Arc::new(run));
        true
    }

    /// Called only when the final response (including optional mirrored text)
    /// will not fit. Never point a stale receipt at a newer run's evidence.
    pub(super) fn workflow_details_uri(&self, result: &Value) -> Option<String> {
        let encoded = serde_json::to_string(result).ok()?;
        let generation = self.workflow_handles.generation();
        let runs = self.workflow_runs.lock().expect("workflow runs lock");
        runs.iter()
            .rev()
            .find(|run| run.generation == Some(generation) && *run.content == encoded)
            .map(|run| format!("{DETAILS_PREFIX}{}/0", run.details_id))
    }

    pub(super) fn workflow_details(&self, uri: &str) -> Option<Value> {
        let location = uri.strip_prefix(DETAILS_PREFIX)?;
        if !self.tool_available("workflow_run") {
            return None;
        }
        let (id, offset) = location.split_once('/')?;
        let id = uuid::Uuid::parse_str(id).ok()?;
        let start = offset.parse::<usize>().ok()?;
        let generation = self.workflow_handles.generation();
        let run = self
            .workflow_runs
            .lock()
            .expect("workflow runs lock")
            .iter()
            .find(|run| {
                run.details_id == id && run.generation.is_none_or(|value| value == generation)
            })
            .cloned()?;
        let text = &run.content;
        if start >= text.len() || !text.is_char_boundary(start) {
            return None;
        }
        let mut end = (start + CHUNK_BYTES).min(text.len());
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        let mut page = json!({"pageDerived":true,"chunk":&text[start..end]});
        if end < text.len() {
            page["nextUri"] = json!(format!("{DETAILS_PREFIX}{id}/{end}"));
        }
        Some(page)
    }
}

/// An invalid-params response naming `reason`, with `detail` saying why.
fn workflow_error(id: Value, reason: &'static str, detail: impl Into<String>) -> Value {
    let mut response = invalid_params_reason(id, reason);
    response["error"]["data"]["detail"] = json!(detail.into());
    response
}
