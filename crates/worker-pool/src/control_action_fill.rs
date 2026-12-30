//! Control-action fill: one route, one evidence path, one postcondition check.
//!
//! Chromium and Firefox implement [`ControlActionAdapter`] and only perform
//! the page primitive. Callers enter through [`run`].

use std::borrow::Cow;

use async_trait::async_trait;
use types::{
    CommandError, ControlAction, ControlActionCommand, ControlActionEvidence, ErrorCode,
    ErrorLayer, Evidence, FormControl, FormControlKind, FormControlState, FormControlTarget,
    PageId, RevealedControl,
};

use crate::{
    control_action_evidence, password_manager_filled, target_specs_equivalent,
    validate_control_action, PASSWORD_MANAGER_FILL_POLL, PASSWORD_MANAGER_FILL_WAIT,
};

/// Page primitives a browser adapter performs. The shared sequence lives in
/// [`run`]; an adapter does not snapshot, validate, or build evidence.
#[async_trait]
pub trait ControlActionAdapter: crate::EventsEngine + Send + Sync {
    type Prepared: Send + Sync;

    fn invalid_action(&self, message: String) -> CommandError {
        CommandError {
            code: ErrorCode::InvalidRequest,
            message,
            layer: ErrorLayer::Driver,
            retryable: false,
        }
    }

    fn missing_control(&self) -> CommandError {
        CommandError {
            code: ErrorCode::TargetNotFound,
            message:
                "target is not a form control from form_snapshot; use click for other elements"
                    .into(),
            layer: ErrorLayer::Driver,
            retryable: false,
        }
    }

    fn detached(&self) -> CommandError {
        CommandError {
            code: ErrorCode::TargetDetached,
            message: "form control was replaced or detached after dispatch".into(),
            layer: ErrorLayer::Driver,
            retryable: true,
        }
    }

    async fn read_control_structure(
        &self,
        page_id: &PageId,
    ) -> Result<Vec<RevealedControl>, CommandError>;

    async fn resolve(
        &self,
        page_id: &PageId,
        target: &FormControlTarget,
        require_visible: bool,
    ) -> Result<Self::Prepared, CommandError>;

    async fn describe(
        &self,
        prepared: &Self::Prepared,
        target: &FormControlTarget,
    ) -> Result<Option<FormControl>, CommandError>;

    /// Re-resolve and read the control after dispatch when the first read misses it.
    async fn recover(
        &self,
        page_id: &PageId,
        target: &FormControlTarget,
        require_visible: bool,
        activated: bool,
    ) -> Result<Option<(Self::Prepared, FormControl)>, CommandError>;

    async fn before_primitive(&self, _prepared: &Self::Prepared) -> Result<(), CommandError> {
        Ok(())
    }

    /// Moves focus off the control as a user leaving the field does, once the
    /// page has handled it; `true` when the control had focus.
    async fn leave(&self, _prepared: &Self::Prepared) -> Result<bool, CommandError> {
        Ok(false)
    }

    async fn type_text(
        &self,
        page_id: &PageId,
        prepared: &Self::Prepared,
        target: &FormControlTarget,
        value: &str,
        clear_first: bool,
    ) -> Result<(), CommandError>;

    async fn set_checked(
        &self,
        page_id: &PageId,
        prepared: &Self::Prepared,
        target: &FormControlTarget,
        checked: bool,
    ) -> Result<(), CommandError>;

    async fn native_options(
        &self,
        _page_id: &PageId,
        prepared: &Self::Prepared,
        target: &FormControlTarget,
    ) -> Result<Vec<types::FormOption>, CommandError> {
        Ok(self
            .describe(prepared, target)
            .await?
            .ok_or_else(|| self.missing_control())?
            .options)
    }

    async fn select_one(
        &self,
        page_id: &PageId,
        prepared: &Self::Prepared,
        target: &FormControlTarget,
        value: &str,
        kind: FormControlKind,
    ) -> Result<String, CommandError>;

    /// `Some` when the adapter resolved the committed option values.
    async fn select_many(
        &self,
        page_id: &PageId,
        prepared: &Self::Prepared,
        target: &FormControlTarget,
        values: &[String],
        kind: FormControlKind,
    ) -> Result<Option<Vec<String>>, CommandError>;

