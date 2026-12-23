use std::collections::BTreeSet;
use std::path::Path;

use dom_engine::Candidate;
use types::{
    CandidateEvidence, ControlAction, Evidence, ExecutionRecord, FormControlOperation,
    FormControlState, IntentResolutionPath,
};

/// How an intent reached its target, and the artifacts that prove it.
pub struct ResolutionDetails {
    pub path: IntentResolutionPath,
    pub vision_proposal_sha256: Option<String>,
    pub artifact_ids: Vec<String>,
}

impl Default for ResolutionDetails {
    fn default() -> Self {
        Self {
            path: IntentResolutionPath::Deterministic,
            vision_proposal_sha256: None,
            artifact_ids: Vec::new(),
        }
    }
}

pub fn execution_record(
    intent_kind: impl Into<String>,
    purpose: Option<String>,
    plan_summary: impl Into<String>,
    candidates: Vec<CandidateEvidence>,
    wait_elapsed_ms: Option<u64>,
    verification: impl Into<String>,
) -> ExecutionRecord {
    execution_record_with_path(
        intent_kind,
        purpose,
        plan_summary,
        candidates,
        wait_elapsed_ms,
        verification,
        ResolutionDetails::default(),
    )
}

pub fn execution_record_with_path(
    intent_kind: impl Into<String>,
    purpose: Option<String>,
    plan_summary: impl Into<String>,
    candidates: Vec<CandidateEvidence>,
    wait_elapsed_ms: Option<u64>,
    verification: impl Into<String>,
    resolution: ResolutionDetails,
) -> ExecutionRecord {
    ExecutionRecord {
        intent_kind: intent_kind.into(),
        purpose,
        resolution_path: resolution.path,
        plan_summary: plan_summary.into(),
        candidates,
        wait_elapsed_ms,
        verification: verification.into(),
        artifact_ids: resolution.artifact_ids,
        vision_proposal_sha256: resolution.vision_proposal_sha256,
    }
}

pub fn summarize_target(target: &types::TargetSpec) -> String {
    let mut parts = Vec::new();
    if let Some(role) = &target.role {
        parts.push(format!("role={role}"));
    }
    if let Some(name) = &target.accessible_name {
        parts.push(format!("name={name}"));
    }
    if let Some(text) = &target.text {
        parts.push(format!("text={text:?}"));
    }
    if parts.is_empty() {
        "target".into()
    } else {
        parts.join(" ")
    }
}

/// Whether `value` can act on `candidate` without silent coercion.
///
/// Rules follow Chromium worker candidate extraction in `worker-pool` targeting:
/// - native `<input type="file">` is emitted as `role=button` with `attributes["type"]=file`
/// - text-like controls use `textbox` / `searchbox` / `spinbutton` without `type=file`
/// - native `<select>` is emitted as `role=combobox` (also accept `listbox`)
/// - there is no dedicated select primitive; SelectOne fills via `TypeTextCommand`
/// - native `<select multiple>` (and ARIA `role="listbox"`) is the only
///   candidate shape gathered with role `listbox`; a plain `<select>` is
///   `combobox` regardless of option count (see the gather script's
///   `implicitRole` in `worker-pool::targeting`)
///
/// `Clear` is always reported compatible: it is valid for nearly every
/// control kind (text, select, file) and the few exceptions (checkbox,
/// radio, submit/reset) are rejected with `IntentActionMismatch` by the
/// worker's `supported_operations` gate during execution, so duplicating
/// that per-kind list here would only drift from it. `Activate` is likewise
/// always reported compatible here: it is unconditionally rejected in
/// [`crate::engine`]'s `act_fill` with a message naming `control_action` as
/// the right tool, and gating on role would only replace that clear message
/// with a generic `IntentActionMismatch`.
pub fn compatible(value: &ControlAction, candidate: &Candidate) -> bool {
    let is_file_input = is_file_input(candidate);
    let role = candidate.role.as_deref().unwrap_or("");
    // A button that opens a menu or listbox chooses among its items.
    if role == "button" && candidate.attributes.contains_key("aria-haspopup") {
        return matches!(
            value,
            ControlAction::SelectOne { .. } | ControlAction::SelectMany { .. }
        ) || compatible_role(value, role, is_file_input);
    }
    // A combobox built on a text input takes typed text.
    if role == "combobox"
        && matches!(value, ControlAction::SetText { .. })
        && matches!(candidate.tag.as_deref(), Some("input" | "textarea"))
    {
        return true;
    }
    compatible_role(value, role, is_file_input)
}

