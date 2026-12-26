use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use companion_protocol::BrowserEngine;
use session_manager::SessionManager;
use types::{
    CommandError, CreateSessionRequest, ExecutionPolicy, RuntimeError, SessionId,
    SkillBrowserEngine, WorkerId,
};
use worker_pool::{
    BrowserWorker, BrowserWorkerSelector, EnginePreference, FactoryRegistration,
    RequiredCapabilities, SelectedWorkerFactory, WorkerFactory, WorkerPool,
};

struct LifecycleWorker {
    id: WorkerId,
    profile: PathBuf,
    closed: Arc<AtomicBool>,
}

#[async_trait]
impl BrowserWorker for LifecycleWorker {
    fn worker_id(&self) -> WorkerId {
        self.id.clone()
    }

    fn profile_dir(&self) -> &Path {
        &self.profile
    }

    async fn close(&self) -> Result<(), CommandError> {
        self.closed.store(true, Ordering::SeqCst);
        Ok(())
    }
}

struct LifecycleFactory {
    closed: Arc<AtomicBool>,
}

#[async_trait]
impl WorkerFactory for LifecycleFactory {
    async fn launch(&self, session_id: &SessionId) -> Result<Arc<dyn BrowserWorker>, CommandError> {
        Ok(Arc::new(LifecycleWorker {
            id: WorkerId::new(),
            profile: PathBuf::from(format!("/profiles/{}", session_id.0)),
            closed: self.closed.clone(),
        }))
    }
}

#[tokio::test]
async fn session_owns_worker_from_creation_through_delete() {
    let closed = Arc::new(AtomicBool::new(false));
    let pool = Arc::new(WorkerPool::new(
        8,
        Arc::new(LifecycleFactory {
            closed: closed.clone(),
        }),
    ));
    let manager = SessionManager::new(pool.clone());
    let session = manager
        .create(CreateSessionRequest {
            profile: "default".into(),
            proxy: None,
            execution_policy: Default::default(),
            zigzagzig: false,
        })
        .await
        .unwrap();

    assert_eq!(pool.active_workers().await, 1);
    manager.delete(&session.id).await.unwrap();
    assert_eq!(pool.active_workers().await, 0);
    assert!(closed.load(Ordering::SeqCst));
}

