mod adaptive;
mod executor;
mod promotion;
mod recovery;
mod skill_recovery;

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use checkpoint_store::CheckpointStore;
use tokio::sync::RwLock;
use types::{
    CommandId, CommandOutcome, CommandPhase, Evidence, OpenPageRequest, PageId, PageMode,
    PageState, RuntimeError, SessionId,
};
use worker_pool::WorkerPool;
use workflow_journal::CommandJournal;

mod context;
pub mod perception;

pub use adaptive::{
    save_file_as, AdaptiveExecution, AdaptivePageEngine, NodeSelection, SessionGate, VisionGate,
};
#[cfg(feature = "test-support")]
pub use context::SemanticWindow;
pub use context::{ContextGraph, CONTEXT_CONFIDENCE_FLOOR};
pub use executor::ExecutorError;
pub use intent_engine::VisionAssist;
pub use promotion::ContextPromotion;
pub use recovery::{
    evaluate_invariants, InvariantEvaluation, RecoveryCoordinator, RecoveryError,
    VerifiedRecoveryCheckpoint,
};
#[cfg(feature = "test-support")]
pub use skill_recovery::RecoveryPreflightObserver;
pub use skill_recovery::{
    SkillRecoveryCoordinator, SkillRecoveryExecution, SkillTacticEffect, SkillTacticEvidence,
};

#[doc(hidden)]
#[async_trait]
pub trait ExecutionPhaseObserver: Send + Sync {
    async fn durable_phase_reached(&self, phase: CommandPhase);
}

/// A description phrased as the instruction a vision provider answers: a
/// bare noun phrase ("sign in button") draws an abstention where "Locate the
/// sign in button" draws a pick.
fn locate_instruction(description: &str) -> String {
    let description = description.trim();
    let rest = description
        .strip_prefix("the ")
        .or_else(|| description.strip_prefix("The "))
        .unwrap_or(description);
    format!("Locate the {rest}")
}

/// A worker failure folded into the runtime error canon. A browser that is
/// gone is an unreachable engine with a recovery path, never an opaque
/// internal failure. The "browser launch failed:" lead is the diagnostic the
/// MCP gateway lets through to the caller.
/// Writes a session's policy to a worker before the worker opens anything.
async fn apply_session_settings(
    settings: &dyn worker_pool::SessionSettings,
    gate: &SessionGate,
) -> Result<(), types::CommandError> {
    settings.set_fingerprint_enabled(gate.fingerprint).await?;
    settings.set_humanization_enabled(gate.humanize).await?;
    settings
        .set_extension_windows_enabled(gate.extension_windows)
        .await?;
    settings.set_page_errors_enabled(gate.page_errors).await
}

fn worker_command_error(error: types::CommandError) -> RuntimeError {
    if worker_pool::is_browser_gone_error(&error) {
        RuntimeError::EngineUnreachable(format!(
            "browser launch failed: {}",
            worker_pool::BROWSER_GONE_MESSAGE
        ))
    } else {
        RuntimeError::Command(error)
    }
}

#[derive(Default)]
struct PageRegistry {
    pages: HashMap<PageId, PageState>,
    closed: HashMap<PageId, SessionId>,
}

#[derive(Clone, Default)]
pub struct PageRuntime {
    inner: Arc<RwLock<PageRegistry>>,
    journal: Option<Arc<dyn CommandJournal>>,
    workers: Option<Arc<WorkerPool>>,
    checkpoints: Option<CheckpointStore>,
    adaptive: AdaptivePageEngine,
    phase_observer: Option<Arc<dyn ExecutionPhaseObserver>>,
    /// Page structure retained for context-node answers. Never optional: the graph is inert
    /// until something records into it, and an `Option` would add a branch to the one path
    /// where forgetting to invalidate is the bug.
    context: Arc<ContextGraph>,
    /// Durable promotion sink. `None` unless the runtime's engine selection
    /// carries a durable profile identity (Firefox companion); Chromium
    /// sessions never promote.
    promotion: Option<Arc<ContextPromotion>>,
    /// `navigate` accepts `file://` URLs only when set.
    allow_file_urls: bool,
}

impl PageRuntime {
    /// The context graph this runtime records page structure into.
    pub fn context(&self) -> &Arc<ContextGraph> {
        &self.context
    }

    pub fn new(journal: Arc<dyn CommandJournal>, workers: Arc<WorkerPool>) -> Self {
        Self::new_adaptive(journal, workers, None, AdaptivePageEngine::browser_only())
    }

