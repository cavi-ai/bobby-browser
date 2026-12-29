//! `bobby workflow run`: run one workflow in a fresh session through the stdio
//! MCP gateway and print a line per step. Exit 0 passed, 1 failed, 2 could not run.

use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Map, Value};

#[derive(clap::Args)]
pub(crate) struct WorkflowRunArgs {
    /// Workflow name from the workflow directories, or a path to a workflow file
    workflow: String,
    /// Workflow input as KEY=VALUE; repeat for more
    #[arg(long = "input", value_name = "KEY=VALUE")]
    inputs: Vec<String>,
    /// Workflow input whose value is JSON, as KEY=JSON
    #[arg(long = "input-json", value_name = "KEY=JSON")]
    json_inputs: Vec<String>,
    /// Open this URL before the first step
    #[arg(long)]
    url: Option<String>,
    /// Browser profile for the session
    #[arg(long, default_value = "default")]
    profile: String,
    /// Browser engine: chromium or firefox
    #[arg(long)]
    engine: Option<String>,
    /// Run the session's Chromium windowless
    #[arg(long)]
    headless: bool,
    /// Pass even when a step reports console errors, exceptions or failed requests
    #[arg(long)]
    allow_page_errors: bool,
    /// Stop when the gateway takes longer than this many seconds to answer one request
    #[arg(long, value_name = "SECONDS", default_value_t = 900)]
    timeout: u64,
    /// Print the workflow_run result as JSON
    #[arg(long)]
    json: bool,
    /// Path to config.toml (overrides BOBBY_BROWSER_CONFIG)
    #[arg(long)]
    config: Option<PathBuf>,
    /// Bootstrap env path (overrides BOBBY_BROWSER_BOOTSTRAP_ENV)
    #[arg(long)]
    bootstrap_env: Option<PathBuf>,
}

pub(crate) async fn run(args: WorkflowRunArgs) -> Result<i32> {
    let (name, dir) = workflow_target(&args.workflow)?;
    let inputs = parse_inputs(&args.inputs, &args.json_inputs)?;
    let bootstrap = crate::resolve_bootstrap_path(args.bootstrap_env.clone())?;
    let config = crate::resolve_config_path(args.config.clone());
    let origin = crate::runtime_scopes::ensure_owner(
        config.clone(),
        bootstrap.clone(),
        crate::VisionSpawnPolicy::Auto,
    )
    .await?;
    let child = crate::onboarding::spawn_mcp_gateway(&bootstrap, &config, &origin, dir.as_deref())?;
    tokio::task::spawn_blocking(move || {
        let mut gateway = Gateway::new(child, Duration::from_secs(args.timeout))?;
        let outcome = gateway.run(&args, &name, inputs);
        gateway.close();
        let (outcome, navigation) = outcome?;
        let report = Report::of(&outcome, &navigation);
        let passed = report.passed(args.allow_page_errors);
        if args.json {
            println!("{}", serde_json::to_string_pretty(&report.outcome)?);
        } else {
            for line in &report.lines {
                println!("{line}");
            }
            println!("{} {name}", if passed { "passed" } else { "failed" });
        }
        Ok(if passed { 0 } else { 1 })
    })
    .await?
}

/// A name runs from the workflow directories; a path runs that file by its stem.
fn workflow_target(workflow: &str) -> Result<(String, Option<PathBuf>)> {
    let path = Path::new(workflow);
    if !workflow.ends_with(".json") && path.components().count() == 1 {
        return Ok((workflow.to_owned(), None));
    }
    mcp_gateway::workflows::validate_file(path)
        .map_err(|error| anyhow!("{}: {error}", path.display()))?;
    let name = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .context("workflow file name is not UTF-8")?
        .to_owned();
    let dir = std::fs::canonicalize(path)?
        .parent()
        .context("workflow file has no directory")?
        .to_path_buf();
    Ok((name, Some(dir)))
}

fn parse_inputs(text: &[String], json_values: &[String]) -> Result<Value> {
    let mut inputs = Map::new();
    for pair in text {
        let (key, value) = pair
            .split_once('=')
            .ok_or_else(|| anyhow!("--input {pair}: expected KEY=VALUE"))?;
        inputs.insert(key.to_owned(), Value::String(value.to_owned()));
    }
    for pair in json_values {
        let (key, value) = pair
            .split_once('=')
            .ok_or_else(|| anyhow!("--input-json {pair}: expected KEY=JSON"))?;
        let value = serde_json::from_str(value)
            .with_context(|| format!("--input-json {key}: the value is not JSON"))?;
        inputs.insert(key.to_owned(), value);
    }
    Ok(Value::Object(inputs))
}