    /// Returns the upload evidence: opaque sources and content digests.
    async fn set_files(
        &self,
        page_id: &PageId,
        prepared: &Self::Prepared,
        target: &FormControlTarget,
        before: &FormControl,
        paths: &[String],
    ) -> Result<Evidence, CommandError>;

    async fn clear(
        &self,
        page_id: &PageId,
        prepared: &Self::Prepared,
        target: &FormControlTarget,
        kind: FormControlKind,
    ) -> Result<(), CommandError>;

    async fn activate(
        &self,
        page_id: &PageId,
        prepared: &Self::Prepared,
        target: &FormControlTarget,
    ) -> Result<(), CommandError>;

    async fn fill_credential(
        &self,
        page_id: &PageId,
        prepared: &Self::Prepared,
        target: &FormControlTarget,
        name: &str,
    ) -> Result<(), CommandError>;

    /// Copies a value the password manager put in the other password field
    /// of the control's form into this empty one; `false` when there is none.
    async fn take_peer_new_password(
        &self,
        _prepared: &Self::Prepared,
    ) -> Result<bool, CommandError> {
        Ok(false)
    }

    fn decorate(&self, evidence: Vec<Evidence>) -> Vec<Evidence> {
        evidence
    }
}

/// Function body, with `el` bound to an empty password field, that copies the
/// value of the other password field of a form holding exactly two, neither
/// marked `current-password`, through the native setter with `input` and
/// `change` events. The value stays in the page. Returns whether it was set.
pub const PEER_NEW_PASSWORD_SCRIPT: &str = "\
    if (!(el instanceof HTMLInputElement) || el.type !== 'password' || el.value || \
        !el.form || !el.isConnected || el.readOnly || el.matches(':disabled')) return false; \
    const elements = Object.getOwnPropertyDescriptor(HTMLFormElement.prototype, 'elements').get.call(el.form); \
    const fields = Array.from(elements).filter((field) => \
        field instanceof HTMLInputElement && field.type === 'password'); \
    if (fields.length !== 2 || fields.some((field) => \
        /\\bcurrent-password\\b/i.test(field.getAttribute('autocomplete') || ''))) return false; \
    const peer = fields.find((field) => field !== el && field.value); \
    if (!peer) return false; \
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set.call(el, peer.value); \
    el.dispatchEvent(new Event('input', { bubbles: true })); \
    el.dispatchEvent(new Event('change', { bubbles: true })); \
    return true;";

pub const MULTILINE_CONTROL_SCRIPT: &str =
    "return el instanceof HTMLTextAreaElement || el.isContentEditable;";
pub const NATIVE_SELECT_OPTIONS: &str = "return [...el.options].map(option => ({value:option.value,label:option.label,disabled:option.matches(':disabled')}));";

pub fn reject_single_line_newline(value: &str, multiline: bool) -> Result<(), CommandError> {
    if value.contains(['\r', '\n']) && !multiline {
        return Err(CommandError {
            code: ErrorCode::InvalidRequest,
            message: "setText cannot insert line breaks into a single-line control".into(),
            layer: ErrorLayer::Driver,
            retryable: false,
        });
    }
    Ok(())
}

