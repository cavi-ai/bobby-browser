//! Vision-escalation corpus collection.
//!
//! When `[vision].corpus_dir` is configured, decisions with a candidate
//! window append to `vision-corpus.jsonl`. The structural mode omits all
//! images and URLs. The default mode retains a masked screenshot, sanitized
//! structural context, a candidate-only proposal, the terminal outcome stage,
//! and — for uniquely grounded clicks — the pre-action index resolved via
//! `element_at_point`.
//!
//! Records are schema-agnostic (raw action kinds + `target_index`), matching
//! the corpus contract; `build_completion` converts at training time.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::{vision::VisionAction, CorpusLine};

/// One escalation, serialized as one JSONL line in the training format.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CorpusRecord {
    pub image_b64: String,
    pub purpose: String,
    pub intent_kind: String,
    pub stuck: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_url: Option<String>,
    pub context_candidates: Vec<CorpusCandidate>,
    /// Executed prompt index or unique pre-action point match. This alone
    /// does not establish that the action achieved the intended result.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_index: Option<usize>,
    /// What `element_at_point` saw, for offline review when matching failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_element: Option<ResolvedElement>,
    pub model_response: CorpusModelResponse,
    pub success: bool,
    pub journey: String,
    pub step: String,
    /// Terminal stage. A dispatched action with an unmet follow destination
    /// is `visionVerifyFailed` and carries no target label.
    pub outcome_stage: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CorpusCandidate {
    pub role: String,
    pub name: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ResolvedElement {
    pub role: String,
    pub name: String,
}

#[derive(Debug, Serialize)]
pub struct CorpusModelResponse {
    pub confidence: f32,
    pub action: serde_json::Value,
}

/// Read-only health of a vision corpus JSONL file. Never creates or rewrites the path.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CorpusHealth {
    pub exists: bool,
    pub bytes: u64,
    pub records: usize,
    pub torn_tail: bool,
    pub corrupt_line: Option<usize>,
}

/// Appends corpus records to `<dir>/vision-corpus.jsonl`.
#[derive(Debug, Clone)]
pub struct VisionCorpus {
    path: PathBuf,
    selector: Option<SelectorScope>,
}

impl VisionCorpus {
    pub fn new(dir: &Path) -> std::io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        set_private_dir_permissions(dir)?;
        Ok(Self {
            path: dir.join("vision-corpus.jsonl"),
            selector: None,
        })
    }

    /// Select the image-free schema. Only a durable profile identity, when
    /// supplied, may group decisions across independent runtime instances.
    pub fn structural(mut self, profile: Option<&str>) -> Self {
        self.selector = Some(SelectorScope {
            run: digest("run", types::SessionId::new().0.as_bytes()),
            profile: profile
                .filter(|id| !id.is_empty())
                .map(|id| digest("profile", id.as_bytes())),
        });
        self
    }

    pub(crate) fn needs_image(&self) -> bool {
        self.selector.is_none()
    }

    pub fn record(&self, record: &CorpusRecord) {
        let value = match &self.selector {
            Some(scope) => Ok(scope.project(record)),
            None => sanitized_record(record),
        };
        let result = value
            .map_err(std::io::Error::from)
            .and_then(|record| CorpusLine::encode(&record))
            .and_then(|line| line.append(&self.path));
        if let Err(error) = result {
            tracing::warn!(%error, path = %self.path.display(), "vision.corpus_write_failed");
        }
    }

    /// Probe corpus health without creating directories or rewriting the file.
    pub fn inspect(path: impl AsRef<Path>) -> std::io::Result<CorpusHealth> {
        let file = match std::fs::File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(CorpusHealth::default());
            }
            Err(error) => return Err(error),
        };
        let mut reader = BufReader::new(file);
        let mut health = CorpusHealth {
            exists: true,
            ..Default::default()
        };
        let mut line = Vec::new();
        let mut line_number = 1;
        let mut oversized = false;
        loop {
            let chunk = reader.fill_buf()?;
            if chunk.is_empty() {
                break;
            }
            health.bytes += chunk.len() as u64;
            health.torn_tail = !chunk.ends_with(b"\n");
            for part in chunk.split_inclusive(|&byte| byte == b'\n') {
                if health.corrupt_line.is_some() {
                    break;
                }
                oversized |= line.len() + part.len() > CorpusLine::LIMIT;
                if !oversized {
                    line.extend_from_slice(part);
                }
                if part.ends_with(b"\n") {
                    // Validate without deserializing the image or arbitrary JSON objects.
                    if oversized
                        || (line.len() > 1
                            && (!line.trim_ascii_start().starts_with(b"{")
                                || serde_json::from_slice::<serde::de::IgnoredAny>(&line).is_err()))
                    {
                        health.corrupt_line = Some(line_number);
                    } else if line.len() > 1 {
                        health.records += 1;
                    }
                    line_number += 1;
                    line.clear();
                    oversized = false;
                }
            }
            let consumed = chunk.len();
            reader.consume(consumed);
        }
        Ok(health)
    }
}

