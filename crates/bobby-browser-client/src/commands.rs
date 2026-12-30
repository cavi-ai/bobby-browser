//! Command envelopes, primitives, intents, and session create/open requests.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

use crate::{
    AttemptId, CommandId, FormControlTarget, PageId, SessionId, WorkflowId, MAX_FORM_REFERENCES,
    MAX_FORM_VALUE_BYTES,
};

/// Maximum UTF-8 byte length for intent `purpose` strings.
pub const MAX_INTENT_PURPOSE_BYTES: usize = 256;

/// Envelope submitted to `POST /v1/commands`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct CommandEnvelope {
    pub schema_version: u16,
    pub command_id: CommandId,
    pub workflow_id: WorkflowId,
    pub attempt_id: AttemptId,
    pub session_id: SessionId,
    pub page_id: Option<PageId>,
    pub deadline: crate::WireTimestamp,
    pub command: RuntimeCommand,
}

impl CommandEnvelope {
    pub const SCHEMA_VERSION: u16 = 2;

    /// Returns a copy safe for durable journals (URLs sanitized).
    /// Keep the live envelope in memory for execution.
    pub fn journal_safe(&self) -> Self {
        let mut safe = self.clone();
        safe.command.sanitize_urls();
        safe
    }
}

/// Nested command wire shape: `{ kind: "intent" | "primitive", input: … }`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "kind", content = "input", rename_all = "camelCase")]
pub enum RuntimeCommand {
    Primitive(PrimitiveCommand),
    Intent(IntentCommand),
}

impl RuntimeCommand {
    pub fn class(&self) -> CommandClass {
        match self {
            Self::Primitive(command) => command.class(),
            Self::Intent(command) => command.class(),
        }
    }

    pub fn sanitize_urls(&mut self) {
        match self {
            Self::Primitive(command) => command.sanitize_urls(),
            Self::Intent(IntentCommand::EnterCode(intent)) => intent.code.redact(),
            Self::Intent(_) => {}
        }
    }