    pub fn new_with_checkpoints(
        journal: Arc<dyn CommandJournal>,
        workers: Arc<WorkerPool>,
        checkpoints: CheckpointStore,
    ) -> Self {
        Self::new_adaptive(
            journal,
            workers,
            Some(checkpoints),
            AdaptivePageEngine::browser_only(),
        )
    }

    pub fn new_adaptive(
        journal: Arc<dyn CommandJournal>,
        workers: Arc<WorkerPool>,
        checkpoints: Option<CheckpointStore>,
        adaptive: AdaptivePageEngine,
    ) -> Self {
        Self {
            inner: Arc::default(),
            journal: Some(journal),
            workers: Some(workers),
            checkpoints,
            adaptive,
            phase_observer: None,
            context: Arc::new(ContextGraph::new()),
            promotion: None,
            allow_file_urls: false,
        }
    }

    /// Lets `navigate` open `file://` URLs.
    pub fn with_file_urls_allowed(mut self) -> Self {
        self.allow_file_urls = true;
        self
    }

    #[doc(hidden)]
    pub fn with_execution_phase_observer(
        mut self,
        observer: Arc<dyn ExecutionPhaseObserver>,
    ) -> Self {
        self.phase_observer = Some(observer);
        self
    }

    /// Attaches the durable context promotion sink (Firefox-companion
    /// runtimes only; see [`ContextPromotion`]).
    pub fn with_context_promotion(mut self, promotion: Arc<ContextPromotion>) -> Self {
        // Share the store with the adaptive engine so `solveChallenge` can
        // read the site-level challenge prior the sink writes.
        self.adaptive =
            std::mem::take(&mut self.adaptive).with_context_store(promotion.store_arc());
        self.promotion = Some(promotion);
        self
    }

    /// The durable promotion sink, if this runtime has one.
    pub fn context_promotion(&self) -> Option<&Arc<ContextPromotion>> {
        self.promotion.as_ref()
    }

    /// Text on the page's screenshot `png`, read once per screenshot while
    /// the page is unchanged; a screenshot of a page that changed is read again.
    pub async fn read_page_text(
        &self,
        page: &PageId,
        png: Vec<u8>,
    ) -> Result<Arc<Vec<perception::TextBox>>, perception::PerceptionError> {
        use sha2::Digest;
        let sha256: [u8; 32] = sha2::Sha256::digest(&png).into();
        if let Some(boxes) = self.context.page_text(page, &sha256) {
            return Ok(boxes);
        }
        let generation = self.context.generation(page);
        let boxes = tokio::task::spawn_blocking(move || perception::read_text(&png))
            .await
            .map_err(|error| perception::PerceptionError::Reader(error.to_string()))??;
        let boxes = Arc::new(boxes);
        if let Some(generation) = generation {
            self.context
                .record_page_text(page, generation, sha256, Arc::clone(&boxes));
        }
        Ok(boxes)
    }

    /// The vision provider a session's node selection resolves to.
    pub fn vision_provider(&self, selection: &NodeSelection) -> Option<Arc<dyn VisionAssist>> {
        self.adaptive.vision_provider(selection)
    }

    /// Asks `assist` which observed control `description` means, from the
    /// controls' labels alone. `None` when the provider needs a screenshot,
    /// abstains, answers under the floor, or the page changed meanwhile.
    pub async fn semantic_ask(
        &self,
        page: &PageId,
        description: &str,
        assist: &dyn VisionAssist,
    ) -> Option<types::ContextAnswer> {
        let window = context::SemanticWindow::capture(&self.context, page, description)?;
        if !window.can_propose() {
            return None;
        }
        let candidates = window
            .targets()
            .iter()
            .map(|target| intent_engine::VisionPromptCandidate {
                role: target.role.clone(),
                name: target.accessible_name.clone(),
                ordinal: None,
            })
            .collect::<Vec<_>>();
        if assist.needs_image("locate", &candidates).await || !window.can_propose() {
            return None;
        }
        let proposal = assist
            .propose(intent_engine::VisionProposeRequest {
                purpose: locate_instruction(description),
                intent_kind: "locate".into(),
                screenshot_png: None,
                corpus_screenshot_png: None,
                stuck: intent_engine::StuckKind::TargetMissing,
                // Labels only: the page URL does not help match a label, and
                // the text tier's pick changes with the port in it.
                context: Some(intent_engine::VisionPromptContext {
                    url: None,
                    candidates,
                    recent_command_kinds: Vec::new(),
                }),
            })
            .await
            .ok()?;
        let intent_engine::VisionAction::ClickCandidate { index } = proposal.action else {
            return None;
        };
        if proposal.confidence < CONTEXT_CONFIDENCE_FLOOR {
            return None;
        }
        Some(types::ContextAnswer {
            target: window.resolve(index as usize)?.clone(),
            confidence: proposal.confidence,
            observed_at: types::ContextObservedAt::Generation {
                generation: window.generation,
            },
            source: Some(types::ContextAnswerSource::Semantic),
        })
    }