struct Gateway {
    child: Child,
    writes: Sender<GatewayWrite>,
    lines: Receiver<io::Result<String>>,
    next_id: u64,
    timeout: Duration,
    unresponsive: bool,
}

struct GatewayWrite {
    message: Value,
    completion: Sender<io::Result<()>>,
}

impl Gateway {
    /// `timeout` bounds sending each request and waiting for its reply.
    fn new(mut child: Child, timeout: Duration) -> Result<Self> {
        let mut stdin = child.stdin.take().context("gateway stdin is not piped")?;
        let stdout = child.stdout.take().context("gateway stdout is not piped")?;
        let (writes, requests) = mpsc::channel::<GatewayWrite>();
        std::thread::spawn(move || {
            for request in requests {
                let result = writeln!(stdin, "{}", request.message).and_then(|()| stdin.flush());
                let failed = result.is_err();
                if request.completion.send(result).is_err() || failed {
                    break;
                }
            }
        });
        let (sender, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        Ok(Self {
            child,
            writes,
            lines,
            next_id: 0,
            timeout,
            unresponsive: false,
        })
    }

    fn send(&mut self, method: &str, started: Instant, message: Value) -> Result<()> {
        let (completion, written) = mpsc::channel();
        self.writes
            .send(GatewayWrite {
                message,
                completion,
            })
            .map_err(|_| anyhow!("the gateway exited"))?;
        let result = written.recv_timeout(self.timeout.saturating_sub(started.elapsed()));
        self.receive(method, result)
    }

    fn receive<T>(
        &mut self,
        method: &str,
        result: Result<io::Result<T>, RecvTimeoutError>,
    ) -> Result<T> {
        match result {
            Ok(result) => Ok(result?),
            Err(RecvTimeoutError::Disconnected) => bail!("the gateway exited"),
            Err(RecvTimeoutError::Timeout) => {
                self.unresponsive = true;
                bail!(
                    "{method}: the gateway did not answer within {:?}",
                    self.timeout
                );
            }
        }
    }

    fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        self.next_id += 1;
        let id = self.next_id;
        let started = Instant::now();
        self.send(
            method,
            started,
            json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}),
        )?;
        loop {
            let wait = self.timeout.saturating_sub(started.elapsed());
            let result = if wait.is_zero() {
                Err(RecvTimeoutError::Timeout)
            } else {
                self.lines.recv_timeout(wait)
            };
            let line = self.receive(method, result)?;
            let Ok(message) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if message["id"] != json!(id) {
                continue;
            }
            if let Some(error) = message.get("error") {
                bail!(
                    "{method}: {}",
                    error["message"].as_str().unwrap_or("request failed")
                );
            }
            return Ok(message["result"].clone());
        }
    }

    fn tool(&mut self, name: &str, arguments: Value) -> Result<Value> {
        let result = self.call("tools/call", json!({"name":name,"arguments":arguments}))?;
        Ok(result["structuredContent"].clone())
    }

    fn run(&mut self, args: &WorkflowRunArgs, name: &str, inputs: Value) -> Result<(Value, Value)> {
        self.call(
            "initialize",
            json!({"protocolVersion":"2025-11-25","capabilities":{},
                   "clientInfo":{"name":"bobby-workflow-run","version":env!("CARGO_PKG_VERSION")}}),
        )?;
        self.send(
            "notifications/initialized",
            Instant::now(),
            json!({"jsonrpc":"2.0","method":"notifications/initialized","params":{}}),
        )?;
        let mut policy = json!({"pageErrors": true});
        if let Some(engine) = &args.engine {
            policy["engine"] = json!(engine);
        }
        if args.headless {
            policy["headless"] = json!(true);
        }
        let mut start = json!({"profile": args.profile, "executionPolicy": policy});
        if let Some(url) = &args.url {
            start["url"] = json!(url);
        }
        let mut started = self.tool("workflow_start", start)?;
        let Some(handle) = started["workflowHandle"].as_str().map(str::to_owned) else {
            bail!("workflow_start: {}", failure(&started));
        };
        let outcome = self.tool(
            "workflow_run",
            json!({"workflowHandle": handle, "workflow": name, "inputs": inputs}),
        );
        let outcome = self.finish_run(&started["sessionId"], outcome)?;
        Ok((outcome, started["navigationOutcome"].take()))
    }

    fn finish_run(&mut self, session_id: &Value, outcome: Result<Value>) -> Result<Value> {
        if self.unresponsive {
            return outcome;
        }
        let close = self.tool("session_close", json!({"sessionId": session_id}));
        let outcome = outcome?;
        if self.unresponsive {
            close?;
        }
        Ok(outcome)
    }

    /// A gateway that stopped answering is killed instead of awaited.
    fn close(mut self) {
        drop(self.writes);
        if self.unresponsive {
            self.child.kill().ok();
        }
        self.child.wait().ok();
    }
}