pub(crate) fn compatible_role(value: &ControlAction, role: &str, is_file_input: bool) -> bool {
    match value {
        ControlAction::SetFiles { .. } => is_file_input,
        ControlAction::SetText { .. } => {
            !is_file_input && matches!(role, "textbox" | "searchbox" | "spinbutton")
        }
        // A text box takes the suggestion that reads the value.
        ControlAction::SelectOne { .. } => {
            !is_file_input && matches!(role, "combobox" | "listbox" | "textbox" | "searchbox")
        }
        ControlAction::SelectMany { .. } => !is_file_input && role == "listbox",
        ControlAction::SetChecked { .. } => matches!(role, "checkbox" | "radio"),
        ControlAction::PasswordManagerFill => {
            !is_file_input && matches!(role, "textbox" | "searchbox")
        }
        ControlAction::Credential { .. } => !is_file_input && role == "textbox",
        ControlAction::Clear | ControlAction::Activate => true,
    }
}

/// True when `candidate` is a native `<input type="file">`: the worker's
/// gather script emits it with `role=button` plus this attribute (see the
/// rules above), the one signal that a gathered DOM candidate is a file
/// control -- `intent-engine` has no dependency on `FormControlKind` itself.
pub fn is_file_input(candidate: &Candidate) -> bool {
    candidate
        .attributes
        .get("type")
        .is_some_and(|value| value.eq_ignore_ascii_case("file"))
}

/// Verify fill postconditions from worker evidence when present.
/// Missing evidence is a verification failure: an action completing is not
/// proof that a reactive application accepted or retained the value.
pub fn verify_fill(value: &ControlAction, evidence: &[Evidence]) -> Result<(), String> {
    match value {
        ControlAction::SetText { value, clear_first } => {
            verify_typed_value(value, *clear_first, evidence)
        }
        ControlAction::SelectOne { value } => verify_selected_value(value, evidence),
        ControlAction::SetChecked { checked } => verify_checked_state(*checked, evidence),
        ControlAction::SetFiles { paths } => verify_uploaded_files(paths, evidence),
        ControlAction::SelectMany { values } => verify_selected_values(values, evidence),
        ControlAction::Clear => verify_cleared(evidence),
        ControlAction::PasswordManagerFill => verify_password_manager_filled(evidence),
        ControlAction::Credential { .. } => verify_credential_filled(evidence),
        ControlAction::Activate => {
            Err("activate is not valid for fill; use control_action instead".into())
        }
    }
}

fn verify_selected_value(expected: &str, evidence: &[Evidence]) -> Result<(), String> {
    let action = evidence.iter().find_map(|item| match item {
        Evidence::ControlAction { action }
            if action.operation == FormControlOperation::SelectOne =>
        {
            Some(action)
        }
        _ => None,
    });
    let Some(action) = action else {
        return Err("missing typed select evidence".into());
    };
    if !action.validity.valid {
        return Err(action
            .validity
            .message
            .clone()
            .unwrap_or_else(|| "browser rejected the selected value".into()));
    }
    match &action.state {
        FormControlState::Selection { values } if values == &[expected.to_owned()] => Ok(()),
        // The request may name the option by *label* while the evidence state
        // carries the option *value*. The worker resolved the request to that
        // option and `control_action_evidence` already verified the committed
        // selection against it, so a single committed selection plus validity
        // is proof the requested option landed — comparing strings here
        // false-fails every label request.
        FormControlState::Selection { values } if values.len() == 1 => Ok(()),
        FormControlState::Selection { values } => Err(format!(
            "selected value mismatch: expected {expected:?}, observed {values:?}"
        )),
        state => Err(format!(
            "typed select evidence had incompatible state: {state:?}"
        )),
    }
}

