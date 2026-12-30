//! Command outcomes, evidence, and accessibility snapshot nodes.

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::{AttemptId, CommandId, PageId, SessionId, WorkflowId};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ControlActionEvidence {
    pub operation: crate::FormControlOperation,
    pub target: crate::FormControlTarget,
    pub state: crate::FormControlState,
    pub validity: crate::FormControlValidity,
    pub node_replaced: bool,
    /// Controls that appeared because of this action (conditional fields,
    /// e.g. a billing-cycle select revealed by a plan choice). Read this
    /// before re-snapshotting: the targets are passable to `control_action`
    /// verbatim.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub revealed_controls: Vec<crate::forms::RevealedControl>,
}

/// Semantic target for accessibility-based commands (role + accessible name).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AccessibilityTarget {
    pub role: String,
    pub accessible_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ordinal: Option<usize>,
    /// Frame hops from the main frame to the document holding this node;
    /// empty for main-frame nodes. Segments are the same role/name/ordinal
    /// shape `FormControlTarget.frame_path` resolves, so the target can be
    /// passed verbatim to `control_action`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub frame_path: Vec<crate::forms::SemanticTargetSegment>,
}

/// Where the retained page context says a described control is.
///
/// Must stay in `types`: the crate-boundary guard requires every wire-advertised
/// shape to be a `types::` one so the schema parity guard covers it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ContextAnswer {
    pub target: AccessibilityTarget,
    pub confidence: f32,
    /// Whether the answer was observed live this session (stamped with the
    /// page's generation) or remembered from a prior session's persisted
    /// context. Additive; absent means a live generation-0 answer.
    #[serde(default)]
    pub observed_at: ContextObservedAt,
    /// How the underlying record entered the graph. Absent for live answers
    /// (always direct observation).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<ContextAnswerSource>,
}

impl ContextAnswer {
    /// Retained and live context answers both originate from page observations.
    pub fn page_derived(&self) -> bool {
        true
    }
}

impl Default for ContextObservedAt {
    fn default() -> Self {
        Self::Generation { generation: 0 }
    }
}

/// Provenance of a [`ContextAnswer`]: live-observed under a page generation,
/// or remembered from the persisted per-profile context store.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum ContextObservedAt {
    Generation { generation: u64 },
    Persisted,
}

/// How a remembered control record entered the graph, or that a provider
/// picked the answer among the observed controls.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "kebab-case")]
pub enum ContextAnswerSource {
    Observed,
    VisionPromoted,
    /// Chosen by the vision provider's text tier from the observed controls'
    /// labels, without a screenshot.
    Semantic,
}

/// The remembered form structure around a located control (`context_neighbors`).
/// Structure only: roles, names, ordinals, and per-intent counters — never
/// values, page text, or timestamps finer than a day.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ContextNeighbors {
    pub answer: ContextAnswer,
    /// Key of the enclosing form within the remembered page.
    pub form: String,
    /// Pattern of the remembered page the form belongs to.
    pub page_pattern: String,
    pub controls: Vec<ContextNeighborControl>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ContextNeighborControl {
    pub role: String,
    pub accessible_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ordinal: Option<usize>,
    /// Per-intent-kind counters, keyed by intent kind.
    pub intents: std::collections::BTreeMap<String, ContextNeighborStats>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ContextNeighborStats {
    pub success_count: u64,
    pub failure_count: u64,
    /// Days since the Unix epoch of the last verified success.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_verified_day: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<ContextAnswerSource>,
}

/// One remembered site's structure: page pattern → form key → controls.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ContextSiteView {
    pub site_key: String,
    pub pages: std::collections::BTreeMap<
        String,
        std::collections::BTreeMap<String, Vec<ContextNeighborControl>>,
    >,
}

/// Machine-readable reason returned when retained context has no answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub enum ContextMissReason {
    #[serde(rename = "notRemembered")]
    NotRemembered,
}

/// Repair step returned with a retained-context miss.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub enum ContextNextStep {
    #[serde(rename = "a11y_snapshot")]
    A11ySnapshot,
}