    /// Enables proactive vision prefill against this runtime's context graph.
    pub fn with_vision_prefill_enabled(mut self) -> Self {
        self.adaptive =
            std::mem::take(&mut self.adaptive).with_vision_prefill(self.context.clone());
        self
    }

    /// Attaches this runtime's context graph to the adaptive engine so
    /// escalation prompts carry the recent-commands block.
    pub fn with_context_graph_attached(mut self) -> Self {
        self.adaptive = std::mem::take(&mut self.adaptive).with_context_graph(self.context.clone());
        self
    }

    pub(crate) async fn observe_durable_phase(&self, phase: CommandPhase) {
        if let Some(observer) = &self.phase_observer {
            observer.durable_phase_reached(phase).await;
        }
    }

    pub async fn open(&self, req: OpenPageRequest) -> PageState {
        self.register_page(req.session_id).await
    }

    /// Evidence the runtime itself recorded for a command.
    ///
    /// The journal is the only authority: a command that never ran, or never reached a
    /// terminal outcome, returns an error rather than an empty vector.
    pub async fn evidence_for_command(
        &self,
        command_id: CommandId,
    ) -> Result<Vec<Evidence>, RecoveryError> {
        let journal = self
            .journal
            .as_ref()
            .ok_or(RecoveryError::WorkersUnavailable)?;
        let scan = journal
            .history(command_id.clone())
            .await
            .map_err(|_| RecoveryError::CommandOutcomeMissing(command_id.clone()))?;
        if scan.torn_tail || scan.incompatible_records > 0 {
            return Err(RecoveryError::CommandOutcomeMissing(command_id.clone()));
        }
        scan.records
            .into_iter()
            .rev()
            .find_map(|record| match record.outcome {
                Some(CommandOutcome::Completed { evidence, .. })
                | Some(CommandOutcome::NeedsReconciliation { evidence, .. }) => Some(evidence),
                _ => None,
            })
            .ok_or(RecoveryError::CommandOutcomeMissing(command_id))
    }

    /// Journals a finished MCP tool call. It is a diagnostic record, so a failed
    /// write is logged and the call's own result stands.
    pub async fn record_tool_call(&self, call: workflow_journal::ToolCall) {
        let Some(journal) = &self.journal else {
            return;
        };
        if let Err(error) = journal
            .append(workflow_journal::JournalRecord::for_tool_call(call))
            .await
        {
            tracing::warn!(%error, "tool call was not journaled");
        }
    }

    /// The session a command was submitted under, per the runtime's own journal.
    ///
    /// Every command's first journal record (`CommandPhase::Accepted`) stores its
    /// `CommandEnvelope`, so this is available for any command with a journal record.
    ///
    /// Authorization keys on this, never on a caller-supplied session: the journal has no
    /// notion of principal, so a command referenced only by id must be checked against the
    /// session it actually ran under before its evidence is resolved or trusted.
    pub async fn command_session(
        &self,
        command_id: &CommandId,
    ) -> Result<SessionId, RecoveryError> {
        let journal = self
            .journal
            .as_ref()
            .ok_or(RecoveryError::WorkersUnavailable)?;
        let scan = journal
            .history(command_id.clone())
            .await
            .map_err(|_| RecoveryError::CommandOutcomeMissing(command_id.clone()))?;
        if scan.torn_tail || scan.incompatible_records > 0 {
            return Err(RecoveryError::CommandOutcomeMissing(command_id.clone()));
        }
        scan.records
            .iter()
            .find_map(|record| {
                record
                    .envelope
                    .as_ref()
                    .map(|envelope| envelope.session_id.clone())
            })
            .ok_or_else(|| RecoveryError::CommandOutcomeMissing(command_id.clone()))
    }

    pub async fn open_browser(&self, session_id: SessionId) -> Result<PageState, RuntimeError> {
        self.open_browser_with_gate(session_id, &SessionGate::default())
            .await
    }

