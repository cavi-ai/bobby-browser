use std::{collections::HashMap, sync::Arc, time::Duration};

use async_trait::async_trait;
use companion_protocol::{BrowserEngine, CompanionCapabilities};
use tokio::sync::Mutex;
use types::{CommandError, ProfileId, SessionId, SkillBrowserEngine};

use crate::{policy_error, BrowserWorker, WorkerFactory};

pub const DEFAULT_REPLACEMENT_CLEANUP_TIMEOUT: Duration = Duration::from_secs(5);

/// Outer bound for first-lease `factory.launch`. Kept under typical host MCP
/// tool timeouts (~80-90s) so a hung Firefox companion/BiDi path fails closed
/// with a structured BrowserLaunchFailed instead of an empty tool result.
pub const DEFAULT_LEASE_LAUNCH_TIMEOUT: Duration = Duration::from_secs(45);

type SessionSelection = Arc<Mutex<Option<Arc<dyn WorkerFactory>>>>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnginePreference {
    ManagedChromium,
    Exact {
        engine: BrowserEngine,
        profile_id: Option<ProfileId>,
    },
    Prefer {
        engines: Vec<BrowserEngine>,
    },
}

impl Default for EnginePreference {
    fn default() -> Self {
        Self::Exact {
            engine: BrowserEngine::Firefox,
            profile_id: None,
        }
    }
}

