use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use futures::channel::mpsc::{Receiver, Sender, channel, unbounded};
use futures::channel::oneshot::channel as oneshot_channel;
use futures::stream::Fuse;
use futures::{SinkExt, StreamExt};

use chromiumoxide_cdp::cdp::browser_protocol::browser::{GetVersionParams, GetVersionReturns};
use chromiumoxide_cdp::cdp::browser_protocol::dom::{
    DiscardSearchResultsParams, GetSearchResultsParams, NodeId, PerformSearchParams,
    QuerySelectorAllParams, QuerySelectorParams, Rgba,
};
use chromiumoxide_cdp::cdp::browser_protocol::emulation::{
    ClearDeviceMetricsOverrideParams, SetDefaultBackgroundColorOverrideParams,
    SetDeviceMetricsOverrideParams,
};
use chromiumoxide_cdp::cdp::browser_protocol::input::{
    DispatchKeyEventParams, DispatchKeyEventType, DispatchMouseEventParams, DispatchMouseEventType,
    MouseButton,
};
use chromiumoxide_cdp::cdp::browser_protocol::page::{
    AddScriptToEvaluateOnNewDocumentParams, CreateIsolatedWorldParams, FrameId,
    GetLayoutMetricsParams, GetLayoutMetricsReturns, RemoveScriptToEvaluateOnNewDocumentParams,
    Viewport,
};
use chromiumoxide_cdp::cdp::browser_protocol::target::{ActivateTargetParams, SessionId, TargetId};
use chromiumoxide_cdp::cdp::js_protocol::runtime::{
    AddBindingParams, CallFunctionOnParams, CallFunctionOnReturns, EvaluateParams,
    EventBindingCalled, ExecutionContextId, RemoteObjectId, RemoveBindingParams,
};
use chromiumoxide_types::{Command, CommandResponse};

use crate::cmd::{CommandMessage, to_command_response};
use crate::error::{CdpError, Result};
use crate::handler::commandfuture::CommandFuture;
use crate::handler::domworld::DOMWorldKind;
use crate::handler::frame::UTILITY_WORLD_NAME;
use crate::handler::httpfuture::HttpFuture;
use crate::handler::target::{
    FrameContext, GetExecutionContext, SetExecutionContext, TargetMessage,
};
use crate::handler::target_message_future::TargetMessageFuture;
use crate::js::EvaluationResult;
use crate::layout::Point;
use crate::listeners::{EventListenerRequest, EventStream};
use crate::page::ScreenshotParams;
use crate::{ArcHttpRequest, keys, utils};

#[derive(Debug)]
pub struct PageHandle {
    pub(crate) rx: Fuse<Receiver<TargetMessage>>,
    page: Arc<PageInner>,
}

impl PageHandle {
    pub fn new(target_id: TargetId, session_id: SessionId, opener_id: Option<TargetId>) -> Self {
        let (commands, rx) = channel(1);
        let page = PageInner {
            target_id,
            session_id,
            opener_id,
            sender: commands,
        };
        Self {
            rx: rx.fuse(),
            page: Arc::new(page),
        }
    }

    pub(crate) fn inner(&self) -> &Arc<PageInner> {
        &self.page
    }
}

#[derive(Clone, Debug)]
pub(crate) struct PageInner {
    target_id: TargetId,
    session_id: SessionId,
    opener_id: Option<TargetId>,
    sender: Sender<TargetMessage>,
}

impl PageInner {
    /// Execute a PDL command and return its response
    pub(crate) async fn execute<T: Command>(&self, cmd: T) -> Result<CommandResponse<T::Response>> {
        execute(cmd, self.sender.clone(), Some(self.session_id.clone())).await
    }

    /// Create a PDL command future
    pub(crate) fn command_future<T: Command>(&self, cmd: T) -> Result<CommandFuture<T>> {
        CommandFuture::new(cmd, self.sender.clone(), Some(self.session_id.clone()))
    }

    /// This creates navigation future with the final http response when the page is loaded
    pub(crate) fn wait_for_navigation(&self) -> TargetMessageFuture<ArcHttpRequest> {
        TargetMessageFuture::<ArcHttpRequest>::wait_for_navigation(self.sender.clone())
    }

    /// This creates HTTP future with navigation and responds with the final
    /// http response when the page is loaded
    pub(crate) fn http_future<T: Command>(&self, cmd: T) -> Result<HttpFuture<T>> {
        Ok(HttpFuture::new(
            self.sender.clone(),
            self.command_future(cmd)?,
        ))
    }

