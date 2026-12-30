//! MCP tool argument structs shared by `tools/call` and prompt get.

use serde::Deserialize;
use serde_json::Value;

pub(crate) fn empty_arguments() -> Value {
    serde_json::json!({})
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ToolCall {
    pub(crate) name: String,
    #[serde(default = "empty_arguments")]
    pub(crate) arguments: Value,
    #[serde(default, rename = "_meta")]
    pub(crate) _meta: Option<Value>,
}

impl ToolCall {
    /// Expand a validated short control target for the shared command type.
    /// The runtime resolves the ref before dispatching the control action.
    pub(crate) fn expand_control_snapshot_ref(&mut self) {
        let target = match self.name.as_str() {
            "control_action" => self.arguments.get_mut("target"),
            "command_execute" => self
                .arguments
                .pointer_mut("/envelope/command")
                .filter(|command| {
                    command["kind"] == "primitive" && command["input"]["kind"] == "controlAction"
                })
                .and_then(|command| command.pointer_mut("/input/input/target")),
            _ => None,
        };
        let Some(target) = target.and_then(Value::as_object_mut) else {
            return;
        };
        if target.len() == 1 && target.get("snapshotRef").is_some_and(Value::is_string) {
            target.insert("role".to_owned(), Value::String(String::new()));
            target.insert("accessibleName".to_owned(), Value::String(String::new()));
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EmptyArgs {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RuntimeInfoArgs {
    #[serde(default)]
    pub(crate) engine: Option<types::SkillBrowserEngine>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct SessionCreateArgs {
    pub(crate) profile: String,
    #[serde(default)]
    pub(crate) proxy: Option<String>,
    #[serde(default)]
    pub(crate) execution_policy: types::ExecutionPolicy,
    /// Godmode session: every capability forced on, and page-bound commands
    /// run under the ZigZagZig recovery ladder. Off by default.
    #[serde(default)]
    pub(crate) zigzagzig: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct WorkflowStartArgs {
    pub(crate) profile: String,
    #[serde(default)]
    pub(crate) include_post_state: bool,
    #[serde(default)]
    pub(crate) proxy: Option<String>,
    #[serde(default)]
    pub(crate) execution_policy: types::ExecutionPolicy,
    /// Godmode session: every capability forced on, and page-bound commands
    /// run under the ZigZagZig recovery ladder. Off by default.
    #[serde(default)]
    pub(crate) zigzagzig: bool,
    #[serde(default)]
    pub(crate) url: Option<String>,
    /// Read by the gateway after the call; echoed in later results.
    #[serde(default, rename = "callerKey")]
    pub(crate) _caller_key: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct WorkflowObserveArgs {
    /// Injected by `normalize_arguments` from a passed `workflowHandle` (the
    /// tool is `WORKFLOW_SCOPE_TOOLS`, SessionPageWorkflow scope); a raw-id
    /// caller sends the three ids directly.
    pub(crate) session_id: types::SessionId,
    pub(crate) page_id: types::PageId,
    #[serde(default)]
    pub(crate) workflow_id: Option<types::WorkflowId>,
    #[serde(default)]
    pub(crate) goal: Option<String>,
    #[serde(default)]
    pub(crate) max_nodes: Option<u32>,
    #[serde(default)]
    pub(crate) include_forms: bool,
    #[serde(default)]
    pub(crate) max_controls: Option<u32>,
    #[serde(default)]
    pub(crate) evidence_detail: Option<EvidenceDetail>,
    /// Scope the observation to one region's subtree (same shape as
    /// `a11y_snapshot.target`) instead of the whole page's chrome.
    #[serde(default)]
    pub(crate) target: Option<types::TargetSpec>,
}

/// The workflows the gateway runs natively.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NamedWorkflow {
    FillForm,
    ExtractPage,
    CollectLinks,
}

impl NamedWorkflow {
    pub(crate) fn parse(name: &str) -> Option<Self> {
        match name {
            "fillForm" => Some(Self::FillForm),
            "extractPage" => Some(Self::ExtractPage),
            "collectLinks" => Some(Self::CollectLinks),
            _ => None,
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::FillForm => "fillForm",
            Self::ExtractPage => "extractPage",
            Self::CollectLinks => "collectLinks",
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct WorkflowRunArgs {
    pub(crate) session_id: types::SessionId,
    pub(crate) page_id: types::PageId,
    #[serde(default)]
    pub(crate) workflow_id: Option<types::WorkflowId>,
    pub(crate) workflow: String,
    #[serde(default)]
    pub(crate) inputs: serde_json::Map<String, Value>,
    #[serde(default)]
    pub(crate) run_id: Option<String>,
    #[serde(default)]
    pub(crate) from: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct WorkflowSaveArgs {
    pub(crate) session_id: String,
    #[serde(default)]
    #[allow(dead_code)]
    pub(crate) page_id: Option<types::PageId>,
    #[serde(default)]
    #[allow(dead_code)]
    pub(crate) workflow_id: Option<types::WorkflowId>,
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) description: Option<String>,
    #[serde(default)]
    pub(crate) inputs: serde_json::Map<String, Value>,
}

/// A built-in workflow's inputs. `fields`, `submit`, `list` and `next` are
/// passed to the tools it runs, which validate them.
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct BuiltinInputs {
    #[serde(default)]
    pub(crate) url: Option<String>,
    #[serde(default)]
    pub(crate) fields: Option<Vec<Value>>,
    #[serde(default)]
    pub(crate) submit: Option<serde_json::Map<String, Value>>,
    #[serde(default)]
    pub(crate) screenshot: Option<bool>,
    #[serde(default)]
    pub(crate) list: Option<serde_json::Map<String, Value>>,
    #[serde(default)]
    pub(crate) next: Option<serde_json::Map<String, Value>>,
    #[serde(default)]
    pub(crate) max_pages: Option<u32>,
}

impl WorkflowObserveArgs {
    /// JSON Schema string lengths are Unicode scalar counts, unlike the
    /// gateway's byte-oriented internal string validator.
    pub(crate) fn goal_within_scalar_bound(&self) -> bool {
        self.goal
            .as_ref()
            .is_none_or(|goal| goal.chars().count() <= crate::schema::MAX_WORKFLOW_GOAL_SCALARS)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct PageOpenArgs {
    pub(crate) session_id: types::SessionId,
    #[serde(default)]
    pub(crate) url: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct CommandExecuteArgs {
    pub(crate) envelope: types::CommandEnvelope,
    #[serde(default)]
    pub(crate) idempotency_key: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct CheckpointSaveArgs {
    pub(crate) checkpoint: types::WorkflowCheckpoint,
    #[serde(default)]
    pub(crate) evidence_refs: Vec<types::CommandId>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ContextAskArgs {
    pub(crate) session_id: types::SessionId,
    pub(crate) page_id: types::PageId,
    pub(crate) description: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ContextNeighborsArgs {
    pub(crate) session_id: types::SessionId,
    pub(crate) page_id: types::PageId,
    pub(crate) description: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ToolsetSelectArgs {
    pub(crate) toolset: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct JobSubmitArgs {
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) payload: Option<Value>,
    #[serde(default)]
    pub(crate) priority: Option<String>,
    #[serde(default)]
    pub(crate) max_retries: Option<u32>,
    #[serde(default)]
    pub(crate) timeout_ms: Option<u64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct JobIdArgs {
    pub(crate) job_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct WorkflowRecoverArgs {
    pub(crate) workflow_id: types::WorkflowId,
}

/// `recovery_status` answers by workflow, or discovers a session's workflows.
///
/// Both optional here, exactly one enforced in the handler: an agent that was
/// compacted has no `workflowId` left to ask with.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct RecoveryStatusArgs {
    #[serde(default)]
    pub(crate) workflow_id: Option<types::WorkflowId>,
    #[serde(default)]
    pub(crate) session_id: Option<types::SessionId>,
    #[serde(default)]
    pub(crate) limit: Option<usize>,
    #[serde(default)]
    pub(crate) summary: bool,
}

macro_rules! page_scoped_args {
    ($name:ident { $($field:ident : $ty:ty),* $(,)? }) => {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        pub(crate) struct $name {
            pub(crate) session_id: types::SessionId,
            pub(crate) page_id: types::PageId,
            #[serde(default)]
            pub(crate) workflow_id: Option<types::WorkflowId>,
            $(pub(crate) $field : $ty,)*
        }
    };
}

/// Intent tools take the same page scope plus the intent's own payload.
/// The server builds the `CommandEnvelope`, so a caller mints no deadline.
/// `commandId`/`attemptId` are optional: a Boundary intent's pre-action
/// checkpoint must name the exact ids the submit will carry, so the caller
/// pins them up front and the server threads them through unchanged.
macro_rules! intent_args {
    ($name:ident { $($(#[$field_meta:meta])* $field:ident : $ty:ty),* $(,)? }) => {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        pub(crate) struct $name {
            pub(crate) session_id: types::SessionId,
            pub(crate) page_id: types::PageId,
            #[serde(default)]
            pub(crate) workflow_id: Option<types::WorkflowId>,
            #[serde(default)]
            pub(crate) command_id: Option<types::CommandId>,
            #[serde(default)]
            pub(crate) attempt_id: Option<types::AttemptId>,
            #[serde(default)]
            pub(crate) idempotency_key: Option<String>,
            $($(#[$field_meta])* pub(crate) $field : $ty,)*
        }
    };
}

intent_args!(IntentLocateArgs {
    purpose: String,
    hints: Option<types::IntentHints>,
});

intent_args!(IntentFillArgs {
    purpose: String,
    hints: Option<types::IntentHints>,
    value: types::ControlAction,
});

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) enum EvidenceDetail {
    Compact,
    Full,
}

intent_args!(IntentCompleteFormArgs {
    purpose: String,
    hints: Option<types::IntentHints>,
    fields: Vec<CompleteFormFieldArgs>,
    evidence_detail: Option<EvidenceDetail>,
    screenshot: Option<bool>,
    #[serde(rename = "fileOnly")]
    _file_only: Option<bool>,
});

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct CompleteFormFieldArgs {
    name: String,
    purpose: Option<String>,
    #[serde(default)]
    hints: types::IntentHints,
    value: types::ControlAction,
    revealed_by: Option<types::IntentHints>,
}

impl From<CompleteFormFieldArgs> for types::CompleteFormField {
    fn from(field: CompleteFormFieldArgs) -> Self {
        Self {
            purpose: field.purpose.unwrap_or_else(|| field.name.clone()),
            name: field.name,
            hints: field.hints,
            value: field.value,
            revealed_by: field.revealed_by,
        }
    }
}

intent_args!(IntentSubmitAndVerifyArgs {
    purpose: String,
    hints: Option<types::IntentHints>,
    expected_state: Option<types::WaitForCommand>,
    evidence_detail: Option<EvidenceDetail>,
    auto_checkpoint: Option<bool>,
    // Acknowledge a prior completed submit for this workflow and submit
    // anyway. Absent/false: a second Boundary submit against the same
    // workflow is refused with `boundaryAlreadyExecuted`.
    re_submit: Option<bool>,
    screenshot: Option<bool>,
    #[serde(rename = "fileOnly")]
    _file_only: Option<bool>,
});

intent_args!(IntentWaitForStateArgs {
    condition: types::WaitCondition,
    timeout_ms: u64,
});

// Both spellings stay `Option` so serde accepts neither and both. Exactly one
// is decided by `argument_contracts::exactly_one_follow_wait`, not by this
// struct. Do not default a wait here: a follow with neither is an unverified
// click, and a default would misreport it as verified.
intent_args!(IntentFollowArgs {
    purpose: String,
    hints: Option<types::IntentHints>,
    expected_destination: Option<types::WaitForCommand>,
    target_wait_ms: Option<u64>,
    expected_state: Option<types::WaitForCommand>,
    evidence_detail: Option<EvidenceDetail>,
    boundary: Option<bool>,
    auto_checkpoint: Option<bool>,
});

intent_args!(IntentDismissObstructionArgs {
    purpose: String,
    hints: Option<types::IntentHints>,
    timeout_ms: Option<u64>,
});

intent_args!(IntentEnterCodeArgs {
    code: String,
    hints: Option<types::IntentHints>,
    submit: Option<bool>,
    expected_state: Option<types::WaitForCommand>,
    auto_checkpoint: Option<bool>,
});

intent_args!(IntentExtractArgs {
    purpose: String,
    fields: Vec<ExtractFieldArgs>,
});

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ExtractFieldArgs {
    name: String,
    purpose: Option<String>,
    #[serde(default)]
    hints: types::IntentHints,
    #[serde(default)]
    value: types::ExtractValueKind,
}

impl From<ExtractFieldArgs> for types::ExtractField {
    fn from(field: ExtractFieldArgs) -> Self {
        Self {
            purpose: field.purpose.unwrap_or_else(|| field.name.clone()),
            name: field.name,
            hints: field.hints,
            value: field.value,
        }
    }
}

intent_args!(IntentSolveChallengeArgs {
    purpose: String,
    hints: Option<types::SolveChallengeHints>,
});

intent_args!(IntentDetectChallengeArgs {
    purpose: String,
    hints: Option<types::DetectChallengeHints>,
});

page_scoped_args!(NavigateArgs {
    url: String,
    include_post_state: Option<bool>,
    wait_until: Option<types::WaitUntil>,
    timeout_ms: Option<u64>,
});

/// Click is the one flat primitive that can be Boundary class, so — like the
/// intent tools — it accepts caller-pinned `commandId`/`attemptId` for the
/// pre-action checkpoint gate (see `pin_envelope_ids`). When `boundary` is
/// true, `autoCheckpoint` defaults to true and mints that checkpoint in the
/// same call.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ClickArgs {
    pub(crate) session_id: types::SessionId,
    pub(crate) page_id: types::PageId,
    #[serde(default)]
    pub(crate) workflow_id: Option<types::WorkflowId>,
    #[serde(default)]
    pub(crate) command_id: Option<types::CommandId>,
    #[serde(default)]
    pub(crate) attempt_id: Option<types::AttemptId>,
    pub(crate) selector: Option<String>,
    pub(crate) target: Option<types::TargetSpec>,
    pub(crate) boundary: Option<bool>,
    #[serde(default)]
    pub(crate) include_post_state: Option<bool>,
    #[serde(default)]
    pub(crate) auto_checkpoint: Option<bool>,
    pub(crate) expected_url: Option<String>,
    #[serde(default)]
    pub(crate) modifiers: Vec<types::ClickModifier>,
}

/// Popup wait is always Boundary class, so — like boundary `click` — it
/// accepts caller-pinned `commandId`/`attemptId` and defaults
/// `autoCheckpoint` to true so the flat tool is usable without a prior
/// `checkpoint_save`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ClickAndWaitForPopupArgs {
    pub(crate) session_id: types::SessionId,
    pub(crate) page_id: types::PageId,
    #[serde(default)]
    pub(crate) workflow_id: Option<types::WorkflowId>,
    #[serde(default)]
    pub(crate) command_id: Option<types::CommandId>,
    #[serde(default)]
    pub(crate) attempt_id: Option<types::AttemptId>,
    pub(crate) selector: Option<String>,
    pub(crate) target: Option<types::TargetSpec>,
    pub(crate) timeout_ms: Option<u64>,
    #[serde(default)]
    pub(crate) auto_checkpoint: Option<bool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ClickAndWaitForDownloadArgs {
    pub(crate) session_id: types::SessionId,
    pub(crate) page_id: types::PageId,
    #[serde(default)]
    pub(crate) workflow_id: Option<types::WorkflowId>,
    #[serde(default)]
    pub(crate) command_id: Option<types::CommandId>,
    #[serde(default)]
    pub(crate) attempt_id: Option<types::AttemptId>,
    pub(crate) selector: Option<String>,
    pub(crate) target: Option<types::TargetSpec>,
    pub(crate) timeout_ms: Option<u64>,
    #[serde(default)]
    pub(crate) auto_checkpoint: Option<bool>,
}

page_scoped_args!(TypeTextArgs {
    selector: Option<String>,
    target: Option<types::TargetSpec>,
    value: String,
    clear_first: Option<bool>,
    expected_url: Option<String>,
});

page_scoped_args!(PressKeyArgs {
    key: types::Key,
    modifiers: Option<Vec<types::ClickModifier>>,
    target: Option<types::TargetSpec>,
});

page_scoped_args!(InspectArgs {
    selector: Option<String>,
    target: Option<types::TargetSpec>,
    include_html: Option<bool>,
});

page_scoped_args!(ScreenshotArgs {
    mode: Option<types::ScreenshotMode>,
    max_edge: Option<u32>,
    save_as: Option<String>,
    file_only: Option<bool>,
});

page_scoped_args!(WaitForArgs {
    condition: Option<types::WaitCondition>,
    timeout_ms: Option<u64>,
    duration_ms: Option<u64>,
});

page_scoped_args!(UploadFilesArgs {
    selector: Option<String>,
    target: Option<types::TargetSpec>,
    control_id: Option<String>,
    paths: Vec<String>,
    expected_state: Option<types::WaitForCommand>,
    auto_checkpoint: Option<bool>,
});

page_scoped_args!(EvaluateJavaScriptArgs {
    expression: String,
    timeout_ms: Option<u64>,
    await_promise: Option<bool>,
});

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct PageListArgs {
    pub(crate) session_id: types::SessionId,
    #[serde(default)]
    pub(crate) workflow_id: Option<types::WorkflowId>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct SessionCloseArgs {
    pub(crate) session_id: types::SessionId,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct PageCloseArgs {
    pub(crate) session_id: types::SessionId,
    pub(crate) page_id: types::PageId,
    #[serde(default)]
    pub(crate) workflow_id: Option<types::WorkflowId>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct FormSnapshotArgs {
    pub(crate) session_id: types::SessionId,
    pub(crate) page_id: types::PageId,
    #[serde(default)]
    pub(crate) max_controls: Option<u32>,
    /// Accepted and ignored: `RuntimeInterface::form_snapshot` takes no
    /// workflow. Kept deserializable so a caller that sends it is not rejected
    /// by `deny_unknown_fields`.
    #[allow(dead_code)]
    #[serde(default)]
    pub(crate) workflow_id: Option<types::WorkflowId>,
}

page_scoped_args!(ControlActionArgs {
    target: types::FormControlTarget,
    action: types::ControlAction,
});

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct A11ySnapshotArgs {
    pub(crate) session_id: types::SessionId,
    pub(crate) page_id: types::PageId,
    #[serde(default)]
    pub(crate) max_nodes: Option<u32>,
    #[serde(default)]
    pub(crate) target: Option<types::TargetSpec>,
    #[serde(default)]
    pub(crate) workflow_id: Option<types::WorkflowId>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct PageHealthArgs {
    pub(crate) session_id: types::SessionId,
    pub(crate) page_id: types::PageId,
    #[serde(default)]
    pub(crate) clear: Option<bool>,
    #[serde(default)]
    pub(crate) workflow_id: Option<types::WorkflowId>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct NetworkLogArgs {
    pub(crate) session_id: types::SessionId,
    pub(crate) page_id: types::PageId,
    #[serde(default)]
    pub(crate) clear: Option<bool>,
    #[serde(default)]
    pub(crate) workflow_id: Option<types::WorkflowId>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct EmulateArgs {
    pub(crate) session_id: types::SessionId,
    pub(crate) page_id: types::PageId,
    #[serde(default)]
    pub(crate) viewport: Option<types::ViewportSize>,
    #[serde(default)]
    pub(crate) geolocation: Option<types::GeolocationCoordinates>,
    #[serde(default)]
    pub(crate) mobile: Option<bool>,
    #[serde(default)]
    pub(crate) workflow_id: Option<types::WorkflowId>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct DialogArgs {
    pub(crate) session_id: types::SessionId,
    pub(crate) page_id: types::PageId,
    pub(crate) action: types::DialogAction,
    #[serde(default)]
    pub(crate) timeout_ms: Option<u64>,
    #[serde(default)]
    pub(crate) workflow_id: Option<types::WorkflowId>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct PdfArgs {
    pub(crate) session_id: types::SessionId,
    pub(crate) page_id: types::PageId,
    #[serde(default)]
    pub(crate) landscape: bool,
    #[serde(default)]
    pub(crate) print_background: Option<bool>,
    #[serde(default)]
    pub(crate) scale: Option<f64>,
    #[serde(default)]
    pub(crate) page_ranges: Option<String>,
    #[serde(default)]
    pub(crate) workflow_id: Option<types::WorkflowId>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct CookieGetArgs {
    pub(crate) session_id: types::SessionId,
    pub(crate) page_id: types::PageId,
    #[serde(default)]
    pub(crate) urls: Vec<String>,
    #[serde(default)]
    pub(crate) workflow_id: Option<types::WorkflowId>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct CookieSetArgs {
    pub(crate) session_id: types::SessionId,
    pub(crate) page_id: types::PageId,
    pub(crate) cookies: Vec<types::SetCookieParam>,
    #[serde(default)]
    pub(crate) workflow_id: Option<types::WorkflowId>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct CookieDeleteArgs {
    pub(crate) session_id: types::SessionId,
    pub(crate) page_id: types::PageId,
    #[serde(default)]
    pub(crate) urls: Vec<String>,
    #[serde(default)]
    pub(crate) names: Vec<String>,
    #[serde(default)]
    pub(crate) workflow_id: Option<types::WorkflowId>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ExtractStructuredArgs {
    pub(crate) session_id: types::SessionId,
    pub(crate) page_id: types::PageId,
    #[serde(default)]
    pub(crate) workflow_id: Option<types::WorkflowId>,
    pub(crate) schema: serde_json::Value,
    #[serde(default)]
    pub(crate) purpose: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct DownloadUrlArgs {
    pub(crate) session_id: types::SessionId,
    pub(crate) page_id: types::PageId,
    pub(crate) url: String,
    #[serde(default)]
    pub(crate) expected_content_type: Option<String>,
    pub(crate) max_bytes: u64,
    #[serde(default)]
    pub(crate) save_as: Option<String>,
    #[serde(default)]
    pub(crate) workflow_id: Option<types::WorkflowId>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct EventsReadArgs {
    #[serde(default)]
    pub(crate) cursor: u64,
    pub(crate) limit: usize,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ResourceReadArgs {
    pub(crate) uri: String,
    #[serde(default, rename = "_meta")]
    pub(crate) _meta: Option<Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PromptGetArgs {
    pub(crate) name: String,
    #[serde(default = "empty_arguments")]
    pub(crate) arguments: Value,
    #[serde(default, rename = "_meta")]
    pub(crate) _meta: Option<Value>,
}

#[cfg(test)]
mod tests {
    use super::{IntentCompleteFormArgs, IntentFollowArgs, UploadFilesArgs, WorkflowObserveArgs};

    #[test]
    fn workflow_observe_goal_limit_counts_unicode_scalars_not_utf8_bytes() {
        let parse = |goal| {
            serde_json::from_value::<WorkflowObserveArgs>(serde_json::json!({
                // `WORKFLOW_SCOPE_TOOLS`: the handle arrives normalized as
                // explicit ids, so the parser (like the validator) only
                // ever sees the id form.
                "sessionId":"00000000-0000-0000-0000-000000000001",
                "pageId":"00000000-0000-0000-0000-000000000002",
                "workflowId":"00000000-0000-0000-0000-000000000003",
                "goal":goal,
            }))
            .expect("observe arguments parse")
        };
        assert!(parse("é".repeat(256)).goal_within_scalar_bound());
        assert!(!parse("é".repeat(257)).goal_within_scalar_bound());
    }

    #[test]
    fn upload_files_accepts_form_snapshot_control_id() {
        let args = serde_json::from_value::<UploadFilesArgs>(serde_json::json!({
            "sessionId":"00000000-0000-0000-0000-000000000001",
            "pageId":"00000000-0000-0000-0000-000000000002",
            "controlId":"control-4",
            "paths":["/allowed/resume.pdf"]
        }))
        .expect("controlId upload arguments parse");
        assert_eq!(args.control_id.as_deref(), Some("control-4"));
        assert!(args.selector.is_none() && args.target.is_none());
    }

    #[test]
    fn upload_files_accepts_application_confirmation_state() {
        let args = serde_json::from_value::<UploadFilesArgs>(serde_json::json!({
            "sessionId":"00000000-0000-0000-0000-000000000001",
            "pageId":"00000000-0000-0000-0000-000000000002",
            "selector":"#resume",
            "paths":["/allowed/resume.pdf"],
            "expectedState":{
                "condition":{"kind":"url","matcher":{"kind":"contains","value":"uploaded"}},
                "timeoutMs":5000
            }
        }))
        .expect("confirmation upload arguments parse");
        assert!(args.expected_state.is_some());
    }

    /// `intent_fill`'s top-level `hints` shape must also parse on
    /// `intent_complete_form`: the dispatch arm decides whether it applies
    /// (single field, no field-level hints) or is rejected (`hintsPerField`).
    #[test]
    fn intent_complete_form_accepts_top_level_hints() {
        let args = serde_json::from_value::<IntentCompleteFormArgs>(serde_json::json!({
            "sessionId":"00000000-0000-0000-0000-000000000001",
            "pageId":"00000000-0000-0000-0000-000000000002",
            "purpose":"pick a billing cycle",
            "fields":[{
                "name":"Billing cycle",
                "purpose":"select the billing cycle",
                "value":{"kind":"selectOne","value":"annual"}
            }],
            "hints":{"role":"combobox","accessibleName":"Billing cycle"}
        }))
        .expect("top-level hints parses");
        let hints = args.hints.expect("hints carried through");
        assert_eq!(hints.role.as_deref(), Some("combobox"));
        assert_eq!(hints.accessible_name.as_deref(), Some("Billing cycle"));
    }

    #[test]
    fn intent_follow_accepts_one_expected_state_spelling() {
        let base = serde_json::json!({
            "sessionId":"00000000-0000-0000-0000-000000000001",
            "pageId":"00000000-0000-0000-0000-000000000002",
            "purpose":"generate report",
            "evidenceDetail":"compact"
        });
        let wait = serde_json::json!({
            "condition":{"kind":"url","matcher":{"kind":"contains","value":"/reports"}},
            "timeoutMs":30_000
        });
        for key in crate::argument_contracts::FOLLOW_WAIT_FIELDS {
            let mut value = base.clone();
            value[key] = wait.clone();
            let args = serde_json::from_value::<IntentFollowArgs>(value)
                .unwrap_or_else(|error| panic!("{key} must parse: {error}"));
            crate::argument_contracts::exactly_one_follow_wait(
                args.expected_destination,
                args.expected_state,
            )
            .unwrap_or_else(|error| panic!("{key} must be the one wait: {error}"));
        }
        let mut both = base.clone();
        both[crate::argument_contracts::EXPECTED_DESTINATION] = wait.clone();
        both[crate::argument_contracts::EXPECTED_STATE] = wait;
        let args = serde_json::from_value::<IntentFollowArgs>(both)
            .expect("both spellings parse; the contract rejects them");
        assert!(crate::argument_contracts::exactly_one_follow_wait(
            args.expected_destination,
            args.expected_state,
        )
        .is_err());
        // Neither spelling still parses. Dispatch names the fix through
        // `exactly_one_follow_wait` instead of a generic `malformedArguments`.
        let args = serde_json::from_value::<IntentFollowArgs>(base)
            .expect("expectedDestination-less intent_follow still parses");
        assert!(crate::argument_contracts::exactly_one_follow_wait(
            args.expected_destination,
            args.expected_state,
        )
        .is_err());
    }

    #[test]
    fn workflow_start_requires_a_profile() {
        let args = serde_json::from_value::<super::WorkflowStartArgs>(serde_json::json!({
            "url": "https://example.test/"
        }));
        assert!(args.is_err());
        assert!(crate::schema::validate_tool_arguments(
            "workflow_start",
            &serde_json::json!({"url": "https://example.test/"})
        )
        .is_err());
    }
}