/// Validate, read, dispatch one primitive, and emit control-action evidence.
pub async fn run<A: ControlActionAdapter + ?Sized>(
    adapter: &A,
    page_id: &PageId,
    command: &ControlActionCommand,
) -> Result<Vec<Evidence>, CommandError> {
    if let Err(message) = command.action.validate() {
        return Err(adapter.invalid_action(message));
    }
    // Intent targets can identify a file input by its stamp or name alone.
    // Uploads must still reach inputs hidden behind a visible upload button.
    let require_visible = !matches!(command.action, ControlAction::SetFiles { .. })
        && command.target.attributes.get("type").map(String::as_str) != Some("file");
    let mut prepared = adapter
        .resolve(page_id, &command.target, require_visible)
        .await?;
    let before = adapter.read_control_structure(page_id).await?;
    let before_control = adapter
        .describe(&prepared, &command.target)
        .await?
        .ok_or_else(|| adapter.missing_control())?;
    validate_control_action(&before_control, &command.action)?;
    adapter.before_primitive(&prepared).await?;
    let lookup_started = if matches!(command.action, ControlAction::SelectOne { .. })
        && crate::presses_options(before_control.control_kind)
        || matches!(command.action, ControlAction::SetText { .. })
            && before_control.control_kind == FormControlKind::Combobox
    {
        adapter.watch_network_activity(page_id).await;
        Some(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs_f64()
                * 1_000.0,
        )
    } else {
        None
    };

    let mut committed: Option<Vec<String>> = None;
    let mut option_confidence = None;
    let mut upload = None;
    match &command.action {
        ControlAction::SetText { value, clear_first } => {
            adapter
                .type_text(page_id, &prepared, &command.target, value, *clear_first)
                .await?;
        }
        ControlAction::SetChecked { checked } => {
            adapter
                .set_checked(page_id, &prepared, &command.target, *checked)
                .await?;
        }
        ControlAction::SelectOne { value } => {
            let options;
            let value = if before_control.control_kind == FormControlKind::SelectOne {
                options = adapter
                    .native_options(page_id, &prepared, &command.target)
                    .await?;
                let (selected, confidence) = resolve_native_option(&options, value)?;
                option_confidence = Some(confidence);
                selected
            } else {
                value
            };
            let selected = adapter
                .select_one(
                    page_id,
                    &prepared,
                    &command.target,
                    value,
                    before_control.control_kind,
                )
                .await;
            committed = Some(vec![match selected {
                Ok(selected) => selected,
                Err(error) => {
                    return Err(lookup_error(adapter, page_id, lookup_started, error).await)
                }
            }]);
        }
        ControlAction::SelectMany { values } => {
            committed = adapter
                .select_many(
                    page_id,
                    &prepared,
                    &command.target,
                    values,
                    before_control.control_kind,
                )
                .await?;
        }
        ControlAction::SetFiles { paths } => {
            upload = Some(
                adapter
                    .set_files(page_id, &prepared, &command.target, &before_control, paths)
                    .await?,
            );
        }
        ControlAction::Clear => {
            adapter
                .clear(
                    page_id,
                    &prepared,
                    &command.target,
                    before_control.control_kind,
                )
                .await?;
        }
        ControlAction::Activate => {
            adapter
                .activate(page_id, &prepared, &command.target)
                .await?;
        }
        ControlAction::Credential { name } => {
            adapter
                .fill_credential(page_id, &prepared, &command.target, name)
                .await?;
        }
        ControlAction::PasswordManagerFill => {
            // Only watches: the field is never clicked, focused, or typed
            // into, which would raise the browser's own credential dialogs.
            // A sign-up suggestion that filled only the other new-password
            // field is copied into this one.
            let deadline = tokio::time::Instant::now() + PASSWORD_MANAGER_FILL_WAIT;
            while tokio::time::Instant::now() < deadline {
                match adapter.describe(&prepared, &command.target).await {
                    Ok(Some(control)) if !password_manager_filled(&control.state) => {
                        if !adapter
                            .take_peer_new_password(&prepared)
                            .await
                            .unwrap_or(false)
                        {
                            tokio::time::sleep(PASSWORD_MANAGER_FILL_POLL).await;
                        }
                    }
                    _ => break,
                }
            }
        }
    }

    let activated = matches!(command.action, ControlAction::Activate);
    let mut after_control = read_after(
        adapter,
        page_id,
        command,
        &mut prepared,
        require_visible,
        activated,
    )
    .await?;
    match &command.action {
        ControlAction::SetText {
            value,
            clear_first: true,
        } if !value.contains(['\n', '\r']) => {
            // Retype once after a dropped keystroke or re-render. Line breaks
            // can dispatch Enter and submit a form, which must not be replayed.
            let landed = after_control.as_ref().is_some_and(|control| {
                let matched = evidence_action(&command.action, control);
                control_action_evidence(control, matched.as_ref(), false, None).is_ok()
            });
            if !landed {
                if let Ok(retry_target) = adapter
                    .resolve(page_id, &command.target, require_visible)
                    .await
                {
                    prepared = retry_target;
                    let control = adapter
                        .describe(&prepared, &command.target)
                        .await?
                        .ok_or_else(|| adapter.missing_control())?;
                    validate_control_action(&control, &command.action)?;
                    adapter.before_primitive(&prepared).await?;
                    adapter
                        .type_text(page_id, &prepared, &command.target, value, true)
                        .await?;
                    after_control = read_after(
                        adapter,
                        page_id,
                        command,
                        &mut prepared,
                        require_visible,
                        false,
                    )
                    .await?;
                }
            }
        }
        _ => {}
    }
    let node_replaced = after_control.is_none();
    let after_control = match after_control {
        Some(control) => control,
        None if activated => before_control.clone(),
        None => return Err(adapter.detached()),
    };
    let matched = evidence_action(&command.action, &after_control);
    let mut action = control_action_evidence(
        &after_control,
        matched.as_ref(),
        node_replaced,
        committed.as_deref(),
    )?;
    if let ControlAction::SetText { value, .. } = &command.action {
        // A line break can submit a form. Keep that path to one dispatch.
        if !value.is_empty() && !value.contains(['\n', '\r']) && adapter.leave(&prepared).await? {
            let control = read_after(
                adapter,
                page_id,
                command,
                &mut prepared,
                require_visible,
                false,
            )
            .await?;
            let control =
                control.ok_or_else(|| postcondition("the field disappeared when focus left it"))?;
            if matches!(&control.state, FormControlState::Empty)
                || matches!(&control.state, FormControlState::Text { value } if value.is_empty())
            {
                return Err(lookup_error(adapter, page_id, lookup_started, postcondition(
                    "the field emptied when focus left it; a suggestion box keeps only a picked suggestion, so use selectOne",
                )).await);
            }
            let matched = evidence_action(&command.action, &control);
            action = control_action_evidence(&control, matched.as_ref(), false, None)?;
        }
    }
    verify_evidence(&command.action, &action)?;
    let after = match adapter.read_control_structure(page_id).await {
        Ok(after) => after,
        Err(_) if activated => Vec::new(),
        Err(error) => return Err(error),
    };
    action.revealed_controls = revealed_controls(&before, after);
    let mut evidence = vec![Evidence::ControlAction { action }];
    if let Some(confidence) = option_confidence {
        evidence.push(Evidence::Configuration {
            name: "selectOneMatchConfidence".into(),
            value: confidence.into(),
        });
    }
    evidence.extend(upload);
    Ok(adapter.decorate(evidence))
}