#[tokio::test]
async fn a_restarted_manager_names_the_sessions_and_pages_the_previous_one_held() {
    let storage = tempfile::tempdir().unwrap();
    let ledger = storage.path().join("sessions.json");
    let pool = Arc::new(WorkerPool::new(
        8,
        Arc::new(LifecycleFactory {
            closed: Arc::default(),
        }),
    ));
    let manager = SessionManager::new(pool).with_ledger(ledger.clone());
    let request = || CreateSessionRequest {
        profile: "default".into(),
        proxy: None,
        execution_policy: Default::default(),
        zigzagzig: false,
    };
    let held = manager.create(request()).await.unwrap();
    let closed = manager.create(request()).await.unwrap();
    let page = types::PageId::new();
    manager.add_page(&held.id, page.clone()).await.unwrap();
    manager.record_owner(&held.id, "owner-a".into()).await;
    manager.delete(&closed.id).await.unwrap();
    // The runtime stops without closing `held`; the next one opens the same storage.
    drop(manager);

    // A runtime that opens its storage but fails before serving must not
    // consume the snapshot that the next startup needs.
    drop(SessionManager::default().with_ledger(ledger.clone()));
    let restarted = SessionManager::default().with_ledger(ledger.clone());
    assert!(restarted.list().await.is_empty());
    restarted.activate_ledger().await;
    let lost = restarted.lost_sessions(None);
    assert_eq!(
        lost,
        vec![types::LostSession {
            session_id: held.id.clone(),
            page_ids: vec![page],
        }]
    );
    assert_eq!(restarted.lost_sessions(Some("owner-a")), lost);
    assert!(restarted.lost_sessions(Some("owner-b")).is_empty());
    // Each runtime names only what the one before it held.
    drop(restarted);
    let again = SessionManager::default().with_ledger(ledger);
    assert!(again.lost_sessions(None).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn concurrent_owner_updates_all_survive_restart() {
    let storage = tempfile::tempdir().unwrap();
    let ledger = storage.path().join("sessions.json");
    let manager = SessionManager::default().with_ledger(ledger.clone());
    let mut sessions = Vec::new();
    for _ in 0..32 {
        let session = manager
            .create(CreateSessionRequest {
                profile: "default".into(),
                proxy: None,
                execution_policy: Default::default(),
                zigzagzig: false,
            })
            .await
            .unwrap();
        sessions.push(session.id);
    }

    let barrier = Arc::new(tokio::sync::Barrier::new(sessions.len()));
    let mut updates = tokio::task::JoinSet::new();
    for (i, id) in sessions.iter().cloned().enumerate() {
        let manager = manager.clone();
        let barrier = barrier.clone();
        updates.spawn(async move {
            barrier.wait().await;
            manager.record_owner(&id, format!("owner-{i}")).await;
        });
    }
    while let Some(update) = updates.join_next().await {
        update.unwrap();
    }

    drop(manager);
    let restarted = SessionManager::default().with_ledger(ledger);
    for (i, id) in sessions.iter().enumerate() {
        let lost = restarted.lost_sessions(Some(&format!("owner-{i}")));
        assert_eq!(
            lost,
            [types::LostSession {
                session_id: id.clone(),
                page_ids: vec![],
            }]
        );
    }
}

fn engine_request(engine: SkillBrowserEngine) -> CreateSessionRequest {
    CreateSessionRequest {
        profile: "default".into(),
        proxy: None,
        execution_policy: ExecutionPolicy {
            engine: Some(engine),
            ..Default::default()
        },
        zigzagzig: false,
    }
}

struct NamedProfileFactory(&'static str);

#[async_trait]
impl WorkerFactory for NamedProfileFactory {
    async fn launch(
        &self,
        _session_id: &SessionId,
    ) -> Result<Arc<dyn BrowserWorker>, CommandError> {
        Ok(Arc::new(LifecycleWorker {
            id: WorkerId::new(),
            profile: PathBuf::from(self.0),
            closed: Arc::new(AtomicBool::new(false)),
        }))
    }
}

fn engine_registration(name: &'static str, engine: BrowserEngine) -> FactoryRegistration {
    FactoryRegistration::negotiated(engine, None, Arc::new(NamedProfileFactory(name)))
}

#[tokio::test]
async fn an_unavailable_engine_declines_session_creation() {
    let pool = Arc::new(WorkerPool::new(
        8,
        Arc::new(LifecycleFactory {
            closed: Arc::new(AtomicBool::new(false)),
        }),
    ));
    let manager = SessionManager::new(pool.clone());

    let error = manager
        .create(engine_request(SkillBrowserEngine::Firefox))
        .await
        .unwrap_err();

    assert!(
        matches!(&error, RuntimeError::InvalidRequest(detail)
            if detail.contains("executionPolicy.engine") && detail.contains("bobby engine")),
        "{error:?}"
    );
    assert!(manager.list().await.is_empty());
    assert_eq!(pool.active_workers().await, 0);
}

#[tokio::test]
async fn closing_a_session_drops_its_engine_choice() {
    let selector = Arc::new(BrowserWorkerSelector::new(
        vec![
            engine_registration("chromium", BrowserEngine::Chromium),
            engine_registration("firefox", BrowserEngine::Firefox),
        ],
        RequiredCapabilities::default(),
    ));
    let pool = Arc::new(WorkerPool::new(
        8,
        Arc::new(SelectedWorkerFactory::new(
            selector,
            EnginePreference::ManagedChromium,
        )),
    ));
    let manager = SessionManager::new(pool.clone());
    let session = manager
        .create(engine_request(SkillBrowserEngine::Firefox))
        .await
        .unwrap();
    assert_eq!(
        pool.lease(session.id.clone()).await.unwrap().profile_dir(),
        Path::new("firefox")
    );

    manager.delete(&session.id).await.unwrap();

    assert_eq!(
        pool.lease(session.id.clone()).await.unwrap().profile_dir(),
        Path::new("chromium")
    );
}

#[tokio::test]
async fn thirty_two_warm_sessions_remain_addressable_with_eight_active_slots() {
    let pool = Arc::new(WorkerPool::new(
        8,
        Arc::new(LifecycleFactory {
            closed: Arc::new(AtomicBool::new(false)),
        }),
    ));
    let manager = SessionManager::new(pool.clone());
    let mut created = Vec::new();
    for index in 0..32 {
        created.push(
            tokio::time::timeout(
                std::time::Duration::from_millis(100),
                manager.create(CreateSessionRequest {
                    profile: format!("warm-{index}"),
                    proxy: None,
                    execution_policy: Default::default(),
                    zigzagzig: false,
                }),
            )
            .await
            .expect("warm session creation retained an active-work permit")
            .unwrap(),
        );
    }
    assert_eq!(manager.list().await.len(), 32);
    assert_eq!(pool.active_workers().await, 32);
    for session in created {
        assert_eq!(
            manager.get(&session.id).await.unwrap().profile,
            session.profile
        );
    }
}

struct FailingCloseWorker {
    id: WorkerId,
}

#[async_trait]
impl BrowserWorker for FailingCloseWorker {
    fn worker_id(&self) -> WorkerId {
        self.id.clone()
    }

    fn profile_dir(&self) -> &Path {
        Path::new("/profiles/failing")
    }

    async fn close(&self) -> Result<(), CommandError> {
        Err(CommandError {
            code: types::ErrorCode::BrowserCommandFailed,
            message: "close refused".into(),
            layer: types::ErrorLayer::Driver,
            retryable: true,
        })
    }
}

struct FailingCloseFactory;

#[async_trait]
impl WorkerFactory for FailingCloseFactory {
    async fn launch(&self, _: &SessionId) -> Result<Arc<dyn BrowserWorker>, CommandError> {
        Ok(Arc::new(FailingCloseWorker {
            id: WorkerId::new(),
        }))
    }
}

#[tokio::test]
async fn failed_release_still_unregisters_the_session() {
    let pool = Arc::new(WorkerPool::new(8, Arc::new(FailingCloseFactory)));
    let manager = SessionManager::new(pool);
    let session = manager
        .create(CreateSessionRequest {
            profile: "default".into(),
            proxy: None,
            execution_policy: Default::default(),
            zigzagzig: false,
        })
        .await
        .unwrap();

    // The pool has already dropped the worker, so a refused browser close
    // must not keep a closed session listed.
    manager.delete(&session.id).await.unwrap();
    assert!(manager.get(&session.id).await.is_err());
}

struct DeadlineFactory;

#[async_trait]
impl WorkerFactory for DeadlineFactory {
    async fn launch(&self, _: &SessionId) -> Result<Arc<dyn BrowserWorker>, CommandError> {
        Err(CommandError {
            code: types::ErrorCode::DeadlineExceeded,
            message: "BiDi connection deadline exceeded".into(),
            layer: types::ErrorLayer::Driver,
            retryable: true,
        })
    }
}

#[tokio::test]
async fn a_launch_deadline_keeps_the_allowlisted_launch_diagnostic() {
    let pool = Arc::new(WorkerPool::new(8, Arc::new(DeadlineFactory)));
    let manager = SessionManager::new(pool);
    let error = manager
        .create(CreateSessionRequest {
            profile: "default".into(),
            proxy: None,
            execution_policy: Default::default(),
            zigzagzig: false,
        })
        .await
        .expect_err("a launch deadline must fail session creation");
    let types::RuntimeError::EngineUnreachable(message) = error else {
        panic!("expected EngineUnreachable, got {error:?}");
    };
    assert_eq!(
        message,
        "browser launch failed: BiDi connection deadline exceeded"
    );
}

#[tokio::test]
async fn a_headless_refusal_keeps_the_allowlisted_policy_diagnostic() {
    let selector = Arc::new(BrowserWorkerSelector::new(
        vec![engine_registration("chromium", BrowserEngine::Chromium)],
        RequiredCapabilities::default(),
    ));
    let pool = Arc::new(WorkerPool::new(
        8,
        Arc::new(SelectedWorkerFactory::new(
            selector,
            EnginePreference::ManagedChromium,
        )),
    ));
    let manager = SessionManager::new(pool);
    let error = manager
        .create(CreateSessionRequest {
            profile: "default".into(),
            proxy: None,
            execution_policy: ExecutionPolicy {
                headless: true,
                ..Default::default()
            },
            zigzagzig: false,
        })
        .await
        .expect_err("a worker that cannot run headless refuses the session");
    let RuntimeError::InvalidRequest(message) = error else {
        panic!("expected InvalidRequest, got {error:?}");
    };
    assert_eq!(
        message,
        "executionPolicy.headless refused: this browser worker cannot launch a session headless; \
         use a Chromium session"
    );
}

#[tokio::test]
async fn headless_refusals_during_engine_selection_keep_the_policy_diagnostic() {
    let selector = Arc::new(BrowserWorkerSelector::new(
        vec![engine_registration("firefox", BrowserEngine::Firefox)],
        RequiredCapabilities::default(),
    ));
    let pool = Arc::new(WorkerPool::new(
        8,
        Arc::new(SelectedWorkerFactory::new(
            selector,
            EnginePreference::for_engine(SkillBrowserEngine::Firefox),
        )),
    ));
    let manager = SessionManager::new(pool.clone());
    for (engine, diagnostic) in [
        (
            Some(SkillBrowserEngine::Firefox),
            "executionPolicy.headless refused: executionPolicy.headless runs the session on \
             Chromium; drop engine firefox or headless",
        ),
        (
            None,
            "executionPolicy.headless refused: executionPolicy.engine Chromium is not available \
             in this runtime; run `bobby engine` to see the engines it can use",
        ),
        (
            Some(SkillBrowserEngine::Chromium),
            "executionPolicy.headless refused: executionPolicy.engine Chromium is not available \
             in this runtime; run `bobby engine` to see the engines it can use",
        ),
    ] {
        let error = manager
            .create(CreateSessionRequest {
                profile: "default".into(),
                proxy: None,
                execution_policy: ExecutionPolicy {
                    engine,
                    headless: true,
                    ..Default::default()
                },
                zigzagzig: false,
            })
            .await
            .expect_err("headless requires an available Chromium engine");
        assert!(
            matches!(&error, RuntimeError::InvalidRequest(message) if message == diagnostic),
            "{error:?}"
        );
    }
    assert!(manager.list().await.is_empty());
    assert_eq!(pool.active_workers().await, 0);
}