    /// True when the command drives the browser's password manager or types a
    /// configured credential, which the session must opt into with
    /// `ExecutionPolicy::password_manager`.
    pub fn uses_password_manager(&self) -> bool {
        let fill = |action: &ControlAction| {
            matches!(
                action,
                ControlAction::PasswordManagerFill | ControlAction::Credential { .. }
            )
        };
        match self {
            Self::Primitive(PrimitiveCommand::ControlAction(command)) => fill(&command.action),
            Self::Intent(IntentCommand::Fill(intent)) => fill(&intent.value),
            Self::Intent(IntentCommand::CompleteForm(intent)) => {
                intent.fields.iter().any(|field| fill(&field.value))
            }
            _ => false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "kind", content = "input", rename_all = "camelCase")]
pub enum IntentCommand {
    Locate(LocateIntent),
    Fill(FillIntent),
    CompleteForm(CompleteFormIntent),
    SubmitAndVerify(SubmitAndVerifyIntent),
    WaitForState(WaitForStateIntent),
    Follow(FollowIntent),
    DismissObstruction(DismissObstructionIntent),
    Extract(ExtractIntent),
    /// Vision-primary challenge solving (captchas, verification widgets).
    /// Bypasses DOM resolution: the engine loops screenshot → vision proposal
    /// → action until the model reports the challenge solved or the hint
    /// timeout elapses.
    SolveChallenge(crate::challenges::SolveChallengeIntent),
    /// Read-only challenge classification: screenshot → vision classify →
    /// report. Never acts on the page, so it is replayable like Locate.
    DetectChallenge(crate::challenges::DetectChallengeIntent),
    /// Enters a one-time code into the code step a page is showing and, by
    /// default, submits it. The code is a credential and never leaves the
    /// command: it is redacted from evidence, errors and the journal.
    EnterCode(EnterCodeIntent),
}

impl IntentCommand {
    pub fn class(&self) -> CommandClass {
        match self {
            Self::Locate(_) | Self::WaitForState(_) | Self::Extract(_) => CommandClass::Replayable,
            Self::DetectChallenge(_) => CommandClass::Replayable,
            Self::Fill(_) | Self::CompleteForm(_) | Self::DismissObstruction(_) => {
                CommandClass::Reconciliable
            }
            Self::SolveChallenge(_) => CommandClass::Reconciliable,
            Self::EnterCode(intent) => {
                if intent.submit {
                    CommandClass::Boundary
                } else {
                    CommandClass::Reconciliable
                }
            }
            Self::SubmitAndVerify(_) => CommandClass::Boundary,
            Self::Follow(intent) => {
                if intent.boundary {
                    CommandClass::Boundary
                } else {
                    CommandClass::Reconciliable
                }
            }
        }
    }
}

/// Optional targeting hints for intents. All fields are optional on the wire
/// (`#[serde(default)]`); a body like `{"role":"textbox"}` must deserialize.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", default)]
pub struct IntentHints {
    pub role: Option<String>,
    pub near_text: Option<TextMatch>,
    /// Accessible name of the control, matched exactly. Accepts an
    /// `a11y_snapshot` node's `target` verbatim, which carries
    /// `{role, accessibleName, ordinal}`.
    /// Equivalent to `near_text: Exact`; setting both to different values is
    /// refused rather than resolved.
    pub accessible_name: Option<String>,
    /// Attribute values the control carries, as a `form_snapshot` target
    /// gives them.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub attributes: BTreeMap<String, String>,
    pub ordinal: Option<usize>,
    pub frame_path: Vec<TargetSpec>,
    pub shadow_path: Vec<TargetSpec>,
    pub allow_best_match: bool,
    /// Optional snapshot ref from the latest accessibility snapshot (`e12`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_ref: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct LocateIntent {
    pub purpose: String,
    #[serde(default)]
    pub hints: IntentHints,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct FillIntent {
    pub purpose: String,
    #[serde(default)]
    pub hints: IntentHints,
    pub value: ControlAction,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct CompleteFormField {
    pub name: String,
    pub purpose: String,
    #[serde(default)]
    pub hints: IntentHints,
    pub value: ControlAction,
    /// Hints for a control to click before this field is resolved -- set
    /// when the field only exists once the fields filled so far are
    /// submitted (for example an MFA code field revealed after email and
    /// password are submitted). Resolved and clicked the same way a
    /// `SubmitAndVerify` button is, then this field's own target is waited
    /// for before it is filled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revealed_by: Option<IntentHints>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct CompleteFormIntent {
    pub purpose: String,
    pub fields: Vec<CompleteFormField>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SubmitAndVerifyIntent {
    pub purpose: String,
    #[serde(default)]
    pub hints: IntentHints,
    /// The state that proves the submit took. Without one, the submit is
    /// verified by the page changing URL, the submit control leaving it, or
    /// the form showing other fields; fields the page marks invalid fail it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_state: Option<WaitForCommand>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct WaitForStateIntent {
    pub condition: WaitCondition,
    pub timeout_ms: u64,
}

/// Maximum polling time for a missing action target.
pub const MAX_TARGET_WAIT_MS: u64 = 5_000;

/// Follow a control and wait for the expected destination.
///
/// Set `boundary` when activation may mutate state or trigger a side effect
/// (same meaning as [`ClickCommand::boundary`]).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct FollowIntent {
    pub purpose: String,
    #[serde(default)]
    pub hints: IntentHints,
    pub expected_destination: WaitForCommand,
    /// Cap polling for a missing control before a non-boundary click. Zero
    /// takes one sample. Omission keeps the normal wait for late controls.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(range(max = MAX_TARGET_WAIT_MS)))]
    pub target_wait_ms: Option<u64>,
    #[serde(default)]
    pub boundary: bool,
}

impl FollowIntent {
    pub fn validate_target_wait(&self) -> Result<(), &'static str> {
        match self.target_wait_ms {
            Some(_) if self.boundary => Err("omit targetWaitMs for boundary actions"),
            Some(ms) if ms > MAX_TARGET_WAIT_MS => Err("targetWaitMs must be between 0 and 5000"),
            _ => Ok(()),
        }
    }
}

/// A one-time code. Serializes as a plain string and never prints: `Debug`
/// redacts it so a logged command cannot leak the credential.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(transparent)]
pub struct OneTimeCode(String);

impl OneTimeCode {
    pub fn new(code: impl Into<String>) -> Self {
        Self(code.into())
    }

    /// The code as the page should receive it: spaces and dashes removed.
    pub fn normalized(&self) -> String {
        self.0
            .chars()
            .filter(|ch| !ch.is_whitespace() && !matches!(ch, '-' | '\u{2010}'..='\u{2015}'))
            .collect()
    }

    /// Replaces the code with a marker, for journals.
    pub fn redact(&mut self) {
        self.0 = "[redacted-code]".into();
    }
}

impl std::fmt::Debug for OneTimeCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("OneTimeCode([redacted])")
    }
}