#[cfg(unix)]
fn set_private_dir_permissions(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
}

#[cfg(not(unix))]
fn set_private_dir_permissions(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

#[derive(Debug, Clone)]
struct SelectorScope {
    run: String,
    profile: Option<String>,
}

fn digest(domain: &str, value: &[u8]) -> String {
    hex::encode(
        Sha256::new()
            .chain_update(domain)
            .chain_update([0])
            .chain_update(value)
            .finalize(),
    )
}

fn known<'a>(value: &str, vocabulary: &[&'a str]) -> &'a str {
    vocabulary
        .iter()
        .copied()
        .find(|label| label.eq_ignore_ascii_case(value.trim()))
        .unwrap_or("[redacted]")
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SelectorLabels {
    common: Vec<String>,
    link: Vec<String>,
    button: Vec<String>,
    purpose: Vec<String>,
}

impl SelectorLabels {
    fn load() -> Self {
        let labels: Self = serde_json::from_str(include_str!(
            "../../../scripts/vision-mlx/selector_labels.json"
        ))
        .expect("invalid embedded selector vocabulary");
        let mut seen = std::collections::HashSet::new();
        for label in labels
            .common
            .iter()
            .chain(&labels.link)
            .chain(&labels.button)
            .chain(&labels.purpose)
        {
            assert!(
                !label.is_empty()
                    && label.len() <= 64
                    && label.trim() == label
                    && label
                        .bytes()
                        .all(|b| b.is_ascii_alphabetic() || matches!(b, b' ' | b'&'))
                    && seen.insert(label.to_ascii_lowercase()),
                "invalid or repeated selector phrase"
            );
        }
        labels
    }
}

const SELECTOR_ROLES: &[&str] = &[
    "button",
    "link",
    "textbox",
    "combobox",
    "checkbox",
    "radio",
    "option",
    "tab",
    "menuitem",
    "searchbox",
    "switch",
    "spinbutton",
];

/// Canonical label written to structural captures. A missing role denotes a
/// task description. New navigation phrases are limited to their declared use.
/// Match whole phrases only. Never echo a suffix or assemble arbitrary text.
pub fn selector_label(value: &str, role: Option<&str>) -> &'static str {
    static LABELS: std::sync::OnceLock<SelectorLabels> = std::sync::OnceLock::new();
    let labels = LABELS.get_or_init(SelectorLabels::load);
    let scoped = match role {
        None => labels.purpose.as_slice(),
        Some("link") => labels.link.as_slice(),
        Some("button") => labels.button.as_slice(),
        Some(role) if SELECTOR_ROLES.contains(&role) => &[],
        Some(_) => return "[redacted]",
    };
    let phrase = value.trim();
    labels
        .common
        .iter()
        .chain(scoped)
        .find(|label| label.eq_ignore_ascii_case(phrase))
        .map(String::as_str)
        .unwrap_or("[redacted]")
}

