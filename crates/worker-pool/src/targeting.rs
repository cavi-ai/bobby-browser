use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::pointer_hit::{
    covering_element_function, parse_pointer_hit, pointer_hit_function, CoveringElement, PointerHit,
};
use chromiumoxide::browser::BrowserHandle;
use chromiumoxide::cdp::browser_protocol::accessibility::{
    GetPartialAxTreeParams, QueryAxTreeParams,
};
#[cfg(test)]
use chromiumoxide::cdp::browser_protocol::dom::Node as CdpNode;
use chromiumoxide::cdp::browser_protocol::dom::{
    BackendNodeId, DescribeNodeParams, GetBoxModelParams, GetContentQuadsParams, GetDocumentParams,
    GetNodeForLocationParams, ResolveNodeParams, SetFileInputFilesParams, ShadowRootType,
};
use chromiumoxide::cdp::browser_protocol::input::InsertTextParams;
use chromiumoxide::cdp::browser_protocol::page::{
    CaptureScreenshotFormat, EventFileChooserOpened, GetFrameTreeParams, GetLayoutMetricsParams,
    SetInterceptFileChooserDialogParams, Viewport,
};
use chromiumoxide::cdp::js_protocol::runtime::{
    CallFunctionOnParams, EvaluateParams, ExecutionContextId, GetPropertiesParams,
    ReleaseObjectGroupParams, ReleaseObjectParams, RemoteObjectId,
};
use chromiumoxide::keys::get_key_definition;
use chromiumoxide::layout::{ElementQuad, Point};
use chromiumoxide::page::ScreenshotParams;
use chromiumoxide::{Command, Element, Method, Page};
use dom_engine::{
    accessibility_alignment_unnecessary, apply_accessibility_alignment, rank_candidates,
    resolve_candidates, Candidate, CandidateState, ResolutionDecision, ResolutionPolicy,
};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use types::{CommandError, ErrorCode, ErrorLayer, Evidence, PageId, TargetFingerprint, TargetSpec};

static TARGET_SCOPE: AtomicU64 = AtomicU64::new(1);
pub(crate) const MAX_TARGET_PATH_DEPTH: usize = 8;

pub struct ResolvedTarget {
    native: Option<Element>,
    locator: JsLocator,
    execution_page: Option<Page>,
    /// The frame the resolved element lives in; `None` for the main frame.
    /// The a11y snapshot's scoped mode fetches that frame's AX tree.
    frame_id: Option<chromiumoxide::cdp::browser_protocol::page::FrameId>,
    /// The selected iframe's semantic hop, ranked within its parent scope.
    pub(crate) iframe_hop: Option<types::SemanticTargetSegment>,
    /// Resolved ancestor hops, ranked within each parent frame.
    pub(crate) frame_path: Vec<types::SemanticTargetSegment>,
    /// The iframe element and its parent's session for every hop into a frame
    /// from another site: that frame reports geometry in its own viewport.
    frame_owners: Vec<FrameOwner>,
    pub evidence: Evidence,
}

struct FrameOwner {
    parent: Page,
    backend_node_id: BackendNodeId,
    child: Page,
}

/// Resolve the exact hit in the CDP session that reported it.
async fn describe_covering_node(
    page: &Page,
    backend_node_id: BackendNodeId,
) -> Option<CoveringElement> {
    let group = format!(
        "bobby-pointer-cover-{}",
        TARGET_SCOPE.fetch_add(1, Ordering::Relaxed)
    );
    let object = page
        .execute(
            ResolveNodeParams::builder()
                .backend_node_id(backend_node_id)
                .object_group(group.clone())
                .build(),
        )
        .await
        .ok()?
        .result
        .object;
    let request = CallFunctionOnParams::builder()
        .object_id(object.object_id?)
        .function_declaration(format!(
            "function(){{return ({})(null,this)}}",
            covering_element_function()
        ))
        .return_by_value(true)
        .build()
        .ok()?;
    let result = page.execute(request).await;
    let _ = page.execute(ReleaseObjectGroupParams::new(group)).await;
    let value = result.ok()?.result.result.value?;
    serde_json::from_value(value).ok()
}

/// Maps a child viewport point through the owner's content quad. Both scale
/// and rotation must be applied before adding the parent's viewport origin.
fn frame_point(point: Point, quad: &[f64], viewport: (f64, f64)) -> Option<Point> {
    if quad.len() != 8
        || viewport.0 <= 0.
        || viewport.1 <= 0.
        || !quad.iter().all(|value| value.is_finite())
    {
        return None;
    }
    Some(Point {
        x: quad[0]
            + point.x / viewport.0 * (quad[2] - quad[0])
            + point.y / viewport.1 * (quad[6] - quad[0]),
        y: quad[1]
            + point.x / viewport.0 * (quad[3] - quad[1])
            + point.y / viewport.1 * (quad[7] - quad[1]),
    })
}

/// Where a [`JsLocator`]'s `find(root, id)` lookups are rooted.
///
/// `ClosedRoot` anchors execution at a closed shadow root `Element` handle
/// (see [`discover_closed_shadow_roots`]) rather than a document/frame context:
/// `document.querySelector` cannot see into a closed tree, a handle already
/// inside one can.
#[derive(Clone)]
pub(crate) enum LocatorScope {
    Context(Option<ExecutionContextId>),
    ClosedRoot(Arc<Element>),
}

#[derive(Clone)]
struct JsLocator {
    scope: LocatorScope,
    shadow_hosts: Vec<String>,
    id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BrowserCandidate {
    id: String,
    css: Option<String>,
    tag: Option<String>,
    test_id: Option<String>,
    role: Option<String>,
    name: Option<String>,
    label: Option<String>,
    text: String,
    attributes: BTreeMap<String, String>,
    attached: bool,
    visible: bool,
    enabled: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FormControlValidity {
    pub valid: bool,
    pub validation_message: String,
}

impl ResolvedTarget {
    /// The session serving the target's frame: `fallback` for the page's own
    /// frames, the frame's own target for a frame from another site.
    pub(crate) fn execution_page<'a>(&'a self, fallback: &'a Page) -> &'a Page {
        self.execution_page.as_ref().unwrap_or(fallback)
    }

    /// The frame holding the resolved element, when it is not the main frame.
    pub(crate) fn frame_id(&self) -> Option<&chromiumoxide::cdp::browser_protocol::page::FrameId> {
        self.frame_id.as_ref()
    }

    /// The element's backend DOM node id, for correlating with AX tree nodes
    /// (`AxNode.backend_dom_node_id`).
    pub(crate) async fn backend_node_id(
        &self,
        page: &Page,
    ) -> Result<chromiumoxide::cdp::browser_protocol::dom::BackendNodeId, CommandError> {
        if let Some(element) = &self.native {
            return Ok(element.backend_node_id);
        }
        let expression = locator_expression(&self.locator, "return el")?;
        let object_id =
            resolve_object_id_scoped(self.execution_page(page), &self.locator.scope, expression)
                .await?;
        Ok(self
            .execution_page(page)
            .execute(DescribeNodeParams::builder().object_id(object_id).build())
            .await
            .map_err(cdp_error)?
            .result
            .node
            .backend_node_id)
    }

    /// The center of the target's border box, for CDP mouse input. `None`
    /// when the element reports no usable rect. Goes through the backend
    /// node id and `DOM.getContentQuads` rather than a JS
    /// `getBoundingClientRect()` eval: the latter is frame-local, so for a
    /// `frame_path`/`shadow_path` target (never `native`, see
    /// `resolve_target_with_visibility`) it returns a point relative to the
    /// wrong origin once the frame or shadow host is offset within its
    /// parent. `DOM.getContentQuads` on a backend node id -- what
    /// `Element::clickable_point` uses for a `native` target -- reports
    /// coordinates in the top-level page's viewport regardless of nesting.
    pub async fn clickable_point(&self, page: &Page) -> Result<Option<Point>, CommandError> {
        let Some(mut point) = self.local_clickable_point(page).await? else {
            return Ok(None);
        };
        for owner in self.frame_owners.iter().rev() {
            point = self.point_in_parent(owner, point).await?.ok_or_else(|| {
                target_error(
                    ErrorCode::TargetOutOfBounds,
                    "frame has no usable content geometry",
                )
            })?;
        }
        Ok(Some(point))
    }

    async fn local_clickable_point(&self, page: &Page) -> Result<Option<Point>, CommandError> {
        if let Some(element) = &self.native {
            return element.clickable_point().await.map(Some).map_err(cdp_error);
        }
        let backend_node_id = self.backend_node_id(page).await?;
        let quads = self
            .execution_page(page)
            .execute(
                GetContentQuadsParams::builder()
                    .backend_node_id(backend_node_id)
                    .build(),
            )
            .await
            .map_err(cdp_error)?;
        let Some(point) = quads
            .quads
            .iter()
            .filter(|quad| quad.inner().len() == 8)
            .map(ElementQuad::from_quad)
            .filter(|quad| quad.quad_area() > 1.)
            .map(|quad| quad.quad_center())
            .next()
        else {
            return Ok(None);
        };
        Ok(Some(point))
    }

    async fn point_in_parent(
        &self,
        owner: &FrameOwner,
        point: Point,
    ) -> Result<Option<Point>, CommandError> {
        let model = owner
            .parent
            .execute(
                GetBoxModelParams::builder()
                    .backend_node_id(owner.backend_node_id)
                    .build(),
            )
            .await
            .map_err(cdp_error)?
            .result
            .model;
        let viewport: (f64, f64) = owner
            .child
            .evaluate("[window.innerWidth, window.innerHeight]")
            .await
            .map_err(cdp_error)?
            .into_value()
            .map_err(|error| target_error(ErrorCode::BrowserCommandFailed, error))?;
        Ok(frame_point(point, model.content.inner(), viewport))
    }

    /// Classifies a pointer at the target's center: reachable, covered,
    /// outside the viewport, or detached. A covered hit can include its blocker.
    pub(crate) async fn receives_pointer(
        &self,
        page: &Page,
    ) -> Result<(PointerHit, Option<CoveringElement>), CommandError> {
        let verdict: String = self
            .eval(page, &format!("return ({})(el);", pointer_hit_function()))
            .await?;
        let verdict = parse_pointer_hit(&verdict).ok_or_else(|| {
            target_error(
                ErrorCode::BrowserCommandFailed,
                "pointer hit check returned an invalid result",
            )
        })?;
        if verdict == PointerHit::Obscured {
            let cover = self
                .eval::<Option<CoveringElement>>(
                    page,
                    &format!("return ({})(el);", covering_element_function()),
                )
                .await
                .ok()
                .flatten();
            return Ok((verdict, cover));
        }
        if verdict != PointerHit::Reachable || self.frame_owners.is_empty() {
            return Ok((verdict, None));
        }
        let Some(mut point) = self.local_clickable_point(page).await? else {
            return Ok((PointerHit::OutOfBounds, None));
        };
        // Test each parent at the mapped dispatch point. CDP may stop at the
        // cross-process frame owner, or descend and report the target frame.
        for owner in self.frame_owners.iter().rev() {
            let Some(mapped) = self.point_in_parent(owner, point).await? else {
                return Ok((PointerHit::OutOfBounds, None));
            };
            point = mapped;
            // The hit test reads document coordinates: add the parent's scroll offset.
            let scroll = owner
                .parent
                .execute(GetLayoutMetricsParams::default())
                .await
                .map_err(cdp_error)?
                .result
                .css_layout_viewport;
            let hit = owner
                .parent
                .execute(GetNodeForLocationParams::new(
                    (point.x + scroll.page_x as f64).round() as i64,
                    (point.y + scroll.page_y as f64).round() as i64,
                ))
                .await
                .map_err(cdp_error)?
                .result;
            if hit.backend_node_id != owner.backend_node_id
                && self.frame_id.as_ref() != Some(&hit.frame_id)
            {
                let cover = describe_covering_node(&owner.parent, hit.backend_node_id).await;
                return Ok((PointerHit::Obscured, cover));
            }
        }
        Ok((PointerHit::Reachable, None))
    }

    /// Scrolls the target to the viewport center and reports whether its
    /// center is covered while an open dialog it is not part of is shown.
    pub async fn covered_by_dialog(&self, page: &Page) -> Result<bool, CommandError> {
        let script = format!(
            "el.scrollIntoView({{block:'center',inline:'center',behavior:'instant'}});\
             if(({hit})(el)!=='obscured')return false;\
             const holds=dialog=>{{for(let node=el;node;node=node.parentNode||node.host)if(node===dialog)return true;return false;}};\
             return [...document.querySelectorAll('dialog[open],[role=dialog],[role=alertdialog]')].some(dialog=>dialog.checkVisibility()&&!holds(dialog));",
            hit = pointer_hit_function()
        );
        self.eval(page, &script).await
    }

    /// Scrolls the target into view. A coordinate-based click dispatch
    /// (`clickable_point` followed by `Input.dispatchMouseEvent`) needs the
    /// target on-screen first -- unlike a native `Element::click()`, which
    /// scrolls internally, or a JS `el.click()`, which needs no coordinate
    /// at all. Best-effort at the call site: this only sharpens
    /// `clickable_point`'s result, so a failure here is logged, not fatal.
    pub async fn scroll_into_view(&self, page: &Page) -> Result<(), CommandError> {
        if let Some(element) = &self.native {
            element.scroll_into_view().await.map_err(cdp_error)?;
            return Ok(());
        }
        self.eval::<bool>(
            page,
            "el.scrollIntoView({block:'center',inline:'center',behavior:'instant'}); return true",
        )
        .await?;
        Ok(())
    }

    /// A target inside a frame from another site takes a pointer press at its
    /// point: only trusted input lets that frame start a download or a popup.
    pub async fn click(&self, page: &Page) -> Result<(), CommandError> {
        if let Some(element) = &self.native {
            element.click().await.map_err(cdp_error)?;
            return Ok(());
        }
        if !self.frame_owners.is_empty() {
            self.scroll_into_view(page).await?;
            let point = self.clickable_point(page).await?.ok_or_else(|| {
                target_error(
                    ErrorCode::BrowserCommandFailed,
                    "target has no clickable point",
                )
            })?;
            page.click(point).await.map_err(cdp_error)?;
            return Ok(());
        }
        self.eval::<bool>(page, "el.click(); return true").await?;
        Ok(())
    }

    pub async fn inner_text(&self, page: &Page) -> Result<Option<String>, CommandError> {
        if let Some(element) = &self.native {
            return element.inner_text().await.map_err(cdp_error);
        }
        self.eval(page, "return el.innerText || ''").await.map(Some)
    }

    /// The element's text, a listbox or menu reading one option per line.
    pub async fn listed_text(&self, page: &Page) -> Result<String, CommandError> {
        self.eval(page, LISTED_TEXT_SCRIPT).await
    }

    /// The control's value, or an editable region's text; empty for an element
    /// with neither.
    pub async fn value(&self, page: &Page) -> Result<Option<String>, CommandError> {
        self.eval(
            page,
            "return el.isContentEditable ? (el.innerText || '') : (el.value || '')",
        )
        .await
        .map(Some)
    }

    /// The origin the browser reports for the frame holding the element;
    /// page scripts cannot change it.
    pub(crate) async fn document_origin(&self, page: &Page) -> Result<String, CommandError> {
        use chromiumoxide::cdp::browser_protocol::page::{
            Frame, FrameId, FrameTree, GetFrameTreeParams,
        };
        fn find<'a>(tree: &'a FrameTree, id: &FrameId) -> Option<&'a Frame> {
            if &tree.frame.id == id {
                return Some(&tree.frame);
            }
            tree.child_frames
                .iter()
                .flatten()
                .find_map(|child| find(child, id))
        }
        let tree = self
            .execution_page(page)
            .execute(GetFrameTreeParams::default())
            .await
            .map_err(cdp_error)?
            .result
            .frame_tree;
        let frame = match &self.frame_id {
            Some(id) => find(&tree, id).ok_or_else(|| {
                target_error(ErrorCode::FrameNotFound, "the field's frame is gone")
            })?,
            None => &tree.frame,
        };
        Ok(frame.security_origin.clone())
    }

    /// Runs a credential fill `script` with `el` bound to the element and
    /// reads whether it set the field.
    pub(crate) async fn fill_secret(
        &self,
        page: &Page,
        script: &str,
    ) -> Result<bool, CommandError> {
        self.eval(page, script).await
    }

    pub async fn attribute(&self, page: &Page, name: &str) -> Result<Option<String>, CommandError> {
        let name = serde_json::to_string(name)
            .map_err(|error| target_error(ErrorCode::InvalidRequest, error))?;
        self.eval(page, &format!("return el.getAttribute({name})"))
            .await
    }

    pub async fn outer_html(&self, page: &Page) -> Result<Option<String>, CommandError> {
        if let Some(element) = &self.native {
            return element.outer_html().await.map_err(cdp_error);
        }
        self.eval(page, "return el.outerHTML || ''").await.map(Some)
    }

    pub async fn visible(&self, page: &Page) -> Result<bool, CommandError> {
        self.eval(page, crate::wait::ELEMENT_VISIBILITY_SCRIPT)
            .await
    }

    pub async fn enabled(&self, page: &Page) -> Result<bool, CommandError> {
        self.eval(page, "return !el.disabled").await
    }

    pub async fn form_control_validity(
        &self,
        page: &Page,
    ) -> Result<FormControlValidity, CommandError> {
        self.eval(
            page,
            "const validates=typeof el.willValidate==='boolean'&&el.willValidate;const message=validates&&!el.validity.valid?el.validationMessage:'';return {valid:!validates||el.validity.valid,validationMessage:message.slice(0,1024)}",
        )
        .await
    }

    /// Presses Enter on the focused control.
    pub async fn press_enter(&self, page: &Page) -> Result<(), CommandError> {
        self.execution_page(page)
            .press_key("Enter")
            .await
            .map_err(cdp_error)?;
        Ok(())
    }