/// Longest code the intent accepts, in characters after normalization.
pub const MAX_ONE_TIME_CODE_CHARS: usize = 32;

fn default_enter_code_submit() -> bool {
    true
}

/// Enter a one-time code into the code step the page shows (one field, or one
/// character per box) and, when `submit` is set, submit it.
///
/// Boundary when it submits: a code consumed by the page cannot be replayed.
/// Verification is built in: the entered value is read back from each field,
/// then `expected_state` must hold, or the page must leave the code step.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct EnterCodeIntent {
    pub code: OneTimeCode,
    #[serde(default)]
    pub hints: IntentHints,
    #[serde(default = "default_enter_code_submit")]
    pub submit: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_state: Option<WaitForCommand>,
}

pub const DEFAULT_DISMISS_OBSTRUCTION_TIMEOUT_MS: u64 = 5_000;

fn default_dismiss_timeout_ms() -> u64 {
    DEFAULT_DISMISS_OBSTRUCTION_TIMEOUT_MS
}

/// Dismiss an obstruction (overlay, cookie banner, etc.).
///
/// Always reconciliable. Verification is built in: after acting, the same
/// target must be detached or hidden.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct DismissObstructionIntent {
    pub purpose: String,
    #[serde(default)]
    pub hints: IntentHints,
    #[serde(default = "default_dismiss_timeout_ms")]
    pub timeout_ms: u64,
}

/// Value to extract from a resolved field. `Href` is shorthand for
/// `attribute = "href"`; other attributes use [`ExtractValueKind::Attribute`].
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum ExtractValueKind {
    #[default]
    Text,
    Attribute {
        attribute: String,
    },
    Href,
}

/// One named field within an [`ExtractIntent`], resolved independently of siblings.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ExtractField {
    pub name: String,
    pub purpose: String,
    #[serde(default)]
    pub hints: IntentHints,
    #[serde(default)]
    pub value: ExtractValueKind,
}

/// Structured extraction intent. Replayable (does not mutate the page).
///
/// Fields resolve independently: a missing field is reported in that field's
/// evidence rather than failing the whole command.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ExtractIntent {
    pub purpose: String,
    pub fields: Vec<ExtractField>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "kind", content = "input", rename_all = "camelCase")]
pub enum PrimitiveCommand {
    Navigate(NavigateCommand),
    DownloadUrl(DownloadUrlCommand),
    Inspect(InspectCommand),
    Click(ClickCommand),
    TypeText(TypeTextCommand),
    UploadFiles(UploadFilesCommand),
    UploadAndConfirm(UploadAndConfirmCommand),
    OpenPage(OpenPageCommand),
    ListPages(ListPagesCommand),
    ClosePage(ClosePageCommand),
    ActivatePage(ActivatePageCommand),
    AccessibilitySnapshot(AccessibilitySnapshotCommand),
    ExtractStructured(ExtractStructuredCommand),
    GetCookies(GetCookiesCommand),
    PrintToPdf(PrintToPdfCommand),
    HandleDialog(HandleDialogCommand),
    Emulate(EmulateCommand),
    NetworkLog(NetworkLogCommand),
    PageHealth(PageHealthCommand),
    SetCookies(SetCookiesCommand),
    DeleteCookies(DeleteCookiesCommand),
    ClickAndWaitForPopup(ClickAndWaitForPopupCommand),
    ClickAndWaitForDownload(ClickAndWaitForDownloadCommand),
    WaitFor(WaitForCommand),
    CaptureScreenshot(CaptureScreenshotCommand),
    ControlAction(ControlActionCommand),
    PressKey(PressKeyCommand),
    SetFocusEmulation(SetFocusEmulationCommand),
    SetEmulatedMedia(SetEmulatedMediaCommand),
    EvaluateJavaScript(EvaluateJavaScriptCommand),
}