async fn lookup_error(
    adapter: &(impl ControlActionAdapter + ?Sized),
    page_id: &PageId,
    started: Option<f64>,
    mut error: CommandError,
) -> CommandError {
    if let Some(since) = started {
        if let Some(Evidence::NetworkActivity { requests }) =
            adapter.network_activity(page_id, since).await
        {
            if !requests.is_empty() {
                error.message.push_str(". Lookup network activity: ");
                error
                    .message
                    .push_str(&serde_json::to_string(&requests).unwrap_or_default());
            }
        }
    }
    error
}

fn resolve_native_option<'a>(
    options: &'a [types::FormOption],
    wanted: &str,
) -> Result<(&'a str, &'static str), CommandError> {
    let normalize = |value: &str| -> String {
        value
            .chars()
            .filter(|ch| ch.is_alphanumeric())
            .flat_map(char::to_lowercase)
            .collect()
    };
    let exact = options
        .iter()
        .filter(|option| option.value == wanted)
        .collect::<Vec<_>>();
    let exact = if exact.is_empty() {
        options
            .iter()
            .filter(|option| option.label == wanted)
            .collect()
    } else {
        exact
    };
    let (matches, confidence) = if exact.is_empty() {
        let wanted = normalize(wanted);
        (
            options
                .iter()
                .filter(|option| !wanted.is_empty() && normalize(&option.label) == wanted)
                .collect::<Vec<_>>(),
            "0.95",
        )
    } else {
        (exact, "1.0")
    };
    match matches.as_slice() {
        [option] if !option.disabled => Ok((&option.value, confidence)),
        _ => Err(CommandError {
            code: if matches.len() > 1 {
                ErrorCode::TargetAmbiguous
            } else {
                ErrorCode::TargetNotFound
            },
            message: format!(
                "select option is missing, ambiguous, or disabled. Available options: {}",
                serde_json::to_string(options).unwrap_or_default()
            ),
            layer: ErrorLayer::Driver,
            retryable: false,
        }),
    }
}