    /// Presses Escape on another focused, expanded control outside a dialog.
    /// Returns whether Escape was sent so the caller can check the new state.
    pub async fn close_foreign_popup(&self, page: &Page) -> Result<bool, CommandError> {
        let open = self
            .eval::<bool>(
                page,
                r#"
                const doc = el.ownerDocument;
                if (!doc.hasFocus()) return false;
                let active = doc.activeElement;
                while (active?.shadowRoot?.activeElement) active = active.shadowRoot.activeElement;
                if (!active || active === el || el.contains(active) || active.contains(el) ||
                    active.getAttribute('aria-expanded') !== 'true') return false;

                // A trusted Escape can cancel the dialog even if it targets a child.
                const dialog = 'dialog[open],[role=dialog],[role=alertdialog],[aria-modal=true]';
                for (let node = active; node; node = node.parentNode || node.host) {
                    if (node.matches?.(dialog)) return false;
                }
                return !doc.querySelector('dialog:modal');
                "#,
            )
            .await?;
        if open {
            self.execution_page(page)
                .press_key("Escape")
                .await
                .map_err(cdp_error)?;
        }
        Ok(open)
    }

    /// Pins the dialog that contains or is controlled by this element.
    pub(crate) async fn enclosing_dialog(
        &self,
        page: &Page,
    ) -> Result<Option<String>, CommandError> {
        let selector = self
            .eval(page, &dom_engine::enclosing_dialog_script(false))
            .await?;
        dom_engine::decode_enclosing_dialog(selector)
    }

    /// The element read as one form control (JSON text), or `None` when it is
    /// detached or not a form control.
    pub async fn form_control(&self, page: &Page) -> Result<Option<String>, CommandError> {
        self.eval(page, &crate::form_control_script()).await
    }

    /// Empties an editable region with select-all and Backspace. Rich-text
    /// editors that own their DOM revert direct edits but accept these keys.
    pub async fn clear_editable(&self, page: &Page) -> Result<(), CommandError> {
        self.eval::<bool>(page, "el.focus(); return true").await?;
        self.clear_focused(page).await
    }

    /// Select-all and Backspace on the focused control.
    async fn clear_focused(&self, page: &Page) -> Result<(), CommandError> {
        use chromiumoxide::cdp::browser_protocol::input::{
            DispatchKeyEventParams, DispatchKeyEventType,
        };
        let page = self.execution_page(page);
        for event in select_all_events() {
            page.execute(event).await.map_err(cdp_error)?;
        }
        // Editors learn the new selection from `selectionchange` a task or more
        // later; Backspace before that deletes from the old selection.
        page.evaluate(crate::typed_focus::PAGE_IDLE_SCRIPT)
            .await
            .map_err(cdp_error)?;
        for event_type in [
            DispatchKeyEventType::RawKeyDown,
            DispatchKeyEventType::KeyUp,
        ] {
            let event = DispatchKeyEventParams::builder()
                .r#type(event_type)
                .key("Backspace")
                .code("Backspace")
                .windows_virtual_key_code(8)
                .build()
                .map_err(|error| target_error(ErrorCode::BrowserCommandFailed, error))?;
            page.execute(event).await.map_err(cdp_error)?;
        }
        Ok(())
    }

    /// The text of the focused control in the target's document: what typing
    /// reached once focus moved off the target to a replacement control.
    pub async fn focused_text(&self, page: &Page) -> Result<String, CommandError> {
        let script = crate::typed_focus::FOCUSED_TEXT_SCRIPT;
        if let Some(element) = &self.native {
            let value = element
                .call_js_fn_by_value(
                    format!("function() {{ const doc=this.ownerDocument; {script} }}"),
                    false,
                )
                .await
                .map_err(cdp_error)?;
            return serde_json::from_value(value)
                .map_err(|error| target_error(ErrorCode::BrowserCommandFailed, error));
        }
        let expression = scoped_expression(
            &self.locator.scope,
            &self.locator.shadow_hosts,
            &format!("const doc=root.ownerDocument||root;{script}"),
        )?;
        eval_scoped(self.execution_page(page), &self.locator.scope, expression).await
    }

    /// Waits for focus to settle after the target was focused; true when the
    /// page swapped in another editable control that took focus. Keys sent
    /// before focus settles land in the field being removed.
    pub async fn settle_focus(&self, page: &Page) -> Result<bool, CommandError> {
        let script = crate::typed_focus::FOCUS_SETTLE_SCRIPT;
        if let Some(element) = &self.native {
            let value = element
                .call_js_fn_by_value(
                    format!(
                        "function() {{ const el=this; const doc=this.ownerDocument; {script} }}"
                    ),
                    true,
                )
                .await
                .map_err(cdp_error)?;
            return serde_json::from_value(value)
                .map_err(|error| target_error(ErrorCode::BrowserCommandFailed, error));
        }
        // The page may already have removed the field; the locator then finds
        // nothing instead of failing.
        let id = serde_json::to_string(&self.locator.id)
            .map_err(|error| target_error(ErrorCode::InvalidRequest, error))?;
        let expression = scoped_expression(
            &self.locator.scope,
            &self.locator.shadow_hosts,
            &format!("const el=find(root,{id});const doc=root.ownerDocument||root;{script}"),
        )?;
        eval_scoped(self.execution_page(page), &self.locator.scope, expression).await
    }

    /// Moves focus off the target as a user leaving the field does; returns
    /// whether it had focus.
    pub async fn leave(&self, page: &Page) -> Result<bool, CommandError> {
        self.eval(page, crate::typed_focus::LEAVE_FIELD_SCRIPT)
            .await
    }

    /// Types into the target and returns whether a page-swapped replacement
    /// control took focus, and the keys, instead of the target.
    pub async fn type_text(
        &self,
        page: &Page,
        value: &str,
        clear_first: bool,
    ) -> Result<bool, CommandError> {
        // Keys go to the focused control: a native target is clicked into, any
        // other is focused through its locator.
        let mut replaced = match &self.native {
            Some(element) => {
                element.click().await.map_err(cdp_error)?;
                self.settle_focus(page).await?
            }
            None => {
                self.eval(page, crate::typed_focus::FOCUS_AND_SETTLE_SCRIPT)
                    .await?
            }
        };
        // A frame from another origin that took focus with the field, such as
        // an inline menu, gets Escape; the field is then focused again.
        if self
            .eval::<bool>(page, crate::typed_focus::FOREIGN_FRAME_FOCUS_SCRIPT)
            .await
            .unwrap_or(false)
        {
            self.execution_page(page)
                .press_key("Escape")
                .await
                .map_err(cdp_error)?;
            tokio::time::sleep(FRAME_OVERLAY_CLOSE_WAIT).await;
            replaced = self
                .eval(page, crate::typed_focus::FOCUS_AND_SETTLE_SCRIPT)
                .await?;
        }
        if clear_first && replaced {
            self.clear_focused(page).await?;
        } else if clear_first {
            let editable = self
                .eval::<bool>(
                    page,
                    "if (el.isContentEditable) return true; el.value = ''; el.dispatchEvent(new Event('input', { bubbles: true })); return false",
                )
                .await?;
            if editable {
                self.clear_editable(page).await?;
            }
        }
        // Runs of chars the US keyboard layout key-presses, runs that need a
        // caret-level insert (Unicode outside the US map), and line breaks,
        // each the Enter key: it submits a single-line input and, unless the
        // page handles it, breaks the line elsewhere.
        let keyboard = self.execution_page(page);
        let mut runs: Vec<(u8, String)> = Vec::new();
        for ch in value.chars() {
            let kind = if ch == '\n' || ch == '\r' {
                2
            } else {
                u8::from(get_key_definition(ch.to_string()).is_some())
            };
            match runs.last_mut() {
                Some((run_kind, run)) if *run_kind == kind && kind != 2 => run.push(ch),
                _ => runs.push((kind, ch.to_string())),
            }
        }
        for (kind, run) in runs {
            if kind == 2 {
                self.press_enter(page).await?;
            } else if kind == 1 {
                keyboard.type_str(run).await.map_err(cdp_error)?;
            } else {
                keyboard
                    .execute(InsertTextParams::new(run))
                    .await
                    .map_err(cdp_error)?;
            }
        }
        Ok(replaced)
    }

    pub async fn prepare_click(
        &self,
        page: &Page,
    ) -> Result<(bool, Option<String>, bool), CommandError> {
        let scroll = if self.native.is_some() {
            "el.scrollIntoViewIfNeeded();"
        } else {
            "el.scrollIntoView({block:'center',inline:'center',behavior:'instant'});"
        };
        self.eval(
            page,
            &format!(
                "const download = el instanceof HTMLAnchorElement && el.hasAttribute('download');
                 if (download) return [true, null, false];
                 const text = el.innerText || '';
                 try {{ {scroll} }} catch {{ return [false, text, false]; }}
                 return [false, text, true];"
            ),
        )
        .await
    }

    /// Native checkboxes and radios report `checked`; ARIA ones `aria-checked`.
    pub async fn set_checked(&self, page: &Page, checked: bool) -> Result<bool, CommandError> {
        let checked = if checked { "true" } else { "false" };
        self.eval(
            page,
            &format!("const native=el instanceof HTMLInputElement&&(el.type==='checkbox'||el.type==='radio');const radio=native?el.type==='radio':el.getAttribute('role')==='radio';const state=()=>native?el.checked:el.getAttribute('aria-checked')==='true';if(radio&&!{checked})throw new Error('radio controls cannot be unchecked directly');if(state()!=={checked}){{el.click()}}return state()"),
        )
        .await
    }
    /// Select a native option by exact value, falling back to a trimmed,
    /// case-insensitive label/text match when no value matches — snapshots
    /// surface option labels, so a caller holding only the label must not
    /// have to guess the underlying value. Rereads the committed value.
    pub async fn select_option(&self, page: &Page, value: &str) -> Result<String, CommandError> {
        let value = serde_json::to_string(value).map_err(|error| {
            target_error(
                ErrorCode::InvalidRequest,
                format!("invalid select value: {error}"),
            )
        })?;
        let script = format!(
            "if (!(el instanceof HTMLSelectElement)) throw new Error('resolved control is not a select'); const wanted={value}; const norm=s=>s.trim().toLowerCase(); const byValue=[...el.options].filter(option=>option.value===wanted); const matches=byValue.length?byValue:[...el.options].filter(option=>norm(option.label)===norm(wanted)||norm(option.textContent)===norm(wanted)); if(matches.length!==1||matches[0].disabled) throw new Error('select option is missing, ambiguous, or disabled'); el.value=matches[0].value; el.dispatchEvent(new Event('input',{{bubbles:true}})); el.dispatchEvent(new Event('change',{{bubbles:true}})); return el.value"
        );
        if let Some(element) = &self.native {
            let selected = element
                .call_js_fn_by_value(format!("function() {{ const el=this; {script}; }}"), false)
                .await
                .map_err(cdp_error)?;
            return serde_json::from_value(selected)
                .map_err(|error| target_error(ErrorCode::BrowserCommandFailed, error));
        }
        self.eval(page, &script).await
    }

    /// Chooses the option of an ARIA combobox, menu button or text box whose
    /// text is `value` (ignoring case and spacing). Uses matching results
    /// already open in the text field's popup or types to filter them. For
    /// a button, opens its menu. Verifies the choice after pressing the option.
    pub async fn select_combobox_option(
        &self,
        page: &Page,
        value: &str,
    ) -> Result<String, CommandError> {
        let takes_text = self.eval::<bool>(page, COMBOBOX_TAKES_TEXT_SCRIPT).await?;
        let wanted = option_json(value)?;
        self.eval::<bool>(page, &format!("{COMBOBOX_OPTIONS} {COMBOBOX_MARK_SCRIPT}"))
            .await?;
        let already_open = takes_text
            && self
                .eval::<bool>(
                    page,
                    &format!(
                        "const wanted={wanted}; {COMBOBOX_OPTIONS}
                         if (!ids.length || el.getAttribute('aria-expanded') === 'false') return false;
                         {COMBOBOX_ROLELESS} rolelessOptions(true); {COMBOBOX_PICK}
                         return Boolean(match);"
                    ),
                )
                .await?;
        if takes_text {
            if !already_open {
                // Typing a newline emits Enter. Option labels use normalized spaces.
                self.type_text(page, &value.replace(['\r', '\n'], " "), true)
                    .await?;
            }
        } else {
            self.click(page).await?;
        }
        let roleless = format!("{COMBOBOX_ROLELESS} rolelessOptions({already_open});");
        let find = format!(
            "const wanted={wanted}; {COMBOBOX_OPTIONS} {roleless} {COMBOBOX_PICK} {COMBOBOX_OPTION_FOUND}"
        );
        let started = Instant::now();
        let option = loop {
            let found: ComboboxOption = self.eval(page, &find).await?;
            if found.ambiguous {
                return Err(ambiguous_roleless_option());
            }
            let wait = if found.loading {
                COMBOBOX_LOADING_WAIT
            } else {
                COMBOBOX_OPTION_WAIT
            };
            if found.text.is_some() || started.elapsed() >= wait {
                break found;
            }
            tokio::time::sleep(COMBOBOX_POLL).await;
        };
        let Some(text) = option.text else {
            let offered = if takes_text {
                self.offered_options(page).await?
            } else {
                Vec::new()
            };
            return Err(target_error(
                ErrorCode::TargetNotFound,
                format!(
                    "no option of the combobox reads {value:?}; options: {:?}",
                    if offered.is_empty() {
                        option.shown
                    } else {
                        offered
                    }
                ),
            ));
        };
        let readback = format!(
            "const chosen={}; {COMBOBOX_OPTIONS} {roleless} {} {COMBOBOX_CHOICE_STATE}",
            option_json(&text)?,
            crate::form_snapshot::SHOWN_VALUE_FUNCTION
        );
        let before = if takes_text {
            self.eval::<serde_json::Value>(
                page,
                &format!("{readback} return {{own, shown, selected}};"),
            )
            .await?
        } else {
            serde_json::Value::Null
        };
        self.press_option(page, option.x.zip(option.y), &wanted, &roleless)
            .await?;
        // Older text suggestions without a selection state signal selection
        // by dismissing the results while retaining the chosen text.
        let allow_dismissal = !already_open && !option.tracks_selection;
        let shows = format!(
            "{readback} const before={before}; const allowDismissal={allow_dismissal}; {COMBOBOX_SHOWS_SCRIPT}"
        );
        let deadline = Instant::now() + COMBOBOX_OPTION_WAIT;
        loop {
            let shown: ComboboxShown = self.eval(page, &shows).await?;
            if shown.chosen {
                if !takes_text {
                    self.close_menu(page).await?;
                }
                return Ok(text);
            }
            if Instant::now() >= deadline {
                return Err(target_error(
                    ErrorCode::VerificationFailed,
                    format!(
                        "the combobox shows {:?} after choosing the option {text:?}",
                        shown.value
                    ),
                ));
            }
            tokio::time::sleep(COMBOBOX_POLL).await;
        }
    }

    /// Sets the checked items of a menu button's menu to exactly `values`,
    /// one press at a time, reopening the menu when a press closes it; closes
    /// the menu and returns the checked item texts.
    pub async fn select_combobox_options(
        &self,
        page: &Page,
        values: &[String],
    ) -> Result<Vec<String>, CommandError> {
        let chosen = serde_json::to_string(values).map_err(|error| {
            target_error(
                ErrorCode::InvalidRequest,
                format!("invalid option values: {error}"),
            )
        })?;
        let read = format!("const chosen={chosen}; {COMBOBOX_OPTIONS} {COMBOBOX_ITEMS_STATE}");
        let mut opens = 0;
        let mut presses = 0;
        loop {
            let mut state: ComboboxItems = self.eval(page, &read).await?;
            if state.items.is_empty() {
                if opens > values.len() + 1 {
                    return Err(target_error(
                        ErrorCode::TargetNotFound,
                        "the menu shows no items",
                    ));
                }
                self.click(page).await?;
                opens += 1;
                let deadline = Instant::now() + COMBOBOX_OPTION_WAIT;
                while state.items.is_empty() && Instant::now() < deadline {
                    tokio::time::sleep(COMBOBOX_POLL).await;
                    state = self.eval(page, &read).await?;
                }
                continue;
            }
            if !state.missing.is_empty() {
                return Err(target_error(
                    ErrorCode::TargetNotFound,
                    format!(
                        "no item of the menu reads {:?}; items: {:?}",
                        state.missing, state.items
                    ),
                ));
            }
            let Some(next) = state.next else {
                self.close_menu(page).await?;
                return Ok(state.checked);
            };
            presses += 1;
            if presses > state.items.len() * 2 {
                return Err(target_error(
                    ErrorCode::VerificationFailed,
                    format!("the menu keeps {:?} checked", state.checked),
                ));
            }
            let was = state.checked.contains(&next);
            self.press_option(page, state.x.zip(state.y), &option_json(&next)?, "")
                .await?;
            // The next read waits for the press to land, so an item is never
            // pressed twice.
            let deadline = Instant::now() + COMBOBOX_OPTION_WAIT;
            loop {
                tokio::time::sleep(COMBOBOX_POLL).await;
                let after: ComboboxItems = self.eval(page, &read).await?;
                if after.items.is_empty()
                    || after.checked.contains(&next) != was
                    || Instant::now() >= deadline
                {
                    break;
                }
            }
        }
    }

    /// A trusted press where the option holds still in the top-level viewport;
    /// otherwise the page's own event sequence.
    async fn press_option(
        &self,
        page: &Page,
        point: Option<(f64, f64)>,
        wanted: &str,
        roleless: &str,
    ) -> Result<(), CommandError> {
        let settled =
            if point.is_some() && self.frame_path.is_empty() && self.frame_owners.is_empty() {
                self.settled_option_point(page, wanted, roleless).await?
            } else {
                None
            };
        match settled {
            Some((x, y)) => {
                page.click(Point { x, y }).await.map_err(cdp_error)?;
            }
            None => {
                let press = format!(
                    "const wanted={wanted}; {COMBOBOX_OPTIONS} {roleless} {COMBOBOX_PICK} {COMBOBOX_OPTION_PRESS}"
                );
                if !self.eval::<bool>(page, &press).await? {
                    return Err(ambiguous_roleless_option());
                }
            }
        }
        Ok(())
    }