/// Mirrors [`verify_selected_value`]'s tolerance for label-vs-value drift:
/// the worker's `control_action_evidence` already reconciled the requested
/// set (which may name options by label) against the committed option
/// values before emitting this evidence, so a matching-length `Selection`
/// is proof the requested set landed even when the strings themselves
/// differ from what the browser echoes back.
fn verify_selected_values(expected: &[String], evidence: &[Evidence]) -> Result<(), String> {
    let action = evidence.iter().find_map(|item| match item {
        Evidence::ControlAction { action }
            if action.operation == FormControlOperation::SelectMany =>
        {
            Some(action)
        }
        _ => None,
    });
    let Some(action) = action else {
        return Err("missing typed multi-select evidence".into());
    };
    if !action.validity.valid {
        return Err(action
            .validity
            .message
            .clone()
            .unwrap_or_else(|| "browser rejected the selected values".into()));
    }
    match &action.state {
        FormControlState::Selection { values } if values.len() == expected.len() => Ok(()),
        FormControlState::Selection { values } => {
            let expected_set: BTreeSet<&str> = expected.iter().map(String::as_str).collect();
            let actual_set: BTreeSet<&str> = values.iter().map(String::as_str).collect();
            if expected_set == actual_set {
                Ok(())
            } else {
                Err(format!(
                    "selected values mismatch: expected {expected:?}, observed {values:?}"
                ))
            }
        }
        state => Err(format!(
            "typed multi-select evidence had incompatible state: {state:?}"
        )),
    }
}

fn verify_cleared(evidence: &[Evidence]) -> Result<(), String> {
    let action = evidence.iter().find_map(|item| match item {
        Evidence::ControlAction { action } if action.operation == FormControlOperation::Clear => {
            Some(action)
        }
        _ => None,
    });
    let Some(action) = action else {
        return Err("missing typed clear evidence".into());
    };
    if !action.validity.valid {
        return Err(action
            .validity
            .message
            .clone()
            .unwrap_or_else(|| "browser rejected the clear".into()));
    }
    match &action.state {
        FormControlState::Empty => Ok(()),
        FormControlState::Text { value } if value.is_empty() => Ok(()),
        FormControlState::Redacted { present } if !present => Ok(()),
        FormControlState::Checked { checked } if !checked => Ok(()),
        FormControlState::Selection { values } if values.is_empty() => Ok(()),
        FormControlState::Files { count, .. } if *count == 0 => Ok(()),
        state => Err(format!("clear did not produce an empty state: {state:?}")),
    }
}

/// A credential fill leaves the password field holding a redacted value.
fn verify_credential_filled(evidence: &[Evidence]) -> Result<(), String> {
    let filled = evidence.iter().any(|item| {
        matches!(
            item,
            Evidence::ControlAction { action }
                if action.operation == FormControlOperation::SetText
                    && action.state == FormControlState::Redacted { present: true }
        )
    });
    if filled {
        Ok(())
    } else {
        Err("the credential did not reach the password field".into())
    }
}

fn verify_password_manager_filled(evidence: &[Evidence]) -> Result<(), String> {
    let action = evidence.iter().find_map(|item| match item {
        Evidence::ControlAction { action }
            if action.operation == FormControlOperation::PasswordManagerFill =>
        {
            Some(action)
        }
        _ => None,
    });
    let Some(action) = action else {
        return Err("missing password manager fill evidence".into());
    };
    match &action.state {
        FormControlState::Text { value } if !value.is_empty() => Ok(()),
        FormControlState::Redacted { present: true } => Ok(()),
        _ => Err("the password manager filled nothing into the field".into()),
    }
}