async fn read_after<A: ControlActionAdapter + ?Sized>(
    adapter: &A,
    page_id: &PageId,
    command: &ControlActionCommand,
    prepared: &mut A::Prepared,
    require_visible: bool,
    activated: bool,
) -> Result<Option<FormControl>, CommandError> {
    let control = match adapter.describe(prepared, &command.target).await {
        Ok(Some(control)) => Some(control),
        _ => adapter
            .recover(page_id, &command.target, require_visible, activated)
            .await?
            .map(|(live_target, control)| {
                *prepared = live_target;
                control
            }),
    };
    Ok(control)
}

/// User-visible postconditions on the one evidence record: the value landed
/// (already required by [`control_action_evidence`]), validity is reported,
/// a committed selection is present for selects, and secrets stay redacted.
///
/// A control the browser marked invalid still returns evidence; this rejects
/// only a missing selection or a secret left in clear text.
pub fn verify_evidence(
    action: &ControlAction,
    evidence: &ControlActionEvidence,
) -> Result<(), CommandError> {
    match action {
        ControlAction::SelectOne { .. } => match &evidence.state {
            FormControlState::Selection { values } if values.len() == 1 => Ok(()),
            _ => Err(postcondition("committed selection was not observed")),
        },
        ControlAction::SelectMany { values } => match &evidence.state {
            FormControlState::Selection { values: observed } if observed.len() == values.len() => {
                Ok(())
            }
            _ => Err(postcondition("committed selection was not observed")),
        },
        ControlAction::Credential { .. } => match evidence.state {
            FormControlState::Redacted { .. } => Ok(()),
            _ => Err(postcondition(
                "the credential did not stay redacted on the control",
            )),
        },
        _ => Ok(()),
    }
}

fn postcondition(message: &str) -> CommandError {
    CommandError {
        code: ErrorCode::VerificationFailed,
        message: message.to_owned(),
        layer: ErrorLayer::Browser,
        retryable: false,
    }
}

/// A read-back the strict equality check would reject, but that still shows
/// the typed value: an input mask's phone formatting, a field whose text
/// contains what was typed, or line breaks the snapshot reads as spaces. The
/// evidence state stays the read-back.
fn evidence_action<'a>(action: &'a ControlAction, control: &FormControl) -> Cow<'a, ControlAction> {
    match (action, &control.state) {
        (
            ControlAction::SetText { value, clear_first },
            FormControlState::Text { value: actual },
        ) if actual != value
            && (actual.contains(value.as_str())
                || actual.contains(dom_engine::snapshot_text(value).as_str())
                || same_phone_number(value, actual)) =>
        {
            Cow::Owned(ControlAction::SetText {
                value: actual.clone(),
                clear_first: *clear_first,
            })
        }
        _ => Cow::Borrowed(action),
    }
}

