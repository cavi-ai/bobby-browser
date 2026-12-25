//! Holds a session's page structure so the driving agent does not have to.
//! A caller asks "where is the control described as X" and gets a bound target
//! plus a confidence score instead of a full accessibility snapshot.
//!
//! A stale graph does not fail loudly, it answers confidently and wrongly.
//! Three things contain that:
//!
//! 1. [`ContextGraph`] tracks a generation per page. An observation is stamped
//!    with the generation it was taken under, and an answer drawn from an older
//!    generation is not returned.
//! 2. Every navigation and every non-replayable command bumps the generation,
//!    so the default on any state change is to forget.
//! 3. A node answer is a proposal; `intent-engine` verification stays the
//!    authority on whether the action happened.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use intent_engine::{CachedProposal, CachedProposalAction, ProposalGeneration, ProposalLookup};

use crate::perception::{NamedControl, TextBox};
use types::{
    AccessibilityNode, AccessibilityTarget, CommandId, ContextAnswer, PageId, PrimitiveCommand,
    RuntimeCommand,
};

/// Answers scoring below this are discarded, not returned with a low score.
/// Kept equal to the vision confidence floor: same decision, one threshold.
pub const CONTEXT_CONFIDENCE_FLOOR: f32 = 0.75;

/// The most pages the graph retains at once.
///
/// Pages are normally evicted on close or session delete. This bound covers
/// what those miss (a worker killed mid-session, a client that never closes),
/// which would otherwise leak page text for the life of the process.
pub const MAX_RETAINED_PAGES: usize = 256;

/// Command ids retained per page. Bounded because this grows with workflow
/// length, not with anything self-limiting.
pub const MAX_RETAINED_COMMANDS: usize = 64;

/// Vision proposals retained per page. One lazy batch per form is the
/// expected working set; the cap keeps a pathological form from growing the
/// entry without bound.
pub const MAX_RETAINED_PROPOSALS: usize = intent_engine::MAX_CACHED_PROPOSALS;

/// Observed controls offered for one semantic answer: the vision prompt's
/// window size.
pub const SEMANTIC_WINDOW: usize = 5;

/// A vision-proposed click target for a field purpose, cached under the
/// page's generation discipline. Structurally incapable of carrying a typed
/// value: only coordinate actions are cacheable — a `TypeText` or
/// `ExtractValue` proposal holds what the user typed and is never cached.
#[derive(Debug, Clone, PartialEq)]
pub struct CandidateProposal {
    /// Normalized purpose (trimmed, lowercased) the proposal answers.
    pub purpose_key: String,
    pub action: CachedProposalAction,
    pub confidence: f32,
    pub source: ProposalSource,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProposalSource {
    Vision,
}

/// Page structure retained for a session, keyed by page.
#[derive(Default)]
pub struct ContextGraph {
    pages: Mutex<HashMap<PageId, PageContext>>,
    /// Monotonic recording counter used to pick an eviction victim. Not a
    /// timestamp: same-tick recordings tie and the clock can move backwards.
    sequence: std::sync::atomic::AtomicU64,
}

#[derive(Default)]
struct PageContext {
    /// Rotates on invalidation; a new entry has a distinct identity even if
    /// its numeric generation matches a previously forgotten entry.
    proposal_generation: ProposalGeneration,
    /// Bumped on every navigation and every non-replayable command.
    generation: u64,
    /// The generation `nodes` was observed under.
    observed_at: u64,
    /// When this page was last recorded, for eviction ordering.
    recorded_seq: u64,
    /// Command ids whose evidence the runtime recorded against this page,
    /// newest last, capped at [`MAX_RETAINED_COMMANDS`].
    ///
    /// Ids only, never the evidence: the journal stays the single authority on
    /// what happened, and a copy here could disagree with it.
    commands: Vec<CommandId>,
    /// Kind names of those same commands, same order, same cap. Kinds are
    /// static strings ("fill", "click"), never values.
    command_kinds: Vec<&'static str>,
    nodes: Arc<Vec<AccessibilityNode>>,
    /// Vision proposals cached for this page, valid only while
    /// `proposals_at == generation`.
    proposals: Vec<CandidateProposal>,
    /// The generation `proposals` was recorded under.
    proposals_at: u64,
    /// Text read from a screenshot: the generation it was taken under, the
    /// screenshot's SHA-256 and the boxes.
    page_text: Option<(u64, [u8; 32], Arc<Vec<TextBox>>)>,
    /// Detected controls named by their text, for the same screenshot and generation rule.
    screen_controls: Option<(u64, [u8; 32], Arc<Vec<NamedControl>>)>,
}

impl ContextGraph {
    pub fn new() -> Self {
        Self::default()
    }

    /// Records an accessibility observation for `page`.
    pub fn record(&self, page: &PageId, nodes: Vec<AccessibilityNode>) {
        let seq = self
            .sequence
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut pages = self.lock();
        if !pages.contains_key(page) && pages.len() >= MAX_RETAINED_PAGES {
            // Evict the least-recently-recorded entry rather than refusing the
            // new page: refusing would leave every later page unanswerable.
            if let Some(stalest) = pages
                .iter()
                .min_by_key(|(_, context)| context.recorded_seq)
                .map(|(id, _)| id.clone())
            {
                pages.remove(&stalest);
            }
        }
        let entry = pages.entry(page.clone()).or_insert_with(|| PageContext {
            recorded_seq: seq,
            ..PageContext::default()
        });
        entry.observed_at = entry.generation;
        entry.recorded_seq = seq;
        entry.nodes = Arc::new(nodes);
    }