impl EnginePreference {
    /// Any worker registered for `engine`.
    pub fn for_engine(engine: SkillBrowserEngine) -> Self {
        let engine = match engine {
            SkillBrowserEngine::Firefox => BrowserEngine::Firefox,
            SkillBrowserEngine::Chromium => BrowserEngine::Chromium,
            SkillBrowserEngine::WebKit => BrowserEngine::WebKit,
        };
        Self::Prefer {
            engines: vec![engine],
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RequiredCapabilities {
    pub observe: bool,
    pub navigate: bool,
    pub native_input: bool,
    pub tabs: bool,
    pub frames: bool,
    pub native_dialogs: bool,
}

impl RequiredCapabilities {
    pub fn are_met_by(self, available: &CompanionCapabilities) -> bool {
        (!self.observe || available.observe)
            && (!self.navigate || available.navigate)
            && (!self.native_input || available.native_input)
            && (!self.tabs || available.tabs)
            && (!self.frames || available.frames)
            && (!self.native_dialogs || available.native_dialogs)
    }
}

#[derive(Clone)]
pub struct FactoryRegistration {
    engine: BrowserEngine,
    profile_id: Option<ProfileId>,
    capabilities: Option<CompanionCapabilities>,
    factory: Arc<dyn WorkerFactory>,
}

impl FactoryRegistration {
    pub fn new(
        engine: BrowserEngine,
        profile_id: Option<ProfileId>,
        capabilities: CompanionCapabilities,
        factory: Arc<dyn WorkerFactory>,
    ) -> Self {
        Self {
            engine,
            profile_id,
            capabilities: Some(capabilities),
            factory,
        }
    }

    pub fn negotiated(
        engine: BrowserEngine,
        profile_id: Option<ProfileId>,
        factory: Arc<dyn WorkerFactory>,
    ) -> Self {
        Self {
            engine,
            profile_id,
            capabilities: None,
            factory,
        }
    }

    fn satisfies(&self, required: RequiredCapabilities) -> bool {
        self.capabilities
            .as_ref()
            .is_none_or(|capabilities| required.are_met_by(capabilities))
    }
}

pub struct BrowserWorkerSelector {
    registrations: Vec<FactoryRegistration>,
    required: RequiredCapabilities,
    selected: Arc<Mutex<HashMap<SessionId, SessionSelection>>>,
    replacement_cleanup_timeout: Duration,
}

impl BrowserWorkerSelector {
    pub fn new(registrations: Vec<FactoryRegistration>, required: RequiredCapabilities) -> Self {
        Self::with_replacement_timeout(registrations, required, DEFAULT_REPLACEMENT_CLEANUP_TIMEOUT)
    }

    pub fn with_replacement_timeout(
        registrations: Vec<FactoryRegistration>,
        required: RequiredCapabilities,
        replacement_cleanup_timeout: Duration,
    ) -> Self {
        Self {
            registrations,
            required,
            selected: Arc::new(Mutex::new(HashMap::new())),
            replacement_cleanup_timeout,
        }
    }

    /// Fan graceful teardown out to every registered factory.
    pub async fn shutdown(&self) {
        for registration in &self.registrations {
            registration.factory.shutdown().await;
        }
    }

    pub async fn select(
        &self,
        session_id: &SessionId,
        preference: &EnginePreference,
    ) -> Result<Arc<dyn WorkerFactory>, CommandError> {
        let selection = self.session_selection(session_id).await;
        let mut selected = selection.lock().await;
        if let Some(factory) = selected.as_ref() {
            return Ok(Arc::clone(factory));
        }

        let factory = self.factory_for(preference)?;
        *selected = Some(Arc::clone(&factory));
        Ok(factory)
    }

    pub async fn release_session(&self, session_id: &SessionId) {
        let selection = self.session_selection(session_id).await;
        let selections = Arc::clone(&self.selected);
        let session_id = session_id.clone();
        let cleanup = tokio::spawn(async move {
            let mut selected = selection.lock().await;
            if let Some(factory) = selected.as_ref() {
                factory.release_session(&session_id).await;
            }
            *selected = None;
            drop(selected);

            let mut registered = selections.lock().await;
            let is_current = registered
                .get(&session_id)
                .is_some_and(|current| Arc::ptr_eq(current, &selection));
            let only_registry_and_cleanup = Arc::strong_count(&selection) == 2;
            let state_is_empty = selection
                .try_lock()
                .is_ok_and(|selected| selected.is_none());
            if is_current && only_registry_and_cleanup && state_is_empty {
                registered.remove(&session_id);
            }
        });
        let _ = cleanup.await;
    }

    pub async fn replace_session(
        &self,
        session_id: &SessionId,
        preference: &EnginePreference,
    ) -> Result<Arc<dyn WorkerFactory>, CommandError> {
        let mut replacement = self.start_replacement(session_id, preference).await?;
        match tokio::time::timeout(self.replacement_cleanup_timeout, &mut replacement).await {
            Ok(result) => Ok(result
                .map_err(|error| policy_error(format!("replacement task failed: {error}")))?),
            // The timeout is a reporting deadline, not a cancellation: the
            // task keeps running so the old factory's cleanup completes and
            // the swap lands atomically -- aborting mid-release could serve
            // a half-closed factory to the next select. Concurrent selects
            // block on the selection mutex until cleanup finishes (pinned by
            // replacement_timeout_keeps_selection_unavailable_until_owned_cleanup_finishes).
            Err(_) => Err(replacement_timeout_error()),
        }
    }

    pub fn can_select(&self, preference: &EnginePreference) -> bool {
        !self.find(preference).is_empty()
    }

    #[cfg(feature = "test-support")]
    pub async fn retained_session_count(&self) -> usize {
        self.selected.lock().await.len()
    }

    async fn session_selection(&self, session_id: &SessionId) -> SessionSelection {
        self.selected
            .lock()
            .await
            .entry(session_id.clone())
            .or_insert_with(|| Arc::new(Mutex::new(None)))
            .clone()
    }

    async fn replace_session_to_completion(
        &self,
        session_id: &SessionId,
        preference: &EnginePreference,
    ) -> Result<Arc<dyn WorkerFactory>, CommandError> {
        self.start_replacement(session_id, preference)
            .await?
            .await
            .map_err(|error| policy_error(format!("replacement task failed: {error}")))
    }

    async fn start_replacement(
        &self,
        session_id: &SessionId,
        preference: &EnginePreference,
    ) -> Result<tokio::task::JoinHandle<Arc<dyn WorkerFactory>>, CommandError> {
        let replacement = self.factory_for(preference)?;
        let selection = self.session_selection(session_id).await;
        let session_id = session_id.clone();
        Ok(tokio::spawn(async move {
            let mut selected = selection.lock().await;
            if let Some(previous) = selected.as_ref() {
                previous.release_session(&session_id).await;
            }
            *selected = Some(Arc::clone(&replacement));
            replacement
        }))
    }

    fn find(&self, preference: &EnginePreference) -> Vec<&FactoryRegistration> {
        match preference {
            EnginePreference::ManagedChromium => self
                .registrations
                .iter()
                .filter(|registration| {
                    registration.engine == BrowserEngine::Chromium
                        && registration.profile_id.is_none()
                        && registration.satisfies(self.required)
                })
                .take(1)
                .collect(),
            EnginePreference::Exact { engine, profile_id } => self
                .matching(engine, profile_id.as_ref())
                .into_iter()
                .take(1)
                .collect(),
            EnginePreference::Prefer { engines } => engines
                .iter()
                .flat_map(|engine| self.matching(engine, None))
                .collect(),
        }
    }

    fn factory_for(
        &self,
        preference: &EnginePreference,
    ) -> Result<Arc<dyn WorkerFactory>, CommandError> {
        let registrations = self.find(preference);
        if registrations.is_empty() {
            return Err(policy_error(
                "no browser worker satisfies the requested engine, profile, and capabilities",
            ));
        }
        Ok(Arc::new(PreferenceWorkerFactory {
            factories: registrations
                .into_iter()
                .map(|registration| Arc::clone(&registration.factory))
                .collect(),
            launched: Mutex::new(HashMap::new()),
            launching: Mutex::new(HashMap::new()),
        }))
    }

    fn matching(
        &self,
        engine: &BrowserEngine,
        profile_id: Option<&ProfileId>,
    ) -> Vec<&FactoryRegistration> {
        self.registrations
            .iter()
            .filter(|registration| {
                &registration.engine == engine
                    && profile_id
                        .is_none_or(|wanted| registration.profile_id.as_ref() == Some(wanted))
                    && registration.satisfies(self.required)
            })
            .collect()
    }
}

struct PreferenceWorkerFactory {
    factories: Vec<Arc<dyn WorkerFactory>>,
    launched: Mutex<HashMap<SessionId, Arc<dyn WorkerFactory>>>,
    /// Per-session launch gates: two commands leasing the same session must
    /// not both miss the cache and launch two browsers against one profile
    /// directory (SingletonLock), so the first launch is single-flighted and
    /// the loser re-reads the winner's registration.
    launching: Mutex<HashMap<SessionId, Arc<Mutex<()>>>>,
}

#[async_trait]
impl WorkerFactory for PreferenceWorkerFactory {
    fn enforces_background_firefox_attachment(&self) -> bool {
        !self.factories.is_empty()
            && self
                .factories
                .iter()
                .all(|factory| factory.enforces_background_firefox_attachment())
    }

    fn enforces_headless_chromium(&self) -> bool {
        !self.factories.is_empty()
            && self
                .factories
                .iter()
                .all(|factory| factory.enforces_headless_chromium())
    }

    fn engine_feature_support(&self) -> Vec<crate::EngineFeatureSupport> {
        self.factories
            .iter()
            .flat_map(|factory| factory.engine_feature_support())
            .collect()
    }

    async fn launch(&self, session_id: &SessionId) -> Result<Arc<dyn BrowserWorker>, CommandError> {
        if let Some(factory) = self.launched.lock().await.get(session_id).cloned() {
            return factory.launch(session_id).await;
        }

        let gate = {
            let mut launching = self.launching.lock().await;
            Arc::clone(launching.entry(session_id.clone()).or_default())
        };
        let _permit = gate.lock().await;
        // Re-check after winning the gate: the launch we raced has already
        // registered its factory.
        if let Some(factory) = self.launched.lock().await.get(session_id).cloned() {
            return factory.launch(session_id).await;
        }

        let mut last_error = None;
        for factory in &self.factories {
            match factory.launch(session_id).await {
                Ok(worker) => {
                    self.launched
                        .lock()
                        .await
                        .insert(session_id.clone(), Arc::clone(factory));
                    return Ok(worker);
                }
                Err(error) => last_error = Some(error),
            }
        }
        Err(last_error.unwrap_or_else(|| policy_error("no browser worker factory is available")))
    }

    async fn finalize_session(&self, session_id: &SessionId) -> Result<(), CommandError> {
        for factory in &self.factories {
            factory.finalize_session(session_id).await?;
        }
        Ok(())
    }

    async fn require_headless(&self, session_id: &SessionId) -> Result<(), CommandError> {
        require_headless_on(self.factories.iter(), session_id).await
    }

    async fn release_session(&self, session_id: &SessionId) {
        let mut launched = self.launched.lock().await;
        if let Some(factory) = launched.get(session_id).cloned() {
            factory.release_session(session_id).await;
            launched.remove(session_id);
        }
        self.launching.lock().await.remove(session_id);
    }
}

/// Succeeds when any factory accepts; otherwise returns the last refusal.
async fn require_headless_on<'a>(
    factories: impl Iterator<Item = &'a Arc<dyn WorkerFactory>>,
    session_id: &SessionId,
) -> Result<(), CommandError> {
    let mut refusal = None;
    for factory in factories {
        match factory.require_headless(session_id).await {
            Ok(()) => return Ok(()),
            Err(error) => refusal = Some(error),
        }
    }
    Err(refusal.unwrap_or_else(|| policy_error("no Chromium worker can launch a headless session")))
}

fn replacement_timeout_error() -> CommandError {
    CommandError {
        code: types::ErrorCode::DeadlineExceeded,
        message: "browser worker replacement cleanup exceeded its deadline; cleanup continues \
                  in the background and the swap lands when it completes"
            .into(),
        layer: types::ErrorLayer::Driver,
        retryable: true,
    }
}

pub struct SelectedWorkerFactory {
    selector: Arc<BrowserWorkerSelector>,
    preference: EnginePreference,
}

impl SelectedWorkerFactory {
    pub fn new(selector: Arc<BrowserWorkerSelector>, preference: EnginePreference) -> Self {
        Self {
            selector,
            preference,
        }
    }
}

#[async_trait]
impl WorkerFactory for SelectedWorkerFactory {
    fn for_engine_info(
        &self,
        engine: SkillBrowserEngine,
    ) -> Option<(bool, bool, Vec<crate::EngineFeatureSupport>)> {
        let candidates = self.selector.find(&EnginePreference::for_engine(engine));
        if candidates.is_empty() {
            return None;
        }
        Some((
            engine == SkillBrowserEngine::Chromium
                && candidates
                    .iter()
                    .all(|r| r.factory.enforces_headless_chromium()),
            engine == SkillBrowserEngine::Firefox
                && candidates
                    .iter()
                    .all(|r| r.factory.enforces_background_firefox_attachment()),
            candidates
                .iter()
                .flat_map(|r| r.factory.engine_feature_support())
                .filter(|feature| {
                    feature.engine_name()
                        == match engine {
                            SkillBrowserEngine::Chromium => "chromium",
                            SkillBrowserEngine::Firefox => "firefox",
                            SkillBrowserEngine::WebKit => "webkit",
                        }
                })
                .collect(),
        ))
    }
    fn enforces_background_firefox_attachment(&self) -> bool {
        let candidates = self.selector.find(&self.preference);
        !candidates.is_empty()
            && candidates.iter().all(|registration| {
                registration.engine == BrowserEngine::Firefox
                    && registration
                        .factory
                        .enforces_background_firefox_attachment()
            })
    }

    fn enforces_headless_chromium(&self) -> bool {
        let candidates = self.selector.find(&self.preference);
        !candidates.is_empty()
            && candidates.iter().all(|registration| {
                registration.engine == BrowserEngine::Chromium
                    && registration.factory.enforces_headless_chromium()
            })
    }

    fn engine_feature_support(&self) -> Vec<crate::EngineFeatureSupport> {
        self.selector
            .find(&self.preference)
            .iter()
            .flat_map(|registration| registration.factory.engine_feature_support())
            .collect()
    }

    async fn launch(&self, session_id: &SessionId) -> Result<Arc<dyn BrowserWorker>, CommandError> {
        self.selector
            .select(session_id, &self.preference)
            .await?
            .launch(session_id)
            .await
    }

    async fn release_session(&self, session_id: &SessionId) {
        self.selector.release_session(session_id).await;
    }

    async fn finalize_session(&self, session_id: &SessionId) -> Result<(), CommandError> {
        for registration in &self.selector.registrations {
            registration.factory.finalize_session(session_id).await?;
        }
        Ok(())
    }

    async fn require_headless(&self, session_id: &SessionId) -> Result<(), CommandError> {
        let chromium = self
            .selector
            .registrations
            .iter()
            .filter(|registration| registration.engine == BrowserEngine::Chromium)
            .map(|registration| &registration.factory);
        require_headless_on(chromium, session_id).await
    }

    async fn shutdown(&self) {
        self.selector.shutdown().await;
    }

    fn can_select(&self, preference: &EnginePreference) -> bool {
        self.selector.can_select(preference)
    }

    async fn replace_session(
        &self,
        session_id: &SessionId,
        preference: &EnginePreference,
    ) -> Result<(), CommandError> {
        self.selector
            .replace_session_to_completion(session_id, preference)
            .await
            .map(|_| ())
    }
}