    /// The option's center once two reads agree and the point hits the option.
    async fn settled_option_point(
        &self,
        page: &Page,
        wanted: &str,
        roleless: &str,
    ) -> Result<Option<(f64, f64)>, CommandError> {
        let read = format!(
            "const wanted={wanted}; {COMBOBOX_OPTIONS} {roleless} {COMBOBOX_PICK} {COMBOBOX_OPTION_POINT}"
        );
        let mut last = None;
        for _ in 0..COMBOBOX_SETTLE_READS {
            let point: Option<ComboboxPoint> = self.eval(page, &read).await?;
            let point = point.ok_or_else(ambiguous_roleless_option)?;
            let current = point.hit.then_some((point.x, point.y));
            if current.is_some() && current == last {
                return Ok(current);
            }
            last = current;
            tokio::time::sleep(COMBOBOX_SETTLE_POLL).await;
        }
        Ok(None)
    }

    /// Empties the text that filtered the options and reads every option the
    /// control then offers.
    async fn offered_options(&self, page: &Page) -> Result<Vec<String>, CommandError> {
        self.clear_editable(page).await?;
        let read = format!(
            "{COMBOBOX_OPTIONS} {COMBOBOX_ROLELESS} rolelessOptions(false); {COMBOBOX_OFFERED}"
        );
        let deadline = Instant::now() + COMBOBOX_OPTION_WAIT / 2;
        loop {
            let offered: Vec<String> = self.eval(page, &read).await?;
            if !offered.is_empty() || Instant::now() >= deadline {
                return Ok(offered);
            }
            tokio::time::sleep(COMBOBOX_POLL).await;
        }
    }

    /// Closes the menu a menu button left open after a choice.
    async fn close_menu(&self, page: &Page) -> Result<(), CommandError> {
        if self.eval::<bool>(page, COMBOBOX_MENU_OPEN_SCRIPT).await? {
            self.click(page).await?;
        }
        Ok(())
    }

    pub async fn select_options(
        &self,
        page: &Page,
        values: &[String],
    ) -> Result<Vec<String>, CommandError> {
        let values = serde_json::to_string(values).map_err(|error| {
            target_error(
                ErrorCode::InvalidRequest,
                format!("invalid select values: {error}"),
            )
        })?;
        self.eval(
            page,
            &format!("if(!(el instanceof HTMLSelectElement)||!el.multiple)throw new Error('resolved control is not a multi-select');const norm=s=>s.trim().toLowerCase();const requested=new Set({values});const wanted=new Map();for(const value of requested){{const byValue=[...el.options].filter(option=>option.value===value);const matches=byValue.length?byValue:[...el.options].filter(option=>norm(option.label)===norm(value)||norm(option.textContent)===norm(value));if(matches.length!==1||matches[0].disabled)throw new Error('select option is missing, ambiguous, or disabled');wanted.set(matches[0].value,true)}}for(const option of el.options)option.selected=wanted.has(option.value);el.dispatchEvent(new Event('input',{{bubbles:true}}));el.dispatchEvent(new Event('change',{{bubbles:true}}));return [...el.selectedOptions].map(option=>option.value)"),
        )
        .await
    }

    pub async fn clear_control(&self, page: &Page) -> Result<(), CommandError> {
        self.eval::<bool>(
            page,
            "if(el instanceof HTMLInputElement&&el.type==='file'){throw new Error('file controls require native clear')}if(el instanceof HTMLSelectElement){for(const option of el.options)option.selected=false}else if(el instanceof HTMLInputElement&&(el.type==='checkbox'||el.type==='radio')){el.checked=false}else if('value'in el){el.value=''}else if(el.isContentEditable){el.textContent=''}else{throw new Error('resolved control cannot be cleared')}el.dispatchEvent(new Event('input',{bubbles:true}));el.dispatchEvent(new Event('change',{bubbles:true}));return true",
        )
        .await?;
        Ok(())
    }

    /// Empties the file input the target stands for, as a person's removal does.
    pub async fn clear_files(&self, page: &Page) -> Result<(), CommandError> {
        let clear = format!(
            "const input=(()=>{{{FILE_INPUT_OF_SCRIPT}}})(); input.value=''; input.dispatchEvent(new Event('input',{{bubbles:true}})); input.dispatchEvent(new Event('change',{{bubbles:true}})); return true;"
        );
        self.eval::<bool>(page, &clear).await?;
        Ok(())
    }

    pub async fn screenshot(&self, page: &Page) -> Result<Vec<u8>, CommandError> {
        let page = self.execution_page(page);
        let rect: Rect = match &self.native {
            Some(element) => serde_json::from_value(
                element
                    .call_js_fn_by_value(
                        format!("function() {{ const el=this; {ELEMENT_SHOT_SCRIPT} }}"),
                        false,
                    )
                    .await
                    .map_err(cdp_error)?,
            )
            .map_err(|error| target_error(ErrorCode::ScreenshotCaptureFailed, error))?,
            None => self.eval(page, ELEMENT_SHOT_SCRIPT).await?,
        };
        if rect.width <= 0.0 || rect.height <= 0.0 {
            return Err(target_error(
                ErrorCode::ScreenshotCaptureFailed,
                "resolved target has no visible screenshot bounds",
            ));
        }
        // Page coordinates, captured past the viewport so a tall element
        // comes back whole.
        page.screenshot(
            ScreenshotParams::builder()
                .format(CaptureScreenshotFormat::Png)
                .clip(Viewport {
                    x: rect.x,
                    y: rect.y,
                    width: rect.width,
                    height: rect.height,
                    scale: 1.0,
                })
                .capture_beyond_viewport(true)
                .build(),
        )
        .await
        .map_err(cdp_error)
    }

    /// Sets `paths` on the file input the target is, labels or holds; a target
    /// with none is clicked and the files go to the input its chooser opens.
    pub async fn set_files(&self, page: &Page, paths: Vec<String>) -> Result<(), CommandError> {
        let session = self.execution_page(page);
        let input = match self.file_input_node(session).await? {
            Some(input) => input,
            None => self.open_file_chooser(page).await?,
        };
        check_file_selection(session, input, &paths).await?;
        set_input_files(session, input, paths).await
    }

    async fn file_input_node(&self, page: &Page) -> Result<Option<BackendNodeId>, CommandError> {
        // Raw selectors own a stable native element handle. Semantic targets,
        // however, are gathered and then re-resolved; using the opportunistic
        // native handle here can hand DOM.setFileInputFiles an already-invalid
        // backend node even when the freshly stamped JS locator still resolves.
        let describe = if self.locator.id.is_empty() {
            let element = self.native.as_ref().ok_or_else(|| {
                target_error(
                    ErrorCode::TargetNotFound,
                    "file input selector did not resolve to a native element",
                )
            })?;
            DescribeNodeParams::builder()
                .backend_node_id(element.backend_node_id)
                .build()
        } else {
            let expression = locator_expression(&self.locator, FILE_INPUT_OF_SCRIPT)?;
            let object_id = resolve_object_id_scoped(page, &self.locator.scope, expression).await?;
            DescribeNodeParams::builder().object_id(object_id).build()
        };
        let node = page.execute(describe).await.map_err(cdp_error)?.result.node;
        let file_input = node.node_name.eq_ignore_ascii_case("input")
            && node.attributes.as_deref().is_some_and(|attributes| {
                attributes.as_chunks::<2>().0.iter().any(|[name, value]| {
                    name.eq_ignore_ascii_case("type") && value.trim().eq_ignore_ascii_case("file")
                })
            });
        Ok(file_input.then_some(node.backend_node_id))
    }

    /// A form's submit or reset button is never clicked to look for a chooser.
    async fn open_file_chooser(&self, page: &Page) -> Result<BackendNodeId, CommandError> {
        let submits = self
            .eval::<bool>(
                page,
                "return Boolean(el.form)&&['submit','reset','image'].includes(el.type)",
            )
            .await?;
        if submits {
            return Err(target_error(
                ErrorCode::InvalidRequest,
                "target is a form's submit or reset button, not a file input",
            ));
        }
        use futures::StreamExt;
        let session = self.execution_page(page);
        let mut opened = session
            .event_listener::<EventFileChooserOpened>()
            .await
            .map_err(cdp_error)?;
        session
            .execute(SetInterceptFileChooserDialogParams::new(true))
            .await
            .map_err(cdp_error)?;
        let chosen = async {
            // Only trusted input may open a file chooser.
            self.scroll_into_view(page).await?;
            let point = self.clickable_point(page).await?.ok_or_else(|| {
                target_error(
                    ErrorCode::BrowserCommandFailed,
                    "target has no clickable point",
                )
            })?;
            crate::chromium::pointer_check(self.receives_pointer(page).await?)?;
            page.click(point).await.map_err(cdp_error)?;
            tokio::time::timeout(FILE_CHOOSER_WAIT, opened.next())
                .await
                .ok()
                .flatten()
                .and_then(|event| event.backend_node_id)
                .ok_or_else(|| {
                    target_error(
                        ErrorCode::TargetNotFound,
                        "target is not a file input and opened no file chooser",
                    )
                })
        }
        .await;
        let _ = session
            .execute(SetInterceptFileChooserDialogParams::new(false))
            .await;
        chosen
    }

    pub(crate) async fn typing_target(&self, page: &Page) -> Result<TypingTarget, CommandError> {
        let script = crate::typed_focus::TYPING_TARGET_SCRIPT;
        self.eval(page, &format!("{script}\nreturn typingTargetKind(el);"))
            .await
    }

    async fn eval<T: DeserializeOwned>(
        &self,
        page: &Page,
        operation: &str,
    ) -> Result<T, CommandError> {
        // A returned promise is awaited on every path, as page evaluation
        // already does.
        if let Some(element) = &self.native {
            let value = element
                .call_js_fn_by_value(format!("function() {{ const el=this; {operation} }}"), true)
                .await
                .map_err(cdp_error)?;
            return serde_json::from_value(value)
                .map_err(|error| target_error(ErrorCode::BrowserCommandFailed, error));
        }
        let page = self.execution_page(page);
        let expression = locator_expression(&self.locator, operation)?;
        eval_scoped(page, &self.locator.scope, expression).await
    }
}

/// How long a clicked upload target may take to open the file chooser.
const FILE_CHOOSER_WAIT: Duration = Duration::from_secs(3);

/// Read the input we will write to, including one created by the click and
/// kept outside the document.
async fn check_file_selection(
    page: &Page,
    input: BackendNodeId,
    paths: &[String],
) -> Result<(), CommandError> {
    let object_id = page
        .execute(ResolveNodeParams::builder().backend_node_id(input).build())
        .await
        .map_err(cdp_error)?
        .result
        .object
        .object_id
        .ok_or_else(|| target_error(ErrorCode::TargetNotFound, "file input is gone"))?;
    let mut request = CallFunctionOnParams::new(format!(
        "function() {{ const el=this; {} }}",
        crate::form_snapshot::file_input_control_script()
    ));
    request.object_id = Some(object_id.clone());
    request.return_by_value = Some(true);
    // Call on the resolved object in its own context. CDP rejects a separate
    // execution context when an object id is supplied.
    let result = page.execute(request).await;
    let _ = page.execute(ReleaseObjectParams::new(object_id)).await;
    let result = result.map_err(cdp_error)?.result;
    if let Some(exception) = result.exception_details {
        return Err(cdp_error(
            chromiumoxide::error::CdpError::JavascriptException(Box::new(exception)),
        ));
    }
    let encoded = result
        .result
        .value
        .as_ref()
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| target_error(ErrorCode::TargetNotFound, "file input is gone"))?;
    crate::chromium::refuse_shown_files_on_control(encoded, paths)
}

async fn set_input_files(
    page: &Page,
    input: BackendNodeId,
    paths: Vec<String>,
) -> Result<(), CommandError> {
    page.execute(
        SetFileInputFilesParams::builder()
            .files(paths)
            .backend_node_id(input)
            .build()
            .map_err(|error| target_error(ErrorCode::BrowserCommandFailed, error))?,
    )
    .await
    .map_err(cdp_error)?;
    Ok(())
}

/// How long an ARIA combobox may take to show the wanted option, and to show
/// the choice once the option is pressed.
const COMBOBOX_OPTION_WAIT: Duration = Duration::from_secs(3);
/// How long a combobox that shows only a loading state may take to list options.
const COMBOBOX_LOADING_WAIT: Duration = Duration::from_secs(15);
const COMBOBOX_POLL: Duration = Duration::from_millis(100);
const COMBOBOX_SETTLE_READS: usize = 10;
const COMBOBOX_SETTLE_POLL: Duration = Duration::from_millis(50);

#[derive(Deserialize)]
struct ComboboxOption {
    text: Option<String>,
    x: Option<f64>,
    y: Option<f64>,
    #[serde(default)]
    shown: Vec<String>,
    #[serde(default)]
    loading: bool,
    #[serde(default)]
    ambiguous: bool,
    #[serde(default)]
    tracks_selection: bool,
}

#[derive(Deserialize)]
struct ComboboxPoint {
    x: f64,
    y: f64,
    hit: bool,
}

#[derive(Deserialize)]
struct ComboboxShown {
    chosen: bool,
    value: String,
}

#[derive(Deserialize)]
struct ComboboxItems {
    items: Vec<String>,
    missing: Vec<String>,
    checked: Vec<String>,
    next: Option<String>,
    x: Option<f64>,
    y: Option<f64>,
}

fn ambiguous_roleless_option() -> CommandError {
    target_error(
        ErrorCode::TargetAmbiguous,
        "more than one roleless option matches the requested value",
    )
}

fn option_json(value: &str) -> Result<String, CommandError> {
    serde_json::to_string(value).map_err(|error| {
        target_error(
            ErrorCode::InvalidRequest,
            format!("invalid option value: {error}"),
        )
    })
}

/// Function body with `el` bound: whether the combobox is a text field.
const COMBOBOX_TAKES_TEXT_SCRIPT: &str = "return el instanceof HTMLInputElement || el instanceof HTMLTextAreaElement || el.isContentEditable;";

/// Records rendered elements in the document and the field's shadow root so
/// the roleless fallback can recognize suggestions that appear after typing.
const COMBOBOX_MARK_SCRIPT: &str = r#"
    const shown = new WeakSet();
    for (const root of pageRoots) {
        for (const node of root.querySelectorAll('*')) {
            if (node.getClientRects().length) shown.add(node);
        }
    }
    el[Symbol.for('bobby.shownBeforeOptions')] = shown;
    return true;
"#;

/// Shared by the option scripts, with `el` bound: the visible, enabled
/// options and menu items of the control's own popup (`aria-controls` or
/// `aria-owns`), else of its document.
const COMBOBOX_OPTIONS: &str = r#"
    const norm = s => String(s || '').replace(/\s+/g, ' ').trim();
    const key = s => norm(s).toLowerCase();
    const doc = el.ownerDocument;
    const home = el.getRootNode();
    const pageRoots = home === doc ? [doc] : [home, doc];
    const visible = o => {
        const r = o.getBoundingClientRect();
        const s = getComputedStyle(o);
        return r.width > 0 && r.height > 0 && s.visibility !== 'hidden' && s.display !== 'none';
    };
    const ids = ['aria-controls', 'aria-owns']
        .flatMap(a => (el.getAttribute(a) || '').split(/\s+/)).filter(Boolean);
    const roots = ids.length
        ? [...new Set(ids.map(id => home.getElementById?.(id) || doc.getElementById(id)).filter(Boolean))]
        : pageRoots;
    const listed = roots.flatMap(r => [...r.querySelectorAll(
        '[role="option"],[role="menuitemradio"],[role="menuitemcheckbox"],[role="menuitem"]'
    )]);
    let options = listed.filter(o => visible(o) && o.getAttribute('aria-disabled') !== 'true');
    let inferredOptions = false;
"#;

/// After [`COMBOBOX_OPTIONS`], detects roleless rows. Only a popup associated
/// with the field can supply rows that were visible before the operation.
/// Visible live containers can hold options alongside announcement nodes.
const COMBOBOX_ROLELESS: &str = r#"
    const rolelessOptions = includeExisting => {
        if (options.length) return;
        const useExisting = includeExisting && ids.length > 0 && el.getAttribute('aria-expanded') !== 'false';
        const before = el[Symbol.for('bobby.shownBeforeOptions')];
        if (!before && !useExisting) return;
        const row = n => {
            const own = norm(n.textContent);
            if (!own || own.length > 200) return false;
            const kids = [...n.children].filter(c => norm(c.textContent));
            return kids.length === 0 || (kids.length === 1 && norm(kids[0].textContent) !== own);
        };
        const tiny = n => {
            const r = n.getBoundingClientRect();
            return r.width <= 1 || r.height <= 1;
        };
        const spoken = n => {
            const region = n.closest('[aria-live]');
            const live = region?.getAttribute('aria-live').trim().toLowerCase();
            const announcement = (live === 'polite' || live === 'assertive')
                && (region === n || tiny(region));
            return tiny(n) || announcement
                || Boolean(n.closest('[role="status"],[role="alert"],[role="log"]'));
        };
        inferredOptions = true;
        options = roots.flatMap(r => [...r.querySelectorAll('*')]).filter(n =>
            (useExisting || !before.has(n)) && n !== el && !n.contains(el) && visible(n) && !spoken(n) && row(n));
    };
"#;

/// After the option lists: prefer exact text, then ignore case. Inferred
/// rows have no semantic identity to break a tie.
const COMBOBOX_PICK: &str = r#"
    const exact = options.filter(o => norm(o.textContent) === norm(wanted));
    const matches = exact.length ? exact : options.filter(o => key(o.textContent) === key(wanted));
    const ambiguous = inferredOptions && matches.length > 1;
    const match = ambiguous ? null : matches[0];