fn failure(result: &Value) -> String {
    let error = &result["error"];
    match (error["code"].as_str(), error["message"].as_str()) {
        (Some(code), Some(message)) => format!("{code}: {message}"),
        _ => result.to_string(),
    }
}

/// The lines `bobby workflow run` prints for a `workflow_run` result.
struct Report {
    outcome: Value,
    lines: Vec<String>,
    page_problems: bool,
}

impl Report {
    fn of(outcome: &Value, navigation: &Value) -> Self {
        let mut lines = Vec::new();
        let mut page_problems = report_page_health(navigation, &mut lines);
        if page_problems {
            lines.insert(0, "workflow_start navigate".to_owned());
        }
        for step in outcome["steps"].as_array().into_iter().flatten() {
            let id = step["id"].as_str().unwrap_or("-");
            let what = step["tool"]
                .as_str()
                .or(step["workflow"].as_str())
                .unwrap_or("step");
            let results: Vec<&Value> = match &step["result"] {
                Value::Array(items) => items.iter().collect(),
                result => vec![result],
            };
            let ok = results.iter().all(|result| {
                result
                    .get("status")
                    .is_none_or(|status| status == "completed")
            });
            let reused = if step["reused"] == true {
                " (reused)"
            } else {
                ""
            };
            lines.push(format!(
                "{} {id} {what}{reused}",
                if ok { "ok" } else { "failed" }
            ));
            for result in results {
                page_problems |= report_page_health(result, &mut lines);
            }
        }
        if outcome["pageErrorsObserved"] == true {
            lines.push("workflow reported page errors in truncated step details".to_owned());
            page_problems = true;
        } else if outcome["truncated"] == true && outcome["pageErrorsObserved"].as_bool().is_none()
        {
            lines.push("page health is unavailable in truncated step details".to_owned());
            page_problems = true;
        }
        if let Some(stopped) = outcome["stoppedAt"].as_str() {
            lines.push(format!("stopped at {stopped}: {}", failure(outcome)));
        }
        Self {
            outcome: outcome.clone(),
            lines,
            page_problems,
        }
    }

    fn passed(&self, allow_page_errors: bool) -> bool {
        self.outcome["status"] == "completed" && (allow_page_errors || !self.page_problems)
    }
}

