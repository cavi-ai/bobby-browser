use super::*;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ExtensionObservation {
    pub url: String,
    pub title: String,
    pub visible_text: String,
    pub controls: Vec<ExtensionControl>,
    #[serde(default)]
    pub html: Option<String>,
    /// The page-side control walk stopped at a bound, so `controls` may omit
    /// visible controls.
    #[serde(default)]
    pub controls_truncated: bool,
    /// The page-side visible-text walk stopped at a bound.
    #[serde(default)]
    pub visible_text_truncated: bool,
    /// Kinds of page-derived field the companion replaced with `[redacted]`
    /// (never their values). Set by the companion, never read from the page.
    #[serde(default, skip_deserializing, skip_serializing_if = "Vec::is_empty")]
    pub redacted_fields: Vec<String>,
}

/// The outcome of an unbounded-by-count search for one target.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TargetLocation {
    pub found: bool,
    pub ambiguous: bool,
    #[serde(default)]
    pub css_path: Option<String>,
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub input_type: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub disabled: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AccessibilitySnapshot {
    pub nodes: Vec<types::AccessibilityNode>,
    pub truncated: bool,
    #[serde(default)]
    pub target_counts: Option<Vec<worker_pool::AccessibilityTargetCount>>,
    /// Frames whose documents the snapshotting content script cannot read,
    /// each left as a leaf `iframe` node; their own content scripts build them.
    #[serde(default)]
    pub remote_frames: Vec<RemoteFrame>,
    #[serde(default)]
    pub frame_path: Vec<types::SemanticTargetSegment>,
}

/// A frame of the page another content script reads: its extension frame id
/// and the hop that re-resolves its iframe element.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RemoteFrame {
    pub frame_id: u64,
    pub hop: types::SemanticTargetSegment,
    #[serde(default)]
    pub frame_path: Vec<types::SemanticTargetSegment>,
}