/// Response from `GET /v1/context/ask`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ContextAskResponse {
    pub answer: Option<ContextAnswer>,
    pub hit: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<ContextMissReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_step: Option<ContextNextStep>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ContextAskResponseWire {
    answer: Option<ContextAnswer>,
    hit: bool,
    #[serde(default)]
    reason: Option<ContextMissReason>,
    #[serde(default)]
    next_step: Option<ContextNextStep>,
    #[serde(default)]
    page_derived: Option<bool>,
}

impl<'de> Deserialize<'de> for ContextAskResponse {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = ContextAskResponseWire::deserialize(deserializer)?;
        if wire.page_derived == Some(false) {
            return Err(serde::de::Error::custom("pageDerived must be true"));
        }
        Ok(Self {
            answer: wire.answer,
            hit: wire.hit,
            reason: wire.reason,
            next_step: wire.next_step,
        })
    }
}

impl ContextAskResponse {
    /// The one shape every surface answers with: a miss is an answer that
    /// names why and the repair, not a bare `null`.
    pub fn from_answer(answer: Option<ContextAnswer>) -> Self {
        let hit = answer.is_some();
        Self {
            answer,
            hit,
            reason: (!hit).then_some(ContextMissReason::NotRemembered),
            next_step: (!hit).then_some(ContextNextStep::A11ySnapshot),
        }
    }

    pub fn page_derived(&self) -> bool {
        true
    }
}

/// Response from `GET /v1/context/neighbors`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ContextNeighborsResponse {
    pub neighbors: Option<ContextNeighbors>,
    pub hit: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<ContextMissReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_step: Option<ContextNextStep>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ContextNeighborsResponseWire {
    neighbors: Option<ContextNeighbors>,
    hit: bool,
    #[serde(default)]
    reason: Option<ContextMissReason>,
    #[serde(default)]
    next_step: Option<ContextNextStep>,
    #[serde(default)]
    page_derived: Option<bool>,
}

impl<'de> Deserialize<'de> for ContextNeighborsResponse {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = ContextNeighborsResponseWire::deserialize(deserializer)?;
        if wire.page_derived == Some(false) {
            return Err(serde::de::Error::custom("pageDerived must be true"));
        }
        Ok(Self {
            neighbors: wire.neighbors,
            hit: wire.hit,
            reason: wire.reason,
            next_step: wire.next_step,
        })
    }
}

impl ContextNeighborsResponse {
    /// Same contract as [`ContextAskResponse::from_answer`].
    pub fn from_neighbors(neighbors: Option<ContextNeighbors>) -> Self {
        let hit = neighbors.is_some();
        Self {
            neighbors,
            hit,
            reason: (!hit).then_some(ContextMissReason::NotRemembered),
            next_step: (!hit).then_some(ContextNextStep::A11ySnapshot),
        }
    }

    pub fn page_derived(&self) -> bool {
        true
    }
}

/// Response from `GET /v1/context/site/{key}`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ContextSiteResponse {
    pub site: Option<ContextSiteView>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ContextSiteResponseWire {
    site: Option<ContextSiteView>,
    #[serde(default)]
    page_derived: Option<bool>,
}

impl<'de> Deserialize<'de> for ContextSiteResponse {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = ContextSiteResponseWire::deserialize(deserializer)?;
        if wire.page_derived == Some(false) {
            return Err(serde::de::Error::custom("pageDerived must be true"));
        }
        Ok(Self { site: wire.site })
    }
}

impl ContextSiteResponse {
    pub fn page_derived(&self) -> bool {
        true
    }
}

