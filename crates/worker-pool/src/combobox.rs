//! Chooses options of ARIA comboboxes, menu buttons and suggestion text
//! boxes. Each engine supplies the page operations on one resolved control
//! through [`ComboboxControl`].

use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use types::{CommandError, ErrorCode};

use crate::targeting::target_error;

/// The page operations the option driver runs on one resolved control.
#[async_trait]
pub trait ComboboxControl: Send + Sync {
    /// Runs `body`, a function body with `el` bound to the control, and
    /// returns its JSON result. A returned promise is awaited.
    async fn eval_json(&self, body: &str) -> Result<serde_json::Value, CommandError>;
    /// Types `text` into the control, emptying it first when `clear_first`.
    async fn type_text(&self, text: &str, clear_first: bool) -> Result<(), CommandError>;
    /// Empties the editable control the way a user's select-all and delete would.
    async fn clear_editable(&self) -> Result<(), CommandError>;
    /// Activates the control.
    async fn click(&self) -> Result<(), CommandError>;
    /// A trusted press at a point in the top-level viewport.
    async fn click_point(&self, x: f64, y: f64) -> Result<(), CommandError>;
    /// Whether the control's option points are top-level viewport points.
    fn top_level(&self) -> bool;
}

async fn eval<T: DeserializeOwned, C: ComboboxControl + ?Sized>(
    control: &C,
    body: &str,
) -> Result<T, CommandError> {
    let value = control.eval_json(body).await?;
    serde_json::from_value(value)
        .map_err(|error| target_error(ErrorCode::BrowserCommandFailed, error))
}

