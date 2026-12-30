//! Name-matched `tools/call` dispatch (kept out of `call_tool` preamble).
//!
//! Routes to one of six per-domain dispatchers. Each owns a disjoint set of
//! tool names, declared in its own `TOOLS`, and returns the finished response.

use super::*;

impl Server {
    /// `handle` is the workflow handle `call_tool` resolved for this call
    /// (`None` for a raw-id call). The `WORKFLOW_SCOPE_TOOLS` dispatchers
    /// need it, to run the closed-page rule in `submit_envelope`;
    /// `workflow_start` takes no scope and `dispatch_workflow` tools mint
    /// their own. `defaulted_handle` is that same handle again, but only
    /// when the call carried no scope at all and
    /// `WorkflowHandles::normalize_arguments` resolved it against this
    /// connection's one live binding -- those same dispatchers thread
    /// it to `finish_tool` (or `workflow_observe_success`), which attaches
    /// `workflowHandleDefaulted` evidence to a successful outcome.
    pub(super) async fn dispatch_named_tool(
        &self,
        id: Value,
        call: ToolCall,
        context: types::RequestContext,
        handle: Option<String>,
        defaulted_handle: Option<String>,
        probe: Option<&tool_call_journal::ToolCallProbe>,
    ) -> Value {
        let name = call.name.as_str();
        match crate::catalog::descriptor(name)
            .expect("availability checked above")
            .group
        {
            crate::catalog::DispatchGroup::AgentWorkflow => {
                self.dispatch_agent_workflow(
                    id,
                    call,
                    context,
                    handle.as_deref(),
                    defaulted_handle.as_deref(),
                    probe,
                )
                .await
            }
            crate::catalog::DispatchGroup::Lifecycle => {
                self.dispatch_lifecycle(id, call, context).await
            }
            crate::catalog::DispatchGroup::Primitives => {
                self.dispatch_primitives(
                    id,
                    call,
                    context,
                    handle.as_deref(),
                    defaulted_handle.as_deref(),
                )
                .await
            }
            crate::catalog::DispatchGroup::Intents => {
                self.dispatch_intents(
                    id,
                    call,
                    context,
                    handle.as_deref(),
                    defaulted_handle.as_deref(),
                )
                .await
            }
            crate::catalog::DispatchGroup::PageOps => {
                self.dispatch_page_ops(
                    id,
                    call,
                    context,
                    handle.as_deref(),
                    defaulted_handle.as_deref(),
                )
                .await
            }
            crate::catalog::DispatchGroup::Workflow => {
                self.dispatch_workflow(id, call, context).await
            }
            crate::catalog::DispatchGroup::Toolset => {
                unreachable!("toolset switch is handled before dispatch")
            }
        }
    }

    /// Turns a dispatched result into the wire response.
    ///
    /// Shared by every domain dispatcher so the success and interface-error
    /// shaping stays in one place rather than being copied six times.
    /// `defaulted_handle` (`Some` only for a call `dispatch_named_tool`
    /// resolved by the single-live-binding default) earns the outcome a
    /// `workflowHandleDefaulted` evidence item -- attached here, after any
    /// per-tool evidence projection (`intent_complete_form`'s compact
    /// summary among them) has already run, so it is always appended to the
    /// final evidence array rather than a copy that projection discards.
    pub(super) async fn finish_tool(
        &self,
        id: Value,
        result: interface_core::InterfaceResult<Value>,
        defaulted_handle: Option<&str>,
        name: &str,
    ) -> Value {
        self.finish_tool_with_images(id, result, defaulted_handle, name, true)
            .await
    }

    pub(super) async fn finish_tool_with_images(
        &self,
        id: Value,
        result: interface_core::InterfaceResult<Value>,
        defaulted_handle: Option<&str>,
        name: &str,
        inline_images: bool,
    ) -> Value {
        match result {
            Ok(mut value) => {
                // A code step's destination hint is page text, whatever tool
                // found it.
                let carries_page_text = value["evidence"].as_array().is_some_and(|evidence| {
                    evidence.iter().any(|item| item["kind"] == "codeEntry")
                });
                if carries_page_text || crate::catalog::is_page_derived(name) {
                    value["pageDerived"] = json!(true);
                }
                if let Some(handle) = defaulted_handle {
                    push_evidence(&mut value, workflow_handle_defaulted_evidence(handle));
                }
                self.tool_success_with_images(id, value, inline_images)
                    .await
            }
            Err(interface_error) => interface_error_response(id, interface_error),
        }
    }
}