impl SelectorScope {
    fn project(&self, record: &CorpusRecord) -> Value {
        let candidates: Vec<_> = record
            .context_candidates
            .iter()
            .map(|c| {
                let role = known(&c.role, SELECTOR_ROLES);
                json!({"role":role, "name":selector_label(&c.name, Some(role))})
            })
            .collect();
        let intent = if types::candidate_action_kinds_for_intent(&record.intent_kind).is_some() {
            &record.intent_kind
        } else {
            "other"
        };
        let target = record.target_index.filter(|i| *i < candidates.len());
        let mut value = json!({
            "corpusSchema": "selector/1",
            "privacyVersion": 1,
            "runId": self.run,
            "timestamp": types::WireTimestamp::now().rfc3339_millis(),
            "purpose": selector_label(&record.purpose, None),
            "intentKind": intent,
            "stuck": known(&record.stuck, &["targetMissing", "targetAmbiguous", "obstructionSuspected", "verifyNoDomSignal", "challengePresent"]),
            "contextCandidates": candidates,
            "modelResponse": {
                "confidence": record.model_response.confidence,
                "action": sanitize_corpus_action(&record.model_response.action, target.map(|index| index as u64)),
            },
            "success": record.success,
            "journey": "production",
            "step": intent,
            "outcomeStage": known(&record.outcome_stage, &["visionFallback", "visionActFailed", "visionVerifyFailed", "visionRejectionFloor", "visionPointAmbiguous", "visionTargetAmbiguous"]),
        });
        if let Some(index) = target {
            value["targetIndex"] = Value::from(index);
        }
        if let Some(profile) = &self.profile {
            value["profileId"] = Value::String(profile.clone());
        }
        if let Some(url) = record
            .context_url
            .as_deref()
            .and_then(|value| url::Url::parse(value).ok())
            .filter(|url| matches!(url.scheme(), "http" | "https"))
        {
            value["siteId"] = Value::String(digest(
                "origin",
                url.origin().ascii_serialization().as_bytes(),
            ));
        }
        value
    }
}

fn sanitized_record(record: &CorpusRecord) -> Result<Value, serde_json::Error> {
    let mut value = serde_json::to_value(record)?;
    let Some(object) = value.as_object_mut() else {
        return Ok(value);
    };
    object.insert("privacyVersion".into(), Value::from(1));
    object.remove("errorMessage");
    sanitize_optional_url(object, "contextUrl");
    sanitize_text_field(object, "purpose");
    sanitize_text_field(object, "stuck");
    sanitize_text_field(object, "journey");
    sanitize_text_field(object, "step");
    sanitize_text_field(object, "outcomeStage");
    sanitize_named_rows(object.get_mut("contextCandidates"));
    sanitize_named_row(object.get_mut("resolvedElement"));

    let target_index = object.get("targetIndex").and_then(Value::as_u64);
    if let Some(response) = object
        .get_mut("modelResponse")
        .and_then(Value::as_object_mut)
    {
        let action = response.remove("action").unwrap_or(Value::Null);
        response.insert(
            "action".into(),
            sanitize_corpus_action(&action, target_index),
        );
    }
    Ok(value)
}

fn sanitize_optional_url(object: &mut Map<String, Value>, field: &str) {
    let replacement = object
        .get(field)
        .and_then(Value::as_str)
        .and_then(sanitize_corpus_url)
        .map(Value::String);
    match replacement {
        Some(value) => {
            object.insert(field.to_owned(), value);
        }
        None => {
            object.remove(field);
        }
    }
}

fn sanitize_text_field(object: &mut Map<String, Value>, field: &str) {
    if let Some(value) = object.get_mut(field) {
        if let Some(text) = value.as_str() {
            *value = Value::String(sanitize_corpus_label(text));
        }
    }
}

fn sanitize_named_rows(value: Option<&mut Value>) {
    if let Some(rows) = value.and_then(Value::as_array_mut) {
        for row in rows {
            sanitize_named_row(Some(row));
        }
    }
}

fn sanitize_named_row(value: Option<&mut Value>) {
    if let Some(row) = value.and_then(Value::as_object_mut) {
        sanitize_text_field(row, "role");
        sanitize_text_field(row, "name");
    }
}

