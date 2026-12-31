use super::*;

#[cfg(test)]
mod observation_redaction_tests {
    use super::{validate_observation, ExtensionControl, ExtensionObservation};

    fn control(css_path: &str, name: &str, value: Option<&str>) -> ExtensionControl {
        ExtensionControl {
            css_path: css_path.into(),
            test_id: None,
            role: Some("textbox".into()),
            name: Some(name.into()),
            label: None,
            value: value.map(str::to_owned),
            attributes: Default::default(),
            disabled: false,
        }
    }

    fn observation(visible_text: &str, controls: Vec<ExtensionControl>) -> ExtensionObservation {
        ExtensionObservation {
            url: "https://example.test/feed".into(),
            title: "Feed".into(),
            visible_text: visible_text.into(),
            controls,
            html: None,
            controls_truncated: false,
            visible_text_truncated: false,
            redacted_fields: Vec::new(),
        }
    }

    #[test]
    fn matching_page_fields_are_redacted_and_named_never_rejected() {
        let mut observed = observation(
            "Session token: k8Qm41ZzK2 Zx9Kq2Lm7Rt4Vw8Yb3Nc6Hd1Jf5Gs0Ae2PuXo7Ti9QaB4cDe",
            vec![control(
                "div:nth-of-type(2) > input",
                "Search",
                Some("Zx9Kq2Lm7Rt4Vw8Yb3Nc6Hd1Jf5Gs0Ae2PuXo7Ti9QaB4cDe"),
            )],
        );
        validate_observation(&mut observed).expect("a redactable field never fails the action");
        assert_eq!(observed.visible_text, "[redacted]");
        assert_eq!(observed.controls[0].value.as_deref(), Some("[redacted]"));
        assert_eq!(observed.controls[0].name.as_deref(), Some("Search"));
        assert_eq!(observed.redacted_fields, ["control.value", "visibleText"]);
    }

    #[test]
    fn companion_generated_fields_are_never_scanned() {
        let long_path = format!("main > ul > li:nth-of-type(3) > {}", "div > ".repeat(8));
        let mut observed = observation("Plain text", vec![control(&long_path, "Search", None)]);
        observed.controls[0].role = Some("aB3dE5gH7jK9mN1pQ3sT5vW7yZ9bC1dE3fG5hJ7kL9".into());
        validate_observation(&mut observed).unwrap();
        assert!(observed.redacted_fields.is_empty());
        assert_eq!(observed.controls[0].css_path, long_path);
    }

    #[test]
    fn unsanitized_markup_in_text_is_redacted() {
        let mut observed = observation("see <script>alert(1)</script>", Vec::new());
        validate_observation(&mut observed).unwrap();
        assert_eq!(observed.visible_text, "[redacted]");
        assert_eq!(observed.redacted_fields, ["visibleText"]);
    }

    #[test]
    fn a_credential_url_keeps_its_origin_and_path() {
        let mut observed = observation("ok", Vec::new());
        observed.url = "https://example.test/feed?access_token=abcd1234efgh".into();
        validate_observation(&mut observed).unwrap();
        assert_eq!(observed.url, "https://example.test/feed");
        assert_eq!(observed.redacted_fields, ["url"]);
    }

    #[test]
    fn oversized_observations_are_still_rejected() {
        let mut observed = observation(&"a ".repeat(super::MAX_VISIBLE_TEXT_BYTES), Vec::new());
        assert!(validate_observation(&mut observed).is_err());
    }
}

#[cfg(test)]
mod accessibility_candidate_tests {
    use super::{accessibility_candidates, accessibility_tree_contains};