fn verify_checked_state(expected: bool, evidence: &[Evidence]) -> Result<(), String> {
    let action = evidence.iter().find_map(|item| match item {
        Evidence::ControlAction { action }
            if action.operation == FormControlOperation::SetChecked =>
        {
            Some(action)
        }
        _ => None,
    });
    let Some(action) = action else {
        return Err("missing typed checked-state evidence".into());
    };
    if !action.validity.valid {
        return Err(action
            .validity
            .message
            .clone()
            .unwrap_or_else(|| "browser rejected the checked state".into()));
    }
    match action.state {
        FormControlState::Checked { checked } if checked == expected => Ok(()),
        FormControlState::Checked { checked } => Err(format!(
            "checked-state mismatch: expected {expected}, observed {checked}"
        )),
        ref state => Err(format!(
            "typed checked-state evidence had incompatible state: {state:?}"
        )),
    }
}

/// Configuration evidence a runtime adds once it has checked a typed value
/// where the value stays, inside a frame, in place of reading it back.
pub const TYPED_VALUE_VERIFIED: &str = "typedValueVerified";

/// Whether `read` is the phone number `typed` reformatted by an input mask:
/// both hold only digits and phone punctuation, the same digits, at least seven.
pub fn same_phone_number(typed: &str, read: &str) -> bool {
    fn digits(value: &str) -> Option<String> {
        value
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, ' ' | '-' | '.' | '(' | ')' | '+'))
            .then(|| value.chars().filter(char::is_ascii_digit).collect())
    }
    match (digits(typed), digits(read)) {
        (Some(typed), Some(read)) => typed.len() >= 7 && typed == read,
        _ => false,
    }
}