impl PrimitiveCommand {
    fn sanitize_urls(&mut self) {
        fn sanitize(value: &mut String) {
            let Ok(mut url) = url::Url::parse(value) else {
                *value = "[redacted-invalid-url]".into();
                return;
            };
            let _ = url.set_username("");
            let _ = url.set_password(None);
            url.set_query(None);
            url.set_fragment(None);
            *value = url.to_string();
        }
        match self {
            Self::Navigate(command) => sanitize(&mut command.url),
            Self::DownloadUrl(command) => {
                sanitize(&mut command.url);
                if let Some(save_as) = &mut command.save_as {
                    *save_as = "[redacted-download-path]".into();
                }
            }
            Self::UploadFiles(command) => {
                for (index, path) in command.paths.iter_mut().enumerate() {
                    *path = format!("upload://input/{index}");
                }
            }
            Self::UploadAndConfirm(command) => {
                for (index, path) in command.upload.paths.iter_mut().enumerate() {
                    *path = format!("upload://input/{index}");
                }
            }
            Self::OpenPage(command) => {
                if let Some(url) = &mut command.url {
                    sanitize(url);
                }
            }
            Self::Click(command) => {
                if let Some(url) = &mut command.expected_url {
                    sanitize(url);
                }
            }
            Self::ControlAction(command) => {
                if let ControlAction::SetFiles { paths } = &mut command.action {
                    for (index, path) in paths.iter_mut().enumerate() {
                        *path = format!("upload://input/{index}");
                    }
                }
            }
            _ => {}
        }
    }