    #[test]
    fn native_file_input_metadata_survives_candidate_collection() {
        let nodes: Vec<types::AccessibilityNode> = serde_json::from_value(serde_json::json!([
            {"role":"button", "name":"Resume", "inputType":"file"},
            {"role":"button", "name":"Resume"}
        ]))
        .unwrap();
        let candidates = accessibility_candidates(&nodes, "firefox-a11y");
        assert_eq!(
            candidates[0].attributes.get("type").map(String::as_str),
            Some("file")
        );
        assert!(!candidates[1].attributes.contains_key("type"));
        let location: super::TargetLocation = serde_json::from_value(serde_json::json!({
            "found":true,"ambiguous":false,"role":"button","name":"Resume","inputType":"file"
        }))
        .unwrap();
        let frame_path = vec![types::SemanticTargetSegment {
            role: "iframe".into(),
            accessible_name: "Widget".into(),
            ordinal: Some(1),
        }];
        let located = super::located_candidate(&location, "#upload".into(), &frame_path);
        assert_eq!(
            located.frame_path,
            vec![Box::new(types::TargetSpec {
                role: Some("iframe".into()),
                accessible_name: Some("Widget".into()),
                ordinal: Some(1),
                ..Default::default()
            })]
        );
        assert_eq!(
            located.attributes.get("type").map(String::as_str),
            Some("file")
        );
    }

    #[test]
    fn structural_wait_finds_named_navigation_inside_the_tree() {
        let nodes = [types::AccessibilityNode {
            role: Some("complementary".into()),
            children: vec![types::AccessibilityNode {
                role: Some("navigation".into()),
                name: Some("Primary navigation".into()),
                ..Default::default()
            }],
            ..Default::default()
        }];
        let target = types::TargetSpec {
            role: Some("navigation".into()),
            accessible_name: Some("Primary navigation".into()),
            ..Default::default()
        };
        assert!(accessibility_tree_contains(&nodes, &target));
        let other = types::TargetSpec {
            accessible_name: Some("Secondary navigation".into()),
            ..target
        };
        assert!(!accessibility_tree_contains(&nodes, &other));
    }

    #[test]
    fn invalid_accessibility_nodes_preserve_validation_metadata() {
        let nodes = [types::AccessibilityNode {
            role: Some("textbox".into()),
            name: Some("Postal code".into()),
            invalid: Some(true),
            ..Default::default()
        }];

        let candidates = accessibility_candidates(&nodes, "firefox-a11y");

        assert_eq!(
            candidates[0]
                .attributes
                .get("aria-invalid")
                .map(String::as_str),
            Some("true")
        );
    }
}

#[cfg(test)]
mod remote_frame_tests {
    use super::{splice_under_frame, stamp_frame_hop, tree_contexts};

    #[test]
    fn a_context_tree_lists_every_nested_context() {
        let tree = serde_json::json!({"contexts":[{"context":"top","children":[
            {"context":"frame","children":[{"context":"nested","children":[]}]},
            {"context":"sibling"}
        ]}]});
        let mut contexts: Vec<_> = tree_contexts(&tree).into_iter().collect();
        contexts.sort();
        assert_eq!(contexts, ["frame", "nested", "sibling", "top"]);
    }

    fn hop(name: &str, ordinal: Option<usize>) -> types::SemanticTargetSegment {
        types::SemanticTargetSegment {
            role: "iframe".into(),
            accessible_name: name.into(),
            ordinal,
        }
    }

    fn frame_tree() -> Vec<types::AccessibilityNode> {
        serde_json::from_value(serde_json::json!([
            {"role":"iframe","target":{"role":"iframe","accessibleName":"Widget","ordinal":0}},
            {"role":"main","children":[
                {"role":"iframe","target":{"role":"iframe","accessibleName":"Widget","ordinal":1}},
                {"role":"iframe"}
            ]}
        ]))
        .unwrap()
    }

    fn close_button() -> Vec<types::AccessibilityNode> {
        serde_json::from_value(serde_json::json!([
            {"role":"button","target":{"role":"button","accessibleName":"Close"}}
        ]))
        .unwrap()
    }

    #[test]
    fn a_frame_subtree_lands_under_the_iframe_its_hop_names() {
        let mut nodes = frame_tree();
        let mut inner = close_button();
        stamp_frame_hop(&mut inner, &hop("Widget", Some(1)));
        assert!(splice_under_frame(
            &mut nodes,
            &hop("Widget", Some(1)),
            &mut inner
        ));
        assert!(nodes[0].children.is_empty());
        let spliced = &nodes[1].children[0].children[0];
        let target = spliced.target.as_ref().unwrap();
        assert_eq!(target.frame_path, vec![hop("Widget", Some(1))]);
    }