"#;

/// After [`COMBOBOX_PICK`]: the matching option's text and viewport center,
/// or the texts of the options shown.
const COMBOBOX_OPTION_FOUND: &str = r#"
    if (ambiguous) return {ambiguous};
    if (!match) {
        const busy = n => n.getAttribute?.('aria-busy') === 'true';
        const loading = busy(el) || roots.some(busy) ||
            options.some(o => /^(loading|searching|please wait)\b/i.test(norm(o.textContent)));
        return {shown: options.slice(0, 10).map(o => norm(o.textContent).slice(0, 80)), loading};
    }
    match.scrollIntoView({block: 'nearest'});
    const r = match.getBoundingClientRect();
    return {
        text: norm(match.textContent), x: r.left + r.width / 2, y: r.top + r.height / 2,
        tracks_selection: match.hasAttribute('aria-checked') || (match.hasAttribute('aria-selected') &&
            match.closest('[role="listbox"]')?.getAttribute('aria-multiselectable') === 'true')
    };
"#;

/// After [`COMBOBOX_PICK`]: the matching option's viewport center and whether
/// that point hits the option.
const COMBOBOX_OPTION_POINT: &str = "if(ambiguous) return null; if(!match) return {x:0,y:0,hit:false}; const r=match.getBoundingClientRect(); const x=r.left+r.width/2; const y=r.top+r.height/2; const at=doc.elementFromPoint(x,y); return {x,y,hit:Boolean(at&&(at===match||match.contains(at)))};";

/// Function body with `el` bound: its text, a listbox or menu reading one
/// option per line so adjacent options never run together.
const LISTED_TEXT_SCRIPT: &str = "const items=el.matches('[role=\"listbox\"],[role=\"menu\"]')?[...el.querySelectorAll('[role=\"option\"],[role=\"menuitem\"],[role=\"menuitemradio\"],[role=\"menuitemcheckbox\"]')]:[]; return items.length?items.map(o=>String(o.innerText||o.textContent||'').replace(/\\s+/g,' ').trim()).filter(Boolean).join('\\n'):(el.innerText||'');";

/// After [`COMBOBOX_PICK`]: hovers, then presses the matching option with the
/// pointer and mouse events a person's click fires, so a list that commits
/// its highlighted option commits this one.
const COMBOBOX_OPTION_PRESS: &str = "if(ambiguous) return false; if(!match) throw new Error('the combobox option is gone'); const r=match.getBoundingClientRect(); const at={clientX:r.left+r.width/2,clientY:r.top+r.height/2}; for(const type of ['pointerover','pointerenter','mouseover','mouseenter','pointermove','mousemove','pointerdown','mousedown','pointerup','mouseup','click']){const E=type.startsWith('pointer')?PointerEvent:MouseEvent; match.dispatchEvent(new E(type,{...at,bubbles:!type.endsWith('enter'),cancelable:true,composed:true,view:doc.defaultView}))} return true;";

/// After the option lists: the texts of every option offered.
const COMBOBOX_OFFERED: &str =
    "return options.slice(0,50).map(o=>norm(o.textContent).slice(0,120));";

/// With `chosen` bound, after [`COMBOBOX_OPTIONS`]: the menu's items, the
/// chosen values no item reads, the checked items, and the first item whose
/// checked state differs from `chosen`, with its viewport center.
const COMBOBOX_ITEMS_STATE: &str = "const want=new Set(chosen.map(key)); const on=o=>o.getAttribute('aria-checked')==='true'||o.getAttribute('aria-selected')==='true'; const items=options.map(o=>({o,text:norm(o.textContent),on:on(o)})); const missing=items.length?chosen.filter(v=>!items.some(i=>key(i.text)===key(v))):[]; const next=items.find(i=>want.has(key(i.text))!==i.on); let x=null,y=null; if(next){next.o.scrollIntoView({block:'nearest'}); const r=next.o.getBoundingClientRect(); x=r.left+r.width/2; y=r.top+r.height/2;} return {items:items.slice(0,50).map(i=>i.text.slice(0,120)), missing, checked:items.filter(i=>i.on).map(i=>i.text), next:next?next.text:null, x, y};";

/// Function body with `el` bound: whether the control's menu is still open.
const COMBOBOX_MENU_OPEN_SCRIPT: &str = "if(el.getAttribute('aria-expanded')==='false') return false; const visible=o=>{const r=o.getBoundingClientRect(); return r.width>0&&r.height>0&&getComputedStyle(o).visibility!=='hidden'}; return [...el.ownerDocument.querySelectorAll('[role=\"menuitemradio\"],[role=\"menuitemcheckbox\"],[role=\"menuitem\"],[role=\"option\"]')].some(visible);";

/// Reads a choice's text, adjacent visible value, and selection state within its popup.
const COMBOBOX_CHOICE_STATE: &str = r#"
    const own = el instanceof HTMLInputElement || el instanceof HTMLTextAreaElement
        ? el.value : el.innerText ?? el.textContent;
    const label = key(chosen);
    const readsChoice = o => key(o.textContent) === label;
    // In a single-select popup aria-selected can follow the highlighted row.
    const selected = listed.some(o => readsChoice(o) &&
        (o.getAttribute('aria-checked') === 'true' || (o.getAttribute('aria-selected') === 'true' &&
            o.closest('[role="listbox"]')?.getAttribute('aria-multiselectable') === 'true')));
    const shown = key(shownValue(el));
"#;

/// A text field must show evidence beyond the query typed before the press.
/// A button may display the choice in its own text or adjacent visible text.
const COMBOBOX_SHOWS_SCRIPT: &str = r#"
    const value = key(own);
    if (selected && (!before || !before.selected)) return {chosen: true, value: label};
    if (value === label && (!before || own !== before.own ||
        (allowDismissal && !options.some(readsChoice)))) return {chosen: true, value};
    const words = s => s.split(' ').filter(Boolean);
    const compact = s => s.replace(/\s/g, '');
    const showsLabel = shown && (shown === label || (!value &&
        (words(shown).every(w => words(label).includes(w)) || compact(label).includes(compact(shown)))));
    // An unchanged display confirms a choice only when it names the full option.
    if (showsLabel && (!before || shown !== before.shown || shown === label)) return {chosen: true, value: shown};
    if (before) return {chosen: false, value};

    let node = el.parentElement;
    for (let hop = 0; node && hop < 3; hop++, node = node.parentElement) {
        if (node.querySelector('[role="option"],[role="menuitemradio"],[role="menuitemcheckbox"],[role="menuitem"]')) break;
        const text = key(node.innerText);
        if (text.length <= label.length + 200 && text.includes(label)) return {chosen: true, value: text};
    }
    return {chosen: false, value};
"#;

/// Function body with `el` bound: the page rectangle to capture for `el`,
/// scrolled into view. An element under 4 px a side (a hidden file input)
/// stands for the nearest of four ancestors that is larger.
const ELEMENT_SHOT_SCRIPT: &str = "const tiny=n=>{const r=n.getBoundingClientRect(); return r.width<4||r.height<4}; let node=el; for(let hop=0; tiny(node)&&node.parentElement&&hop<4; hop++) node=node.parentElement; node.scrollIntoView({block:'nearest',inline:'nearest'}); const r=node.getBoundingClientRect(); return {x:r.x+scrollX,y:r.y+scrollY,width:r.width,height:r.height};";

/// Function body with `el` bound: the file input `el` stands for. A file
/// input is itself; a label, its control; a button or slot, the one file
/// input inside it or inside the nearest of four ancestors holding just one.
const FILE_INPUT_OF_SCRIPT: &str = "const isFile=n=>n instanceof HTMLInputElement&&n.type==='file'; if(isFile(el)) return el; if(isFile(el.control)) return el.control; const inside=n=>[...n.querySelectorAll('input[type=\"file\"]')]; const own=inside(el); if(own.length===1) return own[0]; for(let node=el.parentElement,hop=0; node&&hop<4; node=node.parentElement,hop++){ const found=inside(node); if(found.length===1) return found[0]; if(found.length>1) break; } return el;";

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum TypingTarget {
    Uneditable,
    Checkable,
    Select,
    Text,
}

/// The DOM backend node id for a gathered candidate, for correlating it with
/// a CDP frame owner (`DOM.getFrameOwner`'s `backend_node_id`) or an AX tree
/// node (`AxNode.backend_dom_node_id`) by identity instead of by name/src
/// heuristics. Mirrors [`ResolvedTarget::backend_node_id`] for a candidate
/// that has not been resolved into a `ResolvedTarget` yet.
pub(crate) async fn candidate_backend_node_id(
    page: &Page,
    scope: &LocatorScope,
    shadow_hosts: &[String],
    candidate: &Candidate,
) -> Result<BackendNodeId, CommandError> {
    let locator = JsLocator {
        scope: scope.clone(),
        shadow_hosts: shadow_hosts.to_vec(),
        id: candidate.id.clone(),
    };
    let expression = locator_expression(&locator, "return el")?;
    let object_id = resolve_object_id_scoped(page, scope, expression).await?;
    Ok(page
        .execute(DescribeNodeParams::builder().object_id(object_id).build())
        .await
        .map_err(cdp_error)?
        .result
        .node
        .backend_node_id)
}

#[derive(Deserialize)]
struct Rect {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

pub async fn resolve_target(
    page_id: &PageId,
    page: &Page,
    selector: &str,
    target: Option<&TargetSpec>,
    browser: Option<&BrowserHandle>,
) -> Result<ResolvedTarget, CommandError> {
    resolve_target_with_visibility(page_id, page, selector, target, true, browser).await
}

/// The select-all shortcut, Cmd+A on macOS and Ctrl+A elsewhere. The editing
/// command performs the selection, so the chord carries no text and no native
/// key code: macOS reads code 65 as the keypad decimal key and floods keydowns.
pub(crate) fn select_all_events(
) -> [chromiumoxide::cdp::browser_protocol::input::DispatchKeyEventParams; 2] {
    use chromiumoxide::cdp::browser_protocol::input::{
        DispatchKeyEventParams, DispatchKeyEventType,
    };
    let modifiers = if cfg!(target_os = "macos") { 4 } else { 2 };
    let event = |event_type| {
        DispatchKeyEventParams::builder()
            .r#type(event_type)
            .key("a")
            .code("KeyA")
            .windows_virtual_key_code(65)
            .modifiers(modifiers)
    };
    [
        event(DispatchKeyEventType::RawKeyDown)
            .commands(["selectAll"])
            .build()
            .expect("select-all params carry a type"),
        event(DispatchKeyEventType::KeyUp)
            .build()
            .expect("select-all params carry a type"),
    ]
}

/// Reject empty locator fields before a wait polls until its deadline.
/// Unnamed frame hops and structurally typed file inputs are explicit exceptions.
pub fn validate_target_spec(target: &TargetSpec) -> Result<(), CommandError> {
    validate_target_spec_hop(target, false)
}

/// `is_frame_hop` is true only for entries reached by descending
/// `frame_path`: an unnamed iframe's stamped hop carries `accessibleName: ""`
/// with `role` set (see `descend_a11y_iframes`), which must validate so the
/// snapshot's own target can be passed back verbatim. `shadow_path` entries
/// and the top-level target keep the strict rule.
fn validate_target_spec_hop(target: &TargetSpec, is_frame_hop: bool) -> Result<(), CommandError> {
    for (field, value) in [
        ("css", &target.css),
        ("testId", &target.test_id),
        ("role", &target.role),
        ("accessibleName", &target.accessible_name),
        ("label", &target.label),
    ] {
        if let Some(value) = value {
            // Only an exact `""` is the stamped-hop shape (`unwrap_or_default`
            // on the candidate's name); a whitespace-only value is not that
            // shape and must still be rejected, matching the exact-`""` check
            // both normalization points (`open_target_scope`, `segment()`)
            // use downstream.
            let unnamed_frame_hop = is_frame_hop
                && field == "accessibleName"
                && target.role.is_some()
                && value.is_empty();
            let unnamed_file = field == "accessibleName"
                && value.is_empty()
                && (dom_engine::is_unnamed_file_target(target)
                    || dom_engine::is_stamped_control_target(target));
            if value.trim().is_empty() && !unnamed_frame_hop && !unnamed_file {
                return Err(target_error(
                    ErrorCode::InvalidRequest,
                    format!("target field {field} is empty and can never resolve"),
                ));
            }
        }
    }
    for nested in &target.frame_path {
        validate_target_spec_hop(nested, true)?;
    }
    for nested in &target.shadow_path {
        validate_target_spec_hop(nested, false)?;
    }
    Ok(())
}

/// Iframe elements in the selected context, with the accessible names the a11y
/// snapshot's `Iframe` nodes carry. The snapshot uses these to map each child
/// frame back to its element and stamp in-frame targets with a re-resolvable
/// hop.
pub(crate) async fn iframe_candidates(
    page: &Page,
    context_id: Option<ExecutionContextId>,
) -> Result<Vec<Candidate>, CommandError> {
    let scope_id = TARGET_SCOPE.fetch_add(1, Ordering::Relaxed);
    let raw =
        collect_candidates(page, context_id, &[], scope_id, GatherOptions::plain(true)).await?;
    Ok(raw
        .into_iter()
        .map(into_candidate)
        .filter(|candidate| candidate.tag.as_deref() == Some("iframe") && candidate.state.attached)
        .collect())
}

/// A named hop ranks only same-name frames; an unnamed hop ranks every
/// visible iframe because its normalized name applies no filter.
pub(crate) fn iframe_hop_ordinal(
    visible_iframes: &[&Candidate],
    candidate: &Candidate,
) -> Option<usize> {
    let matching: Vec<_> = visible_iframes
        .iter()
        .filter(|other| candidate.name.is_none() || other.name == candidate.name)
        .collect();
    (matching.len() > 1).then(|| {
        matching
            .iter()
            .position(|other| other.id == candidate.id)
            .unwrap_or(0)
    })
}

fn semantic_iframe_hop(
    candidate: &Candidate,
    candidates: &[Candidate],
) -> types::SemanticTargetSegment {
    let visible_iframes: Vec<_> = candidates
        .iter()
        .filter(|other| {
            other.tag.as_deref() == Some("iframe") && other.state.attached && other.state.visible
        })
        .collect();
    types::SemanticTargetSegment {
        role: "iframe".into(),
        accessible_name: candidate.name.clone().unwrap_or_default(),
        ordinal: iframe_hop_ordinal(&visible_iframes, candidate),
    }
}

/// Gather DOM candidates for intent resolution without choosing a match.
pub async fn gather_candidates(
    page: &Page,
    target: &TargetSpec,
    browser: Option<&BrowserHandle>,
) -> Result<Vec<Candidate>, CommandError> {
    let scope = open_target_scope(page, target, browser).await?;
    let scope_ref = scope.locator_scope();
    let options = GatherOptions::for_target(target);
    let (raw, _owners) = collect_candidates_merged(
        &scope.execution_page,
        &scope_ref,
        &scope.shadow_hosts,
        scope.scope_id,
        options,
    )
    .await?;
    let mut candidates =
        align_with_accessibility(&scope.execution_page, scope.context_id, target, raw).await?;
    // Auto-descend one level into iframes for main-frame intents: agents
    // cannot name a framePath for content they cannot see, so without this
    // every in-frame control resolves as targetNotFound. Each stamped
    // frame_path lets the action path re-resolve through the same frame.
    if target.frame_path.is_empty() {
        let frames: Vec<(Candidate, Box<TargetSpec>)> = candidates
            .iter()
            .filter(|candidate| {
                candidate.role.as_deref() == Some("iframe")
                    && candidate.state.attached
                    && candidate.state.visible
            })
            .take(crate::MAX_DESCENDED_FRAMES)
            .map(|frame| (frame.clone(), frame_hop(frame, &candidates)))
            .collect();
        for (frame, hop) in frames {
            let gathered =
                gather_frame_candidates(&scope, &frame, &hop, browser, options.absolute_links)
                    .await;
            if let Ok(mut gathered) = gathered {
                candidates.append(&mut gathered);
            }
        }
    }
    Ok(candidates)
}

/// Reads the document body after resolving only the target's frame/shadow
/// scope. Page-scoped targets such as `body` are not interactive candidates,
/// so ordinary candidate selection would falsely report `targetNotFound`.
pub async fn inspect_page_scoped_target(
    page_id: &PageId,
    page: &Page,
    target: &TargetSpec,
    include_html: bool,
    browser: Option<&BrowserHandle>,
) -> Result<(String, Option<String>, Evidence), CommandError> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct ScopedInspection {
        text: String,
        html: Option<String>,
    }

    validate_target_spec(target)?;
    let scope = open_target_scope(page, target, browser).await?;
    let expression = format!(
        "(()=>{{const el=document.body;return {{text:el?(el.innerText||''):'',html:{}&&el?el.outerHTML:null}}}})()",
        if include_html { "true" } else { "false" }
    );
    let observed: ScopedInspection =
        evaluate_in_context(&scope.execution_page, scope.context_id, expression).await?;
    let evidence = Evidence::Resolution {
        target: Box::new(target.clone()),
        fingerprint: Box::new(TargetFingerprint {
            page_id: page_id.clone(),
            frame: (!target.frame_path.is_empty()).then(|| format!("{:?}", scope.frame_id)),
            role: target.role.clone(),
            name: target.accessible_name.clone(),
            stable_attributes: BTreeMap::new(),
        }),
        candidates: scope.frame_trace,
        best_match_authorized: false,
    };
    Ok((observed.text, observed.html, evidence))
}

/// The hop that re-resolves `frame` among `candidates`: role, name and
/// ordinal, the shape every frame path carries.
fn frame_hop(frame: &Candidate, candidates: &[Candidate]) -> Box<TargetSpec> {
    Box::new(dom_engine::hop_spec(&semantic_iframe_hop(
        frame, candidates,
    )))
}