pub fn sanitize_corpus_action(action: &Value, target_index: Option<u64>) -> Value {
    let kind = action
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("abstain");
    let index = target_index.or_else(|| action.get("index").and_then(Value::as_u64));
    match (kind, index) {
        ("typeText" | "typeIntoCandidate" | "type_into_candidate", Some(index)) => {
            serde_json::json!({"kind": "typeIntoCandidate", "index": index})
        }
        ("extractValue" | "extractFromCandidate" | "extract_from_candidate", Some(index)) => {
            serde_json::json!({"kind": "extractFromCandidate", "index": index})
        }
        ("click" | "clickCandidate" | "click_candidate", Some(index)) => {
            serde_json::json!({"kind": "clickCandidate", "index": index})
        }
        ("challengeSolved", _) => serde_json::json!({"kind": "challengeSolved"}),
        ("noChallengeDetected", _) => serde_json::json!({"kind": "noChallengeDetected"}),
        ("challengeDetected", _) => serde_json::json!({"kind": "challengeDetected"}),
        _ => serde_json::json!({"kind": "abstain"}),
    }
}

/// Retains stable site and route identity while removing all URL-carried secrets.
pub fn sanitize_corpus_url(raw: &str) -> Option<String> {
    let mut url = url::Url::parse(raw).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    url.set_username("").ok()?;
    url.set_password(None).ok()?;
    url.set_query(None);
    url.set_fragment(None);
    let segments = url
        .path_segments()
        .map(|segments| {
            let mut previous_sensitive = false;
            segments
                .map(|segment| {
                    let redact = previous_sensitive || dynamic_path_segment(segment);
                    previous_sensitive = sensitive_path_key(segment);
                    if redact {
                        ":id".to_owned()
                    } else {
                        segment.to_owned()
                    }
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    if let Ok(mut path) = url.path_segments_mut() {
        path.clear();
        path.extend(segments);
    }
    let mut output = url.to_string();
    if output.ends_with('/') && url.path() != "/" {
        output.pop();
    }
    Some(output)
}

fn sensitive_path_key(segment: &str) -> bool {
    matches!(
        segment.to_ascii_lowercase().as_str(),
        "auth"
            | "code"
            | "credential"
            | "invite"
            | "key"
            | "magic"
            | "password"
            | "reset"
            | "secret"
            | "session"
            | "token"
    )
}

fn dynamic_path_segment(segment: &str) -> bool {
    let compact = segment
        .bytes()
        .filter(|byte| byte.is_ascii_alphanumeric())
        .count();
    let uuid_shape = segment.len() == 36
        && [8, 13, 18, 23]
            .into_iter()
            .all(|index| segment.as_bytes().get(index) == Some(&b'-'));
    uuid_shape
        || (segment.len() >= 24
            && compact * 10 >= segment.len() * 8
            && segment.bytes().any(|byte| byte.is_ascii_digit())
            && segment.bytes().any(|byte| byte.is_ascii_alphabetic()))
}

pub fn sanitize_corpus_label(raw: &str) -> String {
    let text = raw
        .trim()
        .chars()
        .filter(|ch| !ch.is_control())
        .take(512)
        .collect::<String>();
    if has_credential_marker(&text) {
        return "[redacted]".into();
    }
    text.split_whitespace()
        .map(|token| {
            let inspected = token.trim_matches(|ch: char| {
                !ch.is_ascii_alphanumeric() && !matches!(ch, '@' | '.' | '_' | '-')
            });
            let email_value = inspected.contains('@')
                && inspected
                    .rsplit_once('@')
                    .is_some_and(|(_, domain)| domain.contains('.'));
            let high_entropy = inspected.len() >= 24
                && inspected
                    .bytes()
                    .filter(|byte| byte.is_ascii_alphanumeric())
                    .count()
                    * 10
                    >= inspected.len() * 8
                && inspected.bytes().any(|byte| byte.is_ascii_digit())
                && inspected.bytes().any(|byte| byte.is_ascii_alphabetic());
            if email_value || high_entropy {
                "[redacted]"
            } else {
                token
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Model ids are operator configuration, not page data: kept verbatim so
/// rows stay attributable; a filesystem path keeps only its last component.
pub fn sanitize_corpus_model(raw: &str) -> String {
    let text = raw
        .trim()
        .chars()
        .filter(|ch| !ch.is_control())
        .take(256)
        .collect::<String>();
    if has_credential_marker(&text) {
        return "[redacted]".into();
    }
    let path_like = text.starts_with(['/', '~', '.']) || text.contains('\\');
    if !path_like {
        return text;
    }
    text.rsplit(['/', '\\'])
        .find(|component| !component.is_empty())
        .unwrap_or_default()
        .to_owned()
}

fn has_credential_marker(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    ["bearer ", "basic ", "sk-", "ghp_", "github_pat_", "akia"]
        .into_iter()
        .any(|marker| lower.contains(marker))
}

/// Whether two controls have the same visible selector label. Sharing a
/// label does not establish that the controls perform the same action.
pub fn same_selector_label(
    (role, name): (&str, &str),
    (other_role, other_name): (&str, &str),
) -> bool {
    let mut words = other_name.split_whitespace();
    role.eq_ignore_ascii_case(other_role)
        && name.split_whitespace().all(|word| {
            words.next().is_some_and(|other| {
                word.eq_ignore_ascii_case(other)
                    || (!(word.is_ascii() && other.is_ascii())
                        && word.to_lowercase() == other.to_lowercase())
            })
        })
        && words.next().is_none()
}

/// The text selector sees only role and name. A browser ordinal can expose
/// another occurrence even if the observation ends before that control.
pub fn selector_target_exclusion<'a>(
    role: &str,
    name: &str,
    observed: impl Iterator<Item = (&'a str, &'a str, bool)>,
) -> Option<&'static str> {
    if name.trim().is_empty() {
        return Some("visionTargetAmbiguous");
    }
    let mut seen = false;
    for (other_role, other_name, numbered) in observed {
        if same_selector_label((role, name), (other_role, other_name)) {
            if numbered || seen {
                return Some("visionTargetAmbiguous");
            }
            seen = true;
        }
    }
    None
}

/// Resolve a pre-action hit only when its role and name identify one prompt row.
/// Repeated names remain unknown, including case-only variants.
pub fn match_resolved(
    candidates: &[CorpusCandidate],
    resolved: &(String, String),
) -> Option<usize> {
    let (role, name) = resolved;
    if role.trim().is_empty() || name.trim().is_empty() {
        return None;
    }
    let name = name.to_lowercase();
    let mut matches = candidates
        .iter()
        .enumerate()
        .filter(|(_, c)| c.role.eq_ignore_ascii_case(role) && c.name.to_lowercase() == name);
    let (index, _) = matches.next()?;
    matches.next().is_none().then_some(index)
}

/// Serialize a vision action without runtime-owned text or extracted values.
pub fn raw_action(action: &VisionAction, target_index: Option<usize>) -> serde_json::Value {
    let index = target_index.and_then(|index| u64::try_from(index).ok());
    match action {
        VisionAction::Click { .. } => index.map_or_else(
            || serde_json::json!({"kind": "abstain"}),
            |index| serde_json::json!({"kind": "clickCandidate", "index": index}),
        ),
        VisionAction::TypeText { .. } => index.map_or_else(
            || serde_json::json!({"kind": "abstain"}),
            |index| serde_json::json!({"kind": "typeIntoCandidate", "index": index}),
        ),
        VisionAction::ExtractValue { .. } => index.map_or_else(
            || serde_json::json!({"kind": "abstain"}),
            |index| serde_json::json!({"kind": "extractFromCandidate", "index": index}),
        ),
        VisionAction::ClickCandidate { index } => {
            serde_json::json!({"kind": "clickCandidate", "index": index})
        }
        VisionAction::TypeIntoCandidate { index } => {
            serde_json::json!({"kind": "typeIntoCandidate", "index": index})
        }
        VisionAction::ExtractFromCandidate { index } => {
            serde_json::json!({"kind": "extractFromCandidate", "index": index})
        }
        VisionAction::ChallengeSolved => {
            serde_json::json!({"kind": "challengeSolved"})
        }
        VisionAction::ChallengeDetected {
            challenge_type,
            region,
            blocking,
        } => {
            serde_json::json!({
                "kind": "challengeDetected",
                "challengeType": serde_json::to_value(challenge_type).unwrap_or_default(),
                "region": region,
                "blocking": blocking,
            })
        }
        VisionAction::NoChallengeDetected => {
            serde_json::json!({"kind": "noChallengeDetected"})
        }
        // The message is page text; the corpus keeps only the classification.
        VisionAction::OutcomeRead { outcome, .. } => {
            serde_json::json!({
                "kind": "outcomeRead",
                "outcome": serde_json::to_value(outcome).unwrap_or_default(),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::VisionAction;

    fn candidate(role: &str, name: &str) -> CorpusCandidate {
        CorpusCandidate {
            role: role.into(),
            name: name.into(),
        }
    }

    #[test]
    fn model_ids_survive_and_paths_keep_their_last_component() {
        for id in [
            "mlx-community/Qwen3.5-27B-4bit",
            "mlx-community/Qwen2.5-7B-Instruct-4bit",
            "llava:7b",
            "gpt-4.1-mini",
        ] {
            assert_eq!(sanitize_corpus_model(id), id);
        }
        assert_eq!(
            sanitize_corpus_model("/Users/someone/adapters/bobby-vision-v1/"),
            "bobby-vision-v1"
        );
        assert_eq!(sanitize_corpus_model("~/models/local-ft"), "local-ft");
        assert_eq!(sanitize_corpus_model(r"C:\models\qwen-ft"), "qwen-ft");
        assert_eq!(sanitize_corpus_model("Bearer abc"), "[redacted]");
    }

    #[test]
    fn exact_name_match_with_role() {
        let candidates = vec![candidate("button", "Save"), candidate("link", "Save")];
        let resolved = ("button".into(), "Save".into());
        assert_eq!(match_resolved(&candidates, &resolved), Some(0));
    }

    #[test]
    fn case_insensitive_name_match() {
        let candidates = vec![candidate("button", "Create Customer")];
        let resolved = ("button".into(), "create customer".into());
        assert_eq!(match_resolved(&candidates, &resolved), Some(0));
    }

    #[test]
    fn empty_resolved_role_is_unknown() {
        let candidates = vec![candidate("combobox", "Plan")];
        let resolved = (String::new(), "Plan".into());
        assert_eq!(match_resolved(&candidates, &resolved), None);
    }

    #[test]
    fn empty_resolved_name_is_no_match() {
        let candidates = vec![candidate("button", "Save")];
        let resolved = ("button".into(), String::new());
        assert_eq!(match_resolved(&candidates, &resolved), None);
    }

    #[test]
    fn wrong_role_is_unknown() {
        let candidates = vec![candidate("button", "Save")];
        let resolved = ("link".into(), "Save".into());
        assert_eq!(match_resolved(&candidates, &resolved), None);
    }

    #[test]
    fn duplicate_role_and_name_are_unknown() {
        let candidates = vec![candidate("button", "Save"), candidate("button", "save")];
        let resolved = ("button".into(), "Save".into());
        assert_eq!(match_resolved(&candidates, &resolved), None);
    }

    #[test]
    fn no_match_returns_none() {
        let candidates = vec![candidate("button", "Save")];
        let resolved = ("button".into(), "Delete".into());
        assert_eq!(match_resolved(&candidates, &resolved), None);
    }

    #[test]
    fn inspect_counts_records_and_leaves_bytes_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vision-corpus.jsonl");
        std::fs::write(&path, "{\"ok\":true}\n{\"ok\":true}\n").unwrap();
        let before = std::fs::read(&path).unwrap();
        let health = VisionCorpus::inspect(&path).unwrap();
        assert_eq!(health.records, 2);
        assert!(!health.torn_tail);
        assert_eq!(health.corrupt_line, None);
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[test]
    fn selector_vocabulary_preserves_phrase_scope() {
        let labels = SelectorLabels::load();
        for phrase in &labels.common {
            assert_eq!(selector_label(phrase, Some("listbox")), "[redacted]");
            assert_eq!(selector_label(phrase, Some("option")), phrase);
        }
        for (scope, phrases) in [
            (Some("link"), labels.link),
            (Some("button"), labels.button),
            (None, labels.purpose),
        ] {
            assert!(!phrases.is_empty());
            for phrase in phrases {
                for role in [Some("link"), Some("button"), Some("textbox"), None] {
                    let expected = if role == scope {
                        phrase.as_str()
                    } else {
                        "[redacted]"
                    };
                    assert_eq!(selector_label(&phrase.to_ascii_lowercase(), role), expected);
                }
            }
        }
    }

    #[test]
    fn inspect_missing_corpus_is_empty_health() {
        let dir = tempfile::tempdir().unwrap();
        let health = VisionCorpus::inspect(dir.path().join("nope.jsonl")).unwrap();
        assert!(!health.exists);
        assert_eq!(health.bytes, 0);
    }

    #[test]
    fn corpus_url_drops_credentials_query_fragment_and_dynamic_ids() {
        assert_eq!(
            sanitize_corpus_url(
                "https://alice:secret@example.com/accounts/550e8400-e29b-41d4-a716-446655440000/edit?token=secret#recovery"
            ),
            Some("https://example.com/accounts/:id/edit".into())
        );
        assert_eq!(
            sanitize_corpus_url("https://example.com/reset/abc123"),
            Some("https://example.com/reset/:id".into())
        );
    }

    #[test]
    fn corpus_labels_redact_embedded_contact_and_credential_values() {
        assert_eq!(
            sanitize_corpus_label("Enter 'maya@atlas.example' in the email field"),
            "Enter [redacted] in the email field"
        );
        assert_eq!(
            sanitize_corpus_label("Use Bearer sk-live-secret"),
            "[redacted]"
        );
    }

    #[test]
    fn corpus_actions_never_serialize_runtime_payloads() {
        for action in [
            VisionAction::TypeText {
                text: "must-not-survive".into(),
            },
            VisionAction::ExtractValue {
                value: "must-not-survive".into(),
            },
        ] {
            let encoded = raw_action(&action, Some(2)).to_string();
            assert!(!encoded.contains("must-not-survive"));
            assert_eq!(encoded.parse::<serde_json::Value>().unwrap()["index"], 2);
        }
    }

    #[cfg(unix)]
    #[test]
    fn corpus_storage_is_owner_only() {
        use std::os::unix::fs::PermissionsExt as _;

        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("corpus");
        let corpus = VisionCorpus::new(&dir).unwrap();
        let record = CorpusRecord {
            image_b64: "c2FuaXRpemVk".into(),
            purpose: "Find password input".into(),
            intent_kind: "fill".into(),
            stuck: "targetMissing".into(),
            context_url: Some("https://example.com/login?token=secret".into()),
            context_candidates: vec![candidate("textbox", "Password")],
            target_index: Some(0),
            resolved_element: None,
            model_response: CorpusModelResponse {
                confidence: 1.0,
                action: serde_json::json!({"kind":"typeText","text":"secret"}),
            },
            success: true,
            journey: "production".into(),
            step: "fill".into(),
            outcome_stage: "visionFallback".into(),
            error_message: Some("Authorization: Bearer secret".into()),
        };
        corpus.record(&record);

        let dir_mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        let path = dir.join("vision-corpus.jsonl");
        let file_mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        let stored = std::fs::read_to_string(path).unwrap();
        assert_eq!(dir_mode, 0o700);
        assert_eq!(file_mode, 0o600);
        assert!(stored.contains("\"privacyVersion\":1"));
        assert!(stored.contains("https://example.com/login"));
        assert!(!stored.contains("secret"));
        assert!(!stored.contains("errorMessage"));
    }
}