/// Chooses the option of an ARIA combobox, menu button or text box whose
/// text is `value` (ignoring case and spacing). Uses matching results
/// already open in the text field's popup or types to filter them. For
/// a button, opens its menu. Verifies the choice after pressing the option.
pub async fn select_option<C: ComboboxControl + ?Sized>(
    control: &C,
    value: &str,
) -> Result<String, CommandError> {
    let takes_text: bool = eval(control, COMBOBOX_TAKES_TEXT_SCRIPT).await?;
    let wanted = option_json(value)?;
    eval::<bool, C>(
        control,
        &format!("{COMBOBOX_OPTIONS} {COMBOBOX_MARK_SCRIPT}"),
    )
    .await?;
    let already_open = takes_text
        && eval::<bool, C>(
            control,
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
            control
                .type_text(&value.replace(['\r', '\n'], " "), true)
                .await?;
        }
    } else {
        control.click().await?;
    }
    let roleless = format!("{COMBOBOX_ROLELESS} rolelessOptions({already_open});");
    let find = format!(
        "const wanted={wanted}; {COMBOBOX_OPTIONS} {roleless} {COMBOBOX_PICK} {COMBOBOX_OPTION_FOUND}"
    );
    let started = Instant::now();
    let option = loop {
        let found: ComboboxOption = eval(control, &find).await?;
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
            offered_options(control).await?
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
        "const chosen={}; const displayLabel={}; {COMBOBOX_OPTIONS} {roleless} {} {COMBOBOX_CHOICE_STATE}",
        option_json(&text)?,
        option_json(option.label.as_deref().unwrap_or_default())?,
        crate::form_snapshot::SHOWN_VALUE_FUNCTION
    );
    let before = if takes_text {
        eval::<serde_json::Value, C>(
            control,
            &format!("{readback} return {{own, shown, selected}};"),
        )
        .await?
    } else {
        serde_json::Value::Null
    };
    press_option(control, option.x.zip(option.y), &wanted, &roleless).await?;
    // Older text suggestions without a selection state signal selection
    // by dismissing the results while retaining the chosen text.
    let allow_dismissal = !already_open && !option.tracks_selection;
    let shows = format!(
        "{readback} const before={before}; const allowDismissal={allow_dismissal}; {COMBOBOX_SHOWS_SCRIPT}"
    );
    let deadline = Instant::now() + COMBOBOX_OPTION_WAIT;
    loop {
        let shown: ComboboxShown = eval(control, &shows).await?;
        if shown.chosen {
            if !takes_text {
                close_menu(control).await?;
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
pub async fn select_options<C: ComboboxControl + ?Sized>(
    control: &C,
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
        let mut state: ComboboxItems = eval(control, &read).await?;
        if state.items.is_empty() {
            if opens > values.len() + 1 {
                return Err(target_error(
                    ErrorCode::TargetNotFound,
                    "the menu shows no items",
                ));
            }
            control.click().await?;
            opens += 1;
            let deadline = Instant::now() + COMBOBOX_OPTION_WAIT;
            while state.items.is_empty() && Instant::now() < deadline {
                tokio::time::sleep(COMBOBOX_POLL).await;
                state = eval(control, &read).await?;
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
            close_menu(control).await?;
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
        press_option(control, state.x.zip(state.y), &option_json(&next)?, "").await?;
        // The next read waits for the press to land, so an item is never
        // pressed twice.
        let deadline = Instant::now() + COMBOBOX_OPTION_WAIT;
        loop {
            tokio::time::sleep(COMBOBOX_POLL).await;
            let after: ComboboxItems = eval(control, &read).await?;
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
async fn press_option<C: ComboboxControl + ?Sized>(
    control: &C,
    point: Option<(f64, f64)>,
    wanted: &str,
    roleless: &str,
) -> Result<(), CommandError> {
    let settled = if point.is_some() && control.top_level() {
        settled_option_point(control, wanted, roleless).await?
    } else {
        None
    };
    match settled {
        Some((x, y)) => control.click_point(x, y).await?,
        None => {
            let press = format!(
                "const wanted={wanted}; {COMBOBOX_OPTIONS} {roleless} {COMBOBOX_PICK} {COMBOBOX_OPTION_PRESS}"
            );
            if !eval::<bool, C>(control, &press).await? {
                return Err(ambiguous_roleless_option());
            }
        }
    }
    Ok(())
}

/// The option's center once two reads agree and the point hits the option.
async fn settled_option_point<C: ComboboxControl + ?Sized>(
    control: &C,
    wanted: &str,
    roleless: &str,
) -> Result<Option<(f64, f64)>, CommandError> {
    let read = format!(
        "const wanted={wanted}; {COMBOBOX_OPTIONS} {roleless} {COMBOBOX_PICK} {COMBOBOX_OPTION_POINT}"
    );
    let mut last = None;
    for _ in 0..COMBOBOX_SETTLE_READS {
        let point: Option<ComboboxPoint> = eval(control, &read).await?;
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
async fn offered_options<C: ComboboxControl + ?Sized>(
    control: &C,
) -> Result<Vec<String>, CommandError> {
    control.clear_editable().await?;
    let read = format!(
        "{COMBOBOX_OPTIONS} {COMBOBOX_ROLELESS} rolelessOptions(false); {COMBOBOX_OFFERED}"
    );
    let deadline = Instant::now() + COMBOBOX_OPTION_WAIT / 2;
    loop {
        let offered: Vec<String> = eval(control, &read).await?;
        if !offered.is_empty() || Instant::now() >= deadline {
            return Ok(offered);
        }
        tokio::time::sleep(COMBOBOX_POLL).await;
    }
}

/// Closes the menu a menu button left open after a choice.
async fn close_menu<C: ComboboxControl + ?Sized>(control: &C) -> Result<(), CommandError> {
    if eval::<bool, C>(control, COMBOBOX_MENU_OPEN_SCRIPT).await? {
        control.click().await?;
    }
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
    label: Option<String>,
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
    const calendar = ['dialog', 'grid'].includes(el.getAttribute('aria-haspopup'));
    const dateOption = o => o.getAttribute('data-date') || o.getAttribute('datetime') || o.getAttribute('aria-label') || o.textContent;
    const optionText = o => norm(calendar ? dateOption(o) : o.textContent);
    const listed = roots.flatMap(r => [...r.querySelectorAll(calendar
        ? '[role="grid"] button[data-date],[role="grid"] button[aria-label],[role="grid"] [role="gridcell"][data-date],[role="grid"] time[datetime]'
        :
        '[role="option"],[role="menuitemradio"],[role="menuitemcheckbox"],[role="menuitem"]'
    )]);
    let options = listed.filter(o => visible(o) && !o.matches(':disabled, [aria-disabled="true"]'));
    let inferredOptions = false;
"#;

/// After [`COMBOBOX_OPTIONS`], detects roleless rows. Only a popup associated
/// with the field can supply rows that were visible before the operation.
/// Visible live containers can hold options alongside announcement nodes.
const COMBOBOX_ROLELESS: &str = r#"
    const rolelessOptions = includeExisting => {
        if (options.length || calendar) return;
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
    const names = o => calendar ? [optionText(o), norm(o.getAttribute('aria-label'))].filter(Boolean) : [optionText(o)];
    const exact = options.filter(o => names(o).includes(norm(wanted)));
    const matches = exact.length ? exact : options.filter(o => names(o).some(name => key(name) === key(wanted)));
    const ambiguous = (inferredOptions || calendar) && matches.length > 1;
    const match = ambiguous ? null : matches[0];
"#;

/// After [`COMBOBOX_PICK`]: the matching option's text and viewport center,
/// or the texts of the options shown.
const COMBOBOX_OPTION_FOUND: &str = r#"
    if (ambiguous) return {ambiguous};
    if (!match) {
        const busy = n => n.getAttribute?.('aria-busy') === 'true';
        const loading = busy(el) || roots.some(busy) || roots.some(root =>
            [...root.querySelectorAll('[role="status"],[aria-busy="true"]')].some(o =>
                visible(o) && (busy(o) || /^(loading|searching|please wait)\b/i.test(norm(o.textContent))))) ||
            options.some(o => /^(loading|searching|please wait)\b/i.test(norm(o.textContent)));
        return {shown: options.slice(0, 10).map(o => norm(o.textContent).slice(0, 80)), loading};
    }
    match.scrollIntoView({block: 'nearest'});
    const r = match.getBoundingClientRect();
    return {
        text: optionText(match), label: calendar ? norm(match.getAttribute('aria-label')) : null,
        x: r.left + r.width / 2, y: r.top + r.height / 2,
        tracks_selection: match.hasAttribute('aria-checked') || (match.hasAttribute('aria-selected') &&
            match.closest('[role="listbox"]')?.getAttribute('aria-multiselectable') === 'true')
    };
"#;

/// After [`COMBOBOX_PICK`]: the matching option's viewport center and whether
/// that point hits the option.
const COMBOBOX_OPTION_POINT: &str = "if(ambiguous) return null; if(!match) return {x:0,y:0,hit:false}; const r=match.getBoundingClientRect(); const x=r.left+r.width/2; const y=r.top+r.height/2; const at=doc.elementFromPoint(x,y); return {x,y,hit:Boolean(at&&(at===match||match.contains(at)))};";

/// Function body with `el` bound: its text, a listbox or menu reading one
/// option per line so adjacent options never run together.
pub(crate) const LISTED_TEXT_SCRIPT: &str = "const items=el.matches('[role=\"listbox\"],[role=\"menu\"]')?[...el.querySelectorAll('[role=\"option\"],[role=\"menuitem\"],[role=\"menuitemradio\"],[role=\"menuitemcheckbox\"]')]:[]; return items.length?items.map(o=>String(o.innerText||o.textContent||'').replace(/\\s+/g,' ').trim()).filter(Boolean).join('\\n'):(el.innerText||'');";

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
    const readsChoice = o => key(optionText(o)) === label;
    // In a single-select popup aria-selected can follow the highlighted row.
    const selected = listed.some(o => readsChoice(o) &&
        (o.getAttribute('aria-checked') === 'true' || (o.getAttribute('aria-selected') === 'true' &&
            (calendar || o.closest('[role="listbox"]')?.getAttribute('aria-multiselectable') === 'true'))));
    const shownText = shownValue(el);
    const shown = key(shownText);
"#;

/// A text field must show evidence beyond the query typed before the press.
/// A button may display the choice in its own text or adjacent visible text.
const COMBOBOX_SHOWS_SCRIPT: &str = r#"
    const value = key(own);
    if (calendar && key(el.getAttribute('data-date') || el.getAttribute('value')) === label) return {chosen:true,value:label};
    if (calendar && displayLabel && [value, shown].includes(key(displayLabel))) return {chosen:true,value:label};
    if (selected && (!before || !before.selected)) return {chosen: true, value: label};
    if (value === label && (!before || own !== before.own ||
        (allowDismissal && !options.some(readsChoice)))) return {chosen: true, value};
    const words = s => s.split(' ').filter(Boolean);
    const compact = s => s.replace(/\s/g, '');
    const showsLabel = shown && (shown === label || (!value &&
        (words(shown).every(w => words(label).includes(w)) || compact(label).includes(compact(shown)))));
    // An unchanged display confirms a choice only when it names the full option.
    if (showsLabel && (!before || shown !== before.shown || shown === label)) return {chosen: true, value: shown};
    const display = norm(own) || shownText;
    if (before) return {chosen: false, value: display};

    let node = el.parentElement;
    for (let hop = 0; node && hop < 3; hop++, node = node.parentElement) {
        if (node.querySelector('[role="option"],[role="menuitemradio"],[role="menuitemcheckbox"],[role="menuitem"]')) break;
        const text = key(node.innerText);
        if (text.length <= label.length + 200 && text.includes(label)) return {chosen: true, value: text};
    }
    return {chosen: false, value: display};
"#;