    /// Opens a page after writing the session's policy to its worker, so the
    /// page's first document already follows that policy.
    pub async fn open_browser_with_gate(
        &self,
        session_id: SessionId,
        gate: &SessionGate,
    ) -> Result<PageState, RuntimeError> {
        let workers = self
            .workers
            .as_ref()
            .ok_or_else(|| RuntimeError::Internal("browser workers are not configured".into()))?;
        let lease = workers
            .lease(session_id.clone())
            .await
            .map_err(|error| RuntimeError::Internal(error.message))?;
        apply_session_settings(
            worker_pool::session_settings_or_default(lease.worker().session_settings()),
            gate,
        )
        .await
        .map_err(worker_command_error)?;
        let page = self.register_page(session_id.clone()).await;
        if let Err(error) = worker_pool::tabs_or_default(lease.worker().tabs())
            .open_page(page.id.clone())
            .await
        {
            // A dead browser wedges every later call with opaque internal
            // errors. Drop it and retry once on a fresh worker instead. The
            // lease must go first: it holds the session's read gate and
            // invalidation needs the write gate.
            if worker_pool::is_dead_worker_error(&error) {
                let failed_worker_id = lease.worker_id();
                drop(lease);
                let _ = workers
                    .invalidate_session_if_worker(&session_id, &failed_worker_id)
                    .await;
                let revived = match workers.lease(session_id).await {
                    Ok(revived) => revived,
                    Err(error) => {
                        self.inner.write().await.pages.remove(&page.id);
                        return Err(RuntimeError::Internal(error.message));
                    }
                };
                if let Err(error) = apply_session_settings(
                    worker_pool::session_settings_or_default(revived.worker().session_settings()),
                    gate,
                )
                .await
                {
                    self.inner.write().await.pages.remove(&page.id);
                    return Err(worker_command_error(error));
                }
                match worker_pool::tabs_or_default(revived.worker().tabs())
                    .open_page(page.id.clone())
                    .await
                {
                    Ok(()) => return Ok(page),
                    Err(retry) => {
                        self.inner.write().await.pages.remove(&page.id);
                        return Err(worker_command_error(retry));
                    }
                }
            }
            self.inner.write().await.pages.remove(&page.id);
            return Err(worker_command_error(error));
        }
        Ok(page)
    }

    pub async fn form_snapshot(
        &self,
        session_id: &SessionId,
        page_id: &PageId,
        max_controls: Option<u32>,
    ) -> Result<types::FormSnapshot, RuntimeError> {
        let page = self
            .inner
            .read()
            .await
            .pages
            .get(page_id)
            .cloned()
            .ok_or_else(|| RuntimeError::NotFound("page".into()))?;
        if &page.session_id != session_id {
            return Err(RuntimeError::NotFound("page".into()));
        }
        let workers = self
            .workers
            .as_ref()
            .ok_or_else(|| RuntimeError::Internal("browser workers are not configured".into()))?;
        let lease = workers
            .lease(session_id.clone())
            .await
            .map_err(|error| RuntimeError::Internal(error.message))?;
        let evidence = worker_pool::observation_or_default(lease.worker().observation())
            .form_snapshot(page_id, max_controls)
            .await
            .map_err(worker_command_error)?;
        evidence
            .into_iter()
            .find_map(|item| match item {
                types::Evidence::FormSnapshot { snapshot } => Some(snapshot),
                _ => None,
            })
            .ok_or_else(|| RuntimeError::Internal("worker omitted form snapshot evidence".into()))
    }

    async fn register_page(&self, session_id: SessionId) -> PageState {
        let page = PageState {
            id: PageId::default(),
            session_id,
            url: None,
            mode: PageMode::Document,
            ready_state: "created".to_string(),
            pending_requests: 0,
        };
        self.inner
            .write()
            .await
            .pages
            .insert(page.id.clone(), page.clone());
        page
    }

    pub(crate) async fn register_page_id(
        &self,
        session_id: SessionId,
        page_id: PageId,
        url: String,
    ) {
        let mut registry = self.inner.write().await;
        if registry.closed.contains_key(&page_id)
            || registry
                .pages
                .get(&page_id)
                .is_some_and(|page| page.session_id != session_id)
        {
            return;
        }
        registry.pages.insert(
            page_id.clone(),
            PageState {
                id: page_id,
                session_id,
                url: (!url.is_empty()).then_some(url),
                mode: PageMode::Document,
                ready_state: "interactive".into(),
                pending_requests: 0,
            },
        );
    }