async fn gather_frame_candidates(
    scope: &TargetScope,
    frame: &Candidate,
    hop: &TargetSpec,
    browser: Option<&BrowserHandle>,
    absolute_links: bool,
) -> Result<Vec<Candidate>, CommandError> {
    let locator_scope = scope.locator_scope();
    let Some(child) = owned_frame(
        &scope.execution_page,
        browser,
        &locator_scope,
        &scope.shadow_hosts,
        frame,
    )
    .await?
    else {
        return Ok(Vec::new());
    };
    let context_id = child
        .session
        .frame_execution_context(child.frame)
        .await
        .map_err(cdp_error)?;
    let nested_scope = TARGET_SCOPE.fetch_add(1, Ordering::Relaxed);
    let raw = collect_candidates(
        &child.session,
        context_id,
        &[],
        nested_scope,
        GatherOptions {
            pierce_roots: true,
            absolute_links,
        },
    )
    .await?;
    Ok(raw
        .into_iter()
        .map(|item| {
            let mut candidate = into_candidate(item);
            candidate.frame_path = vec![Box::new(hop.clone())];
            candidate
        })
        .collect())
}

struct TargetScope {
    execution_page: Page,
    context_id: Option<ExecutionContextId>,
    shadow_hosts: Vec<String>,
    /// Set once shadow_path traversal enters a closed shadow root; from that
    /// point on, further gathers/lookups are scoped to this `Element`
    /// instead of `context_id` (see [`discover_closed_root_for_candidate`]).
    closed_root: Option<Arc<Element>>,
    scope_id: u64,
    frame_id: chromiumoxide::cdp::browser_protocol::page::FrameId,
    frame_trace: Vec<types::CandidateEvidence>,
    frame_path: Vec<types::SemanticTargetSegment>,
    frame_owners: Vec<FrameOwner>,
}

impl TargetScope {
    fn locator_scope(&self) -> LocatorScope {
        match &self.closed_root {
            Some(element) => LocatorScope::ClosedRoot(Arc::clone(element)),
            None => LocatorScope::Context(self.context_id),
        }
    }
}

