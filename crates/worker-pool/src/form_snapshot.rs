use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use types::{
    CommandError, ControlAction, ControlActionEvidence, ErrorCode, ErrorLayer, FormControl,
    FormControlConstraints, FormControlKind, FormControlOperation, FormControlState,
    FormControlTarget, FormControlValidity, FormDescriptor, FormGroup, FormOption, FormSnapshot,
    FormValidity, FormValidityFlag, PageId, RevealedControl, SemanticTargetSegment,
    FORM_SNAPSHOT_SCHEMA_VERSION, MAX_FORM_SNAPSHOT_CONTROLS,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RawFormSnapshot {
    pub forms: Vec<RawForm>,
    pub groups: Vec<RawFormGroup>,
    pub controls: Vec<RawFormControl>,
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RawForm {
    pub key: String,
    pub accessible_name: Option<String>,
    pub description: Option<String>,
    pub frame_path: Vec<SemanticTargetSegment>,
    pub shadow_path: Vec<SemanticTargetSegment>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RawFormGroup {
    pub key: String,
    pub form_key: String,
    pub label: Option<String>,
    pub description: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RawFormOption {
    pub value: String,
    pub label: String,
    pub disabled: bool,
    pub selected: bool,
    pub group_label: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RawFormControl {
    pub key: String,
    pub form_key: Option<String>,
    pub group_key: Option<String>,
    pub tag: String,
    pub input_type: Option<String>,
    pub content_editable: bool,
    pub explicit_role: Option<String>,
    pub accessible_name: Option<String>,
    pub label: Option<String>,
    pub description: Option<String>,
    pub container_description: Option<String>,
    pub placeholder: Option<String>,
    pub autocomplete: Option<String>,
    pub value: Option<String>,
    pub value_present: bool,
    pub checked: bool,
    pub file_count: usize,
    /// Names of the files a file input holds or, holding none, its widget shows.
    #[serde(default)]
    pub file_names: Vec<String>,
    /// `aria-haspopup`, when the control opens a menu or listbox.
    #[serde(default)]
    pub has_popup: Option<String>,
    pub required: bool,
    pub read_only: bool,
    pub disabled: bool,
    pub pattern: Option<String>,
    pub min_length: Option<u32>,
    pub max_length: Option<u32>,
    pub min: Option<String>,
    pub max: Option<String>,
    pub step: Option<String>,
    pub multiple: bool,
    pub accept: Vec<String>,
    pub will_validate: bool,
    pub valid: bool,
    pub validity_flags: Vec<FormValidityFlag>,
    pub validation_message: Option<String>,
    pub described_by: Vec<String>,
    pub options: Vec<RawFormOption>,
    /// Values of a native select's selected options, including options past
    /// the `options` cap.
    #[serde(default)]
    pub selected_values: Option<Vec<String>>,
    pub frame_path: Vec<SemanticTargetSegment>,
    pub shadow_path: Vec<SemanticTargetSegment>,
    /// The number the snapshot stamped on the element; an element keeps it
    /// across snapshots.
    #[serde(default)]
    pub stamp: Option<u32>,
    /// DOM identifiers read only when filtering page inspection values.
    #[serde(default)]
    pub dom_id: Option<String>,
    #[serde(default)]
    pub dom_name: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RawControlStructure {
    form_key: Option<String>,
    tag: String,
    input_type: Option<String>,
    content_editable: bool,
    explicit_role: Option<String>,
    accessible_name: Option<String>,
    has_popup: Option<String>,
    multiple: bool,
    frame_path: Vec<SemanticTargetSegment>,
    shadow_path: Vec<SemanticTargetSegment>,
    stamp: u32,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RawFormStructure {
    form_keys: Vec<String>,
    controls: Vec<RawControlStructure>,
}

pub fn decode_form_structure(encoded: &str) -> Result<Vec<RevealedControl>, CommandError> {
    let raw: RawFormStructure = serde_json::from_str(encoded).map_err(|error| {
        snapshot_error(
            ErrorCode::BrowserCommandFailed,
            format!("invalid raw form structure: {error}"),
        )
    })?;
    let controls: Vec<_> = raw
        .controls
        .into_iter()
        .take(MAX_FORM_SNAPSHOT_CONTROLS)
        .map(|control| RawFormControl {
            form_key: control.form_key,
            tag: control.tag,
            input_type: control.input_type,
            content_editable: control.content_editable,
            explicit_role: control.explicit_role,
            accessible_name: control.accessible_name,
            has_popup: control.has_popup,
            multiple: control.multiple,
            frame_path: control.frame_path,
            shadow_path: control.shadow_path,
            stamp: Some(control.stamp),
            ..RawFormControl::default()
        })
        .collect();
    let target_totals = count_control_targets(&controls);
    let mut target_seen = BTreeMap::new();
    let mut by_form: BTreeMap<_, Vec<_>> = BTreeMap::new();
    for control in controls {
        let kind = control_kind(&control);
        let target = normalize_control_target(&control, kind, &target_totals, &mut target_seen);
        if target.is_some() {
            by_form
                .entry(control.form_key)
                .or_default()
                .push(RevealedControl {
                    control_kind: kind,
                    accessible_name: control.accessible_name,
                    target,
                });
        }
    }
    let mut ordered = Vec::new();
    for key in raw.form_keys {
        if let Some(controls) = by_form.remove(&Some(key)) {
            ordered.extend(controls);
        }
    }
    ordered.extend(by_form.into_values().flatten());
    Ok(ordered)
}

pub fn normalize_form_snapshot(
    page_id: PageId,
    raw: RawFormSnapshot,
    max_controls: usize,
) -> Result<FormSnapshot, CommandError> {
    if !(1..=MAX_FORM_SNAPSHOT_CONTROLS).contains(&max_controls) {
        return Err(snapshot_error(
            ErrorCode::InvalidRequest,
            "maxControls must be between 1 and 512",
        ));
    }

    let raw_control_count = raw.controls.len();
    let retained = raw
        .controls
        .into_iter()
        .take(max_controls)
        .collect::<Vec<_>>();
    let truncated = raw.truncated || retained.len() < raw_control_count;
    let mut form_ids = BTreeMap::new();
    for (index, form) in raw.forms.iter().enumerate() {
        form_ids.insert(form.key.clone(), format!("form-{}", index + 1));
    }
    let mut group_ids = BTreeMap::new();
    for (index, group) in raw.groups.iter().enumerate() {
        if form_ids.contains_key(&group.form_key) {
            group_ids.insert(group.key.clone(), format!("group-{}", index + 1));
        }
    }
    let control_ids = retained
        .iter()
        .enumerate()
        .map(|(index, control)| {
            let number = control.stamp.map_or(index + 1, |stamp| stamp as usize);
            (control.key.clone(), format!("control-{number}"))
        })
        .collect::<BTreeMap<_, _>>();

    let target_totals = count_control_targets(&retained);
    let mut target_seen = BTreeMap::new();
    let mut normalized = Vec::with_capacity(retained.len());
    for control in retained {
        let id = control_ids[&control.key].clone();
        normalized.push(normalize_control(
            control,
            id,
            &form_ids,
            &group_ids,
            &target_totals,
            &mut target_seen,
        ));
    }

    let mut forms = Vec::new();
    for form in raw.forms {
        let Some(form_id) = form_ids.get(&form.key).cloned() else {
            continue;
        };
        let controls = normalized
            .iter()
            .filter(|control| control.form_id.as_deref() == Some(form_id.as_str()))
            .cloned()
            .collect::<Vec<_>>();
        if controls.is_empty() {
            continue;
        }
        let groups = raw
            .groups
            .iter()
            .filter(|group| group.form_key == form.key)
            .filter_map(|group| {
                let id = group_ids.get(&group.key)?.clone();
                let control_ids = controls
                    .iter()
                    .filter(|control| control.group_id.as_deref() == Some(id.as_str()))
                    .map(|control| control.id.clone())
                    .collect::<Vec<_>>();
                (!control_ids.is_empty()).then(|| FormGroup {
                    id,
                    label: group.label.clone(),
                    description: group.description.clone(),
                    control_ids,
                })
            })
            .collect::<Vec<_>>();
        let invalid_control_ids = controls
            .iter()
            .filter(|control| !control.validity.valid)
            .map(|control| control.id.clone())
            .collect::<Vec<_>>();
        forms.push(FormDescriptor {
            id: form_id,
            target: form.accessible_name.as_ref().map(|name| FormControlTarget {
                attributes: Default::default(),
                role: "form".into(),
                accessible_name: name.clone(),
                ordinal: None,
                frame_path: form.frame_path,
                shadow_path: form.shadow_path,
                snapshot_ref: None,
            }),
            accessible_name: form.accessible_name,
            description: form.description,
            groups,
            submit_control_ids: controls
                .iter()
                .filter(|control| control.control_kind == FormControlKind::Submit)
                .map(|control| control.id.clone())
                .collect(),
            reset_control_ids: controls
                .iter()
                .filter(|control| control.control_kind == FormControlKind::Reset)
                .map(|control| control.id.clone())
                .collect(),
            validity: FormValidity {
                valid: invalid_control_ids.is_empty(),
                invalid_control_ids,
            },
            controls,
        });
    }
    let owned_ids = forms
        .iter()
        .flat_map(|form| form.controls.iter().map(|control| control.id.as_str()))
        .collect::<BTreeSet<_>>();
    let unowned_controls = normalized
        .into_iter()
        .filter(|control| !owned_ids.contains(control.id.as_str()))
        .map(|mut control| {
            control.form_id = None;
            control.group_id = None;
            control
        })
        .collect();
    let snapshot = FormSnapshot {
        schema_version: FORM_SNAPSHOT_SCHEMA_VERSION,
        page_id,
        forms,
        unowned_controls,
        truncated,
        page_busy: false,
    };
    snapshot
        .validate()
        .map_err(|message| snapshot_error(ErrorCode::BrowserCommandFailed, message))?;
    Ok(snapshot)
}

pub fn decode_form_snapshot(
    page_id: PageId,
    encoded: &str,
    max_controls: usize,
) -> Result<FormSnapshot, CommandError> {
    normalize_form_snapshot(page_id, decode_raw_form_snapshot(encoded)?, max_controls)
}

pub(crate) fn decode_raw_form_snapshot(encoded: &str) -> Result<RawFormSnapshot, CommandError> {
    serde_json::from_str(encoded).map_err(|error| {
        snapshot_error(
            ErrorCode::BrowserCommandFailed,
            format!("invalid raw form snapshot: {error}"),
        )
    })
}

/// Adds a frame's snapshot to `raw` under keys of its own, with `frame_path`,
/// the hops into that frame, before each form's and control's own path.
pub(crate) fn append_frame_form_snapshot(
    raw: &mut RawFormSnapshot,
    framed: RawFormSnapshot,
    frame_path: &[SemanticTargetSegment],
    frame: usize,
) {
    let rekey = |key: &str| format!("frame-{frame}-{key}");
    let within = |path: &[SemanticTargetSegment]| [frame_path, path].concat();
    raw.truncated |= framed.truncated;
    raw.forms.extend(framed.forms.into_iter().map(|mut form| {
        form.key = rekey(&form.key);
        form.frame_path = within(&form.frame_path);
        form
    }));
    raw.groups
        .extend(framed.groups.into_iter().map(|mut group| {
            group.key = rekey(&group.key);
            group.form_key = rekey(&group.form_key);
            group
        }));
    raw.controls
        .extend(framed.controls.into_iter().map(|mut control| {
            control.key = rekey(&control.key);
            control.form_key = control.form_key.as_deref().map(rekey);
            control.group_key = control.group_key.as_deref().map(rekey);
            control.frame_path = within(&control.frame_path);
            control
        }));
    if raw.forms.len() > MAX_FORM_SNAPSHOT_FORMS {
        raw.forms.truncate(MAX_FORM_SNAPSHOT_FORMS);
        raw.truncated = true;
    }
}

const MAX_FORM_SNAPSHOT_FORMS: usize = 64;

/// A control target's ordinal counts the controls with its role and name in
/// the frame and shadow root its target resolves in.
type TargetKey = (String, String, String, bool);

fn target_key(role: String, name: String, control: &RawFormControl) -> TargetKey {
    let scope =
        serde_json::to_string(&(&control.frame_path, &control.shadow_path)).unwrap_or_default();
    (
        role,
        name,
        scope,
        control_kind(control) == FormControlKind::File,
    )
}

fn count_control_targets(controls: &[RawFormControl]) -> BTreeMap<TargetKey, usize> {
    let mut totals = BTreeMap::new();
    for control in controls {
        if let Some(role) = control_role(control) {
            let name = control.accessible_name.clone().unwrap_or_default();
            if !name.is_empty() || control_kind(control) == FormControlKind::File {
                *totals.entry(target_key(role, name, control)).or_insert(0) += 1;
            }
        }
    }
    totals
}

fn normalize_control_target(
    raw: &RawFormControl,
    kind: FormControlKind,
    target_totals: &BTreeMap<TargetKey, usize>,
    target_seen: &mut BTreeMap<TargetKey, usize>,
) -> Option<FormControlTarget> {
    control_role(raw)
        .zip(
            raw.accessible_name.clone().or_else(|| {
                (kind == FormControlKind::File || raw.stamp.is_some()).then(String::new)
            }),
        )
        .and_then(|(role, name)| {
            if name.is_empty() && kind != FormControlKind::File {
                // An unnamed control is addressed by the number stamped on it.
                return raw.stamp.map(|stamp| FormControlTarget {
                    attributes: Box::new(
                        [(
                            dom_engine::CONTROL_STAMP_ATTRIBUTE.to_owned(),
                            stamp.to_string(),
                        )]
                        .into_iter()
                        .collect(),
                    ),
                    role,
                    accessible_name: String::new(),
                    ordinal: None,
                    frame_path: raw.frame_path.clone(),
                    shadow_path: raw.shadow_path.clone(),
                    snapshot_ref: None,
                });
            }
            let key = target_key(role.clone(), name.clone(), raw);
            let seen = target_seen.entry(key.clone()).or_default();
            let ordinal =
                (target_totals.get(&key).copied().unwrap_or_default() > 1).then_some(*seen);
            *seen += 1;
            Some(FormControlTarget {
                // A named control's stamp outlives changes to its name and ordinal.
                attributes: Box::new(
                    (kind == FormControlKind::File)
                        .then(|| ("type".to_owned(), "file".to_owned()))
                        .into_iter()
                        .chain(raw.stamp.filter(|_| !name.is_empty()).map(|stamp| {
                            (
                                dom_engine::CONTROL_STAMP_ATTRIBUTE.to_owned(),
                                stamp.to_string(),
                            )
                        }))
                        .collect(),
                ),
                role,
                accessible_name: name,
                ordinal,
                frame_path: raw.frame_path.clone(),
                shadow_path: raw.shadow_path.clone(),
                snapshot_ref: None,
            })
        })
}

fn normalize_control(
    raw: RawFormControl,
    id: String,
    form_ids: &BTreeMap<String, String>,
    group_ids: &BTreeMap<String, String>,
    target_totals: &BTreeMap<TargetKey, usize>,
    target_seen: &mut BTreeMap<TargetKey, usize>,
) -> FormControl {
    let kind = control_kind(&raw);
    let target = normalize_control_target(&raw, kind, target_totals, target_seen);
    let state = match kind {
        FormControlKind::Password => FormControlState::Redacted {
            present: raw.value_present,
        },
        FormControlKind::Checkbox | FormControlKind::Radio | FormControlKind::Switch => {
            FormControlState::Checked {
                checked: raw.checked,
            }
        }
        FormControlKind::SelectOne | FormControlKind::SelectMultiple | FormControlKind::Listbox => {
            FormControlState::Selection {
                values: raw.selected_values.clone().unwrap_or_else(|| {
                    raw.options
                        .iter()
                        .filter(|option| option.selected)
                        .map(|option| option.value.clone())
                        .collect()
                }),
            }
        }
        // An input the widget emptied still holds the files its row shows.
        FormControlKind::File => FormControlState::Files {
            count: raw.file_count.max(raw.file_names.len()),
            names: raw.file_names.clone(),
        },
        FormControlKind::Submit | FormControlKind::Reset | FormControlKind::Other
            if raw.checked =>
        {
            FormControlState::Checked { checked: true }
        }
        _ => raw
            .value
            .clone()
            .filter(|value| !value.is_empty())
            .map(|value| FormControlState::Text { value })
            .unwrap_or(FormControlState::Empty),
    };
    let supported_operations = supported_operations(
        kind,
        raw.disabled,
        raw.read_only,
        &raw.tag,
        raw.content_editable,
        opens_popup(&raw),
    );
    FormControl {
        id,
        form_id: raw
            .form_key
            .as_ref()
            .and_then(|key| form_ids.get(key))
            .cloned(),
        group_id: raw
            .group_key
            .as_ref()
            .and_then(|key| group_ids.get(key))
            .cloned(),
        target,
        control_kind: kind,
        accessible_name: raw.accessible_name.clone(),
        // A label identical to the accessible name carries no second fact:
        // collapse it so the snapshot says the name once. A differing label
        // survives (visible text vs. programmatic name).
        label: raw
            .label
            .filter(|label| Some(label) != raw.accessible_name.as_ref()),
        description: raw.description.or_else(|| {
            raw.container_description.map(|text| {
                let mut description = crate::secret_material::redact_secret_material(text);
                description.truncate(description.floor_char_boundary(160));
                description
            })
        }),
        placeholder: raw.placeholder,
        autocomplete: raw.autocomplete,
        state,
        constraints: FormControlConstraints {
            required: raw.required,
            read_only: raw.read_only,
            disabled: raw.disabled,
            pattern: raw.pattern,
            min_length: raw.min_length,
            max_length: raw.max_length,
            min: raw.min,
            max: raw.max,
            step: raw.step,
            multiple: raw.multiple,
            accept: raw.accept,
        },
        validity: FormControlValidity {
            will_validate: raw.will_validate,
            valid: raw.valid,
            flags: raw.validity_flags,
            message: raw.validation_message,
            described_by: raw.described_by,
        },
        options: raw
            .options
            .into_iter()
            .map(|option| FormOption {
                value: option.value,
                label: option.label,
                disabled: option.disabled,
                selected: option.selected,
                group_label: option.group_label,
            })
            .collect(),
        supported_operations,
    }
}

/// A button that opens a menu or listbox of choices.
fn opens_popup(control: &RawFormControl) -> bool {
    let button = match control.explicit_role.as_deref() {
        Some(role) => role == "button",
        None => {
            control.tag.eq_ignore_ascii_case("button")
                || (control.tag.eq_ignore_ascii_case("input")
                    && control.input_type.as_deref() == Some("button"))
        }
    };
    button
        && matches!(
            control.has_popup.as_deref(),
            Some("menu" | "listbox" | "true")
        )
}

fn control_kind(control: &RawFormControl) -> FormControlKind {
    if opens_popup(control) {
        return FormControlKind::Combobox;
    }
    match control.explicit_role.as_deref() {
        Some("switch") => return FormControlKind::Switch,
        Some("combobox") => return FormControlKind::Combobox,
        Some("listbox") => return FormControlKind::Listbox,
        Some("button") => return FormControlKind::Other,
        Some("checkbox") => return FormControlKind::Checkbox,
        Some("radio") => return FormControlKind::Radio,
        _ => {}
    }
    if control.content_editable {
        return FormControlKind::ContentEditable;
    }
    if control.tag.eq_ignore_ascii_case("select") {
        return if control.multiple {
            FormControlKind::SelectMultiple
        } else {
            FormControlKind::SelectOne
        };
    }
    if control.tag.eq_ignore_ascii_case("textarea") {
        return FormControlKind::Text;
    }
    match control.input_type.as_deref().unwrap_or("text") {
        "email" => FormControlKind::Email,
        "password" => FormControlKind::Password,
        "search" => FormControlKind::Search,
        "number" => FormControlKind::Number,
        "checkbox" => FormControlKind::Checkbox,
        "radio" => FormControlKind::Radio,
        "date" => FormControlKind::Date,
        "time" => FormControlKind::Time,
        "datetime-local" => FormControlKind::DateTimeLocal,
        "range" => FormControlKind::Range,
        "file" => FormControlKind::File,
        "submit" => FormControlKind::Submit,
        "reset" => FormControlKind::Reset,
        "text" | "tel" | "url" => FormControlKind::Text,
        _ if control.tag.eq_ignore_ascii_case("button") => FormControlKind::Other,
        _ => FormControlKind::Other,
    }
}

fn control_role(control: &RawFormControl) -> Option<String> {
    if opens_popup(control) {
        return Some("button".into());
    }
    control.explicit_role.clone().or_else(|| {
        Some(
            match control_kind(control) {
                FormControlKind::Checkbox => "checkbox",
                FormControlKind::Radio => "radio",
                FormControlKind::Switch => "switch",
                FormControlKind::SelectOne | FormControlKind::Combobox => "combobox",
                FormControlKind::SelectMultiple | FormControlKind::Listbox => "listbox",
                FormControlKind::Range => "slider",
                FormControlKind::Number => "spinbutton",
                FormControlKind::Search => "searchbox",
                FormControlKind::Submit | FormControlKind::Reset | FormControlKind::Other => {
                    "button"
                }
                FormControlKind::File => "button",
                _ => "textbox",
            }
            .into(),
        )
    })
}

fn supported_operations(
    kind: FormControlKind,
    disabled: bool,
    read_only: bool,
    tag: &str,
    content_editable: bool,
    popup: bool,
) -> Vec<FormControlOperation> {
    if disabled || read_only {
        return Vec::new();
    }
    // A text input's selectOne types the value and presses the suggestion
    // that reads it.
    let input = tag.eq_ignore_ascii_case("input");
    match kind {
        FormControlKind::Text if input => vec![
            FormControlOperation::SetText,
            FormControlOperation::SelectOne,
            FormControlOperation::Clear,
            FormControlOperation::PasswordManagerFill,
        ],
        FormControlKind::Text | FormControlKind::Email | FormControlKind::Password => vec![
            FormControlOperation::SetText,
            FormControlOperation::Clear,
            FormControlOperation::PasswordManagerFill,
        ],
        FormControlKind::Search => vec![
            FormControlOperation::SetText,
            FormControlOperation::SelectOne,
            FormControlOperation::Clear,
        ],
        FormControlKind::Combobox if popup => vec![
            FormControlOperation::SelectOne,
            FormControlOperation::SelectMany,
            FormControlOperation::Activate,
        ],
        FormControlKind::Number
        | FormControlKind::Date
        | FormControlKind::Time
        | FormControlKind::DateTimeLocal
        | FormControlKind::Range
        | FormControlKind::ContentEditable => {
            vec![FormControlOperation::SetText, FormControlOperation::Clear]
        }
        FormControlKind::Checkbox | FormControlKind::Radio | FormControlKind::Switch => {
            vec![FormControlOperation::SetChecked]
        }
        FormControlKind::Combobox
            if content_editable
                || tag.eq_ignore_ascii_case("input")
                || tag.eq_ignore_ascii_case("textarea") =>
        {
            vec![
                FormControlOperation::SetText,
                FormControlOperation::SelectOne,
                FormControlOperation::Clear,
            ]
        }
        FormControlKind::SelectOne | FormControlKind::Combobox => {
            vec![FormControlOperation::SelectOne, FormControlOperation::Clear]
        }
        FormControlKind::Listbox if !tag.eq_ignore_ascii_case("select") => Vec::new(),
        FormControlKind::SelectMultiple | FormControlKind::Listbox => {
            vec![
                FormControlOperation::SelectMany,
                FormControlOperation::Clear,
            ]
        }
        FormControlKind::File => vec![FormControlOperation::SetFiles, FormControlOperation::Clear],
        FormControlKind::Submit | FormControlKind::Reset | FormControlKind::Other => {
            vec![FormControlOperation::Activate]
        }
    }
}

/// Semantic target equality for control lookup. Snapshots omit `ordinal`
/// when a role/name pair is unique while callers may pass `ordinal: 0`
/// explicitly (a11y targets do); both mean "the first match", so a struct
/// compare false-rejects a target copied from a different snapshot.
pub fn target_specs_equivalent(a: &types::FormControlTarget, b: &types::FormControlTarget) -> bool {
    // Only an unnamed control's identity is its stamp.
    let identity = |target: &types::FormControlTarget| {
        let mut attributes = (*target.attributes).clone();
        if !target.accessible_name.is_empty() {
            attributes.remove(dom_engine::CONTROL_STAMP_ATTRIBUTE);
        }
        attributes
    };
    a.ordinal.unwrap_or(0) == b.ordinal.unwrap_or(0)
        && a.role.eq_ignore_ascii_case(&b.role)
        && a.accessible_name == b.accessible_name
        && identity(a) == identity(b)
        && a.frame_path == b.frame_path
        && a.shadow_path == b.shadow_path
}

pub fn validate_control_action(
    control: &FormControl,
    action: &ControlAction,
) -> Result<(), CommandError> {
    action
        .validate()
        .map_err(|message| snapshot_error(ErrorCode::InvalidRequest, message))?;
    let operation = action.operation();
    if !control.supported_operations.contains(&operation) {
        return Err(snapshot_error(
            ErrorCode::IntentActionMismatch,
            format!(
                "control kind {:?} does not support operation {:?}",
                control.control_kind, operation
            ),
        ));
    }
    if control.constraints.disabled || control.constraints.read_only {
        return Err(snapshot_error(
            ErrorCode::IntentActionMismatch,
            "control is not mutable",
        ));
    }
    if matches!(action, ControlAction::Credential { .. })
        && control.control_kind != FormControlKind::Password
    {
        return Err(snapshot_error(
            ErrorCode::IntentActionMismatch,
            "a credential fills only a password field",
        ));
    }
    Ok(())
}

/// How long `passwordManagerFill` watches a credential field for the browser's
/// password manager to fill it, and how often it looks.
pub const PASSWORD_MANAGER_FILL_WAIT: std::time::Duration = std::time::Duration::from_secs(5);
pub const PASSWORD_MANAGER_FILL_POLL: std::time::Duration = std::time::Duration::from_millis(100);

/// Whether a credential field holds a value, without reading a redacted one.
pub fn password_manager_filled(state: &FormControlState) -> bool {
    match state {
        FormControlState::Text { value } => !value.is_empty(),
        FormControlState::Redacted { present } => *present,
        _ => false,
    }
}

/// Kinds whose selection is the options the worker presses rather than a
/// native `<select>` state.
pub fn presses_options(kind: FormControlKind) -> bool {
    matches!(
        kind,
        FormControlKind::Combobox | FormControlKind::Text | FormControlKind::Search
    )
}

/// Whether a file control's shown `names` are exactly the files at `paths`.
fn shows_files(paths: &[String], names: &[String]) -> bool {
    let wanted = paths
        .iter()
        .filter_map(|path| std::path::Path::new(path).file_name()?.to_str())
        .collect::<BTreeSet<_>>();
    !wanted.is_empty() && wanted == names.iter().map(String::as_str).collect()
}

/// The files a file control already holds or shows when they are not the
/// files at `paths`: an upload there would replace another file.
pub fn other_files_shown<'a>(
    state: &'a FormControlState,
    paths: &[String],
) -> Option<&'a [String]> {
    match state {
        FormControlState::Files { names, .. }
            if !names.is_empty() && !shows_files(paths, names) =>
        {
            Some(names)
        }
        _ => None,
    }
}

/// `committed`: the option values the driver actually selected, when the
/// action resolved them — selection requests may name an option by *label*
/// (snapshots surface labels), while the post-action snapshot state carries
/// option *values*, so verifying against the requested string false-fails
/// whenever the two differ.
pub fn control_action_evidence(
    control: &FormControl,
    action: &ControlAction,
    node_replaced: bool,
    committed: Option<&[String]>,
) -> Result<ControlActionEvidence, CommandError> {
    // The caller validated the action against the control before dispatching
    // it. The control seen here is the post-action state, which the page may
    // have legitimately changed (a button that disables itself on click).
    action
        .validate()
        .map_err(|message| snapshot_error(ErrorCode::InvalidRequest, message))?;
    // A credential never leaves as text, even when the page turned its field
    // into a plain text input after the fill.
    let projected;
    let control = match (action, &control.state, committed) {
        (ControlAction::Credential { .. }, FormControlState::Text { value }, _) => {
            projected = FormControl {
                state: FormControlState::Redacted {
                    present: !value.is_empty(),
                },
                ..control.clone()
            };
            &projected
        }
        // An ARIA combobox, menu button or text box has no native selection:
        // its choice is the option the worker pressed, already read back from
        // what the control or its menu shows.
        (
            ControlAction::SelectOne { .. } | ControlAction::SelectMany { .. },
            _,
            Some(committed),
        ) if presses_options(control.control_kind) => {
            projected = FormControl {
                state: FormControlState::Selection {
                    values: committed.to_vec(),
                },
                ..control.clone()
            };
            &projected
        }
        _ => control,
    };
    let matched = match (action, &control.state) {
        (
            ControlAction::SetText { value, clear_first },
            FormControlState::Text { value: actual },
        ) => {
            value == actual
                || (control.control_kind == FormControlKind::ContentEditable
                    && actual.split_whitespace().eq(value.split_whitespace()))
                || (!clear_first && actual.ends_with(value.as_str()))
        }
        (ControlAction::SetText { value, .. }, FormControlState::Empty) => value.is_empty(),
        (ControlAction::SetText { value, .. }, FormControlState::Redacted { present }) => {
            *present != value.is_empty()
        }
        (ControlAction::SetChecked { checked }, FormControlState::Checked { checked: actual }) => {
            checked == actual
        }
        (ControlAction::SelectOne { value }, FormControlState::Selection { values }) => {
            match committed {
                Some(committed) => values == committed,
                None => values.len() == 1 && values[0] == *value,
            }
        }
        (ControlAction::SelectMany { values }, FormControlState::Selection { values: actual }) => {
            match committed {
                Some(committed) => {
                    committed.iter().collect::<BTreeSet<_>>()
                        == actual.iter().collect::<BTreeSet<_>>()
                }
                None => {
                    values.iter().collect::<BTreeSet<_>>() == actual.iter().collect::<BTreeSet<_>>()
                }
            }
        }
        (ControlAction::SetFiles { paths }, FormControlState::Files { count, names }) => {
            paths.len() == *count || (*count == 0 && shows_files(paths, names))
        }
        (ControlAction::Clear, FormControlState::Empty) => true,
        (ControlAction::Clear, FormControlState::Text { value }) => value.is_empty(),
        (ControlAction::Clear, FormControlState::Redacted { present }) => !present,
        (ControlAction::Clear, FormControlState::Checked { checked }) => !checked,
        (ControlAction::Clear, FormControlState::Selection { values }) => values.is_empty(),
        (ControlAction::Clear, FormControlState::Files { count, .. }) => *count == 0,
        (ControlAction::Activate, _) => true,
        (ControlAction::PasswordManagerFill, state) => password_manager_filled(state),
        (ControlAction::Credential { .. }, state) => password_manager_filled(state),
        _ => false,
    };
    if !matched {
        return Err(snapshot_error(
            ErrorCode::VerificationFailed,
            postcondition_mismatch_message(action, &control.state),
        ));
    }
    let target = control.target.clone().ok_or_else(|| {
        snapshot_error(
            ErrorCode::TargetNotFound,
            "control has no stable semantic target",
        )
    })?;
    Ok(ControlActionEvidence {
        operation: action.operation(),
        target,
        state: control.state.clone(),
        validity: control.validity.clone(),
        node_replaced,
        revealed_controls: Vec::new(),
    })
}

fn postcondition_mismatch_message(action: &ControlAction, state: &FormControlState) -> String {
    let base = "control action immediate postcondition was not observed";
    let detail = match (action, state) {
        (ControlAction::SetText { value, .. }, FormControlState::Text { value: actual }) => {
            format!(
                "expected {} chars, observed {} chars",
                value.chars().count(),
                actual.chars().count()
            )
        }
        (ControlAction::SetText { value, .. }, FormControlState::Empty) => {
            format!("expected {} chars, observed empty", value.chars().count())
        }
        (ControlAction::SetChecked { checked }, FormControlState::Checked { checked: actual }) => {
            format!("expected checked={checked}, observed checked={actual}")
        }
        (ControlAction::SelectOne { .. }, FormControlState::Selection { values }) => {
            format!("expected 1 selected value, observed {}", values.len())
        }
        (ControlAction::SelectMany { values }, FormControlState::Selection { values: actual }) => {
            format!(
                "expected {} selected values, observed {}",
                values.len(),
                actual.len()
            )
        }
        (ControlAction::SetFiles { paths }, FormControlState::Files { count, .. }) => {
            format!("expected {} files, observed {count}", paths.len())
        }
        _ => return base.into(),
    };
    format!("{base} ({detail})")
}

fn snapshot_error(code: ErrorCode, message: impl Into<String>) -> CommandError {
    CommandError {
        code,
        message: message.into(),
        layer: ErrorLayer::Browser,
        retryable: false,
    }
}

/// Projects the form DOM as JSON text and stamps controls with stable IDs.
/// Chromium CDP and Firefox BiDi apply identical serialization semantics.
pub fn form_snapshot_expression(page_id: &PageId) -> String {
    form_snapshot_expression_with_limit(page_id, MAX_FORM_SNAPSHOT_CONTROLS)
}

pub fn form_snapshot_expression_with_limit(_page_id: &PageId, max_controls: usize) -> String {
    form_projection_expression(max_controls, true, None, false)
}

pub fn form_structure_expression() -> String {
    form_projection_expression(MAX_FORM_SNAPSHOT_CONTROLS, true, None, true)
}

/// The snapshot of a frame and its readable descendants. New stamps come
/// from a range already reserved in the top document.
pub(crate) fn frame_form_snapshot_expression(max_controls: usize, first_stamp: u32) -> String {
    form_projection_expression(max_controls, true, Some(first_stamp), false)
}

pub(crate) fn inspection_form_expression(max_controls: usize) -> String {
    form_projection_expression(max_controls, false, None, false)
}

fn form_projection_expression(
    max_controls: usize,
    stamp_controls: bool,
    first_reserved_stamp: Option<u32>,
    structure_only: bool,
) -> String {
    let first_reserved_stamp = first_reserved_stamp
        .map(|stamp| stamp.to_string())
        .unwrap_or_else(|| "null".into());
    RAW_FORM_SNAPSHOT_SCRIPT
        .replace("__FIRST_RESERVED_STAMP__", &first_reserved_stamp)
        .replace(
            "__STAMP_CONTROLS__",
            if stamp_controls { "true" } else { "false" },
        )
        .replace(
            "__STRUCTURE_ONLY__",
            if structure_only { "true" } else { "false" },
        )
        .replace("__CONTROL_FUNCTIONS__", RAW_CONTROL_FUNCTIONS)
        .replace("__SHOWN_VALUE_FUNCTION__", SHOWN_VALUE_FUNCTION)
        .replace(
            "__CONTROL_LABEL_FUNCTION__",
            dom_engine::control_label_function(),
        )
        .replace("__CONTROL_SELECTOR__", CONTROL_SELECTOR)
        .replace("__CONTROL_STAMP__", dom_engine::CONTROL_STAMP_ATTRIBUTE)
        .replace("__MAX_CONTROLS__", &max_controls.to_string())
}

/// Returns a function body that reads `el` as one raw form control, as JSON
/// text, or null when `el` is detached or not a form control.
pub fn form_control_script() -> String {
    form_control_projection_script(&format!(
        "!el.isConnected||!el.matches('{CONTROL_SELECTOR}')"
    ))
}

pub(crate) fn file_input_control_script() -> String {
    form_control_projection_script("el.localName!=='input'||el.type!=='file'")
}

fn form_control_projection_script(skip: &str) -> String {
    format!(
        "const STRUCTURE_ONLY=false;{RAW_CONTROL_FUNCTIONS}if({skip})return null;return JSON.stringify(rawControl(el,[],[],0,new Map(),new Map()));"
    )
    .replace("__SHOWN_VALUE_FUNCTION__", SHOWN_VALUE_FUNCTION)
    .replace("__CONTROL_LABEL_FUNCTION__", dom_engine::control_label_function())
}

/// `shownValue(el)`: the text a custom select shows beside its empty text
/// input, read from at most two ancestors that hold no label and no other
/// control; placeholders, buttons, hidden and live-region text are skipped.
pub(crate) const SHOWN_VALUE_FUNCTION: &str = r#"const shownValue=el=>{const skip=n=>n.matches('[class*="placeholder" i],[aria-hidden="true"],[hidden],[role="button"],button,[aria-live],[role="status"],[role="listbox"],[role="option"],script,style,template');const described=new Set((el.getAttribute('aria-describedby')||'').split(/\s+/).filter(Boolean));const refs=(el.getAttribute('aria-labelledby')||'').split(/\s+/).filter(Boolean).map(id=>el.getRootNode().getElementById?.(id)).filter(Boolean);const read=root=>{let out='';const walk=n=>{if(n===el)return;if(n.nodeType===3){out+=n.data+' ';return}if(n.nodeType!==1||skip(n)||described.has(n.id))return;const s=getComputedStyle(n);if(s.display==='none'||s.visibility==='hidden')return;for(const c of n.childNodes)walk(c)};walk(root);return out.replace(/\s+/g,' ').trim()};let node=el.parentElement;for(let hop=0;node&&hop<2;hop++,node=node.parentElement){if(/^(LABEL|FIELDSET|FORM|BODY)$/.test(node.tagName)||[...(el.labels||[]),...refs].some(l=>node.contains(l)))break;if([...node.querySelectorAll('input,select,textarea')].some(o=>o!==el&&o.type!=='hidden'))break;const t=read(node);if(t)return t.slice(0,4096)}return ''};"#;

/// Decodes [`form_control_script`] output as the control `target` resolves to.
pub fn decode_form_control(
    encoded: &str,
    target: types::FormControlTarget,
) -> Result<FormControl, CommandError> {
    let raw: RawFormControl = serde_json::from_str(encoded).map_err(|error| {
        snapshot_error(
            ErrorCode::BrowserCommandFailed,
            format!("invalid raw form control: {error}"),
        )
    })?;
    let mut control = normalize_control(
        raw,
        "control-0".into(),
        &BTreeMap::new(),
        &BTreeMap::new(),
        &BTreeMap::new(),
        &mut BTreeMap::new(),
    );
    control.target = Some(target);
    Ok(control)
}

const CONTROL_SELECTOR: &str = r#"input,textarea,select,button,[contenteditable]:not([contenteditable="false"]),[role="switch"],[role="combobox"],[role="listbox"],[role="button"],[role="checkbox"],[role="radio"]"#;

const RAW_CONTROL_FUNCTIONS: &str = r#"const clip=(v,n)=>{let s=String(v??'').replace(/[\u0000-\u001f\u007f-\u009f]/gu,' ');const enc=new TextEncoder();let bytes=enc.encode(s).length;while(bytes>n&&s){s=s.slice(0,Math.max(0,Math.floor(s.length*n/bytes)));bytes=enc.encode(s).length}return s};
const text=(v,n=2048)=>{const s=clip(v,n).trim().replace(/\s+/gu,' ');return s||null};
const resolveRefs=(element,attribute)=>{const ids=(element.getAttribute(attribute)||'').trim().split(/\s+/).filter(Boolean).slice(0,512);return ids.map(id=>text(element.ownerDocument.getElementById(id)?.textContent)).filter(Boolean)};
const controlLabel=__CONTROL_LABEL_FUNCTION__;
const label=(element)=>{const isButton=element.getAttribute('role')==='button'||element.tagName.toLowerCase()==='button';return text(element.getAttribute('aria-label'))||text(resolveRefs(element,'aria-labelledby').join(' '))||text(controlLabel(element))||(isButton?text(element.textContent):null)||text(element.getAttribute('placeholder'))};
__SHOWN_VALUE_FUNCTION__
const checkedPeer=e=>{const fieldset=e.closest('fieldset');const scope=e.form||fieldset||e.getRootNode();return [...scope.querySelectorAll('input[type="checkbox"]')].some(o=>o!==e&&o.checked&&(e.name?o.name===e.name:Boolean(fieldset)&&o.closest('fieldset')===fieldset))};
const pressedMark=/(^|[-_])(active|selected|checked|pressed)([-_]|$)/i;
const isButton=e=>e.tagName==='BUTTON'||e.getAttribute('role')==='button';
const pressed=e=>{if(!isButton(e))return false;if(e.getAttribute('aria-pressed')==='true'||e.getAttribute('aria-selected')==='true'||(e.getAttribute('aria-current')||'false')!=='false')return true;const marks=[...e.classList].filter(c=>pressedMark.test(c));return marks.length>0&&[...(e.parentElement?.children||[])].some(o=>o!==e&&isButton(o)&&marks.some(c=>!o.classList.contains(c)))};
const fileNames=e=>{let box=null;for(let node=e.parentElement,hop=0;node&&hop<5&&!/^(FORM|FIELDSET|BODY)$/.test(node.tagName);node=node.parentElement,hop++){if([...node.querySelectorAll('input[type="file"]')].some(other=>other!==e))break;box=node}const shown=new Set();const walker=box&&box.ownerDocument.createTreeWalker(box,NodeFilter.SHOW_TEXT);for(let node=walker?.nextNode();node&&shown.size<8;node=walker.nextNode()){for(const match of node.data.matchAll(/[^\s\/\\:*?"<>|]+\.(?:pdf|docx?|odt|rtf|txt|md|pages|png|jpe?g|gif|webp|heic|csv|xlsx?|pptx?|zip)\b/giu))shown.add(clip(match[0],256))}const held=[...(e.files||[])].slice(0,32).map(f=>clip(f.name,256));if(!held.length)return [...shown].slice(0,8);const r=e.getBoundingClientRect(),s=getComputedStyle(e);return !box||shown.size||(r.width>=4&&r.height>=4&&s.display!=='none'&&s.visibility!=='hidden'&&Number(s.opacity)>0)?held:[]};
const containerText=e=>{
    const buttons='button,[role="button"],input[type="button"],input[type="submit"],input[type="reset"]';
    if(!e.matches(buttons)||label(e))return null;
    let container=e.parentElement;
    for(let depth=0;container&&depth<4&&container.tagName!=='FORM'&&container!==document.body;depth++,container=container.parentElement){
        if(container.querySelectorAll(buttons).length>1)return null;
        const content=container.innerText;
        if(content?.trim()){
            // Send complete text for redaction, or omit an oversized description.
            if(content.length>2048||new TextEncoder().encode(content).length>2048)return null;
            return text(content);
        }
    }
    return null;
};
 const rawControl = (e, framePath, shadowPath, index, formKeys, groupKeys) => {
     const tag = e.tagName.toLowerCase();
     const type = text(e.getAttribute('type')) || ('type' in e ? text(e.type) : null);
     const identity = {
         formKey: e.form && formKeys.get(e.form) || null,
         tag,
         inputType: type,
         contentEditable: Boolean(e.isContentEditable),
         explicitRole: text(e.getAttribute('role')),
         accessibleName: label(e),
         hasPopup: text(e.getAttribute('aria-haspopup')),
         multiple: Boolean(e.multiple || e.getAttribute('aria-multiselectable') === 'true'),
         framePath,
         shadowPath,
     };
     if (STRUCTURE_ONLY) return identity;

     const fieldset = e.closest('fieldset');
     const isPassword = type === 'password';
     const describedBy = resolveRefs(e, 'aria-describedby');
     const description = text(describedBy.join(' ')) || text(e.getAttribute('aria-description'));
     const validity = e.validity || {};
     const validityFlags = ['valueMissing', 'typeMismatch', 'patternMismatch', 'tooLong', 'tooShort',
         'rangeUnderflow', 'rangeOverflow', 'stepMismatch', 'badInput', 'customError'].filter(name => validity[name]);
     const own='value'in e?clip(e.value,4096):clip((e.isContentEditable?e.innerText:e.textContent)||e.textContent||'',4096);
     const current = own || (e.getAttribute('role') === 'combobox' && (tag === 'input' || tag === 'textarea') ? shownValue(e) : '');
     const groupMet = type === 'checkbox' && !e.checked && validityFlags.length === 1
         && validityFlags[0] === 'valueMissing' && checkedPeer(e);
     const options = [];
     if (e.options) for (const option of [...e.options].slice(0, 512)) {
         const group = option.parentElement?.tagName === 'OPTGROUP' ? option.parentElement : null;
         options.push({
             value: clip(option.value, 4096),
             label: clip(option.label || option.textContent || '', 2048),
             disabled: Boolean(option.disabled || group?.disabled),
             selected: Boolean(option.selected),
             groupLabel: text(group?.label),
         });
     }
     return {
         ...identity,
         key: `raw-control-${index + 1}`,
         groupKey: fieldset && groupKeys.get(fieldset) || null,
         label: text(controlLabel(e)),
         description,
         containerDescription: description ? null : containerText(e),
         placeholder: text(e.getAttribute('placeholder')),
         autocomplete: text(e.getAttribute('autocomplete')),
         value: isPassword ? null : current,
         valuePresent: Boolean(isPassword ? e.value : current),
         checked: Boolean(e.checked || e.getAttribute('aria-checked') === 'true' || pressed(e)),
         fileCount: type === 'file' ? Math.min(e.files?.length || 0, 512) : 0,
         fileNames: type === 'file' ? fileNames(e) : [],
         required: Boolean(e.required || e.getAttribute('aria-required') === 'true'),
         readOnly: Boolean(e.readOnly || e.getAttribute('aria-readonly') === 'true'),
         disabled: Boolean(e.matches(':disabled') || e.getAttribute('aria-disabled') === 'true' || e.closest('[inert]')),
         pattern: text(e.getAttribute('pattern')),
         minLength: Number.isInteger(e.minLength) && e.minLength >= 0 ? e.minLength : null,
         maxLength: Number.isInteger(e.maxLength) && e.maxLength >= 0 ? e.maxLength : null,
         min: text(e.getAttribute('min')),
         max: text(e.getAttribute('max')),
         step: text(e.getAttribute('step')),
         accept: (e.getAttribute('accept') || '').split(',').map(value => text(value)).filter(Boolean).slice(0, 128),
         willValidate: Boolean(e.willValidate),
         valid: validity.valid !== false || groupMet,
         validityFlags: groupMet ? [] : validityFlags,
         validationMessage: isPassword || groupMet ? null : text(e.validationMessage, 1024),
         describedBy,
         options,
         selectedValues: e.selectedOptions ? [...e.selectedOptions].slice(0, 512).map(option => clip(option.value, 4096)) : null,
     };
 };
"#;

const RAW_FORM_SNAPSHOT_SCRIPT: &str = r#"JSON.stringify((()=>{
 const LIMIT=Math.max(1,Math.min(512,__MAX_CONTROLS__));
 const STAMP_CONTROLS=__STAMP_CONTROLS__;
 const STRUCTURE_ONLY=__STRUCTURE_ONLY__;
__CONTROL_FUNCTIONS__
const frameName=f=>text(resolveRefs(f,'aria-labelledby').join(' '))||text(f.getAttribute('aria-label'))||text(f.title)||'';
const frameHops=root=>{const frames=[...root.querySelectorAll('iframe')].filter(f=>f.getClientRects().length>0);const names=frames.map(frameName);const totals=new Map();for(const name of names)totals.set(name,(totals.get(name)||0)+1);const seen=new Map();return new Map(frames.map((f,i)=>{const name=names[i];const index=name?(seen.get(name)||0):i;if(name)seen.set(name,index+1);const total=name?totals.get(name):frames.length;return[f,{role:'iframe',accessibleName:name,ordinal:total>1?index:null}]}))};
const hostName=el=>text(el.getAttribute('aria-label'))||text(el.id)||(el.localName.includes('-')?el.localName:'shadow root');
const shownHost=el=>{const s=getComputedStyle(el),r=el.getBoundingClientRect();return s.visibility!=='hidden'&&s.display!=='none'&&r.width>0&&r.height>0};
const hostHops=root=>{const named=[...root.querySelectorAll('*')].filter(el=>!el.getAttribute('role')&&hostName(el)!=='shadow root'&&shownHost(el));const totals=new Map();for(const el of named)totals.set(hostName(el),(totals.get(hostName(el))||0)+1);const seen=new Map();const ordinals=new Map();for(const el of named){const name=hostName(el),at=seen.get(name)||0;seen.set(name,at+1);if(totals.get(name)>1)ordinals.set(el,at)}return el=>({role:el.getAttribute('role')||'group',accessibleName:hostName(el),ordinal:ordinals.get(el)??null})};
const roots=[];const scanRoot=(root,framePath=[],shadowPath=[])=>{roots.push({root,framePath,shadowPath});const hops=frameHops(root);const hostHop=hostHops(root);for(const el of root.querySelectorAll('*')){if(el.shadowRoot)scanRoot(el.shadowRoot,framePath,[...shadowPath,hostHop(el)]);if(STAMP_CONTROLS&&el.tagName==='IFRAME'){try{if(el.contentDocument)scanRoot(el.contentDocument,[...framePath,hops.get(el)||{role:'iframe',accessibleName:frameName(el),ordinal:null}],shadowPath)}catch{}}}};scanRoot(document);
const formElements=[];for(const {root} of roots)for(const form of root.querySelectorAll('form'))if(!formElements.includes(form))formElements.push(form);let truncated=formElements.length>64;formElements.splice(64);
const formKeys=new Map(formElements.map((form,index)=>[form,`raw-form-${index+1}`]));
 const groupElements=[];if(!STRUCTURE_ONLY)for(const form of formElements)for(const group of form.querySelectorAll('fieldset'))if(groupElements.length<128)groupElements.push(group);else truncated=true;
const groupKeys=new Map(groupElements.map((group,index)=>[group,`raw-group-${index+1}`]));
const controlElements=[];for(const {root,framePath,shadowPath} of roots){for(const element of root.querySelectorAll('__CONTROL_SELECTOR__')){if(controlElements.length>=LIMIT){truncated=true;break}if(element.getClientRects().length===0&&!(element.tagName==='INPUT'&&element.type==='file'))continue;if(!controlElements.some(item=>item.element===element))controlElements.push({element,framePath,shadowPath})}}
 const forms=STRUCTURE_ONLY?[]:formElements.map(form=>{const scope=roots.find(item=>item.root===form.getRootNode())||{framePath:[],shadowPath:[]};return{key:formKeys.get(form),accessibleName:text(form.getAttribute('aria-label'))||text(resolveRefs(form,'aria-labelledby').join(' '))||text(form.getAttribute('name')),description:text(resolveRefs(form,'aria-describedby').join(' '))||text(form.getAttribute('aria-description')),framePath:scope.framePath,shadowPath:scope.shadowPath}});
const groups=groupElements.map(group=>({key:groupKeys.get(group),formKey:formKeys.get(group.closest('form')),label:text(group.querySelector(':scope > legend')?.textContent),description:text(resolveRefs(group,'aria-describedby').join(' '))||text(group.getAttribute('aria-description'))})).filter(group=>group.formKey);
const readControl=({element,framePath,shadowPath},index)=>{
   if(!STRUCTURE_ONLY&&element.options?.length>512)truncated=true;
  return rawControl(element,framePath,shadowPath,index,formKeys,groupKeys);
};
if(!STAMP_CONTROLS){
  const controls=controlElements.map((control,index)=>({
    ...readControl(control,index),
    domId:text(control.element.getAttribute('id')),
    domName:text(control.element.getAttribute('name')),
  }));
  return{forms,groups,controls,truncated};
}
const stampKey='__CONTROL_STAMP__',nextKey=stampKey+'-next',docEl=document.documentElement;
const isStamp=v=>/^[1-9][0-9]{0,8}$/.test(v||'');
const firstReservedStamp=__FIRST_RESERVED_STAMP__;
let next=firstReservedStamp;
if(firstReservedStamp===null){
  const cursor=docEl?.getAttribute(nextKey);
  next=isStamp(cursor)?Number(cursor):1;
  for(const {root} of roots)for(const el of root.querySelectorAll(`[${stampKey}]`)){
    const v=el.getAttribute(stampKey);
    if(isStamp(v))next=Math.max(next,Number(v)+1);
  }
}
const used=new Set();
const controls=controlElements.map((control,index)=>{
  const e=control.element;
  const own=e.getAttribute(stampKey);
  let stamp=isStamp(own)&&!used.has(Number(own))?Number(own):0;
  if(!stamp){
    while(used.has(next))next++;
    stamp=next++;
    e.setAttribute(stampKey,String(stamp));
  }
  used.add(stamp);
  return{...readControl(control,index),stamp};
});
if(firstReservedStamp===null&&docEl&&docEl.getAttribute(nextKey)!==String(next))docEl.setAttribute(nextKey,String(next));
 return STRUCTURE_ONLY?{formKeys:[...formKeys.values()],controls}:{forms,groups,controls,truncated};})())"#;

const _LEGACY_FORM_SNAPSHOT_SCRIPT: &str = r#"JSON.stringify((()=>{
const clip=(v,n)=>{let s=String(v??'').replace(/[\u0000-\u001f\u007f-\u009f]/gu,' ');const enc=new TextEncoder();let bytes=enc.encode(s).length;while(bytes>n&&s){s=s.slice(0,Math.max(0,Math.floor(s.length*n/bytes)));bytes=enc.encode(s).length}return s};
const text=(v,n=2048)=>{const s=clip(v,n).trim().replace(/\s+/gu,' ');return s||null};
const controls=[...document.querySelectorAll('input,textarea,select,button,[contenteditable="true"],[role="switch"],[role="combobox"],[role="listbox"]')];
const forms=[...document.forms].slice(0,64);const formIds=new Map(forms.map((e,i)=>[e,`form-${i}`]));
const eligibleControls=controls.filter(e=>!e.form||formIds.has(e.form));let truncated=document.forms.length>64||eligibleControls.length>512||eligibleControls.length!==controls.length;let optionCount=0;
const visibleControls=eligibleControls.slice(0,512);const controlIds=new Map(visibleControls.map((e,i)=>[e,`control-${i}`]));
const label=e=>text(e.getAttribute('aria-label'))||text((e.getAttribute('aria-labelledby')||'').split(/\s+/).filter(Boolean).map(id=>document.getElementById(id)?.textContent||'').join(' '))||text(e.labels?.[0]?.textContent)||text(e.closest('label')?.textContent)||text(e.getAttribute('placeholder'));
const role=e=>{const explicit=text(e.getAttribute('role'));if(explicit)return explicit;const tag=e.tagName.toLowerCase(),type=String(e.type||e.getAttribute('type')||'text').toLowerCase();if(tag==='button'||['submit','reset','button','file'].includes(type))return 'button';if(type==='checkbox')return 'checkbox';if(type==='radio')return 'radio';if(tag==='select')return e.multiple?'listbox':'combobox';if(tag==='textarea'||e.isContentEditable)return 'textbox';return type==='range'?'slider':'textbox'};
const kind=e=>{const tag=e.tagName.toLowerCase(),type=String(e.type||e.getAttribute('type')||'text').toLowerCase(),r=e.getAttribute('role');if(r==='switch')return'switch';if(r==='combobox')return'combobox';if(r==='listbox')return'listbox';if(e.isContentEditable)return'contentEditable';if(tag==='button')return type==='reset'?'reset':type==='button'?'other':'submit';if(tag==='select')return e.multiple?'selectMultiple':'selectOne';if(tag==='textarea')return'text';return ({text:'text',email:'email',password:'password',search:'search',number:'number',checkbox:'checkbox',radio:'radio',date:'date',time:'time','datetime-local':'dateTimeLocal',range:'range',file:'file',submit:'submit',reset:'reset'})[type]||'other'};
const names=new Map();for(const e of visibleControls){const k=`${role(e)}\0${label(e)||''}`;names.set(k,(names.get(k)||0)+1)}const seen=new Map();
const describe=e=>{const k=kind(e),tag=e.tagName.toLowerCase(),editableCombo=k==='combobox'&&(tag==='input'||tag==='textarea'||e.isContentEditable),name=label(e),rk=`${role(e)}\0${name||''}`,ordinal=seen.get(rk)||0;seen.set(rk,ordinal+1);const target=name?{role:role(e),accessibleName:name,...(names.get(rk)>1?{ordinal}:{}),framePath:[],shadowPath:[]}:null;const selected=e.tagName==='SELECT'?[...e.selectedOptions].map(o=>clip(o.value,4096)):[];let state;if(k==='password')state={kind:'redacted',present:Boolean(e.value)};else if(k==='checkbox'||k==='radio'||k==='switch')state={kind:'checked',checked:Boolean(e.checked||e.getAttribute('aria-checked')==='true')};else if(k==='selectOne'||k==='selectMultiple'||k==='listbox'||(k==='combobox'&&!editableCombo))state={kind:'selection',values:selected};else if(k==='file'){const count=e.files?.length||0;if(count>512)truncated=true;state={kind:'files',count:Math.min(count,512)}}else state=e.value||e.textContent?{kind:'text',value:clip(e.value??e.textContent??'',4096)}:{kind:'empty'};
const v=e.validity||{},flags=[['valueMissing','valueMissing'],['typeMismatch','typeMismatch'],['patternMismatch','patternMismatch'],['tooLong','tooLong'],['tooShort','tooShort'],['rangeUnderflow','rangeUnderflow'],['rangeOverflow','rangeOverflow'],['stepMismatch','stepMismatch'],['badInput','badInput'],['customError','customError']].filter(([p])=>v[p]).map(([,n])=>n);const described=k==='password'?[]:(e.getAttribute('aria-describedby')||'').split(/\s+/).filter(Boolean).slice(0,512).map(id=>text(document.getElementById(id)?.textContent)).filter(Boolean);
let opts=[];if(e.options){for(const o of [...e.options]){if(optionCount++>=512){truncated=true;break}const group=o.parentElement?.tagName==='OPTGROUP'?o.parentElement:null;opts.push({value:clip(o.value,4096),label:clip(o.label||o.textContent||'',2048),disabled:Boolean(o.disabled||group?.disabled),selected:Boolean(o.selected),groupLabel:text(group?.label)})}}
let ops=['clear'];if(['text','email','password','search','number','date','time','dateTimeLocal','range','contentEditable'].includes(k)||editableCombo)ops.unshift('setText');else if(['checkbox','radio','switch'].includes(k))ops.unshift('setChecked');else if(['selectOne','combobox'].includes(k))ops.unshift('selectOne');else if(['selectMultiple','listbox'].includes(k))ops.unshift('selectMany');else if(k==='file')ops.unshift('setFiles');else if(['submit','reset'].includes(k)||tag==='button'||(tag==='input'&&e.type==='button'))ops=['activate'];
const owner=e.form&&formIds.has(e.form)?formIds.get(e.form):null,fieldset=e.closest('fieldset'),fieldsetIndex=fieldset&&owner?[...e.form.querySelectorAll('fieldset')].indexOf(fieldset):-1,minLength=Number.isInteger(e.minLength)&&e.minLength>=0?e.minLength:null,maxLength=Number.isInteger(e.maxLength)&&e.maxLength>=0?e.maxLength:null;return{id:controlIds.get(e),formId:owner,groupId:fieldsetIndex>=0?`${owner}-group-${fieldsetIndex}`:null,target,controlKind:k,accessibleName:name,label:text(e.labels?.[0]?.textContent),description:described[0]||null,placeholder:text(e.getAttribute('placeholder')),autocomplete:text(e.getAttribute('autocomplete')),state,constraints:{required:Boolean(e.required),readOnly:Boolean(e.readOnly),disabled:Boolean(e.matches(':disabled')||e.getAttribute('aria-disabled')==='true'),pattern:text(e.getAttribute('pattern')),minLength:minLength!==null&&maxLength!==null&&minLength>maxLength?null:minLength,maxLength,min:text(e.getAttribute('min')),max:text(e.getAttribute('max')),step:text(e.getAttribute('step')),multiple:Boolean(e.multiple),accept:(e.getAttribute('accept')||'').split(',').map(x=>text(x)).filter(Boolean).slice(0,128)},validity:{willValidate:Boolean(e.willValidate),valid:v.valid!==false,flags,message:k==='password'?null:text(e.validationMessage,1024),describedBy:described},options:opts,supportedOperations:ops}};
const all=visibleControls.map(describe);const descriptors=forms.map((f,i)=>{const id=formIds.get(f),owned=all.filter(c=>c.formId===id),fieldsets=[...f.querySelectorAll('fieldset')].slice(0,128);if(f.querySelectorAll('fieldset').length>128)truncated=true;const groups=fieldsets.map((g,j)=>({id:`${id}-group-${j}`,label:text(g.querySelector(':scope > legend')?.textContent),description:null,controlIds:owned.filter(c=>c.groupId===`${id}-group-${j}`).map(c=>c.id)}));const invalid=owned.filter(c=>!c.validity.valid).map(c=>c.id);return{id,target:null,accessibleName:text(f.getAttribute('aria-label'))||text(f.getAttribute('name')),description:null,groups,controls:owned,submitControlIds:owned.filter(c=>c.controlKind==='submit').map(c=>c.id),resetControlIds:owned.filter(c=>c.controlKind==='reset').map(c=>c.id),validity:{valid:invalid.length===0,invalidControlIds:invalid}}});
return{schemaVersion:1,pageId:__PAGE_ID__,forms:descriptors,unownedControls:all.filter(c=>!c.formId),truncated};})())"#;

#[cfg(test)]
mod tests {
    use super::*;
    use types::{
        ControlAction, FormControlKind, FormControlOperation, FormControlState, FormValidityFlag,
        SemanticTargetSegment,
    };

    fn raw_control(key: &str, name: &str) -> RawFormControl {
        RawFormControl {
            key: key.into(),
            form_key: None,
            group_key: None,
            tag: "input".into(),
            input_type: Some("text".into()),
            content_editable: false,
            explicit_role: None,
            accessible_name: Some(name.into()),
            label: Some(name.into()),
            description: None,
            container_description: None,
            placeholder: None,
            autocomplete: None,
            value: None,
            value_present: false,
            checked: false,
            file_count: 0,
            file_names: Vec::new(),
            has_popup: None,
            required: false,
            read_only: false,
            disabled: false,
            pattern: None,
            min_length: None,
            max_length: None,
            min: None,
            max: None,
            step: None,
            multiple: false,
            accept: Vec::new(),
            will_validate: true,
            valid: true,
            validity_flags: Vec::new(),
            validation_message: None,
            described_by: Vec::new(),
            options: Vec::new(),
            selected_values: None,
            frame_path: Vec::new(),
            shadow_path: Vec::new(),
            stamp: None,
            dom_id: None,
            dom_name: None,
        }
    }

    #[test]
    fn a_described_control_carries_the_callers_target() {
        let mut editor = raw_control("editor", "");
        editor.tag = "div".into();
        editor.input_type = None;
        editor.content_editable = true;
        editor.accessible_name = None;
        editor.label = None;
        editor.value = Some("draft".into());
        let target = types::FormControlTarget {
            attributes: Default::default(),
            role: "textbox".into(),
            accessible_name: "Draft".into(),
            ordinal: None,
            frame_path: Vec::new(),
            shadow_path: Vec::new(),
            snapshot_ref: None,
        };
        let control =
            decode_form_control(&serde_json::to_string(&editor).unwrap(), target.clone()).unwrap();
        assert_eq!(control.target, Some(target));
        assert_eq!(control.control_kind, FormControlKind::ContentEditable);
        assert_eq!(
            control.state,
            FormControlState::Text {
                value: "draft".into()
            }
        );
        assert!(control
            .supported_operations
            .contains(&FormControlOperation::Clear));
    }

    #[test]
    fn normalizer_owns_public_semantics_and_never_exposes_password_text() {
        let page_id = PageId::new();
        let mut email = raw_control("email", "Email");
        email.form_key = Some("application".into());
        email.group_key = Some("contact".into());
        email.input_type = Some("email".into());
        email.value = Some("invalid".into());
        email.value_present = true;
        email.required = true;
        email.valid = false;
        email.validity_flags = vec![FormValidityFlag::TypeMismatch];
        email.validation_message = Some("Enter an email address".into());
        email.described_by = vec!["Used for notices".into()];

        let mut password = raw_control("password", "Password");
        password.form_key = Some("application".into());
        password.input_type = Some("password".into());
        password.value = Some("must-never-survive".into());
        password.value_present = true;

        let mut disabled = raw_control("disabled", "Disabled field");
        disabled.form_key = Some("application".into());
        disabled.disabled = true;

        let snapshot = normalize_form_snapshot(
            page_id.clone(),
            RawFormSnapshot {
                forms: vec![RawForm {
                    key: "application".into(),
                    accessible_name: Some("Application".into()),
                    description: Some("Apply now".into()),
                    frame_path: Vec::new(),
                    shadow_path: Vec::new(),
                }],
                groups: vec![RawFormGroup {
                    key: "contact".into(),
                    form_key: "application".into(),
                    label: Some("Contact".into()),
                    description: Some("How we reach you".into()),
                }],
                controls: vec![email, password, disabled],
                truncated: false,
            },
            512,
        )
        .unwrap();

        assert_eq!(snapshot.page_id, page_id);
        assert_eq!(snapshot.forms.len(), 1);
        let form = &snapshot.forms[0];
        assert_eq!(form.groups[0].control_ids, vec!["control-1"]);
        assert_eq!(form.validity.invalid_control_ids, vec!["control-1"]);
        assert_eq!(form.controls[0].control_kind, FormControlKind::Email);
        assert_eq!(
            form.controls[0].validity.flags,
            vec![FormValidityFlag::TypeMismatch]
        );
        assert_eq!(
            form.controls[0].supported_operations,
            vec![
                FormControlOperation::SetText,
                FormControlOperation::Clear,
                FormControlOperation::PasswordManagerFill
            ]
        );
        assert_eq!(form.controls[1].control_kind, FormControlKind::Password);
        assert_eq!(
            form.controls[1].state,
            FormControlState::Redacted { present: true }
        );
        assert!(!serde_json::to_string(&snapshot)
            .unwrap()
            .contains("must-never-survive"));
        assert!(form.controls[2].supported_operations.is_empty());
    }

    #[test]
    fn normalizer_assigns_duplicate_ordinals_and_truncates_without_dangling_references() {
        let mut first = raw_control("home", "Phone");
        first.form_key = Some("application".into());
        let mut second = raw_control("work", "Phone");
        second.form_key = Some("application".into());
        second.shadow_path = vec![SemanticTargetSegment {
            role: "group".into(),
            accessible_name: "Work".into(),
            ordinal: None,
        }];

        let snapshot = normalize_form_snapshot(
            PageId::new(),
            RawFormSnapshot {
                forms: vec![RawForm {
                    key: "application".into(),
                    accessible_name: Some("Application".into()),
                    description: None,
                    frame_path: Vec::new(),
                    shadow_path: Vec::new(),
                }],
                groups: Vec::new(),
                controls: vec![first, second],
                truncated: false,
            },
            1,
        )
        .unwrap();

        assert!(snapshot.truncated);
        assert_eq!(snapshot.forms[0].controls.len(), 1);
        assert_eq!(
            snapshot.forms[0].controls[0]
                .target
                .as_ref()
                .unwrap()
                .ordinal,
            None
        );
        snapshot.validate().unwrap();
    }

    #[test]
    fn duplicate_ordinals_count_within_the_frame_a_target_resolves_in() {
        let frame = |ordinal| {
            vec![SemanticTargetSegment {
                role: "iframe".into(),
                accessible_name: String::new(),
                ordinal: Some(ordinal),
            }]
        };
        let mut controls = Vec::new();
        for (key, framed) in [("a", 0), ("b", 1), ("c", 1)] {
            let mut control = raw_control(key, "Code");
            control.frame_path = frame(framed);
            controls.push(control);
        }
        let snapshot = normalize_form_snapshot(
            PageId::new(),
            RawFormSnapshot {
                forms: Vec::new(),
                groups: Vec::new(),
                controls,
                truncated: false,
            },
            8,
        )
        .unwrap();
        let ordinals: Vec<_> = snapshot
            .unowned_controls
            .iter()
            .map(|control| control.target.as_ref().unwrap().ordinal)
            .collect();
        assert_eq!(ordinals, [None, Some(0), Some(1)]);
    }

    #[test]
    fn file_input_target_matches_the_action_resolvers_button_role() {
        let mut file = raw_control("document", "Customer document");
        file.input_type = Some("file".into());
        let snapshot = normalize_form_snapshot(
            PageId::new(),
            RawFormSnapshot {
                forms: Vec::new(),
                groups: Vec::new(),
                controls: vec![file],
                truncated: false,
            },
            512,
        )
        .unwrap();

        let control = &snapshot.unowned_controls[0];
        assert_eq!(control.control_kind, FormControlKind::File);
        assert_eq!(
            control.target.as_ref().map(|target| target.role.as_str()),
            Some("button")
        );
        assert_eq!(
            control.supported_operations,
            vec![FormControlOperation::SetFiles, FormControlOperation::Clear]
        );
    }

    #[test]
    fn control_action_compatibility_matches_snapshot_operations_and_typed_postconditions() {
        let mut checkbox = raw_control("terms", "Terms");
        checkbox.input_type = Some("checkbox".into());
        checkbox.checked = true;
        let snapshot = normalize_form_snapshot(
            PageId::new(),
            RawFormSnapshot {
                forms: Vec::new(),
                groups: Vec::new(),
                controls: vec![checkbox],
                truncated: false,
            },
            512,
        )
        .unwrap();
        let control = &snapshot.unowned_controls[0];

        let action = ControlAction::SetChecked { checked: true };
        validate_control_action(control, &action).unwrap();
        let evidence = control_action_evidence(control, &action, false, None).unwrap();
        assert_eq!(evidence.operation, FormControlOperation::SetChecked);
        assert_eq!(evidence.state, FormControlState::Checked { checked: true });
        assert!(!evidence.node_replaced);

        assert!(validate_control_action(
            control,
            &ControlAction::SetText {
                value: "wrong kind".into(),
                clear_first: true,
            }
        )
        .is_err());
        assert!(control_action_evidence(
            control,
            &ControlAction::SetChecked { checked: false },
            false,
            None
        )
        .is_err());
        for operation in &control.supported_operations {
            let compatible = match operation {
                FormControlOperation::SetChecked => ControlAction::SetChecked { checked: true },
                _ => panic!("unexpected advertised operation {operation:?}"),
            };
            validate_control_action(control, &compatible).unwrap();
        }
    }

    #[test]
    fn control_action_rejects_disabled_controls_and_redacts_password_receipts() {
        let mut disabled = raw_control("disabled", "Disabled");
        disabled.disabled = true;
        let mut password = raw_control("password", "Password");
        password.input_type = Some("password".into());
        password.value = None;
        password.value_present = true;
        let snapshot = normalize_form_snapshot(
            PageId::new(),
            RawFormSnapshot {
                forms: Vec::new(),
                groups: Vec::new(),
                controls: vec![disabled, password],
                truncated: false,
            },
            512,
        )
        .unwrap();

        assert!(validate_control_action(
            &snapshot.unowned_controls[0],
            &ControlAction::SetText {
                value: "x".into(),
                clear_first: true,
            }
        )
        .is_err());
        let evidence = control_action_evidence(
            &snapshot.unowned_controls[1],
            &ControlAction::SetText {
                value: "never-retained".into(),
                clear_first: true,
            },
            false,
            None,
        )
        .unwrap();
        assert_eq!(evidence.state, FormControlState::Redacted { present: true });
        assert!(!serde_json::to_string(&evidence)
            .unwrap()
            .contains("never-retained"));
    }

    #[test]
    fn custom_listboxes_do_not_advertise_native_select_operations() {
        let mut calendar = raw_control("calendar", "Month");
        calendar.tag = "div".into();
        calendar.input_type = None;
        calendar.explicit_role = Some("listbox".into());
        let mut native = calendar.clone();
        native.key = "choices".into();
        native.accessible_name = Some("Choices".into());
        native.tag = "select".into();
        native.multiple = true;
        let snapshot = normalize_form_snapshot(
            PageId::new(),
            RawFormSnapshot {
                forms: Vec::new(),
                groups: Vec::new(),
                controls: vec![calendar, native],
                truncated: false,
            },
            512,
        )
        .unwrap();
        assert!(snapshot.unowned_controls[0].supported_operations.is_empty());
        assert_eq!(
            snapshot.unowned_controls[1].supported_operations,
            vec![
                FormControlOperation::SelectMany,
                FormControlOperation::Clear
            ]
        );
    }

    /// A SelectOne requested by label must verify against the committed
    /// option value, not the requested label string.
    #[test]
    fn select_by_label_verifies_against_the_committed_value() {
        let mut select = raw_control("priority", "Customer priority");
        select.tag = "select".into();
        select.input_type = None;
        select.options = vec![
            RawFormOption {
                value: "normal".into(),
                label: "Normal".into(),
                disabled: false,
                selected: false,
                group_label: None,
            },
            RawFormOption {
                value: "high".into(),
                label: "High".into(),
                disabled: false,
                selected: true,
                group_label: None,
            },
        ];
        let snapshot = normalize_form_snapshot(
            PageId::new(),
            RawFormSnapshot {
                forms: Vec::new(),
                groups: Vec::new(),
                controls: vec![select],
                truncated: false,
            },
            512,
        )
        .unwrap();
        let control = &snapshot.unowned_controls[0];
        let action = ControlAction::SelectOne {
            value: "High".into(),
        };
        assert!(
            control_action_evidence(control, &action, false, None).is_err(),
            "requested label must not be compared against option values"
        );
        control_action_evidence(control, &action, false, Some(&["high".into()])).unwrap();
    }

    /// `clearFirst: false` appends instead of replacing, so the committed
    /// state ends with the typed value rather than equalling it (mirrors the
    /// `typed_value_verified` suffix rule in `page-runtime::executor` for the
    /// `TypeTextCommand` path).
    #[test]
    fn append_without_clear_first_verifies_against_the_committed_suffix() {
        let mut field = raw_control("notes", "Notes");
        field.value = Some("prefilledx".into());
        field.value_present = true;
        let snapshot = normalize_form_snapshot(
            PageId::new(),
            RawFormSnapshot {
                forms: Vec::new(),
                groups: Vec::new(),
                controls: vec![field],
                truncated: false,
            },
            512,
        )
        .unwrap();
        let control = &snapshot.unowned_controls[0];
        let action = ControlAction::SetText {
            value: "x".into(),
            clear_first: false,
        };
        let evidence = control_action_evidence(control, &action, false, None).unwrap();
        assert_eq!(
            evidence.state,
            FormControlState::Text {
                value: "prefilledx".into()
            }
        );

        let mismatched = ControlAction::SetText {
            value: "y".into(),
            clear_first: false,
        };
        assert!(control_action_evidence(control, &mismatched, false, None).is_err());
    }

    /// An a11y-style target with explicit `ordinal: 0` must match the
    /// form-snapshot target that omits it for a unique control.
    #[test]
    fn explicit_zero_ordinal_matches_an_omitted_ordinal() {
        let base = types::FormControlTarget {
            attributes: Default::default(),
            role: "combobox".into(),
            accessible_name: "Customer priority".into(),
            ordinal: None,
            frame_path: Vec::new(),
            shadow_path: Vec::new(),
            snapshot_ref: None,
        };
        let mut explicit = base.clone();
        explicit.ordinal = Some(0);
        assert!(target_specs_equivalent(&base, &explicit));
        let mut second = base.clone();
        second.ordinal = Some(1);
        assert!(!target_specs_equivalent(&base, &second));
        let mut cased = base.clone();
        cased.role = "ComboBox".into();
        assert!(target_specs_equivalent(&base, &cased));
    }

    #[test]
    fn form_snapshot_reads_inner_text_for_contenteditable_and_hides_values_in_mismatch_errors() {
        let script = form_snapshot_expression(&PageId::new());
        assert!(script.contains("e.isContentEditable?e.innerText:e.textContent"));

        let mut field = raw_control("bio", "Bio");
        field.tag = "div".into();
        field.input_type = None;
        field.content_editable = true;
        field.value = Some("partial".into());
        field.value_present = true;
        let snapshot = normalize_form_snapshot(
            PageId::new(),
            RawFormSnapshot {
                forms: Vec::new(),
                groups: Vec::new(),
                controls: vec![field],
                truncated: false,
            },
            512,
        )
        .unwrap();
        let err = control_action_evidence(
            &snapshot.unowned_controls[0],
            &ControlAction::SetText {
                value: "secret-canary-value".into(),
                clear_first: true,
            },
            false,
            None,
        )
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::VerificationFailed);
        assert!(err.message.contains("expected 19 chars, observed 7 chars"));
        assert!(!err.message.contains("secret-canary-value"));
        assert!(!err.message.contains("partial"));
    }
}

#[cfg(test)]
mod slim_tests {
    use super::*;

    /// An untouched text control serializes as a small object: the old shape
    /// spent 741 bytes per control repeating `accessibleName` as `label`,
    /// null-heavy constraints, and validity flags for a pristine form.
    #[test]
    fn an_untouched_text_control_stays_small() {
        let control = FormControl {
            id: "control-1".into(),
            form_id: Some("form-1".into()),
            group_id: None,
            target: Some(types::FormControlTarget {
                attributes: Default::default(),
                role: "textbox".into(),
                accessible_name: "Full name".into(),
                ordinal: None,
                frame_path: Vec::new(),
                shadow_path: Vec::new(),
                snapshot_ref: None,
            }),
            control_kind: types::FormControlKind::Text,
            accessible_name: Some("Full name".into()),
            label: None,
            description: None,
            placeholder: None,
            autocomplete: Some("name".into()),
            state: types::FormControlState::Empty,
            constraints: types::FormControlConstraints {
                required: true,
                ..types::FormControlConstraints::default()
            },
            validity: types::FormControlValidity {
                will_validate: true,
                valid: false,
                flags: vec![types::FormValidityFlag::ValueMissing],
                message: Some("Please fill out this field.".into()),
                described_by: Vec::new(),
            },
            options: Vec::new(),
            supported_operations: vec![
                types::FormControlOperation::SetText,
                types::FormControlOperation::Clear,
            ],
        };
        let serialized = serde_json::to_string(&control).unwrap();
        assert!(
            serialized.len() <= 400,
            "untouched control serialized to {} bytes: {serialized}",
            serialized.len()
        );
        // Round-trips: omitting default fields must not lose the payload.
        let reparsed: types::FormControl = serde_json::from_str(&serialized).unwrap();
        assert_eq!(reparsed, control);
    }
}