    pub(crate) async fn close_page(&self, session_id: SessionId, page_id: &PageId) {
        let mut registry = self.inner.write().await;
        if registry
            .pages
            .get(page_id)
            .is_some_and(|page| page.session_id == session_id)
        {
            registry.pages.remove(page_id);
            registry.closed.insert(page_id.clone(), session_id);
        }
    }

    async fn record_confirmed_closed(&self, session_id: &SessionId, closed: &[PageId]) {
        let mut registry = self.inner.write().await;
        for id in closed {
            if registry
                .pages
                .get(id)
                .is_some_and(|page| &page.session_id != session_id)
                || registry
                    .closed
                    .get(id)
                    .is_some_and(|owner| owner != session_id)
            {
                continue;
            }
            if registry.pages.remove(id).is_some() {
                self.context().forget(id);
            }
            registry.closed.insert(id.clone(), session_id.clone());
        }
    }

    /// Returns authoritative membership and confirmed closures for this session.
    pub async fn page_membership(
        &self,
        session_id: &SessionId,
        candidates: &[PageId],
    ) -> (Vec<PageId>, Vec<PageId>) {
        let registry = self.inner.read().await;
        (
            candidates
                .iter()
                .filter(|id| {
                    registry
                        .pages
                        .get(*id)
                        .is_some_and(|page| &page.session_id == session_id)
                })
                .cloned()
                .collect(),
            registry
                .closed
                .iter()
                .filter(|(_, owner)| *owner == session_id)
                .map(|(id, _)| id.clone())
                .collect(),
        )
    }

    pub(crate) async fn sync_listed_pages(
        &self,
        session_id: &SessionId,
        listed: &[types::PageEvidence],
    ) {
        let mut registry = self.inner.write().await;
        for entry in listed {
            if registry.closed.contains_key(&entry.page_id) {
                continue;
            }
            if !registry.pages.contains_key(&entry.page_id) {
                registry.pages.insert(
                    entry.page_id.clone(),
                    PageState {
                        id: entry.page_id.clone(),
                        session_id: session_id.clone(),
                        url: (!entry.url.is_empty()).then(|| entry.url.clone()),
                        mode: PageMode::Document,
                        ready_state: "interactive".into(),
                        pending_requests: 0,
                    },
                );
            }
        }
    }

    /// Remove every registered page owned by `session_id` under one registry
    /// write lock. Session metadata is not authoritative for reclamation: a
    /// failed or interrupted page-registration update can leave it stale.
    pub async fn remove_session_pages(&self, session_id: &SessionId) -> Vec<PageId> {
        let mut registry = self.inner.write().await;
        let mut removed = Vec::new();
        registry.pages.retain(|page_id, page| {
            let keep = &page.session_id != session_id;
            if !keep {
                removed.push(page_id.clone());
            }
            keep
        });
        registry.closed.retain(|_, owner| owner != session_id);
        removed
    }

    pub async fn get(&self, id: &PageId) -> Result<PageState, RuntimeError> {
        self.inner
            .read()
            .await
            .pages
            .get(id)
            .cloned()
            .ok_or_else(|| RuntimeError::NotFound("page".to_string()))
    }

    pub async fn set_url(
        &self,
        id: &PageId,
        url: String,
        ready_state: &str,
    ) -> Result<PageState, RuntimeError> {
        let mut guard = self.inner.write().await;
        let page = guard
            .pages
            .get_mut(id)
            .ok_or_else(|| RuntimeError::NotFound("page".to_string()))?;
        page.url = Some(url);
        page.ready_state = ready_state.to_string();
        Ok(page.clone())
    }
}

#[cfg(test)]
mod lifecycle_tests {
    use super::*;

    #[tokio::test]
    async fn confirmed_close_before_first_registration_blocks_stale_listing() {
        let runtime = PageRuntime::default();
        let owner = SessionId::new();
        let other = SessionId::new();
        let closed = PageId::new();
        let other_page = runtime.register_page(other.clone()).await;
        runtime
            .record_confirmed_closed(&owner, &[closed.clone(), other_page.id.clone()])
            .await;
        runtime
            .sync_listed_pages(
                &owner,
                &[types::PageEvidence {
                    page_id: closed.clone(),
                    url: "https://example.test".into(),
                    title: String::new(),
                }],
            )
            .await;
        assert!(runtime.get(&closed).await.is_err());
        assert_eq!(runtime.get(&other_page.id).await.unwrap().session_id, other);
        let (_, tombstones) = runtime.page_membership(&owner, &[]).await;
        assert!(tombstones.contains(&closed));
        assert!(!tombstones.contains(&other_page.id));
    }
}