async fn open_target_scope(
    page: &Page,
    target: &TargetSpec,
    browser: Option<&BrowserHandle>,
) -> Result<TargetScope, CommandError> {
    if target.frame_path.len() > MAX_TARGET_PATH_DEPTH
        || target.shadow_path.len() > MAX_TARGET_PATH_DEPTH
    {
        return Err(target_error(
            ErrorCode::InvalidRequest,
            "target frame or shadow path exceeds configured depth",
        ));
    }

    let scope_id = TARGET_SCOPE.fetch_add(1, Ordering::Relaxed);
    let main_frame = page
        .mainframe()
        .await
        .map_err(cdp_error)?
        .ok_or_else(|| target_error(ErrorCode::FrameNotFound, "page has no main frame"))?;
    let mut frame_id = main_frame;
    let mut execution_page = page.clone();
    let mut context_id = None;
    let mut shadow_hosts = Vec::new();
    let mut frame_trace = Vec::new();
    let mut frame_path = Vec::new();
    let mut frame_owners = Vec::new();

    for (index, frame_target) in target.frame_path.iter().enumerate() {
        let raw = collect_candidates(
            &execution_page,
            context_id,
            &shadow_hosts,
            scope_id,
            GatherOptions::plain(true),
        )
        .await?;
        // A hop stamped for an unnamed iframe carries `accessibleName: ""`
        // (see `descend_a11y_iframes`); normalize it to `None` here so
        // `choose` does not filter out every unnamed candidate.
        let mut normalized_frame_target = (**frame_target).clone();
        if normalized_frame_target.accessible_name.as_deref() == Some("") {
            normalized_frame_target.accessible_name = None;
        }
        let mut candidates: Vec<_> = raw.into_iter().map(into_candidate).collect();
        // A generated iframe hop identifies a DOM frame owner regardless of
        // its ARIA role. Keep explicit non-iframe role selectors as written.
        if normalized_frame_target
            .role
            .as_deref()
            .is_some_and(|role| role.eq_ignore_ascii_case("iframe"))
        {
            candidates.retain(|candidate| candidate.tag.as_deref() == Some("iframe"));
            for candidate in &mut candidates {
                candidate.role = Some("iframe".into());
            }
        }
        let (candidate, evidence, _) = choose(&normalized_frame_target, &candidates, true)?;
        frame_path.push(semantic_iframe_hop(&candidate, &candidates));
        frame_trace.push(evidence);
        // The owner can be in the DOM before its document, or a frame from
        // another site before its target attaches.
        let deadline = Instant::now() + Duration::from_secs(2);
        let child = loop {
            let scope = LocatorScope::Context(context_id);
            if let Some(child) =
                owned_frame(&execution_page, browser, &scope, &shadow_hosts, &candidate).await?
            {
                break child;
            }
            if Instant::now() >= deadline {
                return Err(target_error(
                    ErrorCode::FrameNotFound,
                    format!("frame path component {index} did not map to a child frame"),
                ));
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        };
        if child.session.target_id() != execution_page.target_id() {
            frame_owners.push(FrameOwner {
                parent: execution_page.clone(),
                backend_node_id: child.owner,
                child: child.session.clone(),
            });
        }
        execution_page = child.session;
        frame_id = child.frame.clone();
        context_id = execution_page
            .frame_execution_context(child.frame)
            .await
            .map_err(cdp_error)?;
        shadow_hosts.clear();
    }

    let mut closed_root: Option<Arc<Element>> = None;

    for host_target in &target.shadow_path {
        let scope_ref = match &closed_root {
            Some(element) => LocatorScope::ClosedRoot(Arc::clone(element)),
            None => LocatorScope::Context(context_id),
        };
        // A host is looked for in the current root first, then in the roots
        // nested under it, so a nested host of the same name does not compete.
        let mut resolved = None;
        for pierce in [false, true] {
            let raw = match &scope_ref {
                LocatorScope::Context(_) => {
                    collect_candidates(
                        &execution_page,
                        context_id,
                        &shadow_hosts,
                        scope_id,
                        GatherOptions::plain(pierce),
                    )
                    .await?
                }
                LocatorScope::ClosedRoot(element) => {
                    let nested_scope = TARGET_SCOPE.fetch_add(1, Ordering::Relaxed);
                    collect_candidates_within(
                        element,
                        &shadow_hosts,
                        nested_scope,
                        GatherOptions::plain(pierce),
                    )
                    .await?
                }
            };
            let candidates: Vec<_> = raw.into_iter().map(into_candidate).collect();
            match dom_engine::resolve_shadow_segment(host_target, &candidates) {
                Err(error) if !pierce && error.code == ErrorCode::ShadowRootUnavailable => {}
                outcome => {
                    resolved = Some(outcome?);
                    break;
                }
            }
        }
        let (candidate, evidence, _) =
            resolved.ok_or_else(|| dom_engine::shadow_probe_error("host-missing").unwrap())?;
        let mut prospective = shadow_hosts.clone();
        prospective.push(candidate.id.clone());
        let has_root: bool = eval_scoped(
            &execution_page,
            &scope_ref,
            scoped_expression(&scope_ref, &prospective, "return !!root")?,
        )
        .await?;
        if has_root {
            shadow_hosts.push(candidate.id);
            frame_trace.push(evidence);
            continue;
        }

        // No open root on this candidate; CDP pierce discovery may still find a
        // closed one on the same host.
        let discovered = discover_closed_root_for_candidate(
            &execution_page,
            &scope_ref,
            &shadow_hosts,
            &candidate.id,
        )
        .await?;
        let Some(root_backend_id) = discovered else {
            return Err(dom_engine::shadow_probe_error("shadow-unavailable").unwrap());
        };
        let element = execution_page
            .element_from_backend_node_id(root_backend_id)
            .await
            .map_err(cdp_error)?;
        closed_root = Some(Arc::new(element));
        shadow_hosts.clear();
        frame_trace.push(evidence);
    }

    Ok(TargetScope {
        execution_page,
        context_id,
        shadow_hosts,
        closed_root,
        scope_id,
        frame_id,
        frame_trace,
        frame_path,
        frame_owners,
    })
}

fn into_candidate(mut item: BrowserCandidate) -> Candidate {
    // `data-bobby-target` is an instrumentation id an element keeps across
    // scans. Never treat it as identity or match on it in a later resolution
    // pass.
    item.attributes.remove("data-bobby-target");
    let css = item.css.filter(|css| !css.contains("data-bobby-target"));
    Candidate {
        id: item.id,
        css,
        tag: item.tag.filter(|tag| !tag.is_empty()),
        test_id: item.test_id,
        role: item.role,
        name: item.name,
        label: item.label,
        text: item.text,
        attributes: item.attributes,
        state: CandidateState {
            attached: item.attached,
            visible: item.visible,
            enabled: item.enabled,
        },
        frame_path: Vec::new(),
    }
}

/// The CSS selector of a target that carries `css` and nothing else.
pub(crate) fn css_only_selector(target: &TargetSpec) -> Option<&str> {
    target.css.as_deref().filter(|_| {
        target.test_id.is_none()
            && target.role.is_none()
            && target.accessible_name.is_none()
            && target.label.is_none()
            && target.text.is_none()
            && target.attributes.is_empty()
            && target.frame_path.is_empty()
            && target.shadow_path.is_empty()
            && target.ordinal.is_none()
    })
}

fn selector_target(
    page_id: &PageId,
    element: Element,
    target: TargetSpec,
    best_match_authorized: bool,
) -> ResolvedTarget {
    ResolvedTarget {
        native: Some(element),
        locator: JsLocator {
            scope: LocatorScope::Context(None),
            shadow_hosts: Vec::new(),
            id: String::new(),
        },
        execution_page: None,
        frame_id: None,
        iframe_hop: None,
        frame_path: Vec::new(),
        frame_owners: Vec::new(),
        evidence: Evidence::Resolution {
            target: Box::new(target),
            fingerprint: Box::new(TargetFingerprint {
                page_id: page_id.clone(),
                frame: None,
                role: None,
                name: None,
                stable_attributes: BTreeMap::new(),
            }),
            candidates: Vec::new(),
            best_match_authorized,
        },
    }
}

pub async fn resolve_target_with_visibility(
    page_id: &PageId,
    page: &Page,
    selector: &str,
    target: Option<&TargetSpec>,
    require_visible: bool,
    browser: Option<&BrowserHandle>,
) -> Result<ResolvedTarget, CommandError> {
    let Some(target) = target else {
        let element = query_element(page, None, selector).await?.ok_or_else(|| {
            target_error(
                ErrorCode::TargetNotFound,
                format!("no element matches selector `{selector}`"),
            )
        })?;
        let target = TargetSpec {
            css: Some(selector.into()),
            ..TargetSpec::default()
        };
        return Ok(selector_target(page_id, element, target, false));
    };
    validate_target_spec(target)?;

    let scope = open_target_scope(page, target, browser).await?;
    let base_scope = scope.locator_scope();
    // One read: a target that is not on the page yet fails at once. Waiting
    // for it is the caller's (`wait_for`, or the runtime before an action).
    let (raw, owners) = collect_candidates_merged(
        &scope.execution_page,
        &base_scope,
        &scope.shadow_hosts,
        scope.scope_id,
        GatherOptions::for_target(target),
    )
    .await?;
    let raw =
        align_with_accessibility(&scope.execution_page, scope.context_id, target, raw).await?;
    let (candidate, evidence, best_match_authorized) = match choose(target, &raw, require_visible) {
        Ok(chosen) => chosen,
        // A css-only target on an element no candidate covers (a container,
        // a landmark, a class or combinator selector) resolves as a selector.
        Err(error) if error.code == ErrorCode::TargetNotFound => {
            let Some(css) = css_only_selector(target) else {
                return Err(error);
            };
            return match query_css_target(page, css, require_visible, target.allow_best_match).await
            {
                Ok(Some((element, best_match_authorized))) => Ok(selector_target(
                    page_id,
                    element,
                    target.clone(),
                    best_match_authorized,
                )),
                Err(ambiguous) if ambiguous.code == ErrorCode::TargetAmbiguous => Err(ambiguous),
                _ => Err(error),
            };
        }
        Err(error) => return Err(error),
    };
    let iframe_hop = (candidate.role.as_deref() == Some("iframe"))
        .then(|| semantic_iframe_hop(&candidate, &raw));
    let owner = owners.get(&candidate.id).cloned();
    // A candidate gathered from a closed shadow root must be located relative
    // to that root's own element handle, not the outer document/frame context.
    let (locator_scope, locator_shadow_hosts) = match &owner {
        Some(element) => (LocatorScope::ClosedRoot(Arc::clone(element)), Vec::new()),
        None => (base_scope.clone(), scope.shadow_hosts.clone()),
    };
    let locator = JsLocator {
        scope: locator_scope,
        shadow_hosts: locator_shadow_hosts,
        id: candidate.id.clone(),
    };
    // A css lookup is only safe for a unique `#id`; the collector
    // stamps `#id` only when the id selects that element first. Tag and
    // `[aria-label=…]` stamps match more than one node; using them here
    // would click the first hit (often a wrapper) instead of the candidate
    // the resolver just chose. The JS locator keys off `data-bobby-target`.
    let native = if target.frame_path.is_empty() && target.shadow_path.is_empty() {
        match (&owner, candidate.css.as_deref()) {
            (Some(element), Some(css)) if css.starts_with('#') => {
                query_element(&scope.execution_page, Some(element), css)
                    .await
                    .ok()
                    .flatten()
            }
            (None, Some(css)) if css.starts_with('#') => {
                query_element(&scope.execution_page, None, css)
                    .await
                    .ok()
                    .flatten()
            }
            _ => None,
        }
    } else {
        None
    };
    let fingerprint = TargetFingerprint {
        page_id: page_id.clone(),
        frame: (!target.frame_path.is_empty()).then(|| format!("{:?}", scope.frame_id)),
        role: candidate.role.clone(),
        name: candidate.name.clone(),
        stable_attributes: candidate.attributes.clone(),
    };
    let mut frame_trace = scope.frame_trace;
    frame_trace.push(evidence);
    let main_frame = page.mainframe().await.map_err(cdp_error)?;
    Ok(ResolvedTarget {
        native,
        locator,
        execution_page: (scope.execution_page.target_id() != page.target_id())
            .then_some(scope.execution_page),
        frame_id: match &main_frame {
            Some(main) if *main == scope.frame_id => None,
            _ => Some(scope.frame_id),
        },
        iframe_hop,
        frame_path: scope.frame_path,
        frame_owners: scope.frame_owners,
        evidence: Evidence::Resolution {
            target: Box::new(target.clone()),
            fingerprint: Box::new(fingerprint),
            candidates: frame_trace,
            best_match_authorized,
        },
    })
}

/// For a `Text`/`Value` wait whose target matches more than one candidate:
/// reads every ranked candidate's live innerText/value instead of erroring
/// with `TargetAmbiguous`, so the caller's matcher (not identity) decides
/// which one satisfies the wait. Returns them best-ranked first; a candidate
/// whose read fails (e.g. it detached between ranking and the read) is
/// skipped rather than failing the whole call. An empty result means no
/// attached (and, if required, visible) candidate could be read at all,
/// which the caller treats the same as `TargetNotFound` (keep polling).
pub async fn resolve_ambiguous_wait_values(
    page: &Page,
    target: &TargetSpec,
    is_value: bool,
    browser: Option<&BrowserHandle>,
) -> Result<Vec<String>, CommandError> {
    validate_target_spec(target)?;
    let scope = open_target_scope(page, target, browser).await?;
    let base_scope = scope.locator_scope();
    let (raw, owners) = collect_candidates_merged(
        &scope.execution_page,
        &base_scope,
        &scope.shadow_hosts,
        scope.scope_id,
        GatherOptions::for_target(target),
    )
    .await?;
    let candidates: Vec<Candidate> = raw.into_iter().map(into_candidate).collect();
    let policy = ResolutionPolicy {
        require_visible: true,
        ..ResolutionPolicy::default()
    };
    let ranked = rank_candidates(target, &candidates, &policy)
        .map_err(|error| target_error(ErrorCode::InvalidRequest, error))?;
    let operation = if is_value {
        "return el.value || ''"
    } else {
        "return el.innerText || ''"
    };
    let mut values = Vec::with_capacity(ranked.len());
    for (candidate, _evidence) in ranked {
        let owner = owners.get(&candidate.id).cloned();
        let (locator_scope, locator_shadow_hosts) = match &owner {
            Some(element) => (LocatorScope::ClosedRoot(Arc::clone(element)), Vec::new()),
            None => (base_scope.clone(), scope.shadow_hosts.clone()),
        };
        let locator = JsLocator {
            scope: locator_scope,
            shadow_hosts: locator_shadow_hosts,
            id: candidate.id.clone(),
        };
        let expression = locator_expression(&locator, operation)?;
        let read: Result<String, CommandError> =
            eval_scoped(&scope.execution_page, &locator.scope, expression).await;
        match read {
            Ok(value) => values.push(value),
            // A candidate that matched at collection time can detach (or the
            // page can re-render it away) before its value is read on this
            // same poll. That is "this candidate did not match on this
            // poll", not a wait failure: skip it and let the remaining
            // candidates — or the next poll, if every candidate here failed
            // — decide.
            Err(error) => {
                tracing::debug!(
                    candidate_id = %candidate.id,
                    error = %error.message,
                    "skipping ambiguous wait candidate that failed to read"
                );
            }
        }
    }
    Ok(values)
}

/// Aligns the gathered candidates for a role and name target with Chrome's
/// accessibility tree, which snapshots report, unless exactly one gathered
/// candidate already matches and no ordinal is asked. The tree's matches take
/// the target's role and name, which can come from content the gathered names
/// do not read, such as an element slotted into a label; gathered matches the
/// tree leaves out, such as controls hidden behind a modal dialog, drop out.
async fn align_with_accessibility(
    page: &Page,
    context_id: Option<ExecutionContextId>,
    target: &TargetSpec,
    raw: Vec<BrowserCandidate>,
) -> Result<Vec<Candidate>, CommandError> {
    let mut candidates: Vec<_> = raw.into_iter().map(into_candidate).collect();
    let (Some(role), Some(name)) = (&target.role, &target.accessible_name) else {
        return Ok(candidates);
    };
    if dom_engine::is_unnamed_file_target(target)
        || dom_engine::control_stamp_decides(target, &candidates)
        || accessibility_alignment_unnecessary(&candidates, role, name, target.ordinal)
    {
        return Ok(candidates);
    }
    let mut exposed = accessibility_matches(page, context_id, role, name).await?;
    add_unlabeled_file_matches(page, context_id, role, name, &candidates, &mut exposed).await;
    apply_accessibility_alignment(&mut candidates, role, name, &exposed);
    Ok(candidates)
}

/// An unlabeled file input takes the name the accessibility tree gives it from
/// the browser's own button text, which a name query does not find.
async fn add_unlabeled_file_matches(
    page: &Page,
    context_id: Option<ExecutionContextId>,
    role: &str,
    name: &str,
    candidates: &[Candidate],
    matches: &mut Vec<String>,
) {
    if role != "button" {
        return;
    }
    let scope = LocatorScope::Context(context_id);
    for candidate in candidates.iter().filter(|candidate| {
        candidate.name.as_deref().is_none_or(str::is_empty)
            && candidate.attributes.get("type").map(String::as_str) == Some("file")
    }) {
        let Ok(backend_node_id) = candidate_backend_node_id(page, &scope, &[], candidate).await
        else {
            continue;
        };
        let Ok(tree) = page
            .execute(
                GetPartialAxTreeParams::builder()
                    .backend_node_id(backend_node_id)
                    .fetch_relatives(false)
                    .build(),
            )
            .await
        else {
            continue;
        };
        let name_matches = tree
            .result
            .nodes
            .iter()
            .find(|node| node.backend_dom_node_id == Some(backend_node_id) && !node.ignored)
            .and_then(|node| node.name.as_ref()?.value.as_ref()?.as_str().map(str::trim))
            == Some(name.trim());
        if name_matches {
            matches.push(candidate.id.clone());
        }
    }
}

/// The gathered ids of the elements Chrome's accessibility tree exposes with
/// `role` and `name`.
async fn accessibility_matches(
    page: &Page,
    context_id: Option<ExecutionContextId>,
    role: &str,
    name: &str,
) -> Result<Vec<String>, CommandError> {
    let document = page
        .execute(GetDocumentParams::builder().depth(0).build())
        .await
        .map_err(cdp_error)?
        .result
        .root;
    let backend_node_id = if context_id.is_some() {
        let object_id = scope_root_object_id(page, &LocatorScope::Context(context_id), &[]).await?;
        element_from_remote_object(page, object_id)
            .await?
            .backend_node_id
    } else {
        document.backend_node_id
    };
    let nodes = page
        .execute(
            QueryAxTreeParams::builder()
                .backend_node_id(backend_node_id)
                .accessible_name(name)
                .role(role)
                .build(),
        )
        .await
        .map_err(cdp_error)?
        .result
        .nodes;
    // Each call releases only its own objects; a shared group would free the
    // objects of a concurrent call on the same page.
    let group = format!(
        "{AX_RESOLVE_GROUP}-{}",
        TARGET_SCOPE.fetch_add(1, Ordering::Relaxed)
    );
    let mut ids = Vec::new();
    for backend_node_id in nodes
        .into_iter()
        .filter(|node| !node.ignored)
        .filter_map(|node| node.backend_dom_node_id)
    {
        let object = page
            .execute(
                ResolveNodeParams::builder()
                    .backend_node_id(backend_node_id)
                    .object_group(group.clone())
                    .build(),
            )
            .await
            .map_err(cdp_error)?
            .result
            .object;
        let Some(object_id) = object.object_id else {
            continue;
        };
        let id = page
            .execute(
                CallFunctionOnParams::builder()
                    .object_id(object_id)
                    .function_declaration(
                        "function(){return this.getAttribute('data-bobby-target')}",
                    )
                    .return_by_value(true)
                    .build()
                    .map_err(|error| target_error(ErrorCode::BrowserCommandFailed, error))?,
            )
            .await
            .map_err(cdp_error)?
            .result
            .result
            .value;
        if let Some(id) = id.as_ref().and_then(|id| id.as_str()) {
            ids.push(id.to_owned());
        }
    }
    let _ = page.execute(ReleaseObjectGroupParams::new(group)).await;
    Ok(ids)
}

const AX_RESOLVE_GROUP: &str = "bobby-accessibility-named";

fn choose(
    target: &TargetSpec,
    candidates: &[Candidate],
    require_visible: bool,
) -> Result<(Candidate, types::CandidateEvidence, bool), CommandError> {
    let policy = ResolutionPolicy {
        require_visible,
        ..ResolutionPolicy::default()
    };
    match resolve_candidates(target, candidates, &policy)
        .map_err(|error| target_error(ErrorCode::InvalidRequest, error))?
    {
        ResolutionDecision::NotFound => Err(target_error(
            ErrorCode::TargetNotFound,
            "no target candidate matched",
        )),
        ResolutionDecision::Ambiguous { candidates } => {
            // Machine-readable repair, not a Rust Debug dump: name each
            // contender the way the outcome's resolution evidence does
            // (role/name/score), so the agent reading `error.message` can
            // narrow the target without re-deriving the candidate list.
            let summary = candidates
                .iter()
                .take(10)
                .map(|candidate| {
                    let role = candidate.role.as_deref().unwrap_or("(no role)");
                    let name = candidate.name.as_deref().unwrap_or("(no name)");
                    let frame = candidate
                        .reasons
                        .iter()
                        .find(|reason| reason.starts_with("inside iframe"))
                        .map(|reason| format!(" ({reason})"))
                        .unwrap_or_default();
                    format!("{role} \"{name}\" score={}{frame}", candidate.score)
                })
                .collect::<Vec<_>>()
                .join("; ");
            Err(target_error(
                ErrorCode::TargetAmbiguous,
                format!(
                    "target is ambiguous: {summary}. Narrow the target with an exact \
                     accessibleName and ordinal, or a framePath when a contender sits \
                     inside an iframe, then retry"
                ),
            ))
        }
        ResolutionDecision::Resolved {
            candidate,
            evidence,
            best_match_authorized,
        } => Ok((*candidate, evidence, best_match_authorized)),
    }
}

#[derive(Clone, Copy)]
struct GatherOptions {
    pierce_roots: bool,
    absolute_links: bool,
}

impl GatherOptions {
    fn plain(pierce_roots: bool) -> Self {
        Self {
            pierce_roots,
            absolute_links: false,
        }
    }

    // A snapshot URL identifies a destination, while ordinary attribute
    // queries match the literal HTML. Only opt into destination matching
    // for a strict, named link without an occurrence or best-match override.
    fn for_target(target: &TargetSpec) -> Self {
        let absolute_links = target
            .role
            .as_deref()
            .is_some_and(|r| r.eq_ignore_ascii_case("link"))
            && target
                .accessible_name
                .as_deref()
                .is_some_and(|n| !n.trim().is_empty())
            && target.ordinal.is_none()
            && !target.allow_best_match
            && target.attributes.get("href").is_some_and(|href| {
                url::Url::parse(href).is_ok_and(|url| {
                    matches!(url.scheme(), "http" | "https")
                        && url.username().is_empty()
                        && url.password().is_none()
                        && url.as_str() == href
                })
            });
        Self {
            pierce_roots: !dom_engine::is_unnamed_file_target(target),
            absolute_links,
        }
    }
}

async fn collect_candidates(
    page: &Page,
    context_id: Option<ExecutionContextId>,
    shadow_hosts: &[String],
    scope: u64,
    options: GatherOptions,
) -> Result<Vec<BrowserCandidate>, CommandError> {
    let operation = candidate_collector_operation(scope, options)?;
    evaluate_in_context(
        page,
        context_id,
        scope_expression(shadow_hosts, &operation)?,
    )
    .await
}

/// Same gather as [`collect_candidates`], rooted at an already-resolved closed
/// shadow root `Element` instead of `document`. The collector script is bound
/// as `this`, since a closed root is invisible to `document.querySelector`.
async fn collect_candidates_within(
    element: &Element,
    shadow_hosts: &[String],
    scope: u64,
    options: GatherOptions,
) -> Result<Vec<BrowserCandidate>, CommandError> {
    let operation = candidate_collector_operation(scope, options)?;
    let function_declaration = closed_root_scope_expression(shadow_hosts, &operation)?;
    let value = element
        .call_js_fn_by_value(function_declaration, false)
        .await
        .map_err(cdp_error)?;
    serde_json::from_value(value).map_err(|error| target_error(ErrorCode::InvalidRequest, error))
}

/// Gathers candidates at `scope` plus every closed shadow root reachable
/// within it, merged into one list so purpose matching sees closed shadow DOM
/// like open. Also returns candidate id to owning closed-root `Element`, so a
/// winning candidate can be relocated for later Act calls. Only
/// closed-root-origin candidates appear in that map.
async fn collect_candidates_merged(
    page: &Page,
    scope: &LocatorScope,
    shadow_hosts: &[String],
    gather_scope_id: u64,
    options: GatherOptions,
) -> Result<(Vec<BrowserCandidate>, HashMap<String, Arc<Element>>), CommandError> {
    let mut candidates = match scope {
        LocatorScope::Context(context_id) => {
            collect_candidates(page, *context_id, shadow_hosts, gather_scope_id, options).await?
        }
        LocatorScope::ClosedRoot(element) => {
            collect_candidates_within(element, shadow_hosts, gather_scope_id, options).await?
        }
    };

    let mut owners = HashMap::new();
    if options.pierce_roots {
        let closed_roots = discover_closed_shadow_roots(page, scope, shadow_hosts).await?;
        for root in closed_roots {
            let nested_scope = TARGET_SCOPE.fetch_add(1, Ordering::Relaxed);
            let mut nested = collect_candidates_within(&root, &[], nested_scope, options).await?;
            for candidate in &nested {
                owners.insert(candidate.id.clone(), Arc::clone(&root));
            }
            candidates.append(&mut nested);
        }
    }
    if crate::chromium::is_extension_page(page).await {
        candidates.iter_mut().for_each(withhold_field_contents);
    }
    Ok((candidates, owners))
}

/// An extension window's text field keeps its label but not its value, nor a
/// name read from the text inside it.
fn withhold_field_contents(candidate: &mut BrowserCandidate) {
    let field = match candidate.tag.as_deref() {
        Some("textarea") => true,
        Some("input") => !matches!(
            candidate.attributes.get("type").map(String::as_str),
            Some("button" | "submit" | "reset" | "image" | "file" | "checkbox" | "radio")
        ),
        _ => matches!(
            candidate.role.as_deref(),
            Some("textbox" | "searchbox" | "spinbutton")
        ),
    };
    if !field {
        return;
    }
    candidate.text.clear();
    candidate.name = [
        candidate.label.as_deref(),
        candidate.attributes.get("aria-label").map(String::as_str),
        candidate.attributes.get("placeholder").map(String::as_str),
        candidate.attributes.get("title").map(String::as_str),
    ]
    .into_iter()
    .flatten()
    .find(|name| !name.trim().is_empty())
    .map(str::to_owned);
}

/// Discovers every closed shadow root reachable within the given scope.
///
/// One `DOM.describeNode(pierce: true, depth: -1)` of the scan root, decoded
/// as JSON (not the typed CDP `Node` tree). Typed pierce-trees overflow
/// Linux debug serde; `serde_json::Value` does not. Walks children and
/// shadow roots only — never `contentDocument`.
async fn discover_closed_shadow_roots(
    page: &Page,
    scope: &LocatorScope,
    shadow_hosts: &[String],
) -> Result<Vec<Arc<Element>>, CommandError> {
    let scan_root = discovery_scan_root(page, scope, shadow_hosts).await?;
    let described = page
        .execute(DescribeNodeJson {
            object_id: scan_root.remote_object_id.clone(),
            depth: -1,
            pierce: true,
        })
        .await
        .map_err(cdp_error)?;
    let mut found = Vec::new();
    if let Some(node) = described.result.get("node") {
        collect_closed_from_json(node, &mut found);
    }
    drop(described);
    let mut unique = Vec::new();
    let mut seen = HashSet::new();
    for backend_id in found {
        if seen.insert(backend_id) {
            unique.push(backend_id);
        }
    }
    let mut roots = Vec::with_capacity(unique.len());
    for backend_id in unique {
        if backend_id == scan_root.backend_node_id {
            continue;
        }
        let element = page
            .element_from_backend_node_id(backend_id)
            .await
            .map_err(cdp_error)?;
        roots.push(Arc::new(element));
    }
    Ok(roots)
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct DescribeNodeJson {
    object_id: RemoteObjectId,
    depth: i64,
    pierce: bool,
}

impl Method for DescribeNodeJson {
    fn identifier(&self) -> chromiumoxide::types::MethodId {
        "DOM.describeNode".into()
    }
}

impl Command for DescribeNodeJson {
    type Response = serde_json::Value;
}

fn collect_closed_from_json(root: &serde_json::Value, out: &mut Vec<BackendNodeId>) {
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        let Some(object) = node.as_object() else {
            continue;
        };
        if object
            .get("shadowRootType")
            .and_then(|value| value.as_str())
            == Some("closed")
        {
            if let Some(id) = object.get("backendNodeId").and_then(|value| value.as_i64()) {
                out.push(BackendNodeId::new(id));
            }
        }
        if let Some(children) = object.get("children").and_then(|value| value.as_array()) {
            for child in children {
                stack.push(child);
            }
        }
        if let Some(roots) = object.get("shadowRoots").and_then(|value| value.as_array()) {
            for child in roots {
                stack.push(child);
            }
        }
    }
}

async fn discovery_scan_root(
    page: &Page,
    scope: &LocatorScope,
    shadow_hosts: &[String],
) -> Result<Element, CommandError> {
    match scope {
        LocatorScope::Context(_) if shadow_hosts.is_empty() => query_element(page, None, "html")
            .await?
            .ok_or_else(|| target_error(ErrorCode::TargetDetached, "page has no html element")),
        LocatorScope::ClosedRoot(element) if shadow_hosts.is_empty() => page
            .element_from_backend_node_id(element.backend_node_id)
            .await
            .map_err(cdp_error),
        _ => {
            element_from_remote_object(page, scope_root_object_id(page, scope, shadow_hosts).await?)
                .await
        }
    }
}

async fn element_from_remote_object(
    page: &Page,
    object_id: RemoteObjectId,
) -> Result<Element, CommandError> {
    // Initialize the DOM domain's document before requesting a frontend node.
    // Script-based resolution can reach this path before any DOM query.
    page.execute(GetDocumentParams::builder().depth(0).build())
        .await
        .map_err(cdp_error)?;
    // Built from the backend node id: requesting the document again, as any
    // concurrent call on the page may, discards every frontend node id.
    let backend_node_id = page
        .execute(
            DescribeNodeParams::builder()
                .object_id(object_id)
                .depth(0)
                .build(),
        )
        .await
        .map_err(cdp_error)?
        .result
        .node
        .backend_node_id;
    page.element_from_backend_node_id(backend_node_id)
        .await
        .map_err(cdp_error)
}

/// Resolve CSS matches outside the action candidate census, keeping the
/// selected node and its uniqueness check in the same DOM read.
async fn query_css_target(
    page: &Page,
    selector: &str,
    require_visible: bool,
    allow_best_match: bool,
) -> Result<Option<(Element, bool)>, CommandError> {
    let css = serde_json::to_string(selector)
        .map_err(|error| target_error(ErrorCode::InvalidRequest, error))?;
    let visibility = dom_engine::ELEMENT_VISIBILITY_SCRIPT;
    let group = format!(
        "bobby-css-resolve-{}",
        TARGET_SCOPE.fetch_add(1, Ordering::Relaxed)
    );
    let mut params = EvaluateParams::new(format!(
        r#"(() => {{
            const matches = [];
            for (const el of document.querySelectorAll({css})) {{
                if ({require_visible} && !(() => {{ {visibility} }})()) continue;
                matches.push(el);
                if (matches.length === 2) break;
            }}
            return matches;
        }})()"#
    ));
    params.return_by_value = Some(false);
    params.object_group = Some(group.clone());
    let matched = async {
        let result = page.evaluate(params).await.map_err(cdp_error)?;
        let Some(array_id) = result.object().object_id.clone() else {
            return Ok(None);
        };
        let mut params = GetPropertiesParams::new(array_id);
        params.own_properties = Some(true);
        let properties = page.execute(params).await.map_err(cdp_error)?.result.result;
        let multiple = properties.iter().any(|property| property.name == "1");
        if multiple && !allow_best_match {
            return Err(target_error(
                ErrorCode::TargetAmbiguous,
                "CSS selector matched multiple eligible elements. Narrow the selector or set allowBestMatch",
            ));
        }
        let first = properties
            .into_iter()
            .find(|property| property.name == "0")
            .and_then(|property| property.value)
            .and_then(|object| object.object_id);
        match first {
            Some(id) => Ok(Some((element_from_remote_object(page, id).await?, multiple))),
            None => Ok(None),
        }
    }
    .await;
    let _ = page.execute(ReleaseObjectGroupParams::new(group)).await;
    matched
}