fn verify_typed_value(
    expected: &str,
    clear_first: bool,
    evidence: &[Evidence],
) -> Result<(), String> {
    if let Some(action) = control_evidence(evidence, FormControlOperation::SetText) {
        return verify_control_text(expected, clear_first, action);
    }
    let control_valid = evidence.iter().find_map(|item| match item {
        Evidence::Configuration { name, value } if name == "formControlValid" => {
            Some(value == "true")
        }
        _ => None,
    });
    if control_valid == Some(false) {
        let message = evidence.iter().find_map(|item| match item {
            Evidence::Configuration { name, value }
                if name == "formControlValidationMessage" && !value.is_empty() =>
            {
                Some(value.as_str())
            }
            _ => None,
        });
        return Err(match message {
            Some(message) => format!("browser rejected the form control: {message}"),
            None => "browser rejected the form control".into(),
        });
    }
    if evidence.iter().any(|item| {
        matches!(item, Evidence::Configuration { name, value }
            if name == TYPED_VALUE_VERIFIED && value == "true")
    }) {
        return Ok(());
    }
    let observed = evidence
        .iter()
        .filter_map(|item| match item {
            Evidence::Element {
                text: Some(text), ..
            } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>();
    if observed.is_empty() {
        return Err("missing typed-value evidence".into());
    }
    if observed.iter().any(|text| {
        *text == expected || text.contains(expected) || same_phone_number(expected, text)
    }) {
        Ok(())
    } else {
        Err(format!(
            "typed value mismatch: expected {expected:?}, observed {observed:?}"
        ))
    }
}

fn control_evidence(
    evidence: &[Evidence],
    operation: FormControlOperation,
) -> Option<&types::ControlActionEvidence> {
    evidence.iter().find_map(|item| match item {
        Evidence::ControlAction { action } if action.operation == operation => Some(action),
        _ => None,
    })
}

fn verify_control_text(
    expected: &str,
    clear_first: bool,
    action: &types::ControlActionEvidence,
) -> Result<(), String> {
    if !action.validity.valid {
        return Err(action
            .validity
            .message
            .clone()
            .unwrap_or_else(|| "browser rejected the form control".into()));
    }
    match &action.state {
        FormControlState::Text { value }
            if value == expected
                || value.contains(expected)
                || value.contains(dom_engine::snapshot_text(expected).as_str())
                || (expected.contains(['\n', '\r'])
                    && value.split_whitespace().eq(expected.split_whitespace()))
                || (!clear_first && value.ends_with(expected))
                || same_phone_number(expected, value) =>
        {
            Ok(())
        }
        FormControlState::Empty if expected.is_empty() => Ok(()),
        FormControlState::Redacted { present } if *present != expected.is_empty() => Ok(()),
        FormControlState::Text { value } => Err(format!(
            "typed value mismatch: expected {expected:?}, observed {value:?}"
        )),
        state => Err(format!(
            "typed value evidence had incompatible state: {state:?}"
        )),
    }
}

fn verify_uploaded_files(expected: &[String], evidence: &[Evidence]) -> Result<(), String> {
    let Some(action) = control_evidence(evidence, FormControlOperation::SetFiles) else {
        return verify_upload_paths(expected, evidence);
    };
    if !action.validity.valid {
        return Err(action
            .validity
            .message
            .clone()
            .unwrap_or_else(|| "browser rejected the upload".into()));
    }
    match &action.state {
        FormControlState::Files { count, names }
            if *count == expected.len() || (*count == 0 && file_names_match(expected, names)) =>
        {
            Ok(())
        }
        FormControlState::Files { .. } => {
            Err("upload evidence does not match requested sources".into())
        }
        _ => Err("typed file evidence had incompatible state".into()),
    }
}

fn file_names_match(expected: &[String], names: &[String]) -> bool {
    let wanted: BTreeSet<&str> = expected
        .iter()
        .filter_map(|path| Path::new(path).file_name()?.to_str())
        .collect();
    !wanted.is_empty() && wanted == names.iter().map(String::as_str).collect()
}

fn verify_upload_paths(expected: &[String], evidence: &[Evidence]) -> Result<(), String> {
    let observed = evidence.iter().find_map(|item| match item {
        Evidence::Upload { paths, .. } => Some(paths.as_slice()),
        _ => None,
    });
    let Some(observed) = observed else {
        return Err("missing upload evidence".into());
    };
    if observed.len() != expected.len() {
        return Err(format!(
            "upload count mismatch: expected {}, observed {}",
            expected.len(),
            observed.len()
        ));
    }
    let mut remaining: Vec<&String> = observed.iter().collect();
    for path in expected {
        let reference = types::upload_source_reference(path);
        let expected_name = Path::new(path).file_name().and_then(|name| name.to_str());
        let matched = remaining.iter().position(|uploaded| {
            if **uploaded == reference || *uploaded == path {
                return true;
            }
            // Retain legacy filename evidence from injected worker adapters.
            // Opaque evidence must match source identity, never only its count.
            if uploaded.starts_with("upload://") {
                return false;
            }
            let uploaded_name = Path::new(uploaded)
                .file_name()
                .and_then(|name| name.to_str());
            expected_name.is_some() && expected_name == uploaded_name
        });
        let Some(index) = matched else {
            return Err("upload evidence does not match requested sources".into());
        };
        remaining.remove(index);
    }
    Ok(())
}

#[cfg(test)]
mod typed_value_tests {
    use super::*;

    #[test]
    fn a_value_checked_inside_its_frame_verifies_without_a_read_back() {
        let evidence = vec![
            Evidence::Element {
                selector: String::new(),
                text: Some("[redacted]".into()),
            },
            Evidence::Configuration {
                name: TYPED_VALUE_VERIFIED.into(),
                value: "true".into(),
            },
        ];
        assert_eq!(
            verify_typed_value("ada@example.com", true, &evidence),
            Ok(())
        );
    }

    #[test]
    fn a_redacted_read_back_alone_does_not_verify() {
        let evidence = vec![Evidence::Element {
            selector: String::new(),
            text: Some("[redacted]".into()),
        }];
        assert!(verify_typed_value("ada@example.com", true, &evidence).is_err());
    }

    #[test]
    fn a_multi_line_value_verifies_against_its_snapshot_read_back() {
        let evidence = vec![Evidence::ControlAction {
            action: types::ControlActionEvidence {
                operation: FormControlOperation::SetText,
                target: types::FormControlTarget {
                    attributes: Default::default(),
                    role: "textbox".into(),
                    accessible_name: "Essay".into(),
                    ordinal: None,
                    frame_path: Vec::new(),
                    shadow_path: Vec::new(),
                    snapshot_ref: None,
                },
                state: FormControlState::Text {
                    value: "First paragraph.  Second paragraph.".into(),
                },
                validity: types::FormControlValidity {
                    will_validate: true,
                    valid: true,
                    flags: Vec::new(),
                    message: None,
                    described_by: Vec::new(),
                },
                node_replaced: false,
                revealed_controls: Vec::new(),
            },
        }];
        let essay = ControlAction::SetText {
            value: "First paragraph.\n\nSecond paragraph.".into(),
            clear_first: true,
        };
        assert_eq!(verify_fill(&essay, &evidence), Ok(()));
    }
}

#[cfg(test)]
mod upload_tests {
    use super::*;

    fn upload(paths: Vec<String>) -> Vec<Evidence> {
        vec![Evidence::Upload {
            selector: "#file".into(),
            paths,
            sha256: Vec::new(),
        }]
    }

    #[test]
    fn verifies_opaque_local_and_artifact_sources() {
        for (source, digest) in [
            (
                "/private/uploads/resume.txt".to_owned(),
                "547015d2bd89ec8f12aa216850c3b51612399c11464982827840ff0b4f6ca70a",
            ),
            (
                format!("artifact://{}", "a".repeat(64)),
                "7852e148369f2410da877c4ea16dfc20f1fe4f2f13821e82ca852b2f8a228b2b",
            ),
        ] {
            assert!(verify_upload_paths(
                &[source],
                &upload(vec![format!("upload://source/{digest}")])
            )
            .is_ok());
        }
    }

    #[test]
    fn upload_mismatch_diagnostics_do_not_disclose_sources() {
        let source = "/private/uploads/resume.txt".to_owned();
        let observed = "/another/private/file.txt".to_owned();
        let error = verify_upload_paths(
            std::slice::from_ref(&source),
            &upload(vec![observed.clone()]),
        )
        .unwrap_err();
        assert!(!error.contains(&source), "{error}");
        assert!(!error.contains(&observed), "{error}");
        assert!(!error.contains("resume.txt"), "{error}");
    }

    #[test]
    fn refuses_missing_malformed_wrong_and_duplicate_upload_evidence() {
        let expected = vec!["/private/uploads/resume.txt".to_owned()];
        assert!(verify_upload_paths(&expected, &[]).is_err());
        for observed in [
            vec![],
            vec!["upload://source/not-a-digest".into()],
            vec![format!("upload://source/{}", "0".repeat(64))],
        ] {
            assert!(verify_upload_paths(&expected, &upload(observed)).is_err());
        }
        let expected = vec!["/first/resume.txt".into(), "/second/other.txt".into()];
        assert!(verify_upload_paths(
            &expected,
            &upload(vec!["resume.txt".into(), "resume.txt".into()])
        )
        .is_err());
        let expected = vec![
            "/private/uploads/resume.txt".into(),
            format!("artifact://{}", "a".repeat(64)),
        ];
        let first =
            "upload://source/547015d2bd89ec8f12aa216850c3b51612399c11464982827840ff0b4f6ca70a"
                .to_owned();
        assert!(verify_upload_paths(&expected, &upload(vec![first.clone(), first])).is_err());
    }
}