    /// The identifier of this page's target
    pub fn target_id(&self) -> &TargetId {
        &self.target_id
    }

    /// The identifier of this page's target's session
    pub fn session_id(&self) -> &SessionId {
        &self.session_id
    }

    /// The identifier of this page's target's opener target
    pub fn opener_id(&self) -> &Option<TargetId> {
        &self.opener_id
    }

    pub(crate) fn sender(&self) -> &Sender<TargetMessage> {
        &self.sender
    }

    /// Returns the first element in the node which matches the given CSS
    /// selector.
    pub async fn find_element(&self, selector: impl Into<String>, node: NodeId) -> Result<NodeId> {
        Ok(self
            .execute(QuerySelectorParams::new(node, selector))
            .await?
            .node_id)
    }

    /// Activates (focuses) the target.
    pub async fn activate(&self) -> Result<&Self> {
        self.execute(ActivateTargetParams::new(self.target_id().clone()))
            .await?;
        Ok(self)
    }

    /// Version information about the browser
    pub async fn version(&self) -> Result<GetVersionReturns> {
        Ok(self.execute(GetVersionParams::default()).await?.result)
    }

    /// Return all `Element`s inside the node that match the given selector
    pub(crate) async fn find_elements(
        &self,
        selector: impl Into<String>,
        node: NodeId,
    ) -> Result<Vec<NodeId>> {
        Ok(self
            .execute(QuerySelectorAllParams::new(node, selector))
            .await?
            .result
            .node_ids)
    }

    /// Returns all elements which matches the given xpath selector
    pub async fn find_xpaths(&self, query: impl Into<String>) -> Result<Vec<NodeId>> {
        let perform_search_returns = self
            .execute(PerformSearchParams {
                query: query.into(),
                include_user_agent_shadow_dom: Some(true),
            })
            .await?
            .result;

        let search_results = self
            .execute(GetSearchResultsParams::new(
                perform_search_returns.search_id.clone(),
                0,
                perform_search_returns.result_count,
            ))
            .await?
            .result;

        self.execute(DiscardSearchResultsParams::new(
            perform_search_returns.search_id,
        ))
        .await?;

        Ok(search_results.node_ids)
    }

    /// Moves the mouse to this point (dispatches a mouseMoved event)
    pub async fn move_mouse(&self, point: Point) -> Result<&Self> {
        self.execute(DispatchMouseEventParams::new(
            DispatchMouseEventType::MouseMoved,
            point.x,
            point.y,
        ))
        .await?;
        Ok(self)
    }

    /// Performs a mouse click event at the point's location
    pub async fn click(&self, point: Point) -> Result<&Self> {
        let default_opts = chromiumoxide_types::ClickOptions::default();
        self.click_with(point, default_opts).await
    }

    /// Performs a mouse click event at the point's location with custom options
    pub async fn click_with(
        &self,
        point: Point,
        options: chromiumoxide_types::ClickOptions,
    ) -> Result<&Self> {
        let cmd = DispatchMouseEventParams::builder()
            .x(point.x)
            .y(point.y)
            .button(MouseButton::Left)
            .click_count(options.click_count);

        self.move_mouse(point)
            .await?
            .execute(
                cmd.clone()
                    .r#type(DispatchMouseEventType::MousePressed)
                    .build()
                    .unwrap(),
            )
            .await?;

        self.execute(
            cmd.r#type(DispatchMouseEventType::MouseReleased)
                .build()
                .unwrap(),
        )
        .await?;
        Ok(self)
    }

    /// This simulates pressing keys on the page.
    ///
    /// # Note The `input` is treated as series of `KeyDefinition`s, where each
    /// char is inserted as a separate keystroke. So sending
    /// `page.type_str("Enter")` will be processed as a series of single
    /// keystrokes:  `["E", "n", "t", "e", "r"]`. To simulate pressing the
    /// actual Enter key instead use `page.press_key(
    /// keys::get_key_definition("Enter").unwrap())`.
    pub async fn type_str(&self, input: impl AsRef<str>) -> Result<&Self> {
        for c in input.as_ref().split("").filter(|s| !s.is_empty()) {
            self.press_key(c).await?;
        }
        Ok(self)
    }