/// The first element `selector` matches under `owner`, or in the page's
/// document without one.
async fn query_element(
    page: &Page,
    owner: Option<&Element>,
    selector: &str,
) -> Result<Option<Element>, CommandError> {
    let selector = serde_json::to_string(selector)
        .map_err(|error| target_error(ErrorCode::InvalidRequest, error))?;
    let object = match owner {
        Some(owner) => {
            owner
                .call_js_fn(
                    format!("function(){{return this.querySelector({selector})}}"),
                    false,
                )
                .await
                .map_err(cdp_error)?
                .result
        }
        None => {
            let mut params = EvaluateParams::new(format!("document.querySelector({selector})"));
            params.return_by_value = Some(false);
            page.evaluate(params)
                .await
                .map_err(cdp_error)?
                .object()
                .clone()
        }
    };
    match object.object_id {
        Some(object_id) => element_from_remote_object(page, object_id).await.map(Some),
        None => Ok(None),
    }
}

#[cfg(test)]
fn pierce_followup_backend_ids(root: &CdpNode) -> Vec<BackendNodeId> {
    let mut out = Vec::new();
    if let Some(roots) = &root.shadow_roots {
        for node in roots {
            if pierce_follow_node(node) {
                out.push(node.backend_node_id);
            }
        }
    }
    if let Some(children) = &root.children {
        for node in children {
            if pierce_follow_node(node) {
                out.push(node.backend_node_id);
            }
        }
    }
    out
}

#[cfg(test)]
fn pierce_follow_node(node: &CdpNode) -> bool {
    matches!(node.node_type, 1 | 9 | 11)
}

#[cfg(test)]
fn dismantle_cdp_node(node: CdpNode) {
    let mut stack = vec![node];
    while let Some(mut node) = stack.pop() {
        if let Some(children) = node.children.take() {
            stack.extend(children);
        }
        if let Some(roots) = node.shadow_roots.take() {
            stack.extend(roots);
        }
        if let Some(document) = node.content_document.take() {
            stack.push(*document);
        }
    }
}

/// Walks a `DOM.describeNode(pierce: true)` tree collecting the
/// `backendNodeId` of every *closed* shadow root found. Uses backend ids
/// (not frontend `nodeId`s) because pierce trees return `nodeId`s that are
/// not registered with the frontend. Must never descend into
/// `content_document`: iframes require an explicit `frame_path`. Only
/// `.children` and `.shadow_roots` are followed.
#[cfg(test)]
fn collect_closed_shadow_root_ids(node: &CdpNode, out: &mut Vec<BackendNodeId>) {
    let mut stack = vec![node];
    while let Some(node) = stack.pop() {
        if let Some(shadow_roots) = &node.shadow_roots {
            for root in shadow_roots {
                if matches!(root.shadow_root_type, Some(ShadowRootType::Closed)) {
                    out.push(root.backend_node_id);
                }
                stack.push(root);
            }
        }
        if let Some(children) = &node.children {
            for child in children.iter().rev() {
                stack.push(child);
            }
        }
    }
}

/// Returns the `BackendNodeId` of a closed shadow root attached to the
/// candidate with this per-gather `data-bobby-target` id, if any. Used by the
/// `shadow_path` fallback when the open-root check fails.
async fn discover_closed_root_for_candidate(
    page: &Page,
    scope: &LocatorScope,
    shadow_hosts: &[String],
    candidate_id: &str,
) -> Result<Option<BackendNodeId>, CommandError> {
    let id = serde_json::to_string(candidate_id)
        .map_err(|error| target_error(ErrorCode::InvalidRequest, error))?;
    let operation = format!("const el=find(root,{id});return el;");
    let expression = scoped_expression(scope, shadow_hosts, &operation)?;
    let object_id = resolve_object_id_scoped(page, scope, expression).await?;
    let described = page
        .execute(
            DescribeNodeParams::builder()
                .object_id(object_id)
                .depth(0)
                .build(),
        )
        .await
        .map_err(cdp_error)?;
    Ok(described
        .result
        .node
        .shadow_roots
        .into_iter()
        .flatten()
        .find(|root| matches!(root.shadow_root_type, Some(ShadowRootType::Closed)))
        .map(|root| root.backend_node_id))
}

fn candidate_collector_operation(
    scope: u64,
    options: GatherOptions,
) -> Result<String, CommandError> {
    let GatherOptions {
        pierce_roots,
        absolute_links,
    } = options;
    let prefix = serde_json::to_string(&format!("bobby-{scope}-"))
        .map_err(|error| target_error(ErrorCode::InvalidRequest, error))?;
    Ok(format!(
        "return ({}) (root, {{prefix:{prefix},pierceOpen:{pierce_roots},absoluteLinks:{absolute_links}}}).candidates",
        dom_engine::candidate_gather_function()
    ))
}

/// A child frame and the page session that serves it: the parent's page for a
/// same-process frame, the frame's own target for a frame from another site.
pub(crate) struct ChildFrame {
    pub frame: chromiumoxide::cdp::browser_protocol::page::FrameId,
    pub session: Page,
    /// The iframe element, in the parent's session.
    pub owner: BackendNodeId,
}

/// The frame an iframe `owner` shows, by DOM identity: `DOM.describeNode` on
/// the owner element names its content frame. `None` while the owner has no
/// document yet or, for a frame from another site, while its target is not
/// attached.
pub(crate) async fn owned_frame(
    page: &Page,
    browser: Option<&BrowserHandle>,
    scope: &LocatorScope,
    shadow_hosts: &[String],
    owner: &Candidate,
) -> Result<Option<ChildFrame>, CommandError> {
    let backend_node_id = candidate_backend_node_id(page, scope, shadow_hosts, owner).await?;
    let node = page
        .execute(
            DescribeNodeParams::builder()
                .backend_node_id(backend_node_id)
                .depth(0)
                .build(),
        )
        .await
        .map_err(cdp_error)?
        .result
        .node;
    let Some(frame) = node.frame_id else {
        return Ok(None);
    };
    Ok(frame_session(page, browser, frame)
        .await?
        .map(|(frame, session)| ChildFrame {
            frame,
            session,
            owner: backend_node_id,
        }))
}

/// The session serving `frame`: `page` for one of its own frames, else the
/// frame's own target, whose id is the frame id. `None` while that target is
/// not attached.
pub(crate) async fn frame_session(
    page: &Page,
    browser: Option<&BrowserHandle>,
    frame: chromiumoxide::cdp::browser_protocol::page::FrameId,
) -> Result<Option<(chromiumoxide::cdp::browser_protocol::page::FrameId, Page)>, CommandError> {
    if page.frames().await.map_err(cdp_error)?.contains(&frame) {
        return Ok(Some((frame, page.clone())));
    }
    let Some(browser) = browser else {
        return Ok(None);
    };
    let target = chromiumoxide::cdp::browser_protocol::target::TargetId::new(frame.inner().clone());
    Ok(browser
        .get_page(target)
        .await
        .ok()
        .map(|session| (frame, session)))
}

/// Every frame id in the page's tree, including nested cross-site frames.
pub(crate) async fn page_frames(
    page: &Page,
    browser: &BrowserHandle,
) -> Result<HashSet<chromiumoxide::cdp::browser_protocol::page::FrameId>, CommandError> {
    use chromiumoxide::cdp::browser_protocol::page::FrameId;
    use chromiumoxide::cdp::browser_protocol::target::GetTargetsParams;
    let mut ids = frame_tree_ids(page).await?;
    let targets = browser
        .execute(GetTargetsParams::default())
        .await
        .map_err(cdp_error)?
        .result
        .target_infos;
    loop {
        let nested: Vec<_> = targets
            .iter()
            .filter(|target| {
                target.r#type == "iframe"
                    && target
                        .parent_frame_id
                        .as_ref()
                        .is_some_and(|parent| ids.contains(parent))
                    && !ids.contains(&FrameId::new(target.target_id.inner().clone()))
            })
            .collect();
        if nested.is_empty() {
            return Ok(ids);
        }
        for target in nested {
            ids.insert(FrameId::new(target.target_id.inner().clone()));
            // A frame the page removes meanwhile drops out without failing.
            let Ok(session) = browser.get_page(target.target_id.clone()).await else {
                continue;
            };
            if let Ok(frames) = frame_tree_ids(&session).await {
                ids.extend(frames);
            }
        }
    }
}

/// How long a frame overlay gets to close after Escape.
const FRAME_OVERLAY_CLOSE_WAIT: std::time::Duration = std::time::Duration::from_millis(150);

/// Closes a frame from another origin that holds focus or covers the page's
/// controls with Escape. `Ok(false)` when there is none; an error when it stays.
pub(crate) async fn close_frame_overlay(page: &Page) -> Result<bool, CommandError> {
    let found = |focus: bool| async move {
        page.evaluate(format!(
            "({})({focus})",
            crate::obstruction::FRAME_OVERLAY_SCRIPT
        ))
        .await
        .map_err(cdp_error)?
        .into_value::<bool>()
        .map_err(|error| target_error(ErrorCode::BrowserCommandFailed, error))
    };
    if !found(true).await? {
        return Ok(false);
    }
    page.press_key("Escape").await.map_err(cdp_error)?;
    tokio::time::sleep(FRAME_OVERLAY_CLOSE_WAIT).await;
    if found(false).await? {
        return Err(target_error(
            ErrorCode::ObstructionSuspected,
            crate::obstruction::FRAME_OVERLAY_PERSISTED,
        ));
    }
    Ok(true)
}

/// Extension frames that hold a password manager's own sign-in prompt. Only
/// the extension can load these URLs, so a page cannot draw a lookalike.
const PASSWORD_MANAGER_PROMPT_FRAMES: &[&str] = &[
    // 1Password's banner offering the saved login for the site.
    "chrome-extension://aeblfdkhhhdcdjpifhhbdiojplfjncoa/inline/universal-sign-on/",
];

/// Whether a target is a password manager's prompt frame on the page's own
/// document.
fn is_password_manager_prompt(
    kind: &str,
    url: &str,
    parent: Option<&chromiumoxide::cdp::browser_protocol::page::FrameId>,
    main_frame: &chromiumoxide::cdp::browser_protocol::page::FrameId,
) -> bool {
    kind == "iframe"
        && parent == Some(main_frame)
        && PASSWORD_MANAGER_PROMPT_FRAMES
            .iter()
            .any(|prefix| url.starts_with(prefix))
}

/// The control in a manager's prompt that signs in with the saved login, such
/// as 1Password's "Sign in with <site> — <account>".
fn is_sign_in_control(role: &str, name: &str) -> bool {
    let name = name.trim().to_ascii_lowercase();
    role == "button" && (name.starts_with("sign in") || name.starts_with("log in"))
}

/// Viewport point of the sign-in button in a password manager's prompt frame
/// on this page, or `None` when no known prompt is shown. The button is read
/// from the frame's accessibility tree, which reaches closed shadow roots.
pub(crate) async fn password_manager_prompt_point(
    page: &Page,
    browser: &BrowserHandle,
) -> Option<Point> {
    use chromiumoxide::cdp::browser_protocol::accessibility::{AxValue, GetFullAxTreeParams};
    use chromiumoxide::cdp::browser_protocol::dom::GetFrameOwnerParams;
    use chromiumoxide::cdp::browser_protocol::page::FrameId;
    use chromiumoxide::cdp::browser_protocol::target::GetTargetsParams;
    let main_frame = page
        .execute(GetFrameTreeParams::default())
        .await
        .ok()?
        .result
        .frame_tree
        .frame
        .id;
    let prompt = browser
        .execute(GetTargetsParams::default())
        .await
        .ok()?
        .result
        .target_infos
        .into_iter()
        .find(|target| {
            is_password_manager_prompt(
                &target.r#type,
                &target.url,
                target.parent_frame_id.as_ref(),
                &main_frame,
            )
        })?;
    let owner = page
        .execute(GetFrameOwnerParams::new(FrameId::new(
            prompt.target_id.inner().clone(),
        )))
        .await
        .ok()?
        .result
        .backend_node_id;
    let frame_box = page
        .execute(GetBoxModelParams::builder().backend_node_id(owner).build())
        .await
        .ok()?
        .result
        .model
        .content;
    let frame = browser.get_page(prompt.target_id.clone()).await.ok()?;
    let text = |value: &Option<AxValue>| {
        value
            .as_ref()
            .and_then(|value| value.value.as_ref())
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            .to_owned()
    };
    let control = frame
        .execute(GetFullAxTreeParams::default())
        .await
        .ok()?
        .result
        .nodes
        .into_iter()
        .find(|node| !node.ignored && is_sign_in_control(&text(&node.role), &text(&node.name)))?
        .backend_dom_node_id?;
    let center = frame
        .execute(
            GetContentQuadsParams::builder()
                .backend_node_id(control)
                .build(),
        )
        .await
        .ok()?
        .result
        .quads
        .iter()
        .filter(|quad| quad.inner().len() == 8)
        .map(ElementQuad::from_quad)
        .filter(|quad| quad.quad_area() > 1.)
        .map(|quad| quad.quad_center())
        .next()?;
    let viewport: (f64, f64) = frame
        .evaluate("[window.innerWidth, window.innerHeight]")
        .await
        .ok()?
        .into_value()
        .ok()?;
    frame_point(center, frame_box.inner(), viewport)
}

/// Every frame id in the session's own frame tree.
async fn frame_tree_ids(
    page: &Page,
) -> Result<HashSet<chromiumoxide::cdp::browser_protocol::page::FrameId>, CommandError> {
    let tree = page
        .execute(GetFrameTreeParams::default())
        .await
        .map_err(cdp_error)?
        .result
        .frame_tree;
    let mut ids = HashSet::new();
    let mut pending = vec![tree];
    while let Some(node) = pending.pop() {
        ids.insert(node.frame.id.clone());
        pending.extend(node.child_frames.unwrap_or_default());
    }
    Ok(ids)
}

/// The `find`-by-id helper plus the shadow_hosts descent loop, shared by the
/// document-rooted and closed-root-rooted expression builders. Leaves a mutable
/// `root` binding for the caller's `operation`, already descended through the
/// open shadow hosts named in `shadow_hosts`. Open roots nested inside a closed
/// root resolve here too; only the outermost closed boundary needs CDP.
fn descend_shadow_hosts_snippet(shadow_hosts: &[String]) -> Result<String, CommandError> {
    let hosts = serde_json::to_string(shadow_hosts)
        .map_err(|error| target_error(ErrorCode::InvalidRequest, error))?;
    Ok(format!(
        r#"const find=(root,id)=>{{for(const el of root.querySelectorAll('*')){{if(el.getAttribute('data-bobby-target')===id)return el;if(el.shadowRoot){{const found=find(el.shadowRoot,id);if(found)return found}}}}return null}};for(const id of {hosts}){{const host=find(root,id);if(!host||!host.shadowRoot)return false;root=host.shadowRoot}}"#
    ))
}

/// Builds a bare expression suitable for `Runtime.evaluate`, rooted at
/// `document`.
fn scope_expression(shadow_hosts: &[String], operation: &str) -> Result<String, CommandError> {
    let descend = descend_shadow_hosts_snippet(shadow_hosts)?;
    Ok(format!(
        "(()=>{{let root=document;{descend};{operation}}})()"
    ))
}

/// Builds a `function() {...}` declaration suitable for
/// `Runtime.callFunctionOn` against a closed-root `Element`'s object id,
/// rooted at `this`.
fn closed_root_scope_expression(
    shadow_hosts: &[String],
    operation: &str,
) -> Result<String, CommandError> {
    let descend = descend_shadow_hosts_snippet(shadow_hosts)?;
    Ok(format!("function(){{let root=this;{descend};{operation}}}"))
}

fn scoped_expression(
    scope: &LocatorScope,
    shadow_hosts: &[String],
    operation: &str,
) -> Result<String, CommandError> {
    match scope {
        LocatorScope::Context(_) => scope_expression(shadow_hosts, operation),
        LocatorScope::ClosedRoot(_) => closed_root_scope_expression(shadow_hosts, operation),
    }
}

fn locator_expression(locator: &JsLocator, operation: &str) -> Result<String, CommandError> {
    let id = serde_json::to_string(&locator.id)
        .map_err(|error| target_error(ErrorCode::InvalidRequest, error))?;
    let full_operation = format!(
        "const el=find(root,{id});if(!el||!el.isConnected)throw new Error('target detached');{operation}"
    );
    scoped_expression(&locator.scope, &locator.shadow_hosts, &full_operation)
}

/// Evaluates `expression` (already shaped by [`scoped_expression`]/
/// [`locator_expression`] for the given scope) and deserializes the result.
async fn eval_scoped<T: DeserializeOwned>(
    page: &Page,
    scope: &LocatorScope,
    expression: String,
) -> Result<T, CommandError> {
    match scope {
        LocatorScope::Context(context_id) => {
            evaluate_in_context(page, *context_id, expression).await
        }
        LocatorScope::ClosedRoot(element) => {
            let value = element
                .call_js_fn_by_value(expression, true)
                .await
                .map_err(cdp_error)?;
            serde_json::from_value(value)
                .map_err(|error| target_error(ErrorCode::InvalidRequest, error))
        }
    }
}

/// Resolves `expression` to a live object handle (rather than an inlined
/// JSON value), used where a `RemoteObjectId`/`NodeId` is needed for a
/// follow-up CDP call (e.g. `DOM.requestNode`, `DOM.describeNode`).
async fn resolve_object_id_scoped(
    page: &Page,
    scope: &LocatorScope,
    expression: String,
) -> Result<RemoteObjectId, CommandError> {
    match scope {
        LocatorScope::Context(context_id) => {
            let mut params = EvaluateParams::new(expression);
            params.context_id = *context_id;
            params.return_by_value = Some(false);
            page.evaluate(params)
                .await
                .map_err(cdp_error)?
                .object()
                .object_id
                .clone()
                .ok_or_else(|| target_error(ErrorCode::TargetDetached, "target has no live object"))
        }
        LocatorScope::ClosedRoot(element) => element
            .call_js_fn(expression, false)
            .await
            .map_err(cdp_error)?
            .result
            .object_id
            .clone()
            .ok_or_else(|| target_error(ErrorCode::TargetDetached, "target has no live object")),
    }
}

