//! One outcome contract for built-ins, file steps and loop iterations.

use serde_json::{json, Value};

pub(super) fn schema_rejection(response: &Value) -> Option<(&Value, &str)> {
    let result = &response["result"];
    let data = &result["structuredContent"];
    if result["isError"] == true
        && data["status"] == "rejected"
        && data["reason"] == "schemaViolation"
    {
        let message = result["content"][0]["text"]
            .as_str()
            .unwrap_or("Invalid tool arguments");
        return Some((data, message));
    }
    None
}

pub(super) struct Stop {
    status: Value,
    error: Value,
    command_id: Option<Value>,
    item: Option<usize>,
}

impl Stop {
    /// A boundary may already have taken effect. No continueOn code can
    /// authorize another iteration or a later step in an enclosing workflow.
    pub(super) fn classify(
        result: &Value,
        allowed: &[String],
        item: Option<usize>,
    ) -> Option<Self> {
        let status = result["status"].as_str().unwrap_or("failed");
        let code = result["error"]["code"].as_str().unwrap_or("failed");
        if matches!(status, "completed" | "skipped")
            || (status != "needsReconciliation" && allowed.iter().any(|name| name == code))
        {
            return None;
        }
        Some(Self {
            status: json!(status),
            error: result["error"].clone(),
            command_id: result.get("commandId").cloned(),
            item: item.or_else(|| result["stoppedItem"].as_u64().map(|index| index as usize)),
        })
    }
}

pub(super) struct Run {
    workflow: String,
    workflow_id: types::WorkflowId,
    pub(super) steps: Vec<Value>,
    screenshots: Vec<Value>,
    /// The step name, status and error the run stopped at.
    pub(super) failure: Option<(String, Stop)>,
}

impl Run {
    pub(super) fn new(workflow: &str, workflow_id: types::WorkflowId) -> Self {
        Self {
            workflow: workflow.to_owned(),
            workflow_id,
            steps: Vec::new(),
            screenshots: Vec::new(),
            failure: None,
        }
    }

    pub(super) fn failed(&self) -> bool {
        self.failure.is_some()
    }

    /// The outcome a step's response carries; a refused call reads as a
    /// failed outcome with the refusal's message.
    pub(super) fn outcome(mut response: Value) -> Value {
        if let Some((data, message)) = schema_rejection(&response) {
            return json!({
                "status":"failed",
                "error":{"code":"invalidRequest","message":message,"data":data}
            });
        }
        if let Some(result) = response.pointer_mut("/result/structuredContent") {
            return result.take();
        }
        let refusal = &response["error"];
        let data = &refusal["data"];
        let cause = data.get("interfaceError").unwrap_or(data);
        if cause["reconciliationRequired"] == true {
            return json!({
                "status":"needsReconciliation",
                "error":{
                    "code":cause["code"],
                    "message":refusal["message"],
                    "data":data,
                    "reconciliationRequired":true,
                    "repair":crate::repair::unresolved_outcome_repair()
                }
            });
        }
        json!({
            "status":"failed",
            "error":{
                "code":"invalidRequest",
                "message":refusal.get("message").cloned().unwrap_or(json!("step refused")),
                "data":refusal.get("data").cloned().unwrap_or(Value::Null)
            }
        })
    }

    pub(super) fn hoist_screenshots(&mut self, result: &Value) {
        match result {
            Value::Array(items) => items.iter().for_each(|item| self.hoist_screenshots(item)),
            result => {
                if let Some(evidence) = result["evidence"].as_array() {
                    self.screenshots.extend(
                        evidence
                            .iter()
                            .filter(|item| item["kind"] == "screenshot")
                            .cloned(),
                    );
                }
            }
        }
    }

    /// Records a built-in step, stopping the run when it did not complete.
    pub(super) fn record(&mut self, tool: &str, result: Value) {
        self.record_with(tool, result, &[]);
    }
    pub(super) fn record_with(&mut self, tool: &str, result: Value, allowed: &[String]) {
        if let Some(stop) = Stop::classify(&result, allowed, None) {
            self.failure = Some((tool.to_owned(), stop));
        }
        self.hoist_screenshots(&result);
        let mut entry = json!({"tool":tool});
        entry["result"] = result;
        self.steps.push(entry);
    }

    pub(super) fn into_value(self) -> Value {
        let mut value = json!({
            "status":"completed",
            // Steps, extracted outputs and collected link labels can all
            // contain page-controlled text, even after nesting or reuse.
            "pageDerived":true,
            "workflow":self.workflow,
            "workflowId":self.workflow_id,
        });
        value["steps"] = Value::Array(self.steps);
        value["evidence"] = Value::Array(self.screenshots);
        if let Some((step, stop)) = self.failure {
            value["status"] = stop.status;
            value["stoppedAt"] = json!(step);
            if let Some(item) = stop.item {
                value["stoppedItem"] = json!(item);
            }
            if let Some(command_id) = stop.command_id {
                value["commandId"] = command_id;
            }
            if !stop.error.is_null() {
                value["error"] = stop.error;
            }
        }
        value
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reconciliation_refusal_wins_over_a_listed_code_at_every_level() {
        let refused = Run::outcome(json!({"error":{"message":"unresolved","data":{
            "interfaceError":{"code":"idempotencyConflict","reconciliationRequired":true}
        }}}));
        let allowed = ["idempotencyConflict".to_string()];
        let mut nested = Run::new("child", types::WorkflowId::new());
        nested.record("intent_submit_and_verify", refused);
        let result = nested.into_value();
        let item = Stop::classify(&result, &allowed, Some(1)).unwrap();
        let mut parent = Run::new("batch", types::WorkflowId::new());
        parent.failure = Some(("send".to_owned(), item));
        let receipt = parent.into_value();
        let stop = Stop::classify(&receipt, &allowed, None).unwrap();
        assert_eq!(stop.status, "needsReconciliation");
        assert_eq!(stop.item, Some(1));
        assert_eq!(
            stop.error["repair"],
            crate::repair::unresolved_outcome_repair()
        );
        assert!(Stop::classify(
            &json!({"status":"failed","error":{"code":"targetNotFound"}}),
            &["targetNotFound".to_owned()],
            None
        )
        .is_none());
    }
}