    #[test]
    fn a_remote_sibling_does_not_replace_a_frame_in_another_document() {
        let mut nodes: Vec<types::AccessibilityNode> = serde_json::from_value(serde_json::json!([
            {"role":"iframe","name":"Outer","children":[
                {"role":"iframe","name":"Widget","children":[{"role":"button","name":"Keep"}]}
            ]},
            {"role":"iframe","name":"Widget"}
        ]))
        .unwrap();
        let mut inner = close_button();
        assert!(splice_under_frame(
            &mut nodes,
            &hop("Widget", None),
            &mut inner
        ));
        assert_eq!(
            nodes[0].children[0].children[0].name.as_deref(),
            Some("Keep")
        );
        assert_eq!(nodes[1].children.len(), 1);
    }

    #[test]
    fn an_unnamed_frame_uses_an_ordinal_across_all_frames() {
        let mut nodes = frame_tree();
        let mut inner = close_button();
        assert!(splice_under_frame(
            &mut nodes,
            &hop("", Some(2)),
            &mut inner
        ));
        assert_eq!(nodes[1].children[1].children.len(), 1);
    }

    #[test]
    fn a_hop_with_no_matching_iframe_is_reported() {
        let mut nodes = frame_tree();
        let mut inner = close_button();
        assert!(!splice_under_frame(
            &mut nodes,
            &hop("Advertisement", None),
            &mut inner
        ));
    }
}

#[cfg(test)]
mod wait_scope_contract {
    #[test]
    fn body_text_target_keeps_its_selected_frame() {
        let target: types::TargetSpec = serde_json::from_value(serde_json::json!({
            "css": "body", "framePath": [{"css": "iframe"}]
        }))
        .unwrap();
        assert!(worker_pool::wait::is_page_scoped_text_target(&target));
    }
}

#[cfg(test)]
mod content_failure_tests {
    use super::*;

    #[test]
    fn content_failure_reasons_map_to_their_error_codes() {
        for (code, expected) in [
            ("targetNotFound", ErrorCode::TargetNotFound),
            ("targetAmbiguous", ErrorCode::TargetAmbiguous),
            ("targetObscured", ErrorCode::TargetObscured),
            ("scopeUnresolvable", ErrorCode::InvalidRequest),
            ("invalidInput", ErrorCode::InvalidRequest),
            ("budgetExhausted", ErrorCode::ResourceExhausted),
            ("scriptException", ErrorCode::BrowserCommandFailed),
            ("actionFailed", ErrorCode::FrameNotFound),
            ("deadlineExceeded", ErrorCode::FrameNotFound),
        ] {
            assert_eq!(
                content_failure_code(code, ErrorCode::FrameNotFound),
                expected,
                "{code}"
            );
        }
    }
}

#[cfg(test)]
mod session_error_tests {
    use super::*;
    use companion_core::RegistryError;

    fn assert_mapping(source: CompanionSessionError, code: ErrorCode, retryable: bool) {
        let message = source.to_string();
        let mapped = session_error(source);
        assert_eq!(mapped.code, code);
        assert_eq!(mapped.layer, ErrorLayer::Driver);
        assert_eq!(mapped.retryable, retryable);
        assert_eq!(mapped.message, message);
    }