impl From<(Vec<types::AccessibilityNode>, bool)> for AccessibilitySnapshot {
    fn from((nodes, truncated): (Vec<types::AccessibilityNode>, bool)) -> Self {
        Self {
            nodes,
            truncated,
            target_counts: None,
            remote_frames: Vec::new(),
            frame_path: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ExtensionControl {
    pub css_path: String,
    #[serde(default)]
    pub test_id: Option<String>,
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub value: Option<String>,
    #[serde(default)]
    pub attributes: std::collections::BTreeMap<String, String>,
    pub disabled: bool,
}

#[async_trait]
pub trait ExtensionPageBinding: Send {
    fn nonce(&self) -> &str;

    async fn complete(self: Box<Self>) -> Result<(), CommandError>;
}

#[async_trait]
pub trait ExtensionObserver: Send + Sync {
    /// Read existing connection state without binding, refreshing, or sending a request.
    async fn attachment_connected(&self, _lease: &AttachmentLease) -> Option<bool> {
        None
    }

    fn operation_timeout(&self) -> Duration {
        DEFAULT_NAVIGATION_TIMEOUT
    }

    async fn begin_page_binding(
        &self,
        lease: &AttachmentLease,
        page_id: &PageId,
    ) -> Result<Box<dyn ExtensionPageBinding>, CommandError>;

    async fn observe(
        &self,
        lease: &AttachmentLease,
        page_id: &PageId,
        command: &InspectCommand,
    ) -> Result<ExtensionObservation, CommandError>;

    async fn release_page_binding(
        &self,
        lease: &AttachmentLease,
        page_id: &PageId,
    ) -> Result<(), CommandError>;

    /// Capture a compact accessibility tree for the page, or for the subtree
    /// rooted at `target` when one is given. With `include_text`, visible
    /// text outside named nodes is reported as `StaticText` leaves. Returns
    /// the tree and whether it was truncated to the node bound.
    async fn a11y_snapshot(
        &self,
        lease: &AttachmentLease,
        page_id: &PageId,
        max_nodes: u32,
        target: Option<&types::TargetSpec>,
        include_text: bool,
    ) -> Result<AccessibilitySnapshot, CommandError> {
        let _ = (lease, page_id, max_nodes, target, include_text);
        Err(driver_error(
            ErrorCode::BrowserCommandFailed,
            "accessibility snapshot is not supported by this observer",
            false,
        ))
    }

    /// The accessibility tree of a page frame whose document the page's own
    /// content script cannot read, built by that frame's content script.
    /// `frame_id` is the frame's extension id, as a snapshot's
    /// `remote_frames` reports it.
    async fn frame_a11y_snapshot(
        &self,
        lease: &AttachmentLease,
        page_id: &PageId,
        frame_id: u64,
        max_nodes: u32,
        include_text: bool,
    ) -> Result<AccessibilitySnapshot, CommandError> {
        let _ = (lease, page_id, frame_id, max_nodes, include_text);
        Err(driver_error(
            ErrorCode::BrowserCommandFailed,
            "frame accessibility snapshot is not supported by this observer",
            false,
        ))
    }

    /// Searches the whole page for the one control `target` names, past the
    /// bounds that cap `observe` and `a11y_snapshot`. Observers that cannot
    /// search report the bounded walks' truncation instead.
    async fn locate_target(
        &self,
        lease: &AttachmentLease,
        page_id: &PageId,
        target: &types::TargetSpec,
    ) -> Result<TargetLocation, CommandError> {
        let _ = (lease, page_id, target);
        Err(driver_error(
            ErrorCode::BrowserCommandFailed,
            "target location is not supported by this observer",
            false,
        ))
    }

    /// Renew a live attachment lease, returning the extended lease. Observers
    /// that cannot renew leave leases to expire at their original TTL.
    async fn renew_lease(&self, lease: &AttachmentLease) -> Result<AttachmentLease, CommandError> {
        let _ = lease;
        Err(driver_error(
            ErrorCode::BrowserCommandFailed,
            "attachment lease renewal is not supported by this observer",
            false,
        ))
    }
}

struct CompanionPageBinding {
    ticket: PageBindingTicket,
    expected_page_id: PageId,
    timeout: Duration,
}

#[async_trait]
impl ExtensionPageBinding for CompanionPageBinding {
    fn nonce(&self) -> &str {
        self.ticket.binding_nonce()
    }

    async fn complete(self: Box<Self>) -> Result<(), CommandError> {
        let grant = self
            .ticket
            .complete(self.timeout)
            .await
            .map_err(session_error)?;
        if !grant
            .pages
            .iter()
            .any(|page| page.page_id == self.expected_page_id)
        {
            return Err(driver_error(
                ErrorCode::BrowserCommandFailed,
                "page binding grant omitted the expected page ID",
                false,
            ));
        }
        Ok(())
    }
}

pub struct CompanionExtensionObserver {
    server: Arc<CompanionServerHandle>,
    timeout: Duration,
    refreshed_leases: Arc<AsyncMutex<std::collections::HashMap<ProfileId, AttachmentLease>>>,
}

impl CompanionExtensionObserver {
    pub fn new(server: Arc<CompanionServerHandle>, timeout: Duration) -> Self {
        Self {
            server,
            timeout,
            refreshed_leases: Arc::new(AsyncMutex::new(std::collections::HashMap::new())),
        }
    }

    /// The freshest attachment for this profile. After a companion re-pair
    /// the original attachment is dead; `refresh_lease` replaces it and all
    /// later dispatches use the replacement.
    async fn effective_lease(&self, lease: &AttachmentLease) -> AttachmentLease {
        self.refreshed_leases
            .lock()
            .await
            .get(&lease.profile_id)
            .cloned()
            .unwrap_or_else(|| lease.clone())
    }

    async fn refresh_lease(
        &self,
        lease: &AttachmentLease,
    ) -> Result<AttachmentLease, CompanionSessionError> {
        let grant = self.server.grant_attachment(&lease.profile_id).await?;
        let fresh = self
            .server
            .registry()
            .resolve_attachment(&grant.attachment_id)
            .await
            .map_err(|_| CompanionSessionError::GrantUnavailable)?;
        self.refreshed_leases
            .lock()
            .await
            .insert(lease.profile_id.clone(), fresh.clone());
        Ok(fresh)
    }

    /// Dispatch an action, recovering once from a stale attachment when the
    /// companion connection has cycled since the lease was issued.
    async fn dispatch_with_refresh(
        &self,
        mut action: ActionRequest,
        lease: &AttachmentLease,
    ) -> Result<CompanionEvent, CompanionSessionError> {
        let lease = self.effective_lease(lease).await;
        action.attachment_id = lease.attachment_id.clone();
        match self.server.dispatch_action(action.clone()).await {
            Err(CompanionSessionError::ConnectionClosed) => {
                // The same attachment first: a reconnecting companion
                // re-adopts its grant, and dispatch waits for that.
                match self.server.dispatch_action(action.clone()).await {
                    Err(CompanionSessionError::GrantUnavailable) => {
                        let refreshed = self.refresh_lease(&lease).await?;
                        action.attachment_id = refreshed.attachment_id;
                        self.server.dispatch_action(action).await
                    }
                    result => result,
                }
            }
            result => result,
        }
    }

    /// One `a11yTree` request: the page's frame, or the frame `input` names
    /// by `frameId`. A scoped request whose content action fails reports the
    /// target as missing.
    async fn a11y_tree(
        &self,
        lease: &AttachmentLease,
        page_id: &PageId,
        input: Value,
        scoped: bool,
        max_nodes: u32,
    ) -> Result<AccessibilitySnapshot, CommandError> {
        if lease.expires_at <= Instant::now() {
            return Err(lease_error());
        }
        let command_id = CommandId::new();
        let action = ActionRequest {
            protocol_version: PROTOCOL_VERSION,
            attachment_id: lease.attachment_id.clone(),
            command_id: command_id.clone(),
            page_id: page_id.clone(),
            operation: "a11yTree".into(),
            input,
            deadline_unix_ms: deadline_unix_ms(self.timeout),
        };
        match self
            .dispatch_with_refresh(action, lease)
            .await
            .map_err(session_error)?
        {
            CompanionEvent::ActionCompleted(result)
                if result.command_id == command_id
                    && result.interaction_path == InteractionPath::ExtensionApi =>
            {
                let snapshot: AccessibilitySnapshot = serde_json::from_value(result.output)
                    .map_err(|error| {
                        driver_error(
                            ErrorCode::BrowserCommandFailed,
                            format!("invalid extension accessibility snapshot: {error}"),
                            false,
                        )
                    })?;
                if snapshot.nodes.len() > max_nodes as usize {
                    return Err(driver_error(
                        ErrorCode::BrowserCommandFailed,
                        "extension accessibility snapshot exceeded its node bound",
                        false,
                    ));
                }
                Ok(snapshot)
            }
            CompanionEvent::ActionCompleted(_) => Err(driver_error(
                ErrorCode::BrowserCommandFailed,
                "extension accessibility snapshot returned an invalid execution path",
                false,
            )),
            CompanionEvent::ActionFailed { code, message, .. } => Err(driver_error(
                content_failure_code(
                    &code,
                    if scoped && code == "actionFailed" {
                        ErrorCode::TargetNotFound
                    } else {
                        ErrorCode::BrowserCommandFailed
                    },
                ),
                format!("extension accessibility snapshot failed ({code}): {message}"),
                false,
            )),
            _ => Err(driver_error(
                ErrorCode::BrowserCommandFailed,
                "extension returned an unexpected accessibility snapshot event",
                false,
            )),
        }
    }
}

#[async_trait]
impl ExtensionObserver for CompanionExtensionObserver {
    async fn attachment_connected(&self, lease: &AttachmentLease) -> Option<bool> {
        Some(
            self.server
                .extension_connection(&lease.profile_id)
                .await
                .is_some(),
        )
    }

    fn operation_timeout(&self) -> Duration {
        self.timeout
    }

    async fn renew_lease(&self, lease: &AttachmentLease) -> Result<AttachmentLease, CommandError> {
        let lease = self.effective_lease(lease).await;
        match self.server.renew_grant(&lease.attachment_id).await {
            Ok(grant) => self
                .server
                .registry()
                .resolve_attachment(&grant.attachment_id)
                .await
                .map_err(|error| {
                    driver_error(ErrorCode::BrowserCommandFailed, error.to_string(), true)
                }),
            Err(_) => self.refresh_lease(&lease).await.map_err(|error| {
                driver_error(ErrorCode::BrowserCommandFailed, error.to_string(), true)
            }),
        }
    }

    async fn begin_page_binding(
        &self,
        lease: &AttachmentLease,
        page_id: &PageId,
    ) -> Result<Box<dyn ExtensionPageBinding>, CommandError> {
        if lease.expires_at <= Instant::now() {
            return Err(lease_error());
        }
        let ticket = self
            .server
            .begin_page_binding(&lease.attachment_id, page_id.clone())
            .await
            .map_err(session_error)?;
        Ok(Box::new(CompanionPageBinding {
            ticket,
            expected_page_id: page_id.clone(),
            timeout: self.timeout,
        }))
    }

    async fn observe(
        &self,
        lease: &AttachmentLease,
        page_id: &PageId,
        command: &InspectCommand,
    ) -> Result<ExtensionObservation, CommandError> {
        if lease.expires_at <= Instant::now() {
            return Err(lease_error());
        }
        let command_id = CommandId::new();
        let action = ActionRequest {
            protocol_version: PROTOCOL_VERSION,
            attachment_id: lease.attachment_id.clone(),
            command_id: command_id.clone(),
            page_id: page_id.clone(),
            operation: "observe".into(),
            input: json!({
                "selector": command.selector,
                "target": command.target,
                "includeHtml": command.include_html,
            }),
            deadline_unix_ms: deadline_unix_ms(self.timeout),
        };
        match self
            .dispatch_with_refresh(action, lease)
            .await
            .map_err(session_error)?
        {
            CompanionEvent::ActionCompleted(result) => {
                if result.command_id != command_id
                    || result.interaction_path != InteractionPath::ExtensionApi
                {
                    return Err(driver_error(
                        ErrorCode::BrowserCommandFailed,
                        "extension observation returned an invalid execution path",
                        false,
                    ));
                }
                let mut observation: ExtensionObservation = serde_json::from_value(result.output)
                    .map_err(|error| {
                    driver_error(
                        ErrorCode::BrowserCommandFailed,
                        format!("invalid extension observation: {error}"),
                        false,
                    )
                })?;
                validate_observation(&mut observation)?;
                Ok(observation)
            }
            CompanionEvent::ActionFailed { code, message, .. } => Err(driver_error(
                content_failure_code(
                    &code,
                    if command.target.is_some() || command.selector.is_some() {
                        ErrorCode::TargetNotFound
                    } else {
                        ErrorCode::BrowserCommandFailed
                    },
                ),
                format!("extension observation failed ({code}): {message}"),
                false,
            )),
            _ => Err(driver_error(
                ErrorCode::BrowserCommandFailed,
                "extension returned an unexpected observation event",
                false,
            )),
        }
    }

    async fn a11y_snapshot(
        &self,
        lease: &AttachmentLease,
        page_id: &PageId,
        max_nodes: u32,
        target: Option<&types::TargetSpec>,
        include_text: bool,
    ) -> Result<AccessibilitySnapshot, CommandError> {
        let scope = match target {
            Some(target) => Some(a11y_scope_input(target)?),
            None => None,
        };
        let input = json!({"maxNodes": max_nodes, "target": scope, "includeText": include_text, "includeTargetCounts": true});
        self.a11y_tree(lease, page_id, input, target.is_some(), max_nodes)
            .await
    }

    async fn frame_a11y_snapshot(
        &self,
        lease: &AttachmentLease,
        page_id: &PageId,
        frame_id: u64,
        max_nodes: u32,
        include_text: bool,
    ) -> Result<AccessibilitySnapshot, CommandError> {
        let input =
            json!({"maxNodes": max_nodes, "frameId": frame_id, "includeText": include_text});
        self.a11y_tree(lease, page_id, input, false, max_nodes)
            .await
    }

    async fn locate_target(
        &self,
        lease: &AttachmentLease,
        page_id: &PageId,
        target: &types::TargetSpec,
    ) -> Result<TargetLocation, CommandError> {
        if lease.expires_at <= Instant::now() {
            return Err(lease_error());
        }
        let scope = a11y_scope_input(target)?;
        let command_id = CommandId::new();
        let action = ActionRequest {
            protocol_version: PROTOCOL_VERSION,
            attachment_id: lease.attachment_id.clone(),
            command_id: command_id.clone(),
            page_id: page_id.clone(),
            operation: "locateTarget".into(),
            input: json!({"target": scope}),
            deadline_unix_ms: deadline_unix_ms(self.timeout),
        };
        match self
            .dispatch_with_refresh(action, lease)
            .await
            .map_err(session_error)?
        {
            CompanionEvent::ActionCompleted(result)
                if result.command_id == command_id
                    && result.interaction_path == InteractionPath::ExtensionApi =>
            {
                serde_json::from_value(result.output).map_err(|error| {
                    driver_error(
                        ErrorCode::BrowserCommandFailed,
                        format!("invalid extension target location: {error}"),
                        false,
                    )
                })
            }
            CompanionEvent::ActionFailed { code, message, .. } => Err(driver_error(
                content_failure_code(&code, ErrorCode::BrowserCommandFailed),
                format!("extension target location failed ({code}): {message}"),
                false,
            )),
            _ => Err(driver_error(
                ErrorCode::BrowserCommandFailed,
                "extension returned an unexpected target location event",
                false,
            )),
        }
    }

    async fn release_page_binding(
        &self,
        lease: &AttachmentLease,
        page_id: &PageId,
    ) -> Result<(), CommandError> {
        self.server
            .release_page_binding(&lease.attachment_id, page_id)
            .await
            .map_err(session_error)
    }
}

pub struct FirefoxCompanionFactory {
    bidi_url: Url,
    timeout: Duration,
    profile_dir: PathBuf,
    lease: AttachmentLease,
    observer: Arc<dyn ExtensionObserver>,
    artifacts: Option<ArtifactStore>,
    upload_roots: Vec<PathBuf>,
    credentials: Vec<config::CredentialConfig>,
    downloads_dir: Option<PathBuf>,
    shared_transport: Option<BidiClient>,
}

impl FirefoxCompanionFactory {
    pub fn new(
        bidi_url: Url,
        timeout: Duration,
        profile_dir: PathBuf,
        lease: AttachmentLease,
        observer: Arc<dyn ExtensionObserver>,
    ) -> Self {
        Self {
            bidi_url,
            timeout,
            profile_dir,
            lease,
            observer,
            artifacts: None,
            upload_roots: Vec::new(),
            credentials: Vec::new(),
            downloads_dir: None,
            shared_transport: None,
        }
    }

    /// Reuse an existing profile-wide BiDi session instead of opening one per
    /// worker. Firefox's RemoteAgent accepts exactly one active WebDriver
    /// session, so multi-session runtimes must share the connection.
    pub fn with_shared_transport(mut self, client: BidiClient) -> Self {
        self.shared_transport = Some(client);
        self
    }

    pub fn with_artifacts(mut self, artifacts: ArtifactStore) -> Self {
        self.artifacts = Some(artifacts);
        self
    }

    pub fn with_upload_roots(mut self, upload_roots: Vec<PathBuf>) -> Self {
        self.upload_roots = upload_roots;
        self
    }

    /// Credentials it may fill, by name, on their configured origins.
    pub fn with_credentials(mut self, credentials: Vec<config::CredentialConfig>) -> Self {
        self.credentials = credentials;
        self
    }

    pub fn with_downloads_dir(mut self, downloads_dir: PathBuf) -> Self {
        self.downloads_dir = Some(downloads_dir);
        self
    }
}

#[async_trait]
impl WorkerFactory for FirefoxCompanionFactory {
    fn engine_feature_support(&self) -> Vec<worker_pool::EngineFeatureSupport> {
        vec![worker_pool::EngineFeatureSupport::for_engine(
            BrowserEngine::Firefox,
        )]
    }

    async fn launch(&self, session_id: &SessionId) -> Result<Arc<dyn BrowserWorker>, CommandError> {
        validate_lease(&self.lease)?;
        let transport: Arc<dyn BidiTransport> = match &self.shared_transport {
            Some(client) => Arc::new(SharedBiDiTransport::new(client.clone())),
            None => {
                Arc::new(BidiClient::connect_session(self.bidi_url.clone(), self.timeout).await?)
            }
        };
        let mut worker = FirefoxCompanionWorker::new(
            WorkerId::new(),
            self.profile_dir.clone(),
            self.lease.clone(),
            transport,
            Arc::clone(&self.observer),
        )
        .await?;
        worker.session_id = Some(session_id.clone());
        worker.artifacts = self.artifacts.clone();
        worker.upload_roots = self.upload_roots.clone();
        worker.credentials = self.credentials.clone();
        worker.downloads_dir = self.downloads_dir.clone();
        Ok(Arc::new(worker))
    }
}