    /// Uses the `DispatchKeyEvent` mechanism to simulate pressing keyboard
    /// keys.
    pub async fn press_key(&self, key: impl AsRef<str>) -> Result<&Self> {
        let key = key.as_ref();
        let key_definition = keys::get_key_definition(key)
            .ok_or_else(|| CdpError::msg(format!("Key not found: {key}")))?;
        let mut cmd = DispatchKeyEventParams::builder();

        // See https://github.com/GoogleChrome/puppeteer/blob/62da2366c65b335751896afbb0206f23c61436f1/lib/Input.js#L114-L115
        // And https://github.com/GoogleChrome/puppeteer/blob/62da2366c65b335751896afbb0206f23c61436f1/lib/Input.js#L52
        let key_down_event_type = if let Some(txt) = key_definition.text {
            cmd = cmd.text(txt);
            DispatchKeyEventType::KeyDown
        } else if key_definition.key.len() == 1 {
            cmd = cmd.text(key_definition.key);
            DispatchKeyEventType::KeyDown
        } else {
            DispatchKeyEventType::RawKeyDown
        };

        cmd = cmd
            .r#type(DispatchKeyEventType::KeyDown)
            .key(key_definition.key)
            .code(key_definition.code)
            .windows_virtual_key_code(key_definition.key_code)
            .native_virtual_key_code(key_definition.key_code);

        self.execute(cmd.clone().r#type(key_down_event_type).build().unwrap())
            .await?;
        self.execute(cmd.r#type(DispatchKeyEventType::KeyUp).build().unwrap())
            .await?;
        Ok(self)
    }

    /// Calls function with given declaration on the remote object with the
    /// matching id
    pub async fn call_js_fn(
        &self,
        function_declaration: impl Into<String>,
        await_promise: bool,
        remote_object_id: RemoteObjectId,
    ) -> Result<CallFunctionOnReturns> {
        let resp = self
            .execute(
                CallFunctionOnParams::builder()
                    .object_id(remote_object_id)
                    .function_declaration(function_declaration)
                    .generate_preview(true)
                    .await_promise(await_promise)
                    .build()
                    .unwrap(),
            )
            .await?;
        Ok(resp.result)
    }

    /// Like [`Self::call_js_fn`], but requests the result by value (JSON)
    /// instead of a remote object reference. Used for scripts that return
    /// plain data (e.g. an array of collected records) rather than a DOM
    /// handle.
    pub async fn call_js_fn_by_value(
        &self,
        function_declaration: impl Into<String>,
        await_promise: bool,
        remote_object_id: RemoteObjectId,
    ) -> Result<serde_json::Value> {
        let resp = self
            .execute(
                CallFunctionOnParams::builder()
                    .object_id(remote_object_id)
                    .function_declaration(function_declaration)
                    .return_by_value(true)
                    .await_promise(await_promise)
                    .build()
                    .unwrap(),
            )
            .await?;
        if let Some(exception) = resp.result.exception_details {
            return Err(CdpError::JavascriptException(Box::new(exception)));
        }
        // CDP leaves `value` out for `undefined` and sends `null` for `null`.
        Ok(resp.result.result.value.unwrap_or(serde_json::Value::Null))
    }

    pub async fn evaluate_expression(
        &self,
        evaluate: impl Into<EvaluateParams>,
    ) -> Result<EvaluationResult> {
        // Without a context id Chrome evaluates in the page's main world.
        let mut evaluate = evaluate.into();
        if evaluate.await_promise.is_none() {
            evaluate.await_promise = Some(true);
        }
        if evaluate.return_by_value.is_none() {
            evaluate.return_by_value = Some(true);
        }

        let resp = self.execute(evaluate).await?.result;
        if let Some(exception) = resp.exception_details {
            return Err(CdpError::JavascriptException(Box::new(exception)));
        }

        Ok(EvaluationResult::new(resp.result))
    }

    pub async fn evaluate_function(
        &self,
        evaluate: impl Into<CallFunctionOnParams>,
    ) -> Result<EvaluationResult> {
        let mut evaluate = evaluate.into();
        if evaluate.execution_context_id.is_none() {
            evaluate.execution_context_id = self.execution_context().await?;
        }
        if evaluate.await_promise.is_none() {
            evaluate.await_promise = Some(true);
        }
        if evaluate.return_by_value.is_none() {
            evaluate.return_by_value = Some(true);
        }

        let resp = self.execute(evaluate).await?.result;
        if let Some(exception) = resp.exception_details {
            return Err(CdpError::JavascriptException(Box::new(exception)));
        }
        Ok(EvaluationResult::new(resp.result))
    }

    pub async fn execution_context(&self) -> Result<Option<ExecutionContextId>> {
        self.execution_context_for_world(None, DOMWorldKind::Main)
            .await
    }

    pub async fn secondary_execution_context(&self) -> Result<Option<ExecutionContextId>> {
        self.execution_context_for_world(None, DOMWorldKind::Secondary)
            .await
    }

    pub async fn frame_execution_context(
        &self,
        frame_id: FrameId,
    ) -> Result<Option<ExecutionContextId>> {
        self.execution_context_for_world(Some(frame_id), DOMWorldKind::Main)
            .await
    }

    pub async fn frame_secondary_execution_context(
        &self,
        frame_id: FrameId,
    ) -> Result<Option<ExecutionContextId>> {
        self.execution_context_for_world(Some(frame_id), DOMWorldKind::Secondary)
            .await
    }

    pub async fn execution_context_for_world(
        &self,
        frame_id: Option<FrameId>,
        dom_world: DOMWorldKind,
    ) -> Result<Option<ExecutionContextId>> {
        const ATTEMPTS: usize = 3;
        for _ in 0..ATTEMPTS {
            let (tx, rx) = oneshot_channel();
            self.sender
                .clone()
                .send(TargetMessage::GetExecutionContext(GetExecutionContext {
                    dom_world,
                    frame_id: frame_id.clone(),
                    tx,
                }))
                .await?;
            let Some(frame) = rx.await? else {
                return Ok(None);
            };
            if let Some(context) = frame.context {
                return Ok(Some(context));
            }
            let context = match dom_world {
                DOMWorldKind::Main => self.resolve_main_world(&frame).await?,
                DOMWorldKind::Secondary => self.resolve_isolated_world(&frame).await?,
            };
            let document = frame.document;
            self.sender
                .clone()
                .send(TargetMessage::SetExecutionContext(SetExecutionContext {
                    frame_id: frame.frame_id,
                    document,
                    dom_world,
                    context,
                }))
                .await?;
            let (tx, rx) = oneshot_channel();
            self.sender
                .clone()
                .send(TargetMessage::GetExecutionContext(GetExecutionContext {
                    dom_world,
                    frame_id: frame_id.clone(),
                    tx,
                }))
                .await?;
            match rx.await? {
                Some(current)
                    if current.document == document && current.context == Some(context) =>
                {
                    return Ok(Some(context));
                }
                Some(_) => continue,
                None => return Ok(None),
            }
        }
        Err(CdpError::msg(
            "the frame changed while resolving its execution context",
        ))
    }

    /// Learns a frame's main-world context id without `Runtime.enable`: a page
    /// script takes a one-shot binding off the global object and calls it when
    /// an isolated world of that frame dispatches a random event.
    async fn resolve_main_world(&self, frame: &FrameContext) -> Result<ExecutionContextId> {
        let page = self.clone();
        let frame_id = frame.frame_id.clone();
        let timeout = frame.timeout;
        // Dropping a timed-out caller must leave the registration task running until cleanup.
        tokio::spawn(async move { page.capture_main_world(frame_id, timeout).await })
            .await
            .map_err(|error| CdpError::msg(error.to_string()))?
    }

    async fn capture_main_world(
        &self,
        frame_id: FrameId,
        timeout: Duration,
    ) -> Result<ExecutionContextId> {
        let name = binding_name();
        let (tx, rx) = unbounded();
        self.sender
            .clone()
            .send(TargetMessage::AddEventListener(
                EventListenerRequest::new::<EventBindingCalled>(tx),
            ))
            .await?;
        let mut calls = EventStream::<EventBindingCalled>::new(rx);
        let capture = AddScriptToEvaluateOnNewDocumentParams::builder()
            .source(format!(
                "(()=>{{const n={name:?};const b=globalThis[n];if(typeof b!==\"function\")return;\
                 delete globalThis[n];document.addEventListener(n,()=>b(\"\"),{{once:true}})}})()"
            ))
            .run_immediately(true)
            .build()
            .map_err(CdpError::msg)?;
        if let Err(error) = self.execute(AddBindingParams::new(name.clone())).await {
            let _ = self.execute(RemoveBindingParams::new(name)).await;
            return Err(error);
        }
        let script = match self.execute(capture).await {
            Ok(script) => script.result.identifier,
            Err(error) => {
                let _ = self.execute(RemoveBindingParams::new(name)).await;
                return Err(error);
            }
        };
        let answered = tokio::time::timeout(timeout, async {
            let world = CreateIsolatedWorldParams::builder()
                .frame_id(frame_id)
                .world_name(name.clone())
                .build()
                .map_err(CdpError::msg)?;
            let world = self.execute(world).await?.result.execution_context_id;
            let dispatch = EvaluateParams::builder()
                .expression(format!("document.dispatchEvent(new Event({name:?}))"))
                .context_id(world)
                .build()
                .map_err(CdpError::msg)?;
            self.execute(dispatch).await?;
            while let Some(call) = calls.next().await {
                if call.name == name {
                    return Ok(call.execution_context_id);
                }
            }
            Err(CdpError::msg(
                "the page closed before its main world answered",
            ))
        })
        .await
        .unwrap_or_else(|_| Err(CdpError::msg("the page's main world did not answer")));
        // The binding goes first: a document started after the script is gone
        // would otherwise keep the binding on its global object.
        let _ = self.execute(RemoveBindingParams::new(name)).await;
        let _ = self
            .execute(RemoveScriptToEvaluateOnNewDocumentParams::new(script))
            .await;
        answered
    }

    /// A frame's isolated world, created on demand.
    async fn resolve_isolated_world(&self, frame: &FrameContext) -> Result<ExecutionContextId> {
        let world = CreateIsolatedWorldParams::builder()
            .frame_id(frame.frame_id.clone())
            .world_name(UTILITY_WORLD_NAME)
            .grant_univeral_access(true)
            .build()
            .map_err(CdpError::msg)?;
        Ok(self.execute(world).await?.result.execution_context_id)
    }

    /// Returns metrics relating to the layout of the page
    pub async fn layout_metrics(&self) -> Result<GetLayoutMetricsReturns> {
        Ok(self
            .execute(GetLayoutMetricsParams::default())
            .await?
            .result)
    }

    pub async fn screenshot(&self, params: impl Into<ScreenshotParams>) -> Result<Vec<u8>> {
        let params = params.into();
        let full_page = params.full_page();
        let omit_background = params.omit_background();

        let mut cdp_params = params.cdp_params;

        if full_page {
            let metrics = self.layout_metrics().await?;
            let width = metrics.css_content_size.width;
            let height = metrics.css_content_size.height;

            cdp_params.clip = Some(Viewport {
                x: 0.,
                y: 0.,
                width,
                height,
                scale: 1.,
            });

            self.execute(SetDeviceMetricsOverrideParams::new(
                width as i64,
                height as i64,
                1.,
                false,
            ))
            .await?;
        }

        if omit_background {
            self.execute(SetDefaultBackgroundColorOverrideParams {
                color: Some(Rgba {
                    r: 0,
                    g: 0,
                    b: 0,
                    a: Some(0.),
                }),
            })
            .await?;
        }

        let res = self.execute(cdp_params).await?.result;

        if omit_background {
            self.execute(SetDefaultBackgroundColorOverrideParams { color: None })
                .await?;
        }

        if full_page {
            self.execute(ClearDeviceMetricsOverrideParams {}).await?;
        }

        Ok(utils::base64::decode(&res.data)?)
    }
}

pub(crate) async fn execute<T: Command>(
    cmd: T,
    mut sender: Sender<TargetMessage>,
    session: Option<SessionId>,
) -> Result<CommandResponse<T::Response>> {
    let (tx, rx) = oneshot_channel();
    let method = cmd.identifier();
    let msg = CommandMessage::with_session(cmd, tx, session)?;

    sender.send(TargetMessage::Command(msg)).await?;
    let resp = rx.await??;
    to_command_response::<T>(resp, method)
}

/// A fresh name of 13 lowercase letters a page cannot predict.
fn binding_name() -> String {
    use std::hash::{BuildHasher, Hasher};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u64(NEXT.fetch_add(1, Ordering::Relaxed));
    let mut bits = hasher.finish();
    (0..13)
        .map(|_| {
            let letter = char::from(b'a' + (bits % 26) as u8);
            bits /= 26;
            letter
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chromiumoxide_cdp::cdp::browser_protocol::target::{SessionId, TargetId};
    use chromiumoxide_types::{CallId, Response};
    use futures::StreamExt;

    #[tokio::test]
    async fn cancelled_context_lookup_removes_the_temporary_registration() {
        use std::time::Duration;

        let handle = PageHandle::new(TargetId::new("target"), SessionId::new("session"), None);
        let PageHandle { mut rx, page } = handle;
        let (installed, installed_rx) = oneshot_channel();
        let mut installed = Some(installed);
        let (resume, resume_rx) = oneshot_channel();
        let mut resume_rx = Some(resume_rx);
        let responder = tokio::spawn(async move {
            let mut methods = Vec::new();
            while let Some(message) = rx.next().await {
                match message {
                    TargetMessage::AddEventListener(_) => {}
                    TargetMessage::Command(command) => {
                        let (request, sender) = command.split();
                        let method = request.method.to_string();
                        let result = match method.as_str() {
                            AddScriptToEvaluateOnNewDocumentParams::IDENTIFIER => {
                                installed.take().unwrap().send(()).unwrap();
                                resume_rx.take().unwrap().await.unwrap();
                                serde_json::json!({ "identifier": "temporary-script" })
                            }
                            CreateIsolatedWorldParams::IDENTIFIER => {
                                serde_json::json!({ "executionContextId": 11 })
                            }
                            _ => serde_json::json!({}),
                        };
                        let _ = sender.send(Ok(Response {
                            id: CallId::new(1),
                            result: Some(result),
                            error: None,
                        }));
                        methods.push(method.clone());
                        if method == RemoveScriptToEvaluateOnNewDocumentParams::IDENTIFIER {
                            return methods;
                        }
                    }
                    other => panic!("unexpected target message: {other:?}"),
                }
            }
            methods
        });
        let lookup = tokio::spawn(async move {
            page.resolve_main_world(&FrameContext {
                frame_id: FrameId::new("frame"),
                document: 1,
                context: None,
                timeout: Duration::from_millis(50),
            })
            .await
        });
        tokio::time::timeout(Duration::from_secs(2), installed_rx)
            .await
            .unwrap()
            .unwrap();
        lookup.abort();
        assert!(lookup.await.unwrap_err().is_cancelled());
        resume.send(()).unwrap();
        let methods = tokio::time::timeout(Duration::from_secs(2), responder)
            .await
            .unwrap()
            .unwrap();
        assert!(
            methods.ends_with(&[
                RemoveBindingParams::IDENTIFIER.to_owned(),
                RemoveScriptToEvaluateOnNewDocumentParams::IDENTIFIER.to_owned(),
            ]),
            "{methods:?}"
        );
    }

    #[tokio::test]
    async fn a_context_resolved_across_navigation_is_not_returned() {
        let handle = PageHandle::new(TargetId::new("target"), SessionId::new("session"), None);
        let PageHandle { mut rx, page } = handle;
        let responder = tokio::spawn(async move {
            let mut document = 1u64;
            let mut cached: Option<ExecutionContextId> = None;
            let mut next_context = 11i64;
            let mut navigated = false;
            while let Some(message) = rx.next().await {
                match message {
                    TargetMessage::GetExecutionContext(request) => {
                        let _ = request.tx.send(Some(FrameContext {
                            frame_id: FrameId::new("frame"),
                            document,
                            context: cached,
                            timeout: std::time::Duration::from_secs(1),
                        }));
                    }
                    TargetMessage::SetExecutionContext(resolved) => {
                        if !navigated {
                            navigated = true;
                            document += 1;
                            cached = None;
                        } else if resolved.document == document {
                            cached = Some(resolved.context);
                        }
                    }
                    TargetMessage::Command(command) => {
                        let (request, sender) = command.split();
                        assert_eq!(
                            request.method.as_ref(),
                            CreateIsolatedWorldParams::IDENTIFIER
                        );
                        let context = ExecutionContextId::new(next_context);
                        next_context += 1;
                        let response = Response {
                            id: CallId::new(1),
                            result: Some(serde_json::json!({ "executionContextId": context })),
                            error: None,
                        };
                        let _ = sender.send(Ok(response));
                    }
                    other => panic!("unexpected target message: {other:?}"),
                }
            }
        });

        let resolved = page.secondary_execution_context().await.unwrap();
        responder.abort();
        assert_eq!(resolved, Some(ExecutionContextId::new(12)));
    }
}