    #[test]
    fn session_failures_have_stable_public_error_contracts() {
        for (source, code, retryable) in [
            (
                CompanionSessionError::ProfileUnavailable,
                ErrorCode::BrowserCommandFailed,
                true,
            ),
            (
                CompanionSessionError::DiscoveryUnavailable,
                ErrorCode::BrowserCommandFailed,
                true,
            ),
            (
                CompanionSessionError::GrantUnavailable,
                ErrorCode::BrowserCommandFailed,
                false,
            ),
            (
                CompanionSessionError::Reconnecting,
                ErrorCode::BrowserCommandFailed,
                true,
            ),
            (
                CompanionSessionError::AttachmentMismatch,
                ErrorCode::PolicyDenied,
                false,
            ),
            (
                CompanionSessionError::PageMismatch,
                ErrorCode::NotFound,
                false,
            ),
            (
                CompanionSessionError::ProfileMismatch,
                ErrorCode::PolicyDenied,
                false,
            ),
            (
                CompanionSessionError::InvalidEvent,
                ErrorCode::BrowserCommandFailed,
                false,
            ),
            (
                CompanionSessionError::ConnectionClosed,
                ErrorCode::BrowserCommandFailed,
                true,
            ),
            (
                CompanionSessionError::QueueClosed,
                ErrorCode::BrowserCommandFailed,
                true,
            ),
            (
                CompanionSessionError::DeadlineExceeded,
                ErrorCode::DeadlineExceeded,
                true,
            ),
            (
                CompanionSessionError::ResponseTimeout,
                ErrorCode::DeadlineExceeded,
                true,
            ),
            (
                CompanionSessionError::PendingCapacity,
                ErrorCode::ResourceExhausted,
                true,
            ),
            (
                CompanionSessionError::BindingCapacity,
                ErrorCode::ResourceExhausted,
                true,
            ),
            (
                CompanionSessionError::BindingExpired,
                ErrorCode::DeadlineExceeded,
                true,
            ),
        ] {
            assert_mapping(source, code, retryable);
        }
    }

    #[test]
    fn registry_failures_preserve_security_and_lifecycle_semantics() {
        for (source, code, retryable) in [
            (
                RegistryError::PairingCodeInvalid,
                ErrorCode::PolicyDenied,
                false,
            ),
            (RegistryError::ProfileNotFound, ErrorCode::NotFound, false),
            (
                RegistryError::ProfileMismatch,
                ErrorCode::PolicyDenied,
                false,
            ),
            (RegistryError::Revoked, ErrorCode::PolicyDenied, false),
            (
                RegistryError::AttachmentExpired,
                ErrorCode::PolicyDenied,
                false,
            ),
            (
                RegistryError::CredentialInvalid,
                ErrorCode::PolicyDenied,
                false,
            ),
        ] {
            assert_mapping(CompanionSessionError::Registry(source), code, retryable);
        }
    }
}

#[cfg(test)]
mod cleanup_state_tests {
    use super::*;
    use companion_protocol::{BrowserIdentity, CompanionCapabilities};
    use tokio::sync::broadcast;
    use types::{AttachmentId, CompanionId, ProfileId};

    struct UnusedTransport;

    #[async_trait]
    impl BidiTransport for UnusedTransport {
        async fn send(&self, _method: &str, _params: Value) -> Result<Value, CommandError> {
            panic!("cleanup state-boundary test must not use the transport")
        }

        fn subscribe_events(&self) -> Option<broadcast::Receiver<crate::bidi::BidiEvent>> {
            None
        }
    }

    struct UnusedObserver;

    #[async_trait]
    impl ExtensionObserver for UnusedObserver {
        async fn begin_page_binding(
            &self,
            _lease: &AttachmentLease,
            _page_id: &PageId,
        ) -> Result<Box<dyn ExtensionPageBinding>, CommandError> {
            panic!("cleanup state-boundary test must not begin a binding")
        }

        async fn observe(
            &self,
            _lease: &AttachmentLease,
            _page_id: &PageId,
            _command: &InspectCommand,
        ) -> Result<ExtensionObservation, CommandError> {
            panic!("cleanup state-boundary test must not observe")
        }

        async fn release_page_binding(
            &self,
            _lease: &AttachmentLease,
            _page_id: &PageId,
        ) -> Result<(), CommandError> {
            panic!("cleanup state-boundary test must not release a binding")
        }
    }