/// Resolves the object id of the current scope's root (`document`, the
/// `root` reached after descending `shadow_hosts`, or `this` for a
/// closed-root scope), used as the anchor for closed-shadow-root discovery.
async fn scope_root_object_id(
    page: &Page,
    scope: &LocatorScope,
    shadow_hosts: &[String],
) -> Result<RemoteObjectId, CommandError> {
    match scope {
        LocatorScope::Context(_) if shadow_hosts.is_empty() => {
            resolve_object_id_scoped(page, scope, "document".to_string()).await
        }
        LocatorScope::Context(_) => {
            resolve_object_id_scoped(page, scope, scope_expression(shadow_hosts, "return root")?)
                .await
        }
        LocatorScope::ClosedRoot(element) if shadow_hosts.is_empty() => {
            Ok(element.remote_object_id.clone())
        }
        LocatorScope::ClosedRoot(_) => {
            resolve_object_id_scoped(
                page,
                scope,
                closed_root_scope_expression(shadow_hosts, "return root")?,
            )
            .await
        }
    }
}

async fn evaluate_in_context<T: DeserializeOwned>(
    page: &Page,
    context_id: Option<ExecutionContextId>,
    expression: String,
) -> Result<T, CommandError> {
    let mut params = EvaluateParams::new(expression);
    params.context_id = context_id;
    params.return_by_value = Some(true);
    let result = page.evaluate(params).await.map_err(cdp_error)?;
    // A script that returns `null` or `undefined` decodes as JSON null.
    serde_json::from_value(result.value().cloned().unwrap_or(serde_json::Value::Null))
        .map_err(|error| target_error(ErrorCode::BrowserCommandFailed, error))
}

/// A dead browser target rewritten to this message must still be recognized
/// by `worker_pool::is_dead_worker_error` so click/type/inspect trigger the
/// same revive path as a raw CDP "receiver is gone"; matching on
/// `ErrorCode::TargetDetached` instead would also catch the stale-element
/// case below and relaunch the browser for a handle that just needs a fresh
/// resolve.
pub(crate) const TARGET_GONE_MESSAGE: &str =
    "the browser target is gone (crashed or closed); re-list pages or recover the session before retrying";

fn cdp_error(error: chromiumoxide::error::CdpError) -> CommandError {
    let message = error.to_string();
    // A resolved node id expires when the page re-renders; that is a stale
    // target, not a driver fault — agents repair it with a fresh snapshot.
    if message.contains("Could not find node with given id") {
        return CommandError {
            code: ErrorCode::TargetNotFound,
            message: "resolved node is stale (page re-rendered); take a fresh snapshot and re-resolve the target".into(),
            layer: ErrorLayer::Driver,
            retryable: false,
        };
    }
    // The page's CDP target died (crash or close). Hammering the dead pipe
    // produced the cascade of identical driver errors seen in benchmark
    // runs; say what happened and what to check instead.
    if message.contains("receiver is gone")
        || message.contains("session closed")
        || message.contains("oneshot canceled")
    {
        return CommandError {
            code: ErrorCode::TargetDetached,
            message: TARGET_GONE_MESSAGE.into(),
            layer: ErrorLayer::Driver,
            retryable: true,
        };
    }
    target_error(ErrorCode::BrowserCommandFailed, message)
}

fn target_error(code: ErrorCode, message: impl std::fmt::Display) -> CommandError {
    CommandError {
        code,
        message: message.to_string(),
        layer: ErrorLayer::Driver,
        retryable: false,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_the_managers_own_frame_on_the_page_counts_as_its_prompt() {
        use chromiumoxide::cdp::browser_protocol::page::FrameId;
        let main = FrameId::new("main");
        let other = FrameId::new("nested");
        let prompt = "chrome-extension://aeblfdkhhhdcdjpifhhbdiojplfjncoa/inline/universal-sign-on/universal-sign-on.html?tabId=1";
        assert!(super::is_password_manager_prompt(
            "iframe",
            prompt,
            Some(&main),
            &main
        ));
        // A page cannot serve the extension's URL: a lookalike path on the
        // site's own origin is never the manager's prompt.
        assert!(!super::is_password_manager_prompt(
            "iframe",
            "https://example.test/inline/universal-sign-on/universal-sign-on.html",
            Some(&main),
            &main
        ));
        assert!(!super::is_password_manager_prompt(
            "iframe",
            prompt,
            Some(&other),
            &main
        ));
        assert!(!super::is_password_manager_prompt(
            "page", prompt, None, &main
        ));
        assert!(super::is_sign_in_control(
            "button",
            "Sign in with Hackajob — sasan@example.test"
        ));
        assert!(!super::is_sign_in_control("button", "Dismiss banner"));
        assert!(!super::is_sign_in_control("StaticText", "Sign in"));
    }

    #[test]
    fn every_password_manager_prompt_is_refused_as_an_extension_window() {
        for frame in super::PASSWORD_MANAGER_PROMPT_FRAMES {
            let id = frame
                .strip_prefix("chrome-extension://")
                .and_then(|rest| rest.split('/').next())
                .expect("a password manager prompt is an extension page");
            assert!(
                config::PASSWORD_MANAGER_EXTENSION_IDS.contains(&id),
                "{id} may be listed in extensionWindows"
            );
        }
    }

    #[test]
    fn frame_points_apply_scale_rotation_and_nested_origins() {
        let scaled = super::frame_point(
            chromiumoxide::layout::Point { x: 40., y: 20. },
            &[10., 30., 310., 30., 310., 180., 10., 180.],
            (200., 100.),
        )
        .unwrap();
        assert_eq!((scaled.x, scaled.y), (70., 60.));
        let rotated = super::frame_point(
            scaled,
            &[400., 100., 400., 300., 300., 300., 300., 100.],
            (200., 100.),
        )
        .unwrap();
        assert_eq!((rotated.x, rotated.y), (340., 170.));
        assert!(super::frame_point(scaled, &[0.; 8], (0., 100.)).is_none());
    }

    use super::*;

    fn browser_candidate(
        css: Option<&str>,
        attributes: BTreeMap<String, String>,
    ) -> BrowserCandidate {
        BrowserCandidate {
            id: "1".into(),
            css: css.map(str::to_owned),
            tag: Some("input".into()),
            test_id: None,
            role: Some("textbox".into()),
            name: Some("Name".into()),
            label: None,
            text: String::new(),
            attributes,
            attached: true,
            visible: true,
            enabled: true,
        }
    }

    #[test]
    fn into_candidate_strips_the_per_gather_tracking_attribute_and_selector() {
        let mut attributes = BTreeMap::new();
        attributes.insert("data-bobby-target".to_owned(), "bobby-2-7".to_owned());
        attributes.insert("type".to_owned(), "text".to_owned());
        let raw = browser_candidate(Some("[data-bobby-target=\"bobby-2-7\"]"), attributes);

        let candidate = into_candidate(raw);

        assert_eq!(candidate.css, None);
        assert_eq!(
            candidate.attributes.get("data-bobby-target"),
            None,
            "tracking id is reassigned on every scan and must not be used for matching"
        );
        assert_eq!(candidate.attributes.get("type"), Some(&"text".to_owned()));
    }

    #[test]
    fn into_candidate_preserves_a_real_element_id_selector() {
        let attributes = BTreeMap::new();
        let raw = browser_candidate(Some("#resume-upload"), attributes);

        let candidate = into_candidate(raw);

        assert_eq!(candidate.css, Some("#resume-upload".to_owned()));
    }

    fn cdp_node(
        id: i64,
        shadow_root_type: Option<ShadowRootType>,
        children: Vec<CdpNode>,
        shadow_roots: Vec<CdpNode>,
        content_document: Option<CdpNode>,
    ) -> CdpNode {
        use chromiumoxide::cdp::browser_protocol::dom::BackendNodeId;

        let mut builder = CdpNode::builder()
            .node_id(chromiumoxide::cdp::browser_protocol::dom::NodeId::new(id))
            .backend_node_id(BackendNodeId::new(id))
            .node_type(1)
            .node_name("DIV")
            .local_name("div")
            .node_value("")
            .childrens(children)
            .shadow_roots(shadow_roots);
        if let Some(kind) = shadow_root_type {
            builder = builder.shadow_root_type(kind);
        }
        if let Some(document) = content_document {
            builder = builder.content_document(document);
        }
        builder.build().expect("synthetic CDP node")
    }

    #[test]
    fn collect_closed_from_json_skips_iframe_content_document() {
        let tree = serde_json::json!({
            "backendNodeId": 1,
            "children": [{
                "backendNodeId": 5,
                "shadowRoots": [{
                    "backendNodeId": 4,
                    "shadowRootType": "closed"
                }]
            }, {
                "backendNodeId": 6,
                "contentDocument": {
                    "backendNodeId": 98,
                    "shadowRoots": [{
                        "backendNodeId": 99,
                        "shadowRootType": "closed"
                    }]
                }
            }]
        });
        let mut found = Vec::new();
        collect_closed_from_json(&tree, &mut found);
        assert_eq!(found, vec![BackendNodeId::new(4)]);
    }

    #[test]
    fn collect_closed_shadow_root_ids_finds_closed_roots_and_skips_open_and_iframe_content() {
        // Tree:
        //   document
        //   ├─ host-open  → open shadow (id 2) with child
        //   ├─ host-closed → closed shadow (id 4)
        //   └─ iframe      → content_document with a closed shadow (id 99) that must be ignored
        let open_root = cdp_node(2, Some(ShadowRootType::Open), Vec::new(), Vec::new(), None);
        let closed_root = cdp_node(
            4,
            Some(ShadowRootType::Closed),
            Vec::new(),
            Vec::new(),
            None,
        );
        let nested_closed_in_iframe = cdp_node(
            99,
            Some(ShadowRootType::Closed),
            Vec::new(),
            Vec::new(),
            None,
        );
        let iframe_document = cdp_node(
            98,
            None,
            vec![cdp_node(
                97,
                None,
                Vec::new(),
                vec![nested_closed_in_iframe],
                None,
            )],
            Vec::new(),
            None,
        );
        let tree = cdp_node(
            1,
            None,
            vec![
                cdp_node(3, None, Vec::new(), vec![open_root], None),
                cdp_node(5, None, Vec::new(), vec![closed_root], None),
                cdp_node(6, None, Vec::new(), Vec::new(), Some(iframe_document)),
            ],
            Vec::new(),
            None,
        );

        let mut found = Vec::new();
        collect_closed_shadow_root_ids(&tree, &mut found);

        assert_eq!(found, vec![BackendNodeId::new(4)]);
    }

    #[test]
    fn collect_closed_shadow_root_ids_walks_nested_closed_roots() {
        let inner_closed = cdp_node(
            20,
            Some(ShadowRootType::Closed),
            Vec::new(),
            Vec::new(),
            None,
        );
        let outer_closed = cdp_node(
            10,
            Some(ShadowRootType::Closed),
            vec![cdp_node(11, None, Vec::new(), vec![inner_closed], None)],
            Vec::new(),
            None,
        );
        let tree = cdp_node(
            1,
            None,
            vec![cdp_node(2, None, Vec::new(), vec![outer_closed], None)],
            Vec::new(),
            None,
        );

        let mut found = Vec::new();
        collect_closed_shadow_root_ids(&tree, &mut found);

        assert_eq!(found, vec![BackendNodeId::new(10), BackendNodeId::new(20)]);
    }

    #[test]
    fn pierce_followup_backend_ids_lists_element_children_and_skips_iframe_documents() {
        let iframe_document = cdp_node(
            98,
            None,
            vec![cdp_node(97, None, Vec::new(), Vec::new(), None)],
            Vec::new(),
            None,
        );
        let closed_root = cdp_node(
            4,
            Some(ShadowRootType::Closed),
            Vec::new(),
            Vec::new(),
            None,
        );
        let tree = cdp_node(
            1,
            None,
            vec![
                cdp_node(5, None, Vec::new(), vec![closed_root], None),
                cdp_node(6, None, Vec::new(), Vec::new(), Some(iframe_document)),
            ],
            Vec::new(),
            None,
        );
        let followups = pierce_followup_backend_ids(&tree);
        assert_eq!(
            followups,
            vec![BackendNodeId::new(5), BackendNodeId::new(6)]
        );
    }

    #[test]
    fn dismantle_cdp_node_unwinds_nested_and_iframe_trees() {
        let iframe_document = cdp_node(
            98,
            None,
            vec![cdp_node(
                97,
                None,
                Vec::new(),
                vec![cdp_node(
                    99,
                    Some(ShadowRootType::Closed),
                    Vec::new(),
                    Vec::new(),
                    None,
                )],
                None,
            )],
            Vec::new(),
            None,
        );
        let tree = cdp_node(
            1,
            None,
            vec![cdp_node(
                6,
                None,
                Vec::new(),
                Vec::new(),
                Some(iframe_document),
            )],
            Vec::new(),
            None,
        );
        dismantle_cdp_node(tree);
    }

    #[test]
    fn empty_target_fields_are_rejected_before_resolution() {
        let err = validate_target_spec(&TargetSpec {
            accessible_name: Some(String::new()),
            role: Some("main".into()),
            ..TargetSpec::default()
        })
        .expect_err("empty accessibleName must fail");
        assert_eq!(err.code, ErrorCode::InvalidRequest);
        assert!(err.message.contains("accessibleName"));

        let err = validate_target_spec(&TargetSpec {
            frame_path: vec![Box::new(TargetSpec {
                css: Some("   ".into()),
                ..TargetSpec::default()
            })],
            ..TargetSpec::default()
        })
        .expect_err("empty nested css must fail");
        assert!(err.message.contains("css"));
    }

    #[test]
    fn unnamed_iframe_hop_may_carry_an_empty_accessible_name() {
        validate_target_spec(&TargetSpec {
            frame_path: vec![Box::new(TargetSpec {
                role: Some("iframe".into()),
                accessible_name: Some(String::new()),
                ..TargetSpec::default()
            })],
            ..TargetSpec::default()
        })
        .expect("unnamed iframe hop");

        let err = validate_target_spec(&TargetSpec {
            shadow_path: vec![Box::new(TargetSpec {
                role: Some("group".into()),
                accessible_name: Some(String::new()),
                ..TargetSpec::default()
            })],
            ..TargetSpec::default()
        })
        .expect_err("shadow hop stays strict");
        assert!(err.message.contains("accessibleName"));
    }

    #[test]
    fn implicit_role_covers_headings_lists_images_and_tables() {
        let operation = candidate_collector_operation(1, GatherOptions::plain(true))
            .expect("collector operation");
        for mapping in [
            "if(/^H[1-6]$/.test(el.tagName))return 'heading';",
            "if(el.tagName==='UL'||el.tagName==='OL'||el.tagName==='MENU'||el.tagName==='DL')return 'list';",
            "if(el.tagName==='LI')return 'listitem';",
            "if(el.tagName==='IMG')return 'img';",
            "if(el.tagName==='OPTION')return 'option';",
            "if(el.tagName==='TABLE')return 'table';",
            "if(el.tagName==='TR')return 'row';",
            "if(el.tagName==='TD')return 'cell';",
            "if(el.tagName==='TH')return 'columnheader';",
            "if(el.tagName==='P')return 'paragraph';",
            "if(el.tagName==='HR')return 'separator';",
            "if(el.tagName==='FIELDSET'||el.tagName==='DETAILS')return 'group';",
            "if(el.tagName==='ASIDE')return 'complementary';",
            "if(el.tagName==='HEADER')return 'banner';",
            "if(el.tagName==='FOOTER')return 'contentinfo';",
            "if(el.tagName==='PROGRESS')return 'progressbar';",
            "if(el.tagName==='METER')return 'meter';",
            "if(el.tagName==='OUTPUT')return 'status';",
            "if(el.tagName==='SUMMARY')return 'button';",
            "if(el.tagName==='FIGURE')return 'figure';",
            "if(el.tagName==='BLOCKQUOTE')return 'blockquote';",
            "if(el.tagName==='DT')return 'term';",
            "if(el.tagName==='DD')return 'definition';",
            "if(el.tagName==='AREA'&&el.hasAttribute('href'))return 'link';",
            "if(el.tagName==='TIME')return 'time';",
        ] {
            assert!(
                operation.contains(mapping),
                "missing implicit role mapping: {mapping}"
            );
        }
    }

    fn ambiguous_candidate(
        role: Option<&str>,
        name: Option<&str>,
        _score: i32,
    ) -> BrowserCandidate {
        BrowserCandidate {
            id: "1".into(),
            css: None,
            tag: Some("button".into()),
            test_id: None,
            role: role.map(str::to_owned),
            name: name.map(str::to_owned),
            label: None,
            text: String::new(),
            attributes: BTreeMap::new(),
            attached: true,
            visible: true,
            enabled: true,
        }
    }

    /// The `TargetAmbiguous` message is machine-readable repair, not a Rust
    /// `Debug` dump: contenders read like the resolution evidence (role,
    /// quoted name, score), and the message ends with the narrowing step.
    #[test]
    fn ambiguous_resolution_message_names_role_name_score_and_the_narrowing_step() {
        let target = TargetSpec {
            role: Some("button".into()),
            ..TargetSpec::default()
        };
        let raw = vec![
            ambiguous_candidate(Some("button"), Some("Submit"), 80),
            ambiguous_candidate(Some("button"), Some("Submit now"), 80),
        ];
        let error = choose(
            &target,
            &raw.into_iter().map(into_candidate).collect::<Vec<_>>(),
            true,
        )
        .expect_err("two equal candidates");
        assert_eq!(error.code, ErrorCode::TargetAmbiguous);
        assert!(
            error.message.contains("button \"Submit\" score=")
                && error.message.contains("button \"Submit now\" score="),
            "message names each contender semantically: {}",
            error.message
        );
        assert!(
            !error.message.contains("Some(") && !error.message.contains("None("),
            "message must not leak Rust Debug formatting: {}",
            error.message
        );
        assert!(
            error.message.contains("Narrow the target"),
            "message carries the narrowing repair: {}",
            error.message
        );
    }
}
