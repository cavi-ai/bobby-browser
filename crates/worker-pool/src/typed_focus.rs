//! Page scripts that follow focus when a page swaps a field for another
//! editable control as it takes focus, such as a placeholder that loads an
//! editor.

/// Function body with `doc` and `el` bound; `el` is null once the page removed
/// the field. Resolves once focus has rested on one element for 50 ms (500 ms
/// at most), to whether focus is on another editable control than `el`.
pub const FOCUS_SETTLE_SCRIPT: &str = concat!(
    include_str!("page_scripts/settle_focus.js"),
    "\nreturn settleFocus(doc, el);",
);

pub(crate) const FOCUS_AND_SETTLE_SCRIPT: &str = concat!(
    include_str!("page_scripts/settle_focus.js"),
    "\nreturn focusAndSettle(el);",
);

pub const TYPING_TARGET_SCRIPT: &str = include_str!("page_scripts/typing_target.js");

pub const NOT_EDITABLE_MESSAGE: &str =
    "target is not an editable control (disabled, readonly, hidden, or not a text/select/checkable control)";

pub const TYPED_WITH_ALTERNATE_ROLE: &str = "typedWithAlternateRole";

pub fn alternate_role_evidence() -> types::Evidence {
    types::Evidence::Configuration {
        name: TYPED_WITH_ALTERNATE_ROLE.into(),
        value: "true".into(),
    }
}

/// Function body with `el` bound: whether focus left `el` for a frame from
/// another origin, such as an inline menu opened as the field took focus.
pub const FOREIGN_FRAME_FOCUS_SCRIPT: &str = "const a=el.ownerDocument.activeElement;if(!a||a===el||a.tagName!=='IFRAME')return false;try{return a.contentDocument===null}catch(e){return true}";

/// Expression that resolves once the page has run its pending work, at most
/// 100 ms later.
pub const PAGE_IDLE_SCRIPT: &str =
    "new Promise(resolve=>requestIdleCallback(()=>resolve(true),{timeout:100}))";

/// Function body with `el` bound: moves focus off `el` when it has it, then
/// resolves, once the page has run its blur work (100 ms at most), to whether
/// it had focus.
pub const LEAVE_FIELD_SCRIPT: &str = "const a=el.getRootNode().activeElement;if(!a||(a!==el&&!el.contains(a)))return false;a.blur();return new Promise(resolve=>requestIdleCallback(()=>resolve(true),{timeout:100}));";

/// Function body with `doc` bound: the value of the focused input or text
/// area, or the text of the focused editable region.
pub const FOCUSED_TEXT_SCRIPT: &str = "let a=doc.activeElement;while(a&&a.shadowRoot&&a.shadowRoot.activeElement)a=a.shadowRoot.activeElement;if(!a)return '';if('value'in a&&(a.tagName==='INPUT'||a.tagName==='TEXTAREA'))return String(a.value);return a.isContentEditable?String(a.innerText||a.textContent||''):'';";