    /// Records that `command` produced evidence against `page`.
    ///
    /// Unlike [`Self::record`], this does not require the page to have been
    /// observed, and it survives invalidation: what happened on a page stays
    /// true after the page changes.
    pub fn record_command(&self, page: &PageId, command: CommandId, kind: &'static str) {
        let seq = self
            .sequence
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut pages = self.lock();
        if !pages.contains_key(page) && pages.len() >= MAX_RETAINED_PAGES {
            return;
        }
        let entry = pages.entry(page.clone()).or_insert_with(|| PageContext {
            recorded_seq: seq,
            ..PageContext::default()
        });
        if entry.commands.contains(&command) {
            return;
        }
        if entry.commands.len() >= MAX_RETAINED_COMMANDS {
            entry.commands.remove(0);
            entry.command_kinds.remove(0);
        }
        entry.commands.push(command);
        entry.command_kinds.push(kind);
    }

    /// Kind names of the most recent commands recorded against `page`,
    /// newest last, capped at 8. For the vision prompt's recent-commands
    /// block; kinds only, never values.
    pub fn recent_command_kinds(&self, page: &PageId) -> Vec<String> {
        self.lock()
            .get(page)
            .map(|entry| {
                entry
                    .command_kinds
                    .iter()
                    .rev()
                    .take(8)
                    .rev()
                    .map(|kind| (*kind).to_string())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Caches vision proposals for `page`, stamped at the current
    /// generation. Replaces the prior snapshot wholesale; callers may combine
    /// newly completed proposals with usable entries from the same generation.
    pub fn record_proposals(&self, page: &PageId, proposals: Vec<CandidateProposal>) {
        let mut pages = self.lock();
        let Some(entry) = pages.get_mut(page) else {
            return;
        };
        let mut proposals = proposals;
        proposals.truncate(MAX_RETAINED_PROPOSALS);
        entry.proposals_at = entry.generation;
        entry.proposals = proposals;
    }

    /// Publishes an asynchronous batch only into its original, unchanged cache.
    /// The comparison and replacement share one lock, so invalidation/forget
    /// cannot race between checking the generation and writing the batch.
    pub fn record_proposals_if_current(
        &self,
        page: &PageId,
        generation: &ProposalGeneration,
        mut proposals: Vec<CandidateProposal>,
    ) -> bool {
        let mut pages = self.lock();
        let Some(entry) = pages.get_mut(page) else {
            return false;
        };
        if &entry.proposal_generation != generation {
            return false;
        }
        proposals.truncate(MAX_RETAINED_PROPOSALS);
        entry.proposals_at = entry.generation;
        entry.proposals = proposals;
        true
    }

    /// The cached proposal for `purpose`, or `None`.
    ///
    /// Mirrors [`Self::ask`]: `None` covers no batch recorded, a stale batch
    /// (page changed since), a confidence under the floor, and duplicate
    /// answers for the same purpose.
    pub fn proposal_for(&self, page: &PageId, purpose: &str) -> Option<CandidateProposal> {
        let pages = self.lock();
        let entry = pages.get(page)?;
        if entry.proposals_at != entry.generation {
            return None;
        }
        let needle = purpose.trim().to_lowercase();
        if needle.is_empty() {
            return None;
        }
        let mut matches = entry
            .proposals
            .iter()
            .filter(|proposal| proposal.purpose_key == needle);
        let first = matches.next()?;
        if matches.next().is_some() {
            return None;
        }
        (first.confidence >= CONTEXT_CONFIDENCE_FLOOR).then(|| first.clone())
    }

    /// Drops the cached proposal for `purpose` (e.g. after it fails
    /// verification, so a retry never replays the same bad proposal).
    pub fn drop_proposal(&self, page: &PageId, purpose: &str) {
        let needle = purpose.trim().to_lowercase();
        let mut pages = self.lock();
        if let Some(entry) = pages.get_mut(page) {
            entry
                .proposals
                .retain(|proposal| proposal.purpose_key != needle);
        }
    }

    /// Command ids whose evidence the runtime recorded against `page`, oldest
    /// first. Resolve them through `checkpoint_save`'s `evidenceRefs` or the
    /// journal; this answers *which* commands, never *what* they produced.
    pub fn commands_for(&self, page: &PageId) -> Vec<CommandId> {
        self.lock()
            .get(page)
            .map(|entry| entry.commands.clone())
            .unwrap_or_default()
    }

    /// Drops every page in `pages`, on session close. Retention is bounded by
    /// session lifetime.
    pub fn forget_all(&self, pages: &[PageId]) {
        let mut retained = self.lock();
        for page in pages {
            retained.remove(page);
        }
    }

    /// Number of pages currently retained.
    pub fn retained_pages(&self) -> usize {
        self.lock().len()
    }

    /// Current generation for a retained page.
    pub fn generation(&self, page: &PageId) -> Option<u64> {
        self.lock().get(page).map(|entry| entry.generation)
    }

    /// Invalidates everything known about `page`.
    ///
    /// Bumps the generation rather than clearing the nodes. Keeping the stamped
    /// observation makes the staleness check total; clearing would race a
    /// concurrent `record` landing before the next observation.
    pub fn invalidate(&self, page: &PageId) {
        let mut pages = self.lock();
        if let Some(entry) = pages.get_mut(page) {
            entry.generation = entry.generation.saturating_add(1);
            entry.proposal_generation = ProposalGeneration::default();
            entry.proposals.clear();
        }
    }

    /// Invalidates `page` unless `command` is known to leave page structure
    /// alone.
    ///
    /// Do not switch this to `CommandClass`: `Navigate` and `Emulate` are both
    /// `Replayable` yet both change the DOM. Classification answers "safe to
    /// replay", not "did the DOM change".
    ///
    /// Explicit allowlist with an invalidating default, so a primitive added
    /// later invalidates until someone deliberately adds it below.
    pub fn invalidate_for(&self, page: &PageId, command: &RuntimeCommand) {
        if !preserves_page_structure(command) {
            self.invalidate(page);
        }
    }

    /// Drops everything for `page`, on page close.
    pub fn forget(&self, page: &PageId) {
        self.lock().remove(page);
    }

    /// Answers "where is the control described as `description`" from what was
    /// observed, or `None`.
    ///
    /// `None` covers every uncertain case: nothing recorded, the recording is
    /// stale, no node matched, the match was ambiguous, or the score was under
    /// the floor.
    pub fn ask(&self, page: &PageId, description: &str) -> Option<ContextAnswer> {
        let pages = self.lock();
        let entry = pages.get(page)?;
        if entry.observed_at != entry.generation {
            // Observed before a change that has not been re-observed.
            return None;
        }
        let needle = description.trim().to_lowercase();
        if needle.is_empty() {
            return None;
        }
        let query = ContextQuery::new(&needle);
        let mut best: Option<(f32, &AccessibilityTarget)> = None;
        let mut best_is_tied = false;
        for node in document_order(&entry.nodes) {
            let Some(target) = node.target.as_ref() else {
                continue;
            };
            let Some(score) =
                query.score(&target.role, &target.accessible_name, node.name.as_deref())
            else {
                continue;
            };
            match &best {
                Some((current, _)) if *current > score => {}
                Some((current, _)) if (*current - score).abs() < f32::EPSILON => {
                    best_is_tied = true;
                }
                _ => {
                    best = Some((score, target));
                    best_is_tied = false;
                }
            }
        }
        let (confidence, target) = best?;
        if best_is_tied || confidence < CONTEXT_CONFIDENCE_FLOOR {
            return None;
        }
        Some(ContextAnswer {
            target: target.clone(),
            confidence,
            observed_at: types::ContextObservedAt::Generation {
                generation: entry.generation,
            },
            source: None,
        })
    }

    /// Text read from the screenshot with this SHA-256, while the page has
    /// not changed since it was read.
    pub fn page_text(&self, page: &PageId, sha256: &[u8; 32]) -> Option<Arc<Vec<TextBox>>> {
        let pages = self.lock();
        let entry = pages.get(page)?;
        let (generation, hash, boxes) = entry.page_text.as_ref()?;
        (*generation == entry.generation && hash == sha256).then(|| Arc::clone(boxes))
    }

    /// Keeps `boxes` read from the screenshot with this SHA-256 under the
    /// generation it was taken at; a page that changed since keeps nothing.
    pub fn record_page_text(
        &self,
        page: &PageId,
        generation: u64,
        sha256: [u8; 32],
        boxes: Arc<Vec<TextBox>>,
    ) {
        if let Some(entry) = self.lock().get_mut(page) {
            if entry.generation == generation {
                entry.page_text = Some((generation, sha256, boxes));
            }
        }
    }

    /// Controls detected on the screenshot with this SHA-256, while the page
    /// has not changed since they were detected.
    pub fn screen_controls(
        &self,
        page: &PageId,
        sha256: &[u8; 32],
    ) -> Option<Arc<Vec<NamedControl>>> {
        let pages = self.lock();
        let entry = pages.get(page)?;
        let (generation, hash, controls) = entry.screen_controls.as_ref()?;
        (*generation == entry.generation && hash == sha256).then(|| Arc::clone(controls))
    }

    /// Keeps `controls` detected on the screenshot with this SHA-256 under the
    /// generation it was taken at; a page that changed since keeps nothing.
    pub fn record_screen_controls(
        &self,
        page: &PageId,
        generation: u64,
        sha256: [u8; 32],
        controls: Arc<Vec<NamedControl>>,
    ) {
        if let Some(entry) = self.lock().get_mut(page) {
            if entry.generation == generation {
                entry.screen_controls = Some((generation, sha256, controls));
            }
        }
    }

    /// The original near-miss ranking, including repeated occurrences.
    /// For provider indices use [`SemanticWindow::capture`] and
    /// [`SemanticWindow::resolve`] on the same window.
    pub fn semantic_window(
        &self,
        page: &PageId,
        description: &str,
    ) -> Option<(u64, Vec<AccessibilityTarget>)> {
        let window = SemanticWindow::rank(self, page, description, WindowOrder::Original)?;
        window
            .is_current()
            .then_some((window.generation, window.targets))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<PageId, PageContext>> {
        // Poison recovery is safe here: every read re-checks the generation
        // stamp, so a torn entry answers `None` rather than answering wrongly.
        self.pages
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

enum WindowOrder {
    Original,
    DistinctLabels,
}

/// A provider sees role and name only. Give each label one prompt slot,
/// but never bind a repeated label by its hidden frame or ordinal.
pub struct SemanticWindow<'a> {
    graph: &'a ContextGraph,
    page: &'a PageId,
    pub(crate) generation: u64,
    recorded_seq: u64,
    targets: Vec<AccessibilityTarget>,
    selectable: [bool; SEMANTIC_WINDOW],
}

impl<'a> SemanticWindow<'a> {
    pub fn capture(graph: &'a ContextGraph, page: &'a PageId, description: &str) -> Option<Self> {
        Self::rank(graph, page, description, WindowOrder::DistinctLabels)
    }

    fn rank(
        graph: &'a ContextGraph,
        page: &'a PageId,
        description: &str,
        order: WindowOrder,
    ) -> Option<Self> {
        // Rank outside the graph-wide lock. Release the tree before awaiting a provider.
        let (generation, recorded_seq, nodes) = {
            let pages = graph.lock();
            let entry = pages.get(page)?;
            if entry.observed_at != entry.generation {
                return None;
            }
            (
                entry.generation,
                entry.recorded_seq,
                Arc::clone(&entry.nodes),
            )
        };
        let observed = document_order(&nodes)
            .filter_map(|node| node.target.as_ref())
            .filter(|target| !target.accessible_name.trim().is_empty())
            .collect::<Vec<_>>();
        let rows = observed
            .iter()
            .map(|target| {
                (
                    Some(target.role.as_str()),
                    Some(target.accessible_name.as_str()),
                )
            })
            .collect::<Vec<_>>();
        let mut selectable = [false; SEMANTIC_WINDOW];
        let mut targets: Vec<AccessibilityTarget> = Vec::with_capacity(SEMANTIC_WINDOW);
        for index in intent_engine::near_miss_order(Some(description), &rows) {
            let target = observed[index];
            // Group before truncation. Keep the first ranked spelling and
            // backfill in order. Only the five retained labels need comparing.
            if matches!(order, WindowOrder::DistinctLabels)
                && targets.iter().any(|prior| {
                    intent_engine::same_selector_label(
                        (&prior.role, &prior.accessible_name),
                        (&target.role, &target.accessible_name),
                    )
                })
            {
                continue;
            }
            // The raw diagnostic view never resolves indices. For the prompt,
            // even an ordinal on a lone visible row can signal a hidden sibling.
            if matches!(order, WindowOrder::DistinctLabels) && target.ordinal.is_none() {
                selectable[targets.len()] = intent_engine::selector_target_exclusion(
                    &target.role,
                    &target.accessible_name,
                    observed.iter().map(|other| {
                        (
                            other.role.as_str(),
                            other.accessible_name.as_str(),
                            other.ordinal.is_some(),
                        )
                    }),
                )
                .is_none();
            }
            targets.push(target.clone());
            if targets.len() == SEMANTIC_WINDOW {
                break;
            }
        }
        (!targets.is_empty()).then_some(Self {
            graph,
            page,
            generation,
            recorded_seq,
            targets,
            selectable,
        })
    }

    /// Display order only. A repeated label occupies one blocked slot.
    /// Only [`Self::resolve`] can turn a prompt index into an answer.
    pub fn targets(&self) -> &[AccessibilityTarget] {
        &self.targets
    }

    pub fn can_propose(&self) -> bool {
        self.selectable.contains(&true) && self.is_current()
    }

    pub fn resolve(&self, index: usize) -> Option<&AccessibilityTarget> {
        let target = self.targets.get(index)?;
        (self.selectable[index] && self.is_current()).then_some(target)
    }

    // Recording a new observation need not bump the navigation generation.
    fn is_current(&self) -> bool {
        self.graph.lock().get(self.page).is_some_and(|entry| {
            entry.generation == self.generation && entry.recorded_seq == self.recorded_seq
        })
    }
}

/// Static kind name for a command ("fill", "click", …), for the vision
/// prompt's recent-commands block. Never carries values.
pub fn command_kind_name(command: &RuntimeCommand) -> &'static str {
    match command {
        RuntimeCommand::Intent(intent) => match intent {
            types::IntentCommand::Locate(_) => "locate",
            types::IntentCommand::Fill(_) => "fill",
            types::IntentCommand::CompleteForm(_) => "complete_form",
            types::IntentCommand::SubmitAndVerify(_) => "submit_and_verify",
            types::IntentCommand::WaitForState(_) => "wait_for_state",
            types::IntentCommand::Follow(_) => "follow",
            types::IntentCommand::DismissObstruction(_) => "dismiss_obstruction",
            types::IntentCommand::Extract(_) => "extract",
            types::IntentCommand::SolveChallenge(_) => "solve_challenge",
            types::IntentCommand::DetectChallenge(_) => "detect_challenge",
            types::IntentCommand::EnterCode(_) => "enter_code",
        },
        RuntimeCommand::Primitive(primitive) => match primitive {
            PrimitiveCommand::Navigate(_) => "navigate",
            PrimitiveCommand::Click(_) => "click",
            PrimitiveCommand::TypeText(_) => "type_text",
            PrimitiveCommand::PressKey(_) => "press_key",
            PrimitiveCommand::Inspect(_) => "inspect",
            PrimitiveCommand::WaitFor(_) => "wait_for",
            PrimitiveCommand::AccessibilitySnapshot(_) => "a11y_snapshot",
            PrimitiveCommand::CaptureScreenshot(_) => "screenshot",
            _ => "primitive",
        },
    }
}

/// Whether `command` is known to leave the page's structure as it was.
///
/// Read-only primitives only. Everything else invalidates, including every
/// intent.
fn preserves_page_structure(command: &RuntimeCommand) -> bool {
    let RuntimeCommand::Primitive(primitive) = command else {
        // An intent compiles to a sequence the engine picks after this check.
        return false;
    };
    matches!(
        primitive,
        PrimitiveCommand::Inspect(_)
            | PrimitiveCommand::ListPages(_)
            | PrimitiveCommand::WaitFor(_)
            | PrimitiveCommand::NetworkLog(_)
            | PrimitiveCommand::PageHealth(_)
            | PrimitiveCommand::AccessibilitySnapshot(_)
            | PrimitiveCommand::GetCookies(_)
            | PrimitiveCommand::CaptureScreenshot(_)
    )
}

impl ProposalLookup for ContextGraph {
    fn proposal_generation(&self, page: &PageId) -> Option<ProposalGeneration> {
        let mut pages = self.lock();
        if !pages.contains_key(page) && pages.len() >= MAX_RETAINED_PAGES {
            return None;
        }
        let entry = pages.entry(page.clone()).or_insert_with(|| PageContext {
            recorded_seq: self
                .sequence
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            ..PageContext::default()
        });
        Some(entry.proposal_generation.clone())
    }

    fn record_proposals_if_current(
        &self,
        page: &PageId,
        generation: &ProposalGeneration,
        proposals: Vec<(String, CachedProposal)>,
    ) -> bool {
        ContextGraph::record_proposals_if_current(
            self,
            page,
            generation,
            candidate_proposals(proposals),
        )
    }

    fn proposal_for(&self, page: &PageId, purpose: &str) -> Option<CachedProposal> {
        ContextGraph::proposal_for(self, page, purpose).map(|proposal| CachedProposal {
            action: proposal.action,
            confidence: proposal.confidence,
        })
    }

    fn drop_proposal(&self, page: &PageId, purpose: &str) {
        ContextGraph::drop_proposal(self, page, purpose);
    }

    fn record_proposals(&self, page: &PageId, proposals: Vec<(String, CachedProposal)>) {
        ContextGraph::record_proposals(self, page, candidate_proposals(proposals));
    }
}

fn candidate_proposals(proposals: Vec<(String, CachedProposal)>) -> Vec<CandidateProposal> {
    proposals
        .into_iter()
        .map(|(purpose, cached)| CandidateProposal {
            purpose_key: purpose.trim().to_lowercase(),
            action: cached.action,
            confidence: cached.confidence,
            source: ProposalSource::Vision,
        })
        .collect()
}

/// Every node of a snapshot tree, parents before children, in document order.
fn document_order(nodes: &[AccessibilityNode]) -> impl Iterator<Item = &AccessibilityNode> {
    let mut stack = nodes.iter().rev().collect::<Vec<_>>();
    std::iter::from_fn(move || {
        let node = stack.pop()?;
        stack.extend(node.children.iter().rev());
        Some(node)
    })
}

/// A normalized query shared by every candidate in a live or persisted lookup.
/// Tokenization belongs to the query, not each candidate's scoring pass.
pub(crate) struct ContextQuery<'a> {
    needle: &'a str,
    tokens: Vec<&'a str>,
}

impl<'a> ContextQuery<'a> {
    pub(crate) fn new(needle: &'a str) -> Self {
        Self {
            needle,
            tokens: needle.split_whitespace().collect(),
        }
    }

    /// Exact accessible name 1.0, role+name 0.9, node name 0.8,
    /// then token-overlap fuzzy at 0.8 × coverage.
    pub(crate) fn score(&self, role: &str, name: &str, node_name: Option<&str>) -> Option<f32> {
        let name = name.trim().to_lowercase();
        if name == self.needle {
            return Some(1.0);
        }
        let role = role.trim().to_lowercase();
        if self
            .needle
            .strip_prefix(&role)
            .and_then(|rest| rest.strip_prefix(' '))
            == Some(name.as_str())
        {
            return Some(0.9);
        }
        if let Some(node_name) = node_name {
            if node_name.trim().to_lowercase() == self.needle {
                return Some(0.8);
            }
        }
        self.fuzzy_score(&name)
    }

    /// Duplicate query tokens retain their original coverage weight. A lone
    /// token never fuzzy-matches a long label, and candidate words count once.
    fn fuzzy_score(&self, name: &str) -> Option<f32> {
        if self.tokens.len() < 2 {
            return None;
        }
        let name_tokens: std::collections::HashSet<&str> = name.split_whitespace().collect();
        let covered = self
            .tokens
            .iter()
            .filter(|token| name_tokens.contains(*token))
            .count();
        if covered == 0 {
            return None;
        }
        Some(0.8 * covered as f32 / self.tokens.len() as f32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use types::{
        AccessibilitySnapshotCommand, CaptureScreenshotCommand, EmulateCommand, InspectCommand,
        NavigateCommand, ScreenshotMode,
    };

    fn node(role: &str, name: &str, ordinal: Option<usize>) -> AccessibilityNode {
        AccessibilityNode {
            role: Some(role.to_owned()),
            name: Some(name.to_owned()),
            target: Some(AccessibilityTarget {
                role: role.to_owned(),
                accessible_name: name.to_owned(),
                ordinal,
                frame_path: Vec::new(),
            }),
            ..AccessibilityNode::default()
        }
    }

    fn graph_with(nodes: Vec<AccessibilityNode>) -> (ContextGraph, PageId) {
        let graph = ContextGraph::new();
        let page = PageId::new();
        graph.record(&page, nodes);
        (graph, page)
    }

    #[test]
    fn prepared_queries_preserve_normalization_and_ladder_scores() {
        for (description, role, name, node_name, expected) in [
            (
                "  ÉMAIL ADDRESS  ",
                "textbox",
                "  Émail address ",
                None,
                Some(1.0),
            ),
            (" Button   Save ", " Button ", " Save ", None, Some(0.4)),
            ("button save", "button", "save", None, Some(0.9)),
            ("button  save", "button", "save", None, Some(0.4)),
            ("save", "button", "other", Some(" SAVE "), Some(0.8)),
            (
                "email email address",
                "textbox",
                "address email email",
                None,
                Some(0.8),
            ),
            (
                "email missing missing",
                "textbox",
                "email email",
                None,
                Some(0.8 / 3.0),
            ),
            ("email", "textbox", "email address", None, None),
        ] {
            let needle = description.trim().to_lowercase();
            // The role/name separator remains one literal space, exactly as
            // formatting the independently trimmed role and name did.
            assert_eq!(
                ContextQuery::new(&needle).score(role, name, node_name),
                expected,
                "{description}"
            );
        }
    }

    #[test]
    fn it_answers_an_exact_accessible_name() {
        let (graph, page) = graph_with(vec![
            node("textbox", "Email address", Some(1)),
            node("button", "Continue", None),
        ]);
        let answer = graph.ask(&page, "Email address").expect("a match");
        assert_eq!(answer.target.role, "textbox");
        assert_eq!(answer.confidence, 1.0);
    }

    #[test]
    fn an_unobserved_page_answers_nothing() {
        let graph = ContextGraph::new();
        assert_eq!(graph.ask(&PageId::new(), "Email address"), None);
    }

    #[test]
    fn a_navigation_makes_every_prior_answer_unavailable() {
        let (graph, page) = graph_with(vec![node("textbox", "Email address", Some(1))]);
        assert!(graph.ask(&page, "Email address").is_some());
        graph.invalidate(&page);
        assert_eq!(
            graph.ask(&page, "Email address"),
            None,
            "a stale graph answered after the page changed"
        );
    }

    #[test]
    fn re_observing_after_a_change_makes_the_graph_answer_again() {
        let (graph, page) = graph_with(vec![node("textbox", "Email address", Some(1))]);
        graph.invalidate(&page);
        assert_eq!(graph.ask(&page, "Email address"), None);
        graph.record(&page, vec![node("textbox", "Email address", Some(1))]);
        assert!(
            graph.ask(&page, "Email address").is_some(),
            "the graph stayed stale after being re-observed"
        );
    }

    fn primitive(command: PrimitiveCommand) -> RuntimeCommand {
        RuntimeCommand::Primitive(command)
    }

    /// The commands that must NOT invalidate.
    #[test]
    fn read_only_primitives_leave_the_graph_answerable() {
        for command in [
            primitive(PrimitiveCommand::Inspect(InspectCommand {
                selector: None,
                target: None,
                include_html: false,
            })),
            primitive(PrimitiveCommand::AccessibilitySnapshot(
                AccessibilitySnapshotCommand {
                    max_nodes: None,
                    target: None,
                },
            )),
            primitive(PrimitiveCommand::CaptureScreenshot(
                CaptureScreenshotCommand {
                    mode: ScreenshotMode::Viewport,
                    max_edge: None,
                },
            )),
        ] {
            let (graph, page) = graph_with(vec![node("textbox", "Email address", Some(1))]);
            graph.invalidate_for(&page, &command);
            assert!(
                graph.ask(&page, "Email address").is_some(),
                "a read-only command invalidated the graph: {command:?}"
            );
        }
    }

    /// `Navigate` and `Emulate` are both `Replayable` and both change the page,
    /// which is why invalidation allowlists commands, not command classes.
    #[test]
    fn replayable_commands_that_change_the_page_still_invalidate() {
        for command in [
            primitive(PrimitiveCommand::Navigate(NavigateCommand {
                url: "https://example.test/next".to_owned(),
                wait_until: types::WaitUntil::DomContentLoaded,
                timeout_ms: 30_000,
            })),
            primitive(PrimitiveCommand::Emulate(EmulateCommand {
                viewport: None,
                geolocation: None,
                mobile: None,
            })),
        ] {
            assert_eq!(
                command.class(),
                types::CommandClass::Replayable,
                "this test is pointless if {command:?} is not replayable"
            );
            let (graph, page) = graph_with(vec![node("textbox", "Email address", Some(1))]);
            graph.invalidate_for(&page, &command);
            assert!(
                graph.ask(&page, "Email address").is_none(),
                "a replayable page-changing command left the graph answerable: {command:?}"
            );
        }
    }

    /// An intent compiles to primitives picked at runtime, so it is never
    /// structure-preserving.
    #[test]
    fn every_intent_invalidates() {
        let (graph, page) = graph_with(vec![node("textbox", "Email address", Some(1))]);
        let intent = RuntimeCommand::Intent(types::IntentCommand::Locate(types::LocateIntent {
            purpose: "find the email field".to_owned(),
            hints: types::IntentHints::default(),
        }));
        graph.invalidate_for(&page, &intent);
        assert!(
            graph.ask(&page, "Email address").is_none(),
            "an intent left the graph answerable"
        );
    }

    #[test]
    fn two_controls_with_the_same_name_answer_nothing() {
        let (graph, page) = graph_with(vec![
            node("textbox", "Address", Some(1)),
            node("textbox", "Address", Some(2)),
        ]);
        assert_eq!(
            graph.ask(&page, "Address"),
            None,
            "an ambiguous description produced a confident answer"
        );
    }

    #[test]
    fn a_partial_description_does_not_reach_the_floor() {
        let (graph, page) = graph_with(vec![node(
            "textbox",
            "Email address for billing notifications",
            Some(1),
        )]);
        assert_eq!(
            graph.ask(&page, "Email"),
            None,
            "a substring match was returned as a confident target"
        );
    }

    #[test]
    fn an_empty_description_answers_nothing() {
        let (graph, page) = graph_with(vec![node("textbox", "Email address", Some(1))]);
        assert_eq!(graph.ask(&page, "   "), None);
    }

    #[test]
    fn deleting_a_session_forgets_every_page_it_owned() {
        let graph = ContextGraph::new();
        let owned: Vec<PageId> = (0..3).map(|_| PageId::new()).collect();
        let other = PageId::new();
        for page in owned.iter().chain(std::iter::once(&other)) {
            graph.record(page, vec![node("textbox", "Email address", Some(1))]);
        }
        graph.forget_all(&owned);
        for page in &owned {
            assert_eq!(
                graph.ask(page, "Email address"),
                None,
                "a deleted session's page structure survived"
            );
        }
        assert!(
            graph.ask(&other, "Email address").is_some(),
            "forgetting one session's pages took another session's with it"
        );
    }

    /// The bound covers what close and session delete miss, so the map cannot
    /// grow for the life of the process.
    #[test]
    fn retention_is_bounded() {
        let graph = ContextGraph::new();
        for _ in 0..(MAX_RETAINED_PAGES + 50) {
            graph.record(
                &PageId::new(),
                vec![node("textbox", "Email address", Some(1))],
            );
        }
        assert_eq!(graph.retained_pages(), MAX_RETAINED_PAGES);
    }

    /// Eviction must drop the stalest entry, not refuse the new one.
    #[test]
    fn eviction_drops_the_stalest_page_not_the_newest() {
        let graph = ContextGraph::new();
        let first = PageId::new();
        graph.record(&first, vec![node("textbox", "Email address", Some(1))]);
        for _ in 0..MAX_RETAINED_PAGES {
            graph.record(&PageId::new(), vec![node("textbox", "Other", Some(1))]);
        }
        assert_eq!(
            graph.ask(&first, "Email address"),
            None,
            "the stalest page survived eviction"
        );
        let newest = PageId::new();
        graph.record(&newest, vec![node("textbox", "Newest", Some(1))]);
        assert!(
            graph.ask(&newest, "Newest").is_some(),
            "the graph stopped learning once it hit the bound"
        );
    }

    fn proposal(purpose: &str, confidence: f32) -> CandidateProposal {
        CandidateProposal {
            purpose_key: purpose.trim().to_lowercase(),
            action: CachedProposalAction::Click { x: 120.0, y: 240.0 },
            confidence,
            source: ProposalSource::Vision,
        }
    }

    #[test]
    fn a_recorded_proposal_answers_its_purpose() {
        let (graph, page) = graph_with(vec![node("textbox", "Email address", Some(1))]);
        graph.record_proposals(&page, vec![proposal("Email address", 0.9)]);
        let answer = graph.proposal_for(&page, "email address").expect("a hit");
        assert_eq!(answer.confidence, 0.9);
        assert_eq!(answer.source, ProposalSource::Vision);
    }

    #[test]
    fn prefill_can_capture_a_generation_before_the_first_observation() {
        let graph = ContextGraph::new();
        let page = PageId::new();
        let generation = ProposalLookup::proposal_generation(&graph, &page)
            .expect("the first intent can start a prefill batch");
        assert!(graph.record_proposals_if_current(
            &page,
            &generation,
            vec![proposal("Email address", 0.9)],
        ));
        assert!(graph.proposal_for(&page, "Email address").is_some());
        graph.forget(&page);
        let next = ProposalLookup::proposal_generation(&graph, &page).unwrap();
        assert_ne!(next, generation);
        assert!(!graph.record_proposals_if_current(
            &page,
            &generation,
            vec![proposal("Email address", 0.9)],
        ));
    }

    #[test]
    fn a_navigation_stales_the_whole_batch() {
        let (graph, page) = graph_with(vec![node("textbox", "Email address", Some(1))]);
        graph.record_proposals(&page, vec![proposal("Email address", 0.9)]);
        graph.invalidate(&page);
        assert_eq!(
            graph.proposal_for(&page, "Email address"),
            None,
            "a stale batch answered after the page changed"
        );
    }

    #[test]
    fn a_late_batch_cannot_overwrite_a_new_generations_proposals() {
        let (graph, page) = graph_with(vec![node("textbox", "Email address", Some(1))]);
        let old = ProposalLookup::proposal_generation(&graph, &page).unwrap();
        graph.invalidate(&page);
        let current = ProposalLookup::proposal_generation(&graph, &page).unwrap();
        assert!(graph.record_proposals_if_current(
            &page,
            &current,
            vec![proposal("New field", 0.9)],
        ));
        assert!(!graph.record_proposals_if_current(&page, &old, vec![proposal("Old field", 0.9)],));
        assert!(graph.proposal_for(&page, "New field").is_some());
        assert!(graph.proposal_for(&page, "Old field").is_none());
    }

    #[test]
    fn a_guarded_batch_retains_the_proposal_limit() {
        let (graph, page) = graph_with(vec![node("textbox", "Email address", Some(1))]);
        let current = ProposalLookup::proposal_generation(&graph, &page).unwrap();
        assert!(graph.record_proposals_if_current(
            &page,
            &current,
            (0..MAX_RETAINED_PROPOSALS + 1)
                .map(|index| proposal(&format!("field {index}"), 0.9))
                .collect(),
        ));
        assert!(graph.proposal_for(&page, "field 0").is_some());
        assert!(graph
            .proposal_for(&page, &format!("field {}", MAX_RETAINED_PROPOSALS))
            .is_none());
    }

    #[test]
    fn every_intent_stales_the_batch() {
        let (graph, page) = graph_with(vec![node("textbox", "Email address", Some(1))]);
        graph.record_proposals(&page, vec![proposal("Email address", 0.9)]);
        graph.invalidate_for(
            &page,
            &RuntimeCommand::Intent(types::IntentCommand::Locate(types::LocateIntent {
                purpose: "find the email field".to_owned(),
                hints: types::IntentHints::default(),
            })),
        );
        assert_eq!(graph.proposal_for(&page, "Email address"), None);
    }

    #[test]
    fn proposals_under_the_floor_answer_nothing() {
        let (graph, page) = graph_with(vec![node("textbox", "Email address", Some(1))]);
        graph.record_proposals(&page, vec![proposal("Email address", 0.5)]);
        assert_eq!(graph.proposal_for(&page, "Email address"), None);
    }

    #[test]
    fn duplicate_purposes_answer_nothing() {
        let (graph, page) = graph_with(vec![node("textbox", "Address", Some(1))]);
        graph.record_proposals(
            &page,
            vec![proposal("Address", 0.9), proposal("address", 0.8)],
        );
        assert_eq!(
            graph.proposal_for(&page, "Address"),
            None,
            "two proposals for one purpose produced an answer"
        );
    }

    #[test]
    fn the_batch_is_bounded() {
        let (graph, page) = graph_with(vec![node("textbox", "Email address", Some(1))]);
        let batch: Vec<CandidateProposal> = (0..MAX_RETAINED_PROPOSALS + 10)
            .map(|index| proposal(&format!("field {index}"), 0.9))
            .collect();
        graph.record_proposals(&page, batch);
        assert!(
            graph
                .proposal_for(&page, &format!("field {}", MAX_RETAINED_PROPOSALS + 9))
                .is_none(),
            "a proposal past the cap answered"
        );
        assert!(graph.proposal_for(&page, "field 0").is_some());
    }

    #[test]
    fn forgetting_a_page_drops_its_proposals() {
        let (graph, page) = graph_with(vec![node("textbox", "Email address", Some(1))]);
        graph.record_proposals(&page, vec![proposal("Email address", 0.9)]);
        graph.forget(&page);
        assert_eq!(graph.proposal_for(&page, "Email address"), None);
    }

    #[test]
    fn dropped_proposals_never_answer_again() {
        let (graph, page) = graph_with(vec![node("textbox", "Email address", Some(1))]);
        graph.record_proposals(&page, vec![proposal("Email address", 0.9)]);
        graph.drop_proposal(&page, "email address");
        assert_eq!(graph.proposal_for(&page, "Email address"), None);
    }

    #[test]
    fn a_new_batch_supersedes_the_old_one() {
        let (graph, page) = graph_with(vec![node("textbox", "Email address", Some(1))]);
        graph.record_proposals(&page, vec![proposal("Old field", 0.9)]);
        graph.record_proposals(&page, vec![proposal("New field", 0.9)]);
        assert_eq!(graph.proposal_for(&page, "Old field"), None);
        assert!(graph.proposal_for(&page, "New field").is_some());
    }

    #[test]
    fn closing_a_page_forgets_it() {
        let (graph, page) = graph_with(vec![node("textbox", "Email address", Some(1))]);
        graph.forget(&page);
        assert_eq!(graph.ask(&page, "Email address"), None);
    }

    /// Answers must be a target from the recorded snapshot, matching what
    /// `a11y_snapshot` would return for the same page.
    #[test]
    fn an_answer_is_a_target_from_the_recorded_snapshot() {
        let snapshot = vec![
            node("textbox", "Email address", Some(1)),
            node("textbox", "Postal code", Some(2)),
        ];
        let (graph, page) = graph_with(snapshot.clone());
        let answer = graph.ask(&page, "Postal code").expect("a match");
        let from_snapshot = snapshot
            .iter()
            .find_map(|node| node.target.clone())
            .into_iter()
            .chain(snapshot.iter().filter_map(|node| node.target.clone()))
            .find(|target| target.accessible_name == "Postal code")
            .expect("the snapshot carries the target");
        assert_eq!(answer.target, from_snapshot);
    }

    fn tree(children: Vec<AccessibilityNode>) -> AccessibilityNode {
        AccessibilityNode {
            role: Some("RootWebArea".to_owned()),
            name: Some("Account".to_owned()),
            children,
            ..AccessibilityNode::default()
        }
    }

    #[test]
    fn page_text_is_kept_per_screenshot_until_the_page_changes() {
        let (graph, page) = graph_with(vec![node("button", "Log in", Some(0))]);
        let boxes = Arc::new(vec![TextBox {
            text: "Log in".into(),
            x: 10.0,
            y: 20.0,
            width: 40.0,
            height: 12.0,
            confidence: 1.0,
        }]);
        let generation = graph.generation(&page).unwrap();

        graph.record_page_text(&page, generation, [1; 32], Arc::clone(&boxes));
        assert_eq!(graph.page_text(&page, &[1; 32]), Some(Arc::clone(&boxes)));
        assert_eq!(graph.page_text(&page, &[2; 32]), None);

        graph.invalidate(&page);
        assert_eq!(graph.page_text(&page, &[1; 32]), None);
        graph.record_page_text(&page, generation, [1; 32], boxes);
        assert_eq!(graph.page_text(&page, &[1; 32]), None);
    }

    #[test]
    fn screen_controls_are_kept_per_screenshot_until_the_page_changes() {
        let (graph, page) = graph_with(vec![node("button", "Log in", Some(0))]);
        let controls = Arc::new(vec![crate::perception::NamedControl {
            name: "Export".into(),
            control: crate::perception::DetectedControl {
                x: 10.0,
                y: 20.0,
                width: 80.0,
                height: 30.0,
                score: 0.9,
            },
        }]);
        let generation = graph.generation(&page).unwrap();

        graph.record_screen_controls(&page, generation, [1; 32], Arc::clone(&controls));
        assert_eq!(
            graph.screen_controls(&page, &[1; 32]),
            Some(Arc::clone(&controls))
        );
        assert_eq!(graph.screen_controls(&page, &[2; 32]), None);

        graph.invalidate(&page);
        assert_eq!(graph.screen_controls(&page, &[1; 32]), None);
        graph.record_screen_controls(&page, generation, [1; 32], controls);
        assert_eq!(graph.screen_controls(&page, &[1; 32]), None);
    }

    #[test]
    fn controls_nested_in_the_snapshot_tree_answer() {
        let form = AccessibilityNode {
            role: Some("form".to_owned()),
            children: vec![node("button", "Log in", Some(0))],
            ..AccessibilityNode::default()
        };
        let (graph, page) = graph_with(vec![tree(vec![form])]);

        let answer = graph
            .ask(&page, "Log in")
            .expect("a nested control answers");
        assert_eq!(answer.target.accessible_name, "Log in");
    }

    #[test]
    fn the_semantic_window_ranks_shared_words_first_and_keeps_document_order() {
        let (graph, page) = graph_with(vec![tree(vec![
            node("link", "Help center", Some(0)),
            node("heading", "Sign in", Some(0)),
            node("textbox", "Username", Some(0)),
            node("button", "", Some(0)),
            node("button", "Log in", Some(0)),
        ])]);

        let (generation, window) = graph
            .semantic_window(&page, "sign in button")
            .expect("observed controls");
        let names = window
            .iter()
            .map(|target| target.accessible_name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(names, ["Log in", "Help center", "Username"]);
        assert_eq!(Some(generation), graph.generation(&page));

        graph.invalidate(&page);
        assert_eq!(graph.semantic_window(&page, "sign in button"), None);
    }
}