/// One node in an `accessibilitySnapshot` result tree.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AccessibilityNode {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// Normalized native input type, used to distinguish file controls from buttons.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<AccessibilityTarget>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_only: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invalid: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub autocomplete: Option<String>,
    /// Link destination, when the engine reports one for this node. Lets an
    /// agent feed `download_url` (or navigate) without an HTML round-trip.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value_min: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value_max: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<AccessibilityNode>,
    /// Stable ref for this snapshot (`e12`). Callers may pass it as `target.snapshotRef`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_ref: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(
    tag = "status",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum CommandOutcome {
    Completed {
        command_id: CommandId,
        evidence: Vec<Evidence>,
    },
    RetryableFailure {
        command_id: CommandId,
        error: CommandError,
    },
    NeedsReconciliation {
        command_id: CommandId,
        error: CommandError,
        evidence: Vec<Evidence>,
    },
    PolicyDenied {
        command_id: CommandId,
        error: CommandError,
    },
    ResourceExhausted {
        command_id: CommandId,
        error: CommandError,
        retry_after_ms: u64,
    },
    Restarted {
        command_id: CommandId,
        prior_attempt_id: AttemptId,
        attempt_id: AttemptId,
        reason: String,
        #[serde(default)]
        evidence: Vec<Evidence>,
    },
    Failed {
        command_id: CommandId,
        error: CommandError,
        #[serde(default)]
        evidence: Vec<Evidence>,
    },
}

/// The session, workflow and page a screenshot was taken in, the page's
/// address and when it was taken.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ScreenshotOrigin {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<SessionId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_id: Option<WorkflowId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_id: Option<PageId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub captured_at: Option<crate::WireTimestamp>,
}

/// Upper bound on [`Evidence::Wait`]'s `observed` value, in characters.
///
/// A verification value -- a matched label, a URL, a ready state -- not page
/// text. Truncation is on a character boundary; a byte index can land inside a
/// multi-byte codepoint and panic.
/// The most conditions one `all` wait condition may list.
pub const MAX_WAIT_CONDITIONS: usize = 16;
pub const MAX_WAIT_OBSERVED_CHARS: usize = 512;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub enum SubmitSettlementOutcome {
    Settled,
    ValidationRejected,
}

