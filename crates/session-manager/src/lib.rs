use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;
use types::{
    CreateSessionRequest, ExecutionPolicy, LostSession, PageId, RuntimeError, SessionId,
    SessionState,
};
use worker_pool::{choose_session_engine, WorkerPool};

/// Longest a session close waits on browser-side teardown before it unregisters
/// the session anyway.
const DEFAULT_RELEASE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone)]
pub struct SessionManager {
    inner: Arc<RwLock<HashMap<SessionId, SessionState>>>,
    workers: Option<Arc<WorkerPool>>,
    release_timeout: Duration,
    ledger: Option<Arc<Ledger>>,
}

/// The live sessions on disk, rewritten on every change, so the next runtime
/// can name the sessions this one held when it stopped.
struct Ledger {
    path: PathBuf,
    owners: std::sync::Mutex<HashMap<SessionId, String>>,
    lost: Vec<LedgerEntry>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LedgerEntry {
    session_id: SessionId,
    #[serde(default)]
    page_ids: Vec<PageId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    owner: Option<String>,
}

impl Ledger {
    fn write(&self, sessions: &HashMap<SessionId, SessionState>) {
        let owners = self
            .owners
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let entries: Vec<LedgerEntry> = sessions
            .values()
            .map(|session| LedgerEntry {
                session_id: session.id.clone(),
                page_ids: session.page_ids.clone(),
                owner: owners.get(&session.id).cloned(),
            })
            .collect();
        // Owner updates can share the sessions read lock. Keep the ownership
        // snapshot locked through replacement so older writes cannot land last.
        let written = serde_json::to_vec(&entries)
            .map_err(std::io::Error::other)
            .and_then(|bytes| {
                let parent = self
                    .path
                    .parent()
                    .filter(|parent| !parent.as_os_str().is_empty())
                    .unwrap_or_else(|| Path::new("."));
                std::fs::create_dir_all(parent)?;
                let mut staged = tempfile::NamedTempFile::new_in(parent)?;
                staged.write_all(&bytes)?;
                staged.persist(&self.path).map_err(|error| error.error)?;
                Ok(())
            });
        drop(owners);
        if let Err(error) = written {
            tracing::warn!(%error, path = %self.path.display(), "session.ledger_write_failed");
        }
    }
}

impl Default for SessionManager {
    fn default() -> Self {
        Self {
            inner: Arc::default(),
            workers: None,
            release_timeout: DEFAULT_RELEASE_TIMEOUT,
            ledger: None,
        }
    }
}

impl SessionManager {
    pub fn new(workers: Arc<WorkerPool>) -> Self {
        Self {
            workers: Some(workers),
            ..Self::default()
        }
    }

    pub fn with_release_timeout(mut self, release_timeout: Duration) -> Self {
        self.release_timeout = release_timeout;
        self
    }