/// Whether `read` is the phone number `typed` reformatted by an input mask.
fn same_phone_number(typed: &str, read: &str) -> bool {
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

fn revealed_controls(
    before: &[RevealedControl],
    after: Vec<RevealedControl>,
) -> Vec<RevealedControl> {
    let before_targets: Vec<_> = before
        .iter()
        .filter_map(|control| control.target.as_ref())
        .collect();
    after
        .into_iter()
        .filter(|control| {
            control.target.as_ref().is_some_and(|target| {
                !before_targets
                    .iter()
                    .any(|before| target_specs_equivalent(before, target))
            })
        })
        .take(8)
        .collect()
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;

    use super::*;
    use types::{FormControlConstraints, FormControlOperation, FormControlValidity};

    struct FakeAdapter {
        calls: Mutex<Vec<&'static str>>,
        dispatched: AtomicBool,
        kind: FormControlKind,
        operations: Vec<FormControlOperation>,
        options: Vec<types::FormOption>,
        before: FormControlState,
        after: FormControlState,
        committed: Option<Vec<String>>,
        valid: bool,
        reveal: bool,
    }

    impl FakeAdapter {
        fn text(before: &str, after: &str) -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                dispatched: AtomicBool::new(false),
                kind: FormControlKind::Text,
                operations: vec![FormControlOperation::SetText, FormControlOperation::Clear],
                options: Vec::new(),
                before: FormControlState::Text {
                    value: before.into(),
                },
                after: FormControlState::Text {
                    value: after.into(),
                },
                committed: None,
                valid: true,
                reveal: false,
            }
        }

        fn control(&self, state: FormControlState, name: &str) -> FormControl {
            FormControl {
                id: name.into(),
                form_id: None,
                group_id: None,
                target: Some(target(name)),
                control_kind: self.kind,
                accessible_name: Some(name.into()),
                label: None,
                description: None,
                placeholder: None,
                autocomplete: None,
                state,
                constraints: FormControlConstraints::default(),
                validity: FormControlValidity {
                    will_validate: true,
                    valid: self.valid,
                    flags: Vec::new(),
                    message: None,
                    described_by: Vec::new(),
                },
                options: self.options.clone(),
                supported_operations: self.operations.clone(),
            }
        }
    }

    fn target(name: &str) -> FormControlTarget {
        FormControlTarget {
            attributes: Default::default(),
            role: "textbox".into(),
            accessible_name: name.into(),
            ordinal: None,
            frame_path: Vec::new(),
            shadow_path: Vec::new(),
            snapshot_ref: None,
        }
    }

    impl crate::EventsEngine for FakeAdapter {}

    #[async_trait]
    impl ControlActionAdapter for FakeAdapter {
        type Prepared = ();

        async fn read_control_structure(
            &self,
            _page_id: &PageId,
        ) -> Result<Vec<RevealedControl>, CommandError> {
            let mut controls = vec![RevealedControl {
                control_kind: self.kind,
                accessible_name: Some("Email".into()),
                target: Some(target("Email")),
            }];
            if self.reveal && self.dispatched.load(Ordering::SeqCst) {
                controls.push(RevealedControl {
                    control_kind: FormControlKind::Combobox,
                    accessible_name: Some("Billing cycle".into()),
                    target: Some(target("Billing cycle")),
                });
            }
            Ok(controls)
        }

        async fn resolve(
            &self,
            _page_id: &PageId,
            _target: &FormControlTarget,
            require_visible: bool,
        ) -> Result<(), CommandError> {
            self.calls.lock().expect("calls").push(if require_visible {
                "resolve"
            } else {
                "resolve-hidden"
            });
            Ok(())
        }

        async fn describe(
            &self,
            _prepared: &(),
            target: &FormControlTarget,
        ) -> Result<Option<FormControl>, CommandError> {
            let name = target.accessible_name.as_str();
            if name == "Billing cycle" {
                return Ok(None);
            }
            let state = if self.dispatched.load(Ordering::SeqCst) {
                self.after.clone()
            } else {
                self.before.clone()
            };
            Ok(Some(self.control(state, "Email")))
        }

        async fn recover(
            &self,
            _page_id: &PageId,
            _target: &FormControlTarget,
            _require_visible: bool,
            _activated: bool,
        ) -> Result<Option<(Self::Prepared, FormControl)>, CommandError> {
            Ok(None)
        }

        async fn type_text(
            &self,
            _: &PageId,
            _: &(),
            _: &FormControlTarget,
            _: &str,
            _: bool,
        ) -> Result<(), CommandError> {
            self.calls.lock().expect("calls").push("type");
            self.dispatched.store(true, Ordering::SeqCst);
            Ok(())
        }

        async fn set_checked(
            &self,
            _: &PageId,
            _: &(),
            _: &FormControlTarget,
            _: bool,
        ) -> Result<(), CommandError> {
            self.calls.lock().expect("calls").push("set_checked");
            self.dispatched.store(true, Ordering::SeqCst);
            Ok(())
        }

        async fn select_one(
            &self,
            _: &PageId,
            _: &(),
            _: &FormControlTarget,
            _: &str,
            _: FormControlKind,
        ) -> Result<String, CommandError> {
            self.calls.lock().expect("calls").push("select");
            self.dispatched.store(true, Ordering::SeqCst);
            Ok(self
                .committed
                .as_ref()
                .and_then(|values| values.first().cloned())
                .unwrap_or_default())
        }

        async fn select_many(
            &self,
            _: &PageId,
            _: &(),
            _: &FormControlTarget,
            _: &[String],
            _: FormControlKind,
        ) -> Result<Option<Vec<String>>, CommandError> {
            self.calls.lock().expect("calls").push("select");
            self.dispatched.store(true, Ordering::SeqCst);
            Ok(self.committed.clone())
        }

        async fn set_files(
            &self,
            _: &PageId,
            _: &(),
            _: &FormControlTarget,
            _: &FormControl,
            paths: &[String],
        ) -> Result<Evidence, CommandError> {
            self.calls.lock().expect("calls").push("upload");
            self.dispatched.store(true, Ordering::SeqCst);
            Ok(Evidence::Upload {
                selector: String::new(),
                paths: crate::upload::opaque_upload_paths(paths),
                sha256: Vec::new(),
            })
        }

        async fn clear(
            &self,
            _: &PageId,
            _: &(),
            _: &FormControlTarget,
            _: FormControlKind,
        ) -> Result<(), CommandError> {
            self.calls.lock().expect("calls").push("clear");
            self.dispatched.store(true, Ordering::SeqCst);
            Ok(())
        }

        async fn activate(
            &self,
            _: &PageId,
            _: &(),
            _: &FormControlTarget,
        ) -> Result<(), CommandError> {
            self.calls.lock().expect("calls").push("activate");
            self.dispatched.store(true, Ordering::SeqCst);
            Ok(())
        }

        async fn fill_credential(
            &self,
            _: &PageId,
            _: &(),
            _: &FormControlTarget,
            _: &str,
        ) -> Result<(), CommandError> {
            self.calls.lock().expect("calls").push("credential");
            self.dispatched.store(true, Ordering::SeqCst);
            Ok(())
        }
    }

    fn command(action: ControlAction) -> ControlActionCommand {
        ControlActionCommand {
            target: target("Email"),
            action,
        }
    }

    fn evidence_of(evidence: Vec<Evidence>) -> ControlActionEvidence {
        evidence
            .into_iter()
            .find_map(|item| match item {
                Evidence::ControlAction { action } => Some(action),
                _ => None,
            })
            .expect("control-action evidence")
    }

    #[tokio::test]
    async fn fill_routes_text_and_reports_one_evidence_path() {
        let adapter = FakeAdapter::text("", "Ada");
        let evidence = run(
            &adapter,
            &PageId::new(),
            &command(ControlAction::SetText {
                value: "Ada".into(),
                clear_first: true,
            }),
        )
        .await
        .expect("fill");
        assert_eq!(
            adapter.calls.lock().expect("calls").as_slice(),
            ["resolve", "type"]
        );
        let action = evidence_of(evidence);
        assert!(action.validity.valid);
        assert_eq!(
            action.state,
            FormControlState::Text {
                value: "Ada".into()
            }
        );
        verify_evidence(
            &ControlAction::SetText {
                value: "Ada".into(),
                clear_first: true,
            },
            &action,
        )
        .unwrap();
    }

    #[tokio::test]
    async fn file_fill_reaches_hidden_inputs_without_a_type_attribute_on_the_target() {
        let mut adapter = FakeAdapter::text("", "");
        adapter.kind = FormControlKind::File;
        adapter.operations = vec![FormControlOperation::SetFiles];
        adapter.before = FormControlState::Files {
            count: 0,
            names: Vec::new(),
        };
        adapter.after = FormControlState::Files {
            count: 1,
            names: vec!["resume.pdf".into()],
        };
        let evidence = run(
            &adapter,
            &PageId::new(),
            &command(ControlAction::SetFiles {
                paths: vec!["/uploads/resume.pdf".into()],
            }),
        )
        .await
        .expect("hidden file fill");
        assert_eq!(
            adapter.calls.lock().expect("calls").as_slice(),
            ["resolve-hidden", "upload"]
        );
        assert!(
            evidence
                .iter()
                .any(|item| matches!(item, Evidence::Upload { .. })),
            "a file fill returns its upload evidence"
        );
        assert_eq!(evidence_of(evidence).state, adapter.after);
    }

    #[tokio::test]
    async fn a_phone_mask_still_counts_as_the_typed_number() {
        let adapter = FakeAdapter::text("", "(555) 010-0199");
        let evidence = run(
            &adapter,
            &PageId::new(),
            &command(ControlAction::SetText {
                value: "555-010-0199".into(),
                clear_first: true,
            }),
        )
        .await
        .expect("phone fill");
        let action = evidence_of(evidence);
        assert_eq!(
            action.state,
            FormControlState::Text {
                value: "(555) 010-0199".into()
            }
        );
    }

    #[tokio::test]
    async fn credential_evidence_redacts_the_filled_secret() {
        let secret = "canary-secret-value";
        let mut adapter = FakeAdapter::text("", secret);
        adapter.kind = FormControlKind::Password;
        adapter.operations = vec![FormControlOperation::SetText];
        let evidence = run(
            &adapter,
            &PageId::new(),
            &command(ControlAction::Credential {
                name: "login".into(),
            }),
        )
        .await
        .expect("credential");
        assert_eq!(
            adapter.calls.lock().expect("calls").as_slice(),
            ["resolve", "credential"]
        );
        let action = evidence_of(evidence);
        assert_eq!(action.state, FormControlState::Redacted { present: true });
        let rendered = format!("{action:?}");
        assert!(!rendered.contains(secret), "{rendered}");
        verify_evidence(
            &ControlAction::Credential {
                name: "login".into(),
            },
            &action,
        )
        .unwrap();
    }

    #[tokio::test]
    async fn select_keeps_the_committed_value_when_the_request_used_a_label() {
        let mut adapter = FakeAdapter::text("", "");
        adapter.kind = FormControlKind::SelectOne;
        adapter.operations = vec![FormControlOperation::SelectOne];
        adapter.options = vec![types::FormOption {
            value: "us".into(),
            label: "United States".into(),
            disabled: false,
            selected: true,
            group_label: None,
        }];
        adapter.before = FormControlState::Selection {
            values: vec!["us".into()],
        };
        adapter.after = FormControlState::Selection {
            values: vec!["us".into()],
        };
        adapter.committed = Some(vec!["us".into()]);
        let evidence = run(
            &adapter,
            &PageId::new(),
            &command(ControlAction::SelectOne {
                value: "United States".into(),
            }),
        )
        .await
        .expect("select");
        assert_eq!(
            adapter.calls.lock().expect("calls").as_slice(),
            ["resolve", "select"]
        );
        let action = evidence_of(evidence);
        verify_evidence(
            &ControlAction::SelectOne {
                value: "United States".into(),
            },
            &action,
        )
        .unwrap();
        assert_eq!(
            action.state,
            FormControlState::Selection {
                values: vec!["us".into()]
            }
        );
        let rendered = format!("{action:?}");
        assert!(!rendered.contains("United States"), "{rendered}");
    }

    #[tokio::test]
    async fn a_rejected_postcondition_does_not_quote_the_typed_value() {
        let secret = "not-landed-secret";
        let adapter = FakeAdapter::text("", "something-else");
        let error = run(
            &adapter,
            &PageId::new(),
            &command(ControlAction::SetText {
                value: secret.into(),
                clear_first: true,
            }),
        )
        .await
        .expect_err("mismatch");
        assert_eq!(error.code, ErrorCode::VerificationFailed);
        assert!(!error.message.contains(secret), "{}", error.message);
    }

    #[tokio::test]
    async fn revealed_controls_come_back_on_the_same_evidence() {
        let mut adapter = FakeAdapter::text("", "growth");
        adapter.reveal = true;
        let action = evidence_of(
            run(
                &adapter,
                &PageId::new(),
                &command(ControlAction::SetText {
                    value: "growth".into(),
                    clear_first: true,
                }),
            )
            .await
            .expect("fill"),
        );
        assert_eq!(action.revealed_controls.len(), 1);
        assert_eq!(
            action.revealed_controls[0].accessible_name.as_deref(),
            Some("Billing cycle")
        );
    }
}