    fn test_cleanup() -> OpenPageCleanup {
        let registry = Arc::new(RwLock::new(HashMap::new()));
        OpenPageCleanup::new(
            PageOpenResources {
                lease: AttachmentLease {
                    attachment_id: AttachmentId::new(),
                    companion_id: CompanionId::new(),
                    profile_id: ProfileId::new(),
                    identity: BrowserIdentity {
                        engine: BrowserEngine::Firefox,
                        browser_name: "Firefox".into(),
                        browser_version: "128.0".into(),
                        os: "test".into(),
                        profile_label: "default-release".into(),
                    },
                    capabilities: CompanionCapabilities {
                        observe: true,
                        navigate: true,
                        native_input: true,
                        tabs: true,
                        frames: true,
                        native_dialogs: false,
                    },
                    expires_at: Instant::now() + Duration::from_secs(30),
                },
                transport: Arc::new(UnusedTransport),
                observer: Arc::new(UnusedObserver),
                pages: Arc::new(RwLock::new(HashMap::new())),
                page_cleanups: Arc::downgrade(&registry),
                har_recorder: Arc::new(worker_pool::HarRecorder::default()),
                cleanup_timeout: Duration::from_millis(10),
            },
            PageId::new(),
            Arc::new(AtomicBool::new(false)),
        )
    }

    #[tokio::test]
    async fn network_log_capture_stops_when_cleanup_removes_a_missing_page() {
        let cleanup = test_cleanup();
        let context = "missing-context";
        cleanup.context_created(context.into()).await;
        cleanup.resources.pages.write().await.insert(
            cleanup.page_id.clone(),
            PageContext::Ready {
                context: context.into(),
                title: "Page".into(),
            },
        );
        let recorder = &cleanup.resources.har_recorder;
        let (since, _) = recorder.start_export_for(context);
        assert!(recorder.exports_request_for(Some(context), since));
        let cleanups = Arc::new(RwLock::new(HashMap::from([(
            cleanup.page_id.clone(),
            cleanup.clone(),
        )])));

        let removals = mark_all_contexts(&cleanup.resources.pages, &cleanups).await;
        let failure = Arc::new(TaskMutex::new(None));
        release_removed_pages(&failure, removals).await;

        assert!(cleanup.resources.pages.read().await.is_empty());
        assert!(!recorder.exports_request_for(Some(context), since));
    }

    #[tokio::test]
    async fn resource_setters_wait_for_cleanup_boundary_before_clearing_completed_stages() {
        let cleanup = test_cleanup();
        cleanup.execution.stage.store(
            CLEANUP_RESTORE_DONE | CLEANUP_CLOSE_DONE | CLEANUP_BINDING_DONE,
            Ordering::Release,
        );
        let boundary = cleanup.execution.run.lock().await;
        let setter_cleanup = cleanup.clone();
        let setters = tokio::spawn(async move {
            setter_cleanup.binding_started().await;
            setter_cleanup.context_created("late-context".into()).await;
            setter_cleanup.title_captured("Late title".into()).await;
        });

        tokio::task::yield_now().await;
        assert!(!setters.is_finished());
        assert_eq!(cleanup.details().context, None);
        assert_eq!(
            cleanup.execution.stage.load(Ordering::Acquire),
            CLEANUP_RESTORE_DONE | CLEANUP_CLOSE_DONE | CLEANUP_BINDING_DONE
        );

        drop(boundary);
        setters.await.unwrap();
        let details = cleanup.details();
        assert!(details.binding_started);
        assert_eq!(details.context.as_deref(), Some("late-context"));
        assert_eq!(details.original_title.as_deref(), Some("Late title"));
        assert_eq!(
            cleanup.execution.stage.load(Ordering::Acquire)
                & (CLEANUP_RESTORE_DONE | CLEANUP_CLOSE_DONE | CLEANUP_BINDING_DONE),
            0
        );
    }
}

#[cfg(test)]
mod truncate_tests {
    use super::truncate_utf8;

    #[test]
    fn truncation_never_splits_a_codepoint() {
        let text = "é".repeat(100);
        let cut = truncate_utf8(&text, 51);
        assert_eq!(cut.len(), 50);

        let ascii = "a".repeat(100);
        assert_eq!(truncate_utf8(&ascii, 51).len(), 51);

        let short = "héllo";
        assert_eq!(truncate_utf8(short, 100), short);
    }
}

#[cfg(test)]
mod js_string_tests {
    use super::js_string;