/// What the page showed after a landed submit, as the vision model read it.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub enum PageOutcome {
    /// A success or confirmation message.
    Confirmed,
    /// An error, rejection or validation message.
    Rejected,
    /// Neither.
    NoMessage,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum Evidence {
    ExecutionPath {
        path: ExecutionPath,
        reason: ExecutionReason,
        state_version: u64,
        elapsed_ms: u64,
        bytes: Option<u64>,
        sha256: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        final_url: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        content_type: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<u16>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        redirect_chain: Vec<String>,
    },
    Navigation {
        url: String,
        title: String,
    },
    Inspection {
        selector: Option<String>,
        url: String,
        title: String,
        text: String,
        html: Option<String>,
        /// `text` was cut at the page-text bound; present only when true.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        truncated: bool,
    },
    /// Result of a boundary submit that used `networkQuiet` or no expected
    /// state as its postcondition. This classifies the settled page without
    /// requiring the caller to predict confirmation copy or risk a second submit.
    SubmitSettlement {
        outcome: SubmitSettlementOutcome,
    },
    NetworkActivity {
        requests: Vec<NetworkRequestSummary>,
    },
    Element {
        selector: String,
        text: Option<String>,
    },
    Upload {
        selector: String,
        paths: Vec<String>,
        /// The SHA-256 of each uploaded file's content, in `paths` order.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        sha256: Vec<String>,
    },
    Page {
        page_id: PageId,
        url: String,
        title: String,
    },
    /// Retained page-context generation after command bookkeeping.
    PageGeneration {
        page_id: PageId,
        generation: u64,
    },
    Pages {
        pages: Vec<PageEvidence>,
    },
    Popup {
        opener_page_id: PageId,
        page_id: PageId,
        url: String,
        title: String,
    },
    /// A popup closed during creation, or a handle's popup has since closed.
    /// The opener remains the handle's target. A subsequent read-only retry
    /// can carry this evidence on completion. A subsequent mutation that hits a
    /// closed popup carries it on failure.
    PopupClosed {
        popup_page_id: PageId,
        opener_page_id: PageId,
    },
    Download {
        filename: String,
        path: String,
        bytes: u64,
        sha256: String,
        /// The exact caller-supplied destination after it passed the configured
        /// downloads-root policy. Absolute input is echoed as absolute; relative
        /// input remains relative. The runtime never discovers or exposes a path
        /// the caller did not already provide.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        saved_to: Option<String>,
    },
    Configuration {
        name: String,
        value: String,
    },
    Resolution {
        target: Box<crate::TargetSpec>,
        fingerprint: Box<TargetFingerprint>,
        candidates: Vec<CandidateEvidence>,
        best_match_authorized: bool,
    },
    Wait {
        condition: crate::WaitCondition,
        elapsed_ms: u64,
        observations: u64,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        excluded_classes: Vec<String>,
        /// What the satisfying poll actually read: the element text or value,
        /// the URL, or the document ready state, depending on the condition.
        ///
        /// Bounded by [`MAX_WAIT_OBSERVED_CHARS`]: a verification value, never
        /// a page-text dump.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        observed: Option<String>,
    },
    Screenshot {
        artifact_id: String,
        media_type: String,
        width: u32,
        height: u32,
        bytes: u64,
        sha256: String,
        #[serde(flatten)]
        origin: ScreenshotOrigin,
    },
    BrowserExecution {
        engine: String,
        browser_version: String,
        profile_id: String,
        interaction_path: String,
    },
    JavaScriptResult {
        value: serde_json::Value,
        truncated: bool,
    },
    AccessibilitySnapshot {
        page_id: PageId,
        nodes: Vec<AccessibilityNode>,
        truncated: bool,
    },
    FormSnapshot {
        snapshot: crate::FormSnapshot,
    },
    FormValidation {
        issues: Vec<crate::FormValidationIssue>,
    },
    /// The one-time-code step the page is showing: where the code goes, how
    /// long it is when the page says, and the page's own words about where it
    /// was sent. Page-derived.
    CodeEntry {
        fields: Vec<crate::FormControlTarget>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code_length: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        destination_hint: Option<String>,
    },
    ControlAction {
        action: ControlActionEvidence,
    },
    KeyPress {
        key: crate::Key,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        modifiers: Vec<crate::ClickModifier>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        focused: Option<FocusedControl>,
    },
    StructuredExtraction {
        page_id: PageId,
        value: serde_json::Value,
        truncated: bool,
    },
    /// A challenge classification from `detectChallenge`: `Some` is a
    /// detected challenge, `None` is a provably clean page. `confidence` is
    /// the model's confidence in its answer either way — a caller gating a
    /// solve spend on a clean answer needs it. `prior_kind` records the site
    /// prior that enriched the prompt when one existed — transparency, never
    /// a blended answer.
    ChallengeDetection {
        confidence: f32,
        detection: Option<crate::challenges::ChallengeDetection>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prior_kind: Option<String>,
    },
    /// The vision model's reading of the page after a landed submit.
    /// `message` is page-derived text the model quoted.
    OutcomeReading {
        outcome: PageOutcome,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
        confidence: f32,
    },
    CookieState {
        page_id: Option<PageId>,
        cookies: Vec<crate::CookieRecord>,
    },
    PdfArtifact {
        artifact_id: String,
        media_type: String,
        bytes: u64,
        sha256: String,
    },
    Dialog {
        dialog_type: String,
        message: String,
        action: String,
    },
    Emulation {
        viewport: Option<crate::ViewportSize>,
        geolocation: Option<crate::GeolocationCoordinates>,
    },
    HarArtifact {
        artifact_id: String,
        media_type: String,
        bytes: u64,
        sha256: String,
        entries: u32,
    },
    /// Console errors, uncaught exceptions and failed or error-status requests
    /// the page produced, deduplicated with occurrence counts. Page-derived.
    PageHealth {
        entries: Vec<PageHealthEntry>,
        /// Distinct entries evicted once the per-page record was full.
        #[serde(default, skip_serializing_if = "is_zero")]
        dropped: u32,
    },
    IntentExecution {
        record: ExecutionRecord,
    },
    /// Input timing the runtime synthesized rather than observed, emitted when
    /// the session opted into `executionPolicy.humanize`. Lets `intent-engine`
    /// verify an effect against the timing actually issued. Carries no typed
    /// text: action counts and durations only.
    Humanization {
        engine: String,
        actions: u32,
        synthesized_ms: u64,
    },
    /// Result of resolving one named field of an `ExtractIntent`, emitted once
    /// per field in field order. `value: None` means unresolved, with the
    /// reason in `errorCode`; the rest of the extraction still runs.
    Extraction {
        field: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value: Option<String>,
        resolution_path: IntentResolutionPath,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error_code: Option<ErrorCode>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub enum IntentResolutionPath {
    Deterministic,
    VisionFallback,
    /// Resolved from a cached proactive vision proposal.
    VisionPrefill,
    /// Resolved from a label a verified vision answer stored on an earlier
    /// visit, without a vision call.
    Context,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ExecutionRecord {
    pub intent_kind: String,
    pub purpose: Option<String>,
    pub resolution_path: IntentResolutionPath,
    pub plan_summary: String,
    pub candidates: Vec<CandidateEvidence>,
    pub wait_elapsed_ms: Option<u64>,
    pub verification: String,
    pub artifact_ids: Vec<String>,
    pub vision_proposal_sha256: Option<String>,
}

impl Evidence {
    pub fn page_derived(&self) -> bool {
        matches!(
            self,
            Self::Inspection { .. }
                | Self::AccessibilitySnapshot { .. }
                | Self::FormSnapshot { .. }
                | Self::CodeEntry { .. }
                | Self::KeyPress { .. }
                | Self::StructuredExtraction { .. }
                | Self::OutcomeReading { .. }
                | Self::NetworkActivity { .. }
        )
    }

    pub fn journal_safe(&self) -> Self {
        fn safe_url(value: &str) -> String {
            let Ok(mut url) = url::Url::parse(value) else {
                return "[redacted-invalid-url]".into();
            };
            let _ = url.set_username("");
            let _ = url.set_password(None);
            url.set_query(None);
            url.set_fragment(None);
            url.to_string()
        }
        let mut safe = self.clone();
        match &mut safe {
            Self::ExecutionPath {
                final_url,
                redirect_chain,
                ..
            } => {
                if let Some(url) = final_url {
                    *url = safe_url(url);
                }
                for url in redirect_chain {
                    *url = safe_url(url);
                }
            }
            Self::Navigation { url, .. }
            | Self::Inspection { url, .. }
            | Self::Page { url, .. }
            | Self::Popup { url, .. } => *url = safe_url(url),
            Self::Pages { pages } => {
                for page in pages {
                    page.url = safe_url(&page.url);
                }
            }
            Self::Upload { paths, .. } => {
                for (index, path) in paths.iter_mut().enumerate() {
                    *path = format!("upload://evidence/{index}");
                }
            }
            Self::Download {
                path,
                sha256,
                saved_to,
                ..
            } => {
                *path = format!("artifact://sha256/{sha256}");
                *saved_to = None;
            }
            Self::PageHealth { entries, .. } => {
                for entry in entries {
                    entry.message = "redacted durable diagnostic".into();
                    entry.source = None;
                }
            }
            Self::NetworkActivity { requests } => {
                for request in requests {
                    request.url = None;
                }
            }
            Self::PopupClosed { .. } => {}
            Self::BrowserExecution { .. } => {}
            Self::IntentExecution { .. } => {}
            Self::Extraction { .. } => {}
            _ => {}
        }
        safe
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct NetworkRequestSummary {
    pub method: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    pub pending: bool,
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

/// What kind of page problem a [`PageHealthEntry`] records.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub enum PageHealthKind {
    ConsoleError,
    Exception,
    RequestFailed,
    HttpError,
}

/// One distinct page problem and how many times it occurred.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct PageHealthEntry {
    pub kind: PageHealthKind,
    /// Page-derived text, at most 300 characters.
    pub message: String,
    /// Script location or request URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    pub count: u32,
}

/// Add provenance only to page-derived evidence in a serialized outcome.
/// This keeps public Rust enum variants source-compatible while extending the
/// HTTP and MCP JSON representations.
pub fn annotate_page_derived_evidence(outcome: &mut serde_json::Value) {
    let Some(evidence) = outcome
        .get_mut("evidence")
        .and_then(serde_json::Value::as_array_mut)
    else {
        return;
    };
    for item in evidence {
        if matches!(
            item.get("kind").and_then(serde_json::Value::as_str),
            Some(
                "inspection"
                    | "accessibilitySnapshot"
                    | "formSnapshot"
                    | "keyPress"
                    | "structuredExtraction"
                    | "outcomeReading"
                    | "pageHealth"
                    | "networkActivity"
            )
        ) {
            item["pageDerived"] = serde_json::Value::Bool(true);
        }
    }
}

/// What a command's recorded evidence establishes. This never proves a site's
/// business result beyond the caller's explicit wait condition. Optional MCP
/// follow-up observations do not change this status or authorize another action.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub enum VerificationStatus {
    NotCompleted,
    NotReported,
    ConditionObserved,
    Settled,
    ValidationRejected,
}

impl CommandOutcome {
    /// Classify typed evidence without interpreting diagnostic text. A settled
    /// submit means the page settled, not that the server accepted the request.
    pub fn verification_status(&self) -> VerificationStatus {
        let Self::Completed { evidence, .. } = self else {
            return VerificationStatus::NotCompleted;
        };
        if evidence.iter().any(|item| {
            matches!(
                item,
                Evidence::SubmitSettlement {
                    outcome: SubmitSettlementOutcome::ValidationRejected
                }
            )
        }) {
            VerificationStatus::ValidationRejected
        } else if evidence.iter().any(|item| {
            matches!(
                item,
                Evidence::SubmitSettlement {
                    outcome: SubmitSettlementOutcome::Settled
                }
            )
        }) {
            VerificationStatus::Settled
        } else if evidence
            .iter()
            .any(|item| matches!(item, Evidence::Wait { .. }))
        {
            VerificationStatus::ConditionObserved
        } else {
            VerificationStatus::NotReported
        }
    }

    pub fn journal_safe(&self) -> Self {
        let mut safe = self.clone();
        match &mut safe {
            Self::Completed { evidence, .. }
            | Self::NeedsReconciliation { evidence, .. }
            | Self::Restarted { evidence, .. }
            | Self::Failed { evidence, .. } => {
                *evidence = evidence.iter().map(Evidence::journal_safe).collect();
            }
            _ => {}
        }
        match &mut safe {
            Self::RetryableFailure { error, .. }
            | Self::NeedsReconciliation { error, .. }
            | Self::PolicyDenied { error, .. }
            | Self::ResourceExhausted { error, .. }
            | Self::Failed { error, .. } => error.message = "redacted durable diagnostic".into(),
            _ => {}
        }
        safe
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
/// Which strategy served a command: the direct-HTTP reader, or the live
/// browser. The browser variants name the *strategy*, never an engine — a
/// Firefox-companion run reports `browser`, and reporting `chromium` there
/// contradicted the `browserExecution` evidence sitting beside it. The old
/// wire names still deserialize so recorded journals keep replaying.
pub enum ExecutionPath {
    DirectHttp,
    #[serde(alias = "chromium")]
    Browser,
    // Historical evidence can still be returned by command recovery.
    #[serde(alias = "chromiumFallback")]
    BrowserFallback,
}

// Preserve the historical reasons when replaying stored outcomes and checkpoints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub enum ExecutionReason {
    EligibleStaticDocument,
    EligibleExplicitDownload,
    IneligibleCommand,
    SemanticTargetRequired,
    JavascriptRequired,
    UnsupportedContentType,
    StateConflict,
    PolicyRequired,
    /// The page has mutated since load (a non-read-only command ran against
    /// it), so a whole-page read must come from the live DOM, not a refetch.
    PageMutated,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct CandidateEvidence {
    pub role: Option<String>,
    pub name: Option<String>,
    /// Zero-based index among candidates with the same role and name, when
    /// several share them; with `role` and `name` it targets this candidate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ordinal: Option<usize>,
    pub score: i32,
    pub reasons: Vec<String>,
}

/// The control holding focus, named the way target resolution names it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct FocusedControl {
    pub tag: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct TargetFingerprint {
    pub page_id: PageId,
    pub frame: Option<String>,
    pub role: Option<String>,
    pub name: Option<String>,
    pub stable_attributes: std::collections::BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct PageEvidence {
    pub page_id: PageId,
    pub url: String,
    pub title: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct CommandError {
    pub code: ErrorCode,
    pub message: String,
    pub layer: ErrorLayer,
    pub retryable: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub enum ErrorCode {
    InvalidRequest,
    NotFound,
    DeadlineExceeded,
    BrowserLaunchFailed,
    BrowserCommandFailed,
    VerificationFailed,
    JournalFailed,
    ResourceExhausted,
    PolicyDenied,
    Internal,
    TargetNotFound,
    TargetAmbiguous,
    FrameNotFound,
    ShadowRootUnavailable,
    TargetDetached,
    TargetObscured,
    TargetOutOfBounds,
    WaitConditionTimedOut,
    ScreenshotCaptureFailed,
    NetworkPolicyDenied,
    HttpResponseTooLarge,
    HttpTransferFailed,
    HttpStateConflict,
    HttpEquivalenceUnproven,
    IntentCompileFailed,
    IntentActionMismatch,
    ObstructionSuspected,
    VisionAssistDenied,
    VisionAssistFailed,
    // `submitAndVerify`'s expected state already held before the submit ran,
    // so a post-act pass would prove nothing (static-copy matcher).
    ExpectedStatePreSatisfied,
    // A Boundary submit already completed within this workflow; running
    // another would double-apply the effect unless the caller explicitly
    // acknowledges the prior one (`reSubmit`).
    BoundaryAlreadyExecuted,
    // A submit did not reach its expected state because the page now asks for
    // a one-time code. Not a failure of the submit: the code is the next step.
    VerificationCodeRequired,
    // A submit did not reach its expected state because the page asks to
    // confirm an email address through a link it sent.
    VerificationLinkRequired,
    // A submit missed its expected state while the page reads as a
    // confirmation: the effect likely landed somewhere the caller did not expect.
    ConfirmedOutsideExpectedState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub enum ErrorLayer {
    Interface,
    Broker,
    Workflow,
    Page,
    Driver,
    Browser,
    Network,
    Site,
    Journal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub enum CommandPhase {
    Accepted,
    Prepared,
    Executing,
    ResultPrepared,
    Verifying,
    Recovering,
    Completed,
    Failed,
}

#[derive(Debug, Error, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub enum RuntimeError {
    #[error("not found: {0}")]
    NotFound(String),
    #[error("invalid request: {0}")]
    InvalidRequest(String),
    /// The configured browser engine could not be reached or started. An
    /// environment fault, not a bad call: the caller's arguments were fine and
    /// resubmitting them unchanged is the right move once the engine is up.
    #[error("{0}")]
    EngineUnreachable(String),
    /// A browser command failed. The worker's error keeps its code and
    /// whether resubmitting the same call can succeed.
    #[error("browser command failed: {}", .0.message)]
    Command(CommandError),
    #[error("internal error: {0}")]
    Internal(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_health_journal_keeps_counts_without_page_diagnostics() {
        let live = Evidence::PageHealth {
            entries: vec![PageHealthEntry {
                kind: PageHealthKind::ConsoleError,
                message: "synthetic message".into(),
                source: Some("https://example.test/synthetic-path".into()),
                count: 2,
            }],
            dropped: 1,
        };
        let safe = serde_json::to_value(live.journal_safe()).unwrap();
        let live = serde_json::to_value(live).unwrap();
        assert_eq!(live["entries"][0]["message"], "synthetic message");
        assert_eq!(safe["entries"][0]["kind"], "consoleError");
        assert_eq!(safe["entries"][0]["count"], 2);
        assert_eq!(safe["dropped"], 1);
        assert!(!safe.to_string().contains("synthetic"));
    }
}