    pub fn class(&self) -> CommandClass {
        match self {
            Self::Navigate(_)
            | Self::Inspect(_)
            | Self::OpenPage(_)
            | Self::ListPages(_)
            | Self::WaitFor(_)
            | Self::ActivatePage(_)
            | Self::Emulate(_)
            | Self::NetworkLog(_)
            | Self::PageHealth(_)
            | Self::AccessibilitySnapshot(_)
            | Self::ExtractStructured(_)
            | Self::GetCookies(_)
            | Self::PrintToPdf(_)
            | Self::CaptureScreenshot(_) => CommandClass::Replayable,
            Self::SetCookies(_) | Self::DeleteCookies(_) | Self::HandleDialog(_) => {
                CommandClass::Reconciliable
            }
            Self::DownloadUrl(_)
            | Self::TypeText(_)
            | Self::UploadFiles(_)
            | Self::ClosePage(_)
            | Self::EvaluateJavaScript(_) => CommandClass::Reconciliable,
            Self::ControlAction(_) => CommandClass::Reconciliable,
            Self::PressKey(_) => CommandClass::Reconciliable,
            Self::ClickAndWaitForPopup(_)
            | Self::ClickAndWaitForDownload(_)
            | Self::UploadAndConfirm(_) => CommandClass::Boundary,
            Self::Click(command) if command.boundary => CommandClass::Boundary,
            Self::Click(_) => CommandClass::Reconciliable,
            Self::SetFocusEmulation(_) => CommandClass::Reconciliable,
            Self::SetEmulatedMedia(_) => CommandClass::Reconciliable,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ControlActionCommand {
    pub target: FormControlTarget,
    pub action: ControlAction,
}

fn default_clear_first() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum ControlAction {
    SetText {
        value: String,
        #[serde(default = "default_clear_first", rename = "clearFirst")]
        clear_first: bool,
    },
    SetChecked {
        checked: bool,
    },
    SelectOne {
        value: String,
    },
    SelectMany {
        values: Vec<String>,
    },
    SetFiles {
        paths: Vec<String>,
    },
    Clear,
    Activate,
    /// Accept the browser password manager's suggestion for this credential
    /// field. Requires the session's `passwordManager` policy; never returns a value.
    PasswordManagerFill,
    /// Type the operator's configured credential `name` into this password
    /// field, on its configured origin only. Requires the session's
    /// `passwordManager` policy; never returns a value.
    Credential {
        name: String,
    },
}

impl ControlAction {
    pub fn validate(&self) -> Result<(), String> {
        fn bounded(value: &str, field: &str) -> Result<(), String> {
            if value.len() > MAX_FORM_VALUE_BYTES {
                return Err(format!("{field} exceeds {MAX_FORM_VALUE_BYTES} bytes"));
            }
            Ok(())
        }

        match self {
            Self::SetText { value, .. } | Self::SelectOne { value } => bounded(value, "value"),
            Self::SelectMany { values } => {
                if values.is_empty() || values.len() > MAX_FORM_REFERENCES {
                    return Err(format!(
                        "values must contain between 1 and {MAX_FORM_REFERENCES} items"
                    ));
                }
                let mut unique = BTreeSet::new();
                for value in values {
                    bounded(value, "selection value")?;
                    if !unique.insert(value) {
                        return Err("selection values must be unique".into());
                    }
                }
                Ok(())
            }
            Self::SetFiles { paths } => {
                if paths.is_empty() || paths.len() > MAX_FORM_REFERENCES {
                    return Err(format!(
                        "paths must contain between 1 and {MAX_FORM_REFERENCES} items"
                    ));
                }
                for path in paths {
                    bounded(path, "file path")?;
                }
                Ok(())
            }
            Self::SetChecked { .. } | Self::Clear | Self::Activate | Self::PasswordManagerFill => {
                Ok(())
            }
            Self::Credential { name } => {
                if name.is_empty() || name.len() > MAX_CREDENTIAL_NAME_BYTES {
                    return Err(format!(
                        "credential name must be 1 to {MAX_CREDENTIAL_NAME_BYTES} bytes"
                    ));
                }
                Ok(())
            }
        }
    }

    pub fn operation(&self) -> crate::FormControlOperation {
        match self {
            Self::SetText { .. } => crate::FormControlOperation::SetText,
            Self::SetChecked { .. } => crate::FormControlOperation::SetChecked,
            Self::SelectOne { .. } => crate::FormControlOperation::SelectOne,
            Self::SelectMany { .. } => crate::FormControlOperation::SelectMany,
            Self::SetFiles { .. } => crate::FormControlOperation::SetFiles,
            Self::Clear => crate::FormControlOperation::Clear,
            Self::Activate => crate::FormControlOperation::Activate,
            Self::PasswordManagerFill => crate::FormControlOperation::PasswordManagerFill,
            Self::Credential { .. } => crate::FormControlOperation::SetText,
        }
    }
}

/// Longest credential name a fill accepts.
pub const MAX_CREDENTIAL_NAME_BYTES: usize = 128;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct DownloadUrlCommand {
    pub url: String,
    pub expected_content_type: Option<String>,
    pub max_bytes: u64,
    pub save_as: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub enum CommandClass {
    Replayable,
    Reconciliable,
    Boundary,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct NavigateCommand {
    pub url: String,
    pub wait_until: WaitUntil,
    pub timeout_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub enum WaitUntil {
    Commit,
    DomContentLoaded,
    Interactive,
    NetworkIdle,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct InspectCommand {
    pub selector: Option<String>,
    pub target: Option<TargetSpec>,
    pub include_html: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub enum ClickModifier {
    Shift,
    Ctrl,
    Alt,
    Meta,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ClickCommand {
    pub selector: String,
    pub target: Option<TargetSpec>,
    pub boundary: bool,
    pub expected_url: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub modifiers: Vec<ClickModifier>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct TypeTextCommand {
    pub selector: String,
    pub target: Option<TargetSpec>,
    pub value: String,
    pub clear_first: bool,
    /// When set, fail before typing unless the page URL matches
    /// (same role as [`ClickCommand::expected_url`]).
    #[serde(default)]
    pub expected_url: Option<String>,
}

/// One key: a name from [`Key::NAMED`], or exactly one character that is neither
/// a control character nor private-use (U+E000 to U+F8FF).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "schema", schemars(with = "String"))]
#[serde(try_from = "String", into = "String")]
pub struct Key(String);

impl Key {
    pub const NAMED: [&'static str; 27] = [
        "Enter",
        "Tab",
        "Escape",
        "Backspace",
        "Delete",
        "Space",
        "ArrowUp",
        "ArrowDown",
        "ArrowLeft",
        "ArrowRight",
        "Home",
        "End",
        "PageUp",
        "PageDown",
        "Insert",
        "F1",
        "F2",
        "F3",
        "F4",
        "F5",
        "F6",
        "F7",
        "F8",
        "F9",
        "F10",
        "F11",
        "F12",
    ];

    pub fn parse(value: &str) -> Result<Self, String> {
        let mut characters = value.chars();
        let one_character = matches!(
            (characters.next(), characters.next()),
            (Some(character), None)
                if !character.is_control() && !('\u{e000}'..='\u{f8ff}').contains(&character)
        );
        if one_character || Self::NAMED.contains(&value) {
            return Ok(Self(value.to_owned()));
        }
        Err(format!(
            "key must be one printable character or one of {}",
            Self::NAMED.join(", ")
        ))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn is_named(&self) -> bool {
        Self::NAMED.contains(&self.as_str())
    }
}

impl TryFrom<String> for Key {
    type Error = String;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value)
    }
}

impl From<Key> for String {
    fn from(key: Key) -> Self {
        key.0
    }
}

/// Presses one key, alone or with held modifiers, on the target.
/// With no target the key goes to the control that holds focus.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PressKeyCommand {
    pub key: Key,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub modifiers: Vec<ClickModifier>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<TargetSpec>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct UploadFilesCommand {
    pub selector: String,
    pub target: Option<TargetSpec>,
    pub paths: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct UploadAndConfirmCommand {
    pub upload: UploadFilesCommand,
    pub expected_state: WaitForCommand,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct OpenPageCommand {
    pub url: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ListPagesCommand;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ClosePageCommand {
    pub page_id: PageId,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ActivatePageCommand {
    pub page_id: PageId,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct AccessibilitySnapshotCommand {
    pub max_nodes: Option<u32>,
    /// Scope the tree to the subtree rooted at this target (e.g. the form or
    /// dialog being worked on) instead of paying for the whole page on every
    /// re-read. Accepts the same shape as `wait_for` targets.
    #[serde(default)]
    pub target: Option<TargetSpec>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ExtractStructuredCommand {
    pub schema: serde_json::Value,
    pub purpose: Option<String>,
}

/// One cookie as returned by a cookie read on any engine.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CookieRecord {
    pub name: String,
    pub value: String,
    pub domain: String,
    pub path: String,
    pub secure: bool,
    pub http_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub same_site: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_unix: Option<f64>,
}

/// One cookie to store. `url` anchors the cookie's origin; `path`, flags, and
/// expiry are optional per the driver defaults.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SetCookieParam {
    pub name: String,
    pub value: String,
    pub url: String,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub secure: bool,
    #[serde(default)]
    pub http_only: bool,
    #[serde(default)]
    pub same_site: Option<String>,
    #[serde(default)]
    pub expires_unix: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NetworkLogCommand {
    /// Clear the recorded log after producing the artifact (default true).
    #[serde(default = "default_true")]
    pub clear: bool,
}

/// Read the page's recorded console errors, uncaught exceptions and failed requests.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PageHealthCommand {
    /// Empty the record after reading it.
    #[serde(default)]
    pub clear: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ViewportSize {
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GeolocationCoordinates {
    pub latitude: f64,
    pub longitude: f64,
    #[serde(default)]
    pub accuracy: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EmulateCommand {
    #[serde(default)]
    pub viewport: Option<ViewportSize>,
    #[serde(default)]
    pub geolocation: Option<GeolocationCoordinates>,
    /// Mobile device-metrics flag (Chromium); harmless elsewhere.
    #[serde(default)]
    pub mobile: Option<bool>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub enum DialogAction {
    Accept,
    Dismiss,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HandleDialogCommand {
    pub action: DialogAction,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PrintToPdfCommand {
    #[serde(default)]
    pub landscape: bool,
    #[serde(default = "default_print_background")]
    pub print_background: bool,
    #[serde(default)]
    pub scale: Option<f64>,
    #[serde(default)]
    pub page_ranges: Option<String>,
}

fn default_print_background() -> bool {
    true
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GetCookiesCommand {
    /// Restrict to these origin URLs; empty returns all cookies for the page's jar.
    #[serde(default)]
    pub urls: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SetCookiesCommand {
    pub cookies: Vec<SetCookieParam>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeleteCookiesCommand {
    /// Restrict deletion to these origin URLs; empty means every origin.
    #[serde(default)]
    pub urls: Vec<String>,
    /// Restrict deletion to these cookie names; empty means every cookie.
    #[serde(default)]
    pub names: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ClickAndWaitForPopupCommand {
    pub selector: String,
    pub target: Option<TargetSpec>,
    pub timeout_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ClickAndWaitForDownloadCommand {
    pub selector: String,
    pub target: Option<TargetSpec>,
    pub timeout_ms: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct TargetSpec {
    pub css: Option<String>,
    pub test_id: Option<String>,
    pub role: Option<String>,
    pub accessible_name: Option<String>,
    pub label: Option<String>,
    pub text: Option<TextMatch>,
    #[serde(default)]
    pub attributes: BTreeMap<String, String>,
    #[serde(default)]
    pub frame_path: Vec<Box<TargetSpec>>,
    #[serde(default)]
    pub shadow_path: Vec<Box<TargetSpec>>,
    pub ordinal: Option<usize>,
    #[serde(default)]
    pub allow_best_match: bool,
    /// Optional snapshot ref from the latest accessibility snapshot (`e12`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_ref: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "kind", content = "value", rename_all = "camelCase")]
pub enum TextMatch {
    Exact(String),
    Contains(String),
    Regex(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub enum ElementState {
    Attached,
    Detached,
    Visible,
    Hidden,
    Enabled,
    Disabled,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "PascalCase")]
pub enum NetworkResourceType {
    Document,
    Stylesheet,
    Image,
    Media,
    Font,
    Script,
    TextTrack,
    #[serde(rename = "XHR", alias = "Xhr")]
    Xhr,
    Fetch,
    Prefetch,
    EventSource,
    WebSocket,
    Manifest,
    SignedExchange,
    Ping,
    #[serde(rename = "CSPViolationReport")]
    CspViolationReport,
    Preflight,
    #[serde(rename = "FedCM")]
    FedCm,
    Other,
}

impl NetworkResourceType {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Document => "Document",
            Self::Stylesheet => "Stylesheet",
            Self::Image => "Image",
            Self::Media => "Media",
            Self::Font => "Font",
            Self::Script => "Script",
            Self::TextTrack => "TextTrack",
            Self::Xhr => "XHR",
            Self::Fetch => "Fetch",
            Self::Prefetch => "Prefetch",
            Self::EventSource => "EventSource",
            Self::WebSocket => "WebSocket",
            Self::Manifest => "Manifest",
            Self::SignedExchange => "SignedExchange",
            Self::Ping => "Ping",
            Self::CspViolationReport => "CSPViolationReport",
            Self::Preflight => "Preflight",
            Self::FedCm => "FedCM",
            Self::Other => "Other",
        }
    }
}

impl std::str::FromStr for NetworkResourceType {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "Document" | "document" => Ok(Self::Document),
            "Stylesheet" | "stylesheet" => Ok(Self::Stylesheet),
            "Image" | "image" => Ok(Self::Image),
            "Media" | "media" => Ok(Self::Media),
            "Font" | "font" => Ok(Self::Font),
            "Script" | "script" => Ok(Self::Script),
            "TextTrack" | "textTrack" | "texttrack" => Ok(Self::TextTrack),
            "XHR" | "Xhr" | "xhr" => Ok(Self::Xhr),
            "Fetch" | "fetch" => Ok(Self::Fetch),
            "Prefetch" | "prefetch" => Ok(Self::Prefetch),
            "EventSource" | "eventSource" | "eventsource" => Ok(Self::EventSource),
            "WebSocket" | "webSocket" | "websocket" => Ok(Self::WebSocket),
            "Manifest" | "manifest" => Ok(Self::Manifest),
            "SignedExchange" | "signedExchange" => Ok(Self::SignedExchange),
            "Ping" | "ping" => Ok(Self::Ping),
            "CSPViolationReport" | "cspViolationReport" => Ok(Self::CspViolationReport),
            "Preflight" | "preflight" => Ok(Self::Preflight),
            "FedCM" | "FedCm" | "fedCM" => Ok(Self::FedCm),
            "Other" | "other" => Ok(Self::Other),
            other => Err(format!("unknown network resource type: {other}")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum WaitCondition {
    Delay {
        #[serde(rename = "durationMs")]
        duration_ms: u64,
    },
    Element {
        target: Box<TargetSpec>,
        state: ElementState,
    },
    Text {
        target: Box<TargetSpec>,
        matcher: TextMatch,
    },
    Value {
        target: Box<TargetSpec>,
        matcher: TextMatch,
    },
    Url {
        matcher: TextMatch,
    },
    Document {
        ready: WaitUntil,
    },
    NetworkQuiet {
        #[serde(rename = "idleMs", alias = "idle_ms")]
        idle_ms: u64,
        #[serde(rename = "maxInFlight", alias = "max_in_flight")]
        max_in_flight: usize,
        #[serde(
            default,
            rename = "ignoreUrlSubstrings",
            alias = "ignore_url_substrings",
            skip_serializing_if = "Vec::is_empty"
        )]
        ignore_url_substrings: Vec<String>,
        #[serde(
            default,
            rename = "ignoreResourceTypes",
            alias = "ignore_resource_types",
            skip_serializing_if = "Vec::is_empty"
        )]
        ignore_resource_types: Vec<NetworkResourceType>,
        #[serde(
            default,
            rename = "ignoreLongLived",
            alias = "ignore_long_lived",
            skip_serializing_if = "std::ops::Not::not"
        )]
        ignore_long_lived: bool,
    },
    /// Every listed condition holds in the same poll. Lists 1 to 16
    /// conditions and cannot nest.
    All {
        conditions: Vec<WaitCondition>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct WaitForCommand {
    pub condition: WaitCondition,
    pub timeout_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum ScreenshotMode {
    Viewport,
    FullPage,
    Element {
        target: Box<TargetSpec>,
    },
    Clip {
        x: f64,
        y: f64,
        width: f64,
        height: f64,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct CaptureScreenshotCommand {
    pub mode: ScreenshotMode,
    /// Longest side, in pixels, of the stored screenshot; a larger capture
    /// is shrunk to it. Unset stores the capture as taken.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_edge: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SetFocusEmulationCommand {
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SetEmulatedMediaCommand {
    pub media: String,
    pub features: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct EvaluateJavaScriptCommand {
    pub expression: String,
    pub timeout_ms: u64,
    #[serde(default)]
    pub await_promise: bool,
}

/// Per-session gate for privileged execution. Defaults to deny; a session must
/// opt in even when the bearer token holds the matching capability.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ExecutionPolicy {
    #[serde(default)]
    pub javascript_evaluation: bool,
    #[serde(default)]
    pub vision_assist: bool,
    /// Whether workers leased for this session apply fingerprint spoofing.
    ///
    /// Per session, never process-wide: it changes what the browser presents to
    /// the page, so the caller chooses it and the runtime records the choice.
    #[serde(default)]
    pub fingerprint: bool,
    /// Whether workers leased for this session synthesize human-like input
    /// timing (`behavioral-engine`) instead of driving the browser directly.
    ///
    /// Off by default: it changes observable timing on the intent execution
    /// path. When on, the synthesized timing is carried in
    /// `Evidence::Humanization` so intent verification still agrees.
    #[serde(default)]
    pub humanize: bool,
    /// Whether `passwordManagerFill` may drive the browser's own password
    /// manager for this session. Off by default; the agent never sees a value.
    #[serde(default)]
    pub password_manager: bool,
    /// Whether this session may read and press the windows opened by the
    /// extensions the operator listed for its browser. Off by default.
    #[serde(default)]
    pub extension_windows: bool,
    /// Name of the registered vision node this session escalates to.
    ///
    /// `None` means no escalation, and naming an unconfigured node declines, so
    /// a session is never redirected to a provider it did not choose.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vision_node: Option<String>,
    /// Browser engine this session runs on; `None` uses the runtime's default.
    ///
    /// Sessions on different engines run side by side in one runtime. An
    /// engine the runtime has no worker for declines at creation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine: Option<crate::SkillBrowserEngine>,
    /// Launch this session's browser windowless even when the runtime opens
    /// windows. Runs on Chromium with a disposable profile.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub headless: bool,
    /// Record console errors and uncaught exceptions on Chromium. Turns on the
    /// Runtime domain, which pages can detect; Firefox records them always.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub page_errors: bool,
}

/// `POST /v1/sessions` body.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct CreateSessionRequest {
    pub profile: String,
    pub proxy: Option<String>,
    #[serde(default)]
    pub execution_policy: ExecutionPolicy,
    /// Godmode session: every execution-policy capability forced on, and
    /// every page-bound command runs under the ZigZagZig recovery ladder —
    /// a stuck command escalates through observe, re-resolve, retry,
    /// challenge solve, checkpoint, and session replacement automatically.
    /// Off by default; the ladder is opt-in per session.
    #[serde(default)]
    pub zigzagzig: bool,
}

/// `POST /v1/pages` body.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct OpenPageRequest {
    pub session_id: SessionId,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct NavigationRequest {
    pub page_id: PageId,
    pub url: String,
    pub wait_until: Option<String>,
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ExtractRequest {
    pub page_id: PageId,
    pub fields: serde_json::Value,
}

#[cfg(test)]
mod tests {
    use super::{Key, PrimitiveCommand};

    #[test]
    fn press_key_accepts_named_keys_and_single_characters_only() {
        for key in ["Tab", "F12", "a", "é", " "] {
            assert_eq!(Key::parse(key).unwrap().as_str(), key);
        }
        for key in ["", "Tabb", "ab", "\n", "\u{7}", "\u{e004}"] {
            assert!(Key::parse(key).is_err(), "{key:?} is not one key");
        }

        let command = |key: &str| {
            serde_json::from_value::<PrimitiveCommand>(serde_json::json!({
                "kind": "pressKey",
                "input": {"key": key}
            }))
        };
        let PrimitiveCommand::PressKey(input) = command("Tab").unwrap() else {
            panic!("pressKey must parse as a key press");
        };
        assert_eq!(input.key.as_str(), "Tab");
        assert!(input.modifiers.is_empty());
        assert!(input.target.is_none());
        assert!(command("Tabb").is_err());
    }
}