    #[test]
    fn cookie_text_cannot_escape_its_string_literal() {
        assert_eq!(js_string("a;b\n"), "\"a;b\\n\"");
        assert_eq!(js_string("x\";alert(1);//"), "\"x\\\";alert(1);//\"");
        assert_eq!(js_string("back\\slash"), "\"back\\\\slash\"");
    }
}

#[cfg(test)]
mod enter_key_tests {
    use super::FirefoxCompanionWorker;
    use behavioral_engine::{SessionRandom, TextConfig, TypingSimulator};

    #[test]
    fn a_typed_line_break_is_dispatched_as_the_enter_key() {
        let simulator = TypingSimulator::new(TextConfig::default());
        let mut random = SessionRandom::new(7);
        let actions = simulator.generate_with_clear(&mut random, "widget\n", true);
        let params = FirefoxCompanionWorker::behavioral_typing_to_bidi("context-1", &actions);
        let keys = params["actions"][0]["actions"]
            .as_array()
            .expect("key actions");
        for kind in ["keyDown", "keyUp"] {
            assert!(
                keys.iter()
                    .any(|action| action["type"] == kind && action["value"] == "\u{e007}"),
                "no {kind} for Enter in {keys:?}"
            );
        }
        assert!(
            keys.iter()
                .all(|action| action["value"] != "\n" && action["value"] != "\r"),
            "a raw line break reached the BiDi key actions: {keys:?}"
        );
    }
}

#[cfg(test)]
mod har_export_tests {
    use super::*;
    use companion_protocol::{BrowserIdentity, CompanionCapabilities};
    use tokio::sync::broadcast;
    use types::{AttachmentId, CompanionId, ProfileId};

    struct DummyTransport {
        events: broadcast::Sender<BidiEvent>,
    }

    #[async_trait]
    impl BidiTransport for DummyTransport {
        async fn send(&self, method: &str, _params: Value) -> Result<Value, CommandError> {
            if method == "script.addPreloadScript" {
                return Ok(json!({"script": "preload-1"}));
            }
            Ok(json!({}))
        }

        fn subscribe_events(&self) -> Option<broadcast::Receiver<BidiEvent>> {
            Some(self.events.subscribe())
        }
    }

    struct DummyObserver;

    #[async_trait]
    impl ExtensionObserver for DummyObserver {
        async fn begin_page_binding(
            &self,
            _lease: &AttachmentLease,
            _page_id: &PageId,
        ) -> Result<Box<dyn ExtensionPageBinding>, CommandError> {
            panic!("HAR export test must not begin a binding")
        }

        async fn observe(
            &self,
            _lease: &AttachmentLease,
            _page_id: &PageId,
            _command: &InspectCommand,
        ) -> Result<ExtensionObservation, CommandError> {
            panic!("HAR export test must not observe")
        }