fn report_page_health(value: &Value, lines: &mut Vec<String>) -> bool {
    let previous = lines.len();
    match value {
        Value::Object(fields) if value["kind"] == "pageHealth" => {
            for entry in value["entries"].as_array().into_iter().flatten() {
                let mut line = format!(
                    "  {} {}",
                    entry["kind"].as_str().unwrap_or("pageProblem"),
                    entry["message"].as_str().unwrap_or_default()
                );
                if let Some(source) = entry["source"].as_str() {
                    line.push_str(&format!(" at {source}"));
                }
                if let Some(count) = entry["count"].as_u64().filter(|count| *count > 1) {
                    line.push_str(&format!(" x{count}"));
                }
                lines.push(line);
            }
            if let Some(count) = fields
                .get("dropped")
                .and_then(Value::as_u64)
                .filter(|count| *count > 0)
            {
                lines.push(format!("  {count} page health entries were dropped"));
            }
        }
        Value::Object(fields) => {
            for field in fields.values() {
                report_page_health(field, lines);
            }
        }
        Value::Array(items) => {
            for item in items {
                report_page_health(item, lines);
            }
        }
        _ => {}
    }
    previous != lines.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn a_silent_gateway_ends_the_call_at_the_timeout() {
        let child = std::process::Command::new("sleep")
            .arg("60")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut gateway = Gateway::new(child, Duration::from_millis(200)).unwrap();
        let started = Instant::now();
        let error = gateway.call("initialize", json!({})).unwrap_err();
        assert!(
            error.to_string().contains("did not answer within"),
            "{error}"
        );
        gateway.close();
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "close waited for the silent gateway"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_gateway_that_does_not_read_stdin_cannot_block_the_request() {
        let child = std::process::Command::new("sleep")
            .arg("4")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut gateway = Gateway::new(child, Duration::from_millis(200)).unwrap();
        let result = gateway.call("tools/call", json!({"input": "x".repeat(1024 * 1024)}));
        gateway.close();
        let error = result.unwrap_err();
        assert!(
            error.to_string().contains("did not answer within"),
            "{error}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_session_close_timeout_fails_an_otherwise_successful_run() {
        let child = std::process::Command::new("sleep")
            .arg("60")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut gateway = Gateway::new(child, Duration::from_millis(200)).unwrap();
        let result = gateway.finish_run(&json!("s1"), Ok(json!({"status":"completed"})));
        gateway.close();
        let error = result.unwrap_err();
        assert!(
            error.to_string().contains("did not answer within"),
            "{error}"
        );
    }

    #[test]
    fn inputs_are_strings_unless_given_as_json() {
        let inputs = parse_inputs(
            &["baseUrl=http://127.0.0.1:3000/a=b".into()],
            &["retries=3".into(), "tags=[\"x\"]".into()],
        )
        .unwrap();
        assert_eq!(
            inputs,
            json!({"baseUrl":"http://127.0.0.1:3000/a=b","retries":3,"tags":["x"]})
        );
        assert!(parse_inputs(&["missing".into()], &[]).is_err());
        assert!(parse_inputs(&[], &["bad=nope".into()]).is_err());
    }

    #[test]
    fn a_bare_name_runs_from_the_workflow_directories() {
        assert_eq!(
            workflow_target("checkout").unwrap(),
            ("checkout".into(), None)
        );
        assert!(workflow_target("e2e/missing.json").is_err());
    }

    #[test]
    fn page_problems_fail_a_completed_run_unless_allowed() {
        let outcome = json!({"status":"completed","workflow":"signIn","steps":[
            {"id":"open","tool":"navigate","result":{"status":"completed","evidence":[]}},
            {"id":"submit","tool":"intent_submit_and_verify","result":{"status":"completed","evidence":[
                {"kind":"pageHealth","entries":[
                    {"kind":"httpError","message":"HTTP 404 Not Found","source":"http://app.test/api/stats","count":2}]}]}}
        ]});
        let report = Report::of(&outcome, &Value::Null);
        assert_eq!(
            report.lines,
            [
                "ok open navigate",
                "ok submit intent_submit_and_verify",
                "  httpError HTTP 404 Not Found at http://app.test/api/stats x2"
            ]
        );
        assert!(!report.passed(false));
        assert!(report.passed(true));
    }

    #[test]
    fn startup_and_truncated_step_errors_still_fail_the_run() {
        let navigation = json!({"status":"completed","evidence":[{"kind":"pageHealth",
            "entries":[{"kind":"consoleError","message":"startup error"}]}]});
        let clean =
            json!({"status":"completed","truncated":true,"pageErrorsObserved":false,"steps":[]});
        let report = Report::of(&clean, &navigation);
        assert_eq!(
            report.lines,
            ["workflow_start navigate", "  consoleError startup error"]
        );
        assert!(!report.passed(false));
        assert!(Report::of(&clean, &Value::Null).passed(false));

        let mut unhealthy = clean;
        unhealthy["pageErrorsObserved"] = json!(true);
        let report = Report::of(&unhealthy, &Value::Null);
        assert!(!report.passed(false));
        assert!(report.passed(true));
    }

    #[test]
    fn a_stopped_run_names_the_failed_step() {
        let outcome = json!({"status":"failed","workflow":"signIn","stoppedAt":"submit",
            "error":{"code":"waitConditionTimedOut","message":"wait condition was not satisfied within 5000ms"},
            "steps":[{"id":"submit","tool":"intent_submit_and_verify","result":{"status":"failed"}}]});
        let report = Report::of(&outcome, &Value::Null);
        assert_eq!(
            report.lines,
            [
                "failed submit intent_submit_and_verify",
                "stopped at submit: waitConditionTimedOut: wait condition was not satisfied within 5000ms"
            ]
        );
        assert!(!report.passed(true));
    }
}