    /// Reads the previous runtime's sessions for [`Self::lost_sessions`].
    /// The snapshot stays on disk until startup succeeds or live sessions change.
    pub fn with_ledger(mut self, path: PathBuf) -> Self {
        let lost: Vec<LedgerEntry> = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|error| {
                tracing::warn!(%error, path = %path.display(), "session.ledger_unreadable");
                Vec::new()
            }),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => {
                tracing::warn!(%error, path = %path.display(), "session.ledger_unreadable");
                Vec::new()
            }
        };
        for entry in &lost {
            tracing::warn!(
                session_id = %entry.session_id.0,
                pages = entry.page_ids.len(),
                "session.lost_on_restart"
            );
        }
        self.ledger = Some(Arc::new(Ledger {
            path,
            owners: Default::default(),
            lost,
        }));
        self
    }

    /// Starts recording this runtime after its listeners and adapters are ready.
    /// The previous snapshot remains available in memory for this runtime.
    pub async fn activate_ledger(&self) {
        if let Some(ledger) = &self.ledger {
            let sessions = self.inner.read().await;
            ledger.write(&sessions);
        }
    }

    /// Sessions the previous runtime held when it stopped, with their pages.
    /// `owner` keeps only the sessions recorded for that owner.
    pub fn lost_sessions(&self, owner: Option<&str>) -> Vec<LostSession> {
        self.ledger
            .iter()
            .flat_map(|ledger| ledger.lost.iter())
            .filter(|entry| owner.is_none() || entry.owner.as_deref() == owner)
            .map(|entry| LostSession {
                session_id: entry.session_id.clone(),
                page_ids: entry.page_ids.clone(),
            })
            .collect()
    }

    /// Records who owns `id`, so a later runtime reports it only to that owner.
    pub async fn record_owner(&self, id: &SessionId, owner: String) {
        let Some(ledger) = &self.ledger else {
            return;
        };
        let sessions = self.inner.read().await;
        if !sessions.contains_key(id) {
            return;
        }
        ledger
            .owners
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(id.clone(), owner);
        ledger.write(&sessions);
    }

    fn persist(&self, sessions: &HashMap<SessionId, SessionState>) {
        if let Some(ledger) = &self.ledger {
            ledger.write(sessions);
        }
    }

    pub async fn create(&self, req: CreateSessionRequest) -> Result<SessionState, RuntimeError> {
        let now = types::WireTimestamp::now();
        // Godmode: a zigzagzig session forces every capability on — the
        // ladder escalates into vision solving, so the session must be
        // allowed to use what the ladder reaches for.
        let execution_policy = if req.zigzagzig {
            ExecutionPolicy {
                javascript_evaluation: true,
                vision_assist: true,
                fingerprint: true,
                humanize: true,
                ..req.execution_policy
            }
        } else {
            req.execution_policy
        };
        let session = SessionState {
            id: SessionId::default(),
            profile: req.profile,
            proxy: req.proxy,
            page_ids: Vec::new(),
            created_at: now,
            last_used_at: now,
            execution_policy,
            zigzagzig: req.zigzagzig,
        };
        if let Some(workers) = &self.workers {
            let policy = &session.execution_policy;
            let engine_policy_error = |detail: String| {
                // The MCP gateway recognizes this lead on headless session refusals.
                RuntimeError::InvalidRequest(if policy.headless {
                    format!("executionPolicy.headless refused: {detail}")
                } else {
                    detail
                })
            };
            if policy.headless && policy.engine == Some(types::SkillBrowserEngine::Firefox) {
                return Err(engine_policy_error(
                    "executionPolicy.headless runs the session on Chromium; drop engine firefox \
                     or headless"
                        .into(),
                ));
            }
            let engine = policy.engine.or(policy
                .headless
                .then_some(types::SkillBrowserEngine::Chromium));
            if let Some(engine) = engine {
                let chosen =
                    choose_session_engine(config::BrowserSelectionConfig::default(), Some(engine))
                        .map_err(|error| RuntimeError::InvalidRequest(error.to_string()))?;
                workers
                    .pin_session_engine(&session.id, chosen.preference)
                    .await
                    .map_err(|_| {
                        engine_policy_error(format!(
                            "executionPolicy.engine {engine:?} is not available in this runtime; \
                             run `bobby engine` to see the engines it can use"
                        ))
                    })?;
            }
            if policy.headless {
                if let Err(error) = workers.require_headless(&session.id).await {
                    workers.forget_session_engine(&session.id).await;
                    return Err(engine_policy_error(error.message));
                }
            }
            if let Err(error) = workers.lease(session.id.clone()).await {
                workers.forget_session_engine(&session.id).await;
                return Err(
                    if error.code == types::ErrorCode::BrowserLaunchFailed
                        || error.code == types::ErrorCode::DeadlineExceeded
                    {
                        // Keep the diagnostic prefix leading the message: the MCP
                        // gateway allowlists it by prefix before letting any runtime
                        // detail cross to an external agent. Preserve the concrete
                        // factory/companion/lease error body after the prefix.
                        RuntimeError::EngineUnreachable(format!(
                            "browser launch failed: {}",
                            error.message
                        ))
                    } else {
                        RuntimeError::Internal(error.message)
                    },
                );
            }
        }
        let mut sessions = self.inner.write().await;
        sessions.insert(session.id.clone(), session.clone());
        self.persist(&sessions);
        drop(sessions);
        tracing::info!(session_id = %session.id.0, "session.created");
        Ok(session)
    }

    pub async fn delete(&self, id: &SessionId) -> Result<(), RuntimeError> {
        self.remove_session(id, None)
            .await
            .map(|_| ())
            .ok_or_else(|| RuntimeError::NotFound("session".into()))
    }

    async fn remove_session(
        &self,
        id: &SessionId,
        idle_cutoff: Option<(types::WireTimestamp, jiff::SignedDuration)>,
    ) -> Option<SessionState> {
        let mut sessions = self.inner.write().await;
        if let Some((now, ttl)) = idle_cutoff {
            let session = sessions.get(id)?;
            if now.duration_since(session.last_used_at) < ttl {
                return None;
            }
        }
        let session = sessions.remove(id)?;
        if let Some(ledger) = &self.ledger {
            ledger
                .owners
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .remove(id);
        }
        self.persist(&sessions);
        drop(sessions);

        // The session is unregistered whatever the browser does: a dead or hung
        // browser must not keep a closed session listed and holding capacity.
        if let Some(workers) = &self.workers {
            match tokio::time::timeout(self.release_timeout, workers.release_session(id)).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => tracing::warn!(
                    session_id = %id.0,
                    error = %error.message,
                    "session.release_failed"
                ),
                Err(_) => tracing::warn!(session_id = %id.0, "session.release_timed_out"),
            }
            workers.forget_session_engine(id).await;
        }
        tracing::info!(session_id = %id.0, "session.deleted");
        Some(session)
    }

    /// Passive inspection never leases or launches a worker.
    pub async fn feature_observation(
        &self,
        id: &SessionId,
    ) -> Option<worker_pool::WorkerFeatureObservation> {
        match &self.workers {
            Some(workers) => workers.feature_observation(id).await,
            None => None,
        }
    }

    pub async fn list(&self) -> Vec<SessionState> {
        self.inner.read().await.values().cloned().collect()
    }

    pub async fn get(&self, id: &SessionId) -> Result<SessionState, RuntimeError> {
        self.inner
            .read()
            .await
            .get(id)
            .cloned()
            .ok_or_else(|| RuntimeError::NotFound("session".to_string()))
    }

    pub async fn touch(&self, id: &SessionId) {
        if let Some(session) = self.inner.write().await.get_mut(id) {
            session.last_used_at = types::WireTimestamp::now();
        }
    }

    pub async fn reap_idle_at(
        &self,
        max_idle: Duration,
        now: types::WireTimestamp,
    ) -> Vec<(SessionId, Vec<PageId>)> {
        let Ok(ttl) = jiff::SignedDuration::try_from(max_idle) else {
            return Vec::new();
        };
        let expired: Vec<SessionId> = {
            let sessions = self.inner.read().await;
            sessions
                .values()
                .filter(|session| now.duration_since(session.last_used_at) >= ttl)
                .map(|session| session.id.clone())
                .collect()
        };
        let mut reaped = Vec::new();
        for id in expired {
            if let Some(session) = self.remove_session(&id, Some((now, ttl))).await {
                tracing::info!(session_id = %id.0, "session.idle_reaped");
                reaped.push((id, session.page_ids));
            }
        }
        reaped
    }

    pub async fn add_page(&self, id: &SessionId, page_id: PageId) -> Result<(), RuntimeError> {
        let mut guard = self.inner.write().await;
        let session = guard
            .get_mut(id)
            .ok_or_else(|| RuntimeError::NotFound("session".to_string()))?;
        let added = !session.page_ids.contains(&page_id);
        if added {
            session.page_ids.push(page_id);
        }
        session.last_used_at = types::WireTimestamp::now();
        if added {
            self.persist(&guard);
        }
        Ok(())
    }

    pub async fn sync_pages(
        &self,
        id: &SessionId,
        live: &[PageId],
        closed: &[PageId],
    ) -> Result<(), RuntimeError> {
        use std::collections::HashSet;
        let mut guard = self.inner.write().await;
        let session = guard
            .get_mut(id)
            .ok_or_else(|| RuntimeError::NotFound("session".into()))?;
        let closed: HashSet<_> = closed.iter().collect();
        let before = session.page_ids.clone();
        session.page_ids.retain(|page| !closed.contains(page));
        let mut known: HashSet<_> = session.page_ids.iter().cloned().collect();
        for page in live {
            if !closed.contains(page) && known.insert(page.clone()) {
                session.page_ids.push(page.clone());
            }
        }
        session.last_used_at = types::WireTimestamp::now();
        if session.page_ids != before {
            self.persist(&guard);
        }
        Ok(())
    }

    pub async fn remove_page(&self, id: &SessionId, page_id: &PageId) -> Result<(), RuntimeError> {
        let mut guard = self.inner.write().await;
        let session = guard
            .get_mut(id)
            .ok_or_else(|| RuntimeError::NotFound("session".to_string()))?;
        let before = session.page_ids.len();
        session.page_ids.retain(|candidate| candidate != page_id);
        session.last_used_at = types::WireTimestamp::now();
        if session.page_ids.len() != before {
            self.persist(&guard);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reap_idle_removes_expired_sessions_and_keeps_touched_ones() {
        let manager = SessionManager::default();
        let req = || CreateSessionRequest {
            profile: "default".into(),
            proxy: None,
            execution_policy: ExecutionPolicy::default(),
            zigzagzig: false,
        };
        let s1 = manager.create(req()).await.unwrap();
        let s2 = manager.create(req()).await.unwrap();
        let p1 = PageId::new();
        manager.add_page(&s1.id, p1.clone()).await.unwrap();

        let future = types::WireTimestamp::now() + jiff::SignedDuration::from_secs(600);
        let kept = manager
            .reap_idle_at(Duration::from_secs(1_800), future)
            .await;
        assert!(kept.is_empty());
        assert_eq!(manager.list().await.len(), 2);

        {
            let mut sessions = manager.inner.write().await;
            sessions.get_mut(&s1.id).unwrap().last_used_at =
                types::WireTimestamp::now() - jiff::SignedDuration::from_secs(3_600);
        }
        manager.touch(&s2.id).await;
        assert!(manager
            .reap_idle_at(
                Duration::from_secs(i64::MAX as u64),
                types::WireTimestamp::now()
            )
            .await
            .is_empty());

        let reaped = manager
            .reap_idle_at(Duration::from_secs(1_800), types::WireTimestamp::now())
            .await;
        assert_eq!(reaped.len(), 1);
        assert_eq!(reaped[0].0, s1.id);
        assert_eq!(reaped[0].1, vec![p1]);
        assert!(manager.get(&s1.id).await.is_err());
        assert!(manager.get(&s2.id).await.is_ok());
    }
}