        async fn release_page_binding(
            &self,
            _lease: &AttachmentLease,
            _page_id: &PageId,
        ) -> Result<(), CommandError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn pre_export_requests_strip_url_and_omit_raw_metadata_even_when_completed_later() {
        let (events, _) = broadcast::channel(8);
        let transport = Arc::new(DummyTransport {
            events: events.clone(),
        });
        let lease = AttachmentLease {
            attachment_id: AttachmentId::new(),
            companion_id: CompanionId::new(),
            profile_id: ProfileId::new(),
            identity: BrowserIdentity {
                engine: BrowserEngine::Firefox,
                browser_name: "Firefox".into(),
                browser_version: "140.0".into(),
                os: "test".into(),
                profile_label: "default-release".into(),
            },
            capabilities: CompanionCapabilities {
                observe: true,
                navigate: true,
                native_input: true,
                tabs: true,
                frames: true,
                native_dialogs: false,
            },
            expires_at: Instant::now() + Duration::from_secs(30),
        };
        let worker = FirefoxCompanionWorker::new(
            WorkerId::new(),
            PathBuf::from("ff-har-test"),
            lease,
            transport,
            Arc::new(DummyObserver),
        )
        .await
        .unwrap();

        events
            .send(BidiEvent {
                method: "network.beforeRequestSent".into(),
                params: json!({
                    "context": "ctx-1",
                    "request": {"request": "req-ok", "url": "https://user:pass@example.test/ok?token=secret#frag", "method": "GET"}
                }),
            })
            .unwrap();
        events
            .send(BidiEvent {
                method: "network.beforeRequestSent".into(),
                params: json!({
                    "context": "ctx-1",
                    "request": {"request": "req-err", "url": "https://example.test/err?secret=2", "method": "GET"}
                }),
            })
            .unwrap();
        tokio::time::sleep(Duration::from_millis(15)).await;

        // Start export for ctx-1 while both requests are still in flight.
        let (since_1, started) = worker.har_recorder.start_export_for("ctx-1");
        assert!(started);

        events
            .send(BidiEvent {
                method: "network.responseCompleted".into(),
                params: json!({
                    "context": "ctx-1",
                    "request": {"request": "req-ok"},
                    "response": {"status": 200, "statusText": "Secret OK", "mimeType": "application/json", "content": {"size": 10}}
                }),
            })
            .unwrap();
        events
            .send(BidiEvent {
                method: "network.fetchError".into(),
                params: json!({
                    "context": "ctx-1",
                    "request": {"request": "req-err"},
                    "errorText": "SECRET_ERROR_TEXT"
                }),
            })
            .unwrap();
        // Queued pre-export event on ctx-1 delivered after start_export_for,
        // carrying browser timestamps before export started.
        let queued_start = since_1 - 1000.0;
        let queued_end = since_1 - 920.0;
        events
            .send(BidiEvent {
                method: "network.beforeRequestSent".into(),
                params: json!({
                    "context": "ctx-1",
                    "timestamp": queued_start,
                    "request": {"request": "req-queued", "url": "https://example.test/queued?secret=3", "method": "GET"}
                }),
            })
            .unwrap();
        events
            .send(BidiEvent {
                method: "network.responseCompleted".into(),
                params: json!({
                    "context": "ctx-1",
                    "timestamp": queued_end,
                    "request": {"request": "req-queued"},
                    "response": {"status": 200, "statusText": "Queued Secret", "mimeType": "text/plain", "content": {"size": 4}}
                }),
            })
            .unwrap();
        // Post-export request on ctx-2 must stay redacted because only ctx-1 exported.
        events
            .send(BidiEvent {
                method: "network.beforeRequestSent".into(),
                params: json!({
                    "context": "ctx-2",
                    "request": {"request": "req-other", "url": "https://other.test/api?token=priv", "method": "GET"}
                }),
            })
            .unwrap();
        events
            .send(BidiEvent {
                method: "network.responseCompleted".into(),
                params: json!({
                    "context": "ctx-2",
                    "request": {"request": "req-other"},
                    "response": {"status": 200, "statusText": "Other Secret", "mimeType": "application/json", "content": {"size": 5}}
                }),
            })
            .unwrap();

        tokio::time::timeout(Duration::from_secs(2), async {
            while worker.har_recorder.take(false).await.len() < 4 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();

        let entries = worker.har_recorder.take(false).await;
        let ok = entries
            .iter()
            .find(|entry| entry.url == "https://example.test/ok")
            .expect("stripped ok url missing");
        assert_eq!(ok.status, Some(200));
        assert_eq!(ok.status_text, None);
        assert_eq!(ok.mime_type, None);
        assert!(ok.elapsed_ms.unwrap_or(0.0) >= 5.0);

        let err = entries
            .iter()
            .find(|entry| entry.url == "https://example.test/err")
            .expect("stripped err url missing");
        assert_eq!(err.error_text, None);
        assert!(err.elapsed_ms.unwrap_or(0.0) >= 5.0);

        let queued = entries
            .iter()
            .find(|entry| entry.url == "https://example.test/queued")
            .expect("stripped queued url missing");
        assert_eq!(queued.status_text, None);
        assert_eq!(queued.mime_type, None);
        assert_eq!(queued.started_unix_ms, queued_start);
        assert_eq!(queued.elapsed_ms, Some(80.0));

        let other = entries
            .iter()
            .find(|entry| entry.url == "https://other.test/api")
            .expect("stripped ctx-2 url missing");
        assert_eq!(other.status_text, None);
        assert_eq!(other.mime_type, None);
    }
}
