//! Browser-independent wait semantics. Adapters supply bounded observations;
//! this module owns matching, the continuous quiet window, and wait evidence.

use async_trait::async_trait;
use std::time::{Duration, Instant};
use types::{
    CommandError, ErrorCode, ErrorLayer, Evidence, TargetSpec, TextMatch, WaitCondition,
    WaitForCommand, WaitUntil,
};

pub use dom_engine::ELEMENT_VISIBILITY_SCRIPT;

/// An unresolved element satisfies Detached and Hidden. Every other state stays unsatisfied.
pub fn unresolved_element_satisfies(state: types::ElementState) -> bool {
    matches!(
        state,
        types::ElementState::Detached | types::ElementState::Hidden
    )
}

fn visibility_holds(hidden: bool) -> String {
    if hidden {
        format!("!el||!el.isConnected||!(()=>{{{ELEMENT_VISIBILITY_SCRIPT}}})()")
    } else {
        format!("Boolean(el)&&el.isConnected&&(()=>{{{ELEMENT_VISIBILITY_SCRIPT}}})()")
    }
}

/// Boolean expression over a bound `el` (a node the adapter already holds).
pub fn bound_element_state(state: types::ElementState) -> String {
    match state {
        types::ElementState::Attached => "el.isConnected".to_owned(),
        types::ElementState::Visible => visibility_holds(false),
        types::ElementState::Detached => "!el.isConnected".to_owned(),
        types::ElementState::Enabled => {
            "el.isConnected&&!el.matches(':disabled,[aria-disabled=\"true\"]')".to_owned()
        }
        types::ElementState::Disabled => {
            "el.isConnected&&el.matches(':disabled,[aria-disabled=\"true\"]')".to_owned()
        }
        types::ElementState::Hidden => visibility_holds(true),
    }
}

/// Boolean expression for a selector query that yields the element or null.
/// `query` is the call that resolves the element, already including its argument.
pub fn queried_element_state(state: types::ElementState, query: &str) -> String {
    match state {
        types::ElementState::Attached => format!("Boolean({query})"),
        types::ElementState::Visible | types::ElementState::Hidden => {
            let predicate = visibility_holds(matches!(state, types::ElementState::Hidden));
            format!("(()=>{{const el={query};return {predicate};}})()")
        }
        types::ElementState::Detached => format!("!{query}"),
        types::ElementState::Enabled => {
            format!("(()=>{{const el={query};return Boolean(el)&&el.isConnected&&!el.matches(':disabled,[aria-disabled=\"true\"]');}})()")
        }
        types::ElementState::Disabled => {
            format!("Boolean({query}?.matches(':disabled,[aria-disabled=\"true\"]'))")
        }
    }
}

pub fn bound_text_read(is_value: bool) -> &'static str {
    if is_value {
        "el.isContentEditable?(el.innerText||''):(el.value??'')"
    } else {
        "el.innerText??''"
    }
}

/// A missing element is null, distinct from a present empty control.
pub fn text_read_expression(query: &str, is_value: bool) -> String {
    let read = bound_text_read(is_value);
    format!("(()=>{{const el={query};return el?({read}):null;}})()")
}

/// A transport observation, before condition matching or evidence truncation.
pub enum WaitObservation {
    Pending,
    Element(bool),
    Text(Vec<String>),
    Url(String),
    Document(String),
    Network {
        in_flight: usize,
        excluded_classes: Vec<String>,
    },
}

#[async_trait]
pub trait WaitObserver: Send + Sync {
    async fn observe(&self, condition: &WaitCondition) -> Result<WaitObservation, CommandError>;
}

/// An element read. `Missing` is unresolved; the module decides which states that satisfies.
pub enum ElementProbe {
    Satisfied(bool),
    Missing,
}

/// A text or value read. `Missing` stays pending. An empty `Values` list was read.
pub enum TextProbe {
    Values(Vec<String>),
    Missing,
}

pub fn element_observation(state: types::ElementState, probe: ElementProbe) -> WaitObservation {
    WaitObservation::Element(match probe {
        ElementProbe::Satisfied(satisfied) => satisfied,
        ElementProbe::Missing => unresolved_element_satisfies(state),
    })
}

pub fn text_observation(probe: TextProbe) -> WaitObservation {
    match probe {
        TextProbe::Values(values) => WaitObservation::Text(values),
        TextProbe::Missing => WaitObservation::Pending,
    }
}

/// DOM reads an engine can perform. Condition matching stays in [`observe_condition`].
#[async_trait]
pub trait WaitDom: Send + Sync {
    async fn element(
        &self,
        target: &TargetSpec,
        state: types::ElementState,
    ) -> Result<ElementProbe, CommandError>;
    async fn text(&self, target: &TargetSpec, is_value: bool) -> Result<TextProbe, CommandError>;
    async fn url(&self) -> Result<String, CommandError>;
    async fn document_ready(&self) -> Result<String, CommandError>;
    async fn network(
        &self,
        filters: &crate::NetworkQuietFilters<'_>,
    ) -> Result<(usize, Vec<String>), CommandError>;
}

pub async fn observe_condition(
    dom: &(impl WaitDom + ?Sized),
    condition: &WaitCondition,
) -> Result<WaitObservation, CommandError> {
    match condition {
        WaitCondition::Element { target, state } => Ok(element_observation(
            *state,
            dom.element(target, *state).await?,
        )),
        WaitCondition::Text { target, .. } | WaitCondition::Value { target, .. } => {
            let is_value = matches!(condition, WaitCondition::Value { .. });
            Ok(text_observation(dom.text(target, is_value).await?))
        }
        WaitCondition::Url { .. } => Ok(WaitObservation::Url(dom.url().await?)),
        WaitCondition::Document { .. } => {
            Ok(WaitObservation::Document(dom.document_ready().await?))
        }
        WaitCondition::NetworkQuiet {
            ignore_url_substrings,
            ignore_resource_types,
            ignore_long_lived,
            ..
        } => {
            let filters = crate::NetworkQuietFilters {
                ignore_url_substrings,
                ignore_resource_types,
                ignore_long_lived: *ignore_long_lived,
            };
            let (in_flight, excluded_classes) = dom.network(&filters).await?;
            Ok(WaitObservation::Network {
                in_flight,
                excluded_classes,
            })
        }
        WaitCondition::Delay { .. } | WaitCondition::All { .. } => Err(error(
            ErrorCode::InvalidRequest,
            "an all condition is observed one listed condition at a time",
        )),
    }
}

fn error(code: ErrorCode, message: impl Into<String>) -> CommandError {
    CommandError {
        code,
        message: message.into(),
        layer: ErrorLayer::Driver,
        retryable: false,
    }
}

pub fn bound_observed(value: &str) -> String {
    match value.char_indices().nth(types::MAX_WAIT_OBSERVED_CHARS) {
        Some((index, _)) => value[..index].to_owned(),
        None => value.to_owned(),
    }
}

pub fn text_matches(matcher: &TextMatch, value: &str) -> Result<bool, CommandError> {
    match matcher {
        TextMatch::Exact(expected) => Ok(value == expected),
        TextMatch::Contains(expected) => Ok(value.contains(expected)),
        TextMatch::Regex(pattern) => {
            if pattern.len() > 256 {
                return Err(error(
                    ErrorCode::InvalidRequest,
                    "wait regular expression exceeds configured limit",
                ));
            }
            regex::Regex::new(pattern)
                .map(|regex| regex.is_match(value))
                .map_err(|cause| error(ErrorCode::InvalidRequest, cause.to_string()))
        }
    }
}

pub fn is_page_scoped_text_target(target: &TargetSpec) -> bool {
    let field = |value: &Option<String>| value.as_deref().is_some_and(|v| !v.trim().is_empty());
    if field(&target.test_id)
        || field(&target.accessible_name)
        || field(&target.label)
        || target.text.is_some()
        || !target.attributes.is_empty()
        || !target.shadow_path.is_empty()
        || target.ordinal.is_some()
    {
        return false;
    }
    // A frame path scopes the document being read; it does not make body text
    // into an individual control. Both adapters must descend it before reading.
    let role = target
        .role
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty());
    let css = target
        .css
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty());
    let page_role = |role: &str| {
        [
            "RootWebArea",
            "document",
            "main",
            "body",
            "application",
            "generic",
        ]
        .iter()
        .any(|v| role.eq_ignore_ascii_case(v))
    };
    let page_css = |css: &str| {
        ["body", "html", ":root"]
            .iter()
            .any(|v| css.eq_ignore_ascii_case(v))
    };
    match (role, css) {
        (Some(role), None) => page_role(role),
        (None, Some(css)) => page_css(css),
        (Some(role), Some(css)) => page_role(role) && page_css(css),
        (None, None) => false,
    }
}

pub fn is_static_text_target(target: &TargetSpec) -> bool {
    target
        .role
        .as_deref()
        .is_some_and(|role| role.eq_ignore_ascii_case("StaticText"))
        && target.css.is_none()
        && target.test_id.is_none()
        && target.label.is_none()
        && target.text.is_none()
        && target.attributes.is_empty()
        && target.shadow_path.is_empty()
        && target.snapshot_ref.is_none()
}

pub fn static_text_values(values: Vec<String>, target: &TargetSpec) -> TextProbe {
    let values = values.into_iter().filter(|value| {
        target
            .accessible_name
            .as_ref()
            .is_none_or(|name| value.trim().eq_ignore_ascii_case(name.trim()))
    });
    TextProbe::Values(match target.ordinal {
        Some(ordinal) => values.skip(ordinal).take(1).collect(),
        None => values.collect(),
    })
}

pub const VISIBLE_TEXT_NODES: &str = r#"(() => {
    const values = [];
    const walker = document.createTreeWalker(document.body || document.documentElement, NodeFilter.SHOW_TEXT);
    const range = document.createRange();
    for (let node; (node = walker.nextNode());) {
        const text = node.data.trim().replace(/\s+/g, ' ');
        const parent = node.parentElement;
        if (!text || !parent || parent.closest('[aria-hidden="true"], [inert]') ||
            getComputedStyle(parent).visibility !== 'visible') continue;
        range.selectNodeContents(node);
        if ([...range.getClientRects()].some(rect => rect.width && rect.height)) values.push(text);
    }
    return JSON.stringify(values);
})()"#;

struct Match {
    satisfied: bool,
    observed: Option<String>,
    excluded_classes: Vec<String>,
}

fn match_observation(
    condition: &WaitCondition,
    observation: WaitObservation,
    window: &mut crate::policy::QuietWindow,
) -> Result<Match, CommandError> {
    let mut result = Match {
        satisfied: false,
        observed: None,
        excluded_classes: Vec::new(),
    };
    match (condition, observation) {
        (_, WaitObservation::Pending) => {}
        (WaitCondition::Element { .. }, WaitObservation::Element(satisfied)) => {
            result.satisfied = satisfied
        }
        (
            WaitCondition::Text { matcher, .. } | WaitCondition::Value { matcher, .. },
            WaitObservation::Text(values),
        ) => {
            for value in values {
                result.satisfied = text_matches(matcher, &value)?;
                result.observed = Some(value);
                if result.satisfied {
                    break;
                }
            }
        }
        (WaitCondition::Url { matcher }, WaitObservation::Url(value)) => {
            result.satisfied = text_matches(matcher, &value)?;
            result.observed = Some(value);
        }
        (WaitCondition::Document { ready }, WaitObservation::Document(value)) => {
            result.satisfied = match ready {
                WaitUntil::Commit => true,
                WaitUntil::DomContentLoaded | WaitUntil::Interactive => {
                    value == "interactive" || value == "complete"
                }
                WaitUntil::NetworkIdle => value == "complete",
            };
            result.observed = Some(value);
        }
        (
            WaitCondition::NetworkQuiet {
                idle_ms,
                max_in_flight,
                ..
            },
            WaitObservation::Network {
                in_flight,
                excluded_classes,
            },
        ) => {
            result.satisfied = window.observe(
                Instant::now(),
                in_flight,
                *max_in_flight,
                Duration::from_millis(*idle_ms),
            );
            result.excluded_classes = excluded_classes;
        }
        _ => {
            return Err(error(
                ErrorCode::BrowserCommandFailed,
                "wait adapter returned an observation for another condition",
            ))
        }
    }
    Ok(result)
}

/// The conditions a wait polls: the condition itself, or the list of an `all`.
fn leaf_conditions(condition: &WaitCondition) -> Result<&[WaitCondition], CommandError> {
    let WaitCondition::All { conditions } = condition else {
        return Ok(std::slice::from_ref(condition));
    };
    if conditions.is_empty() || conditions.len() > types::MAX_WAIT_CONDITIONS {
        return Err(error(
            ErrorCode::InvalidRequest,
            format!(
                "an all condition lists 1 to {} conditions",
                types::MAX_WAIT_CONDITIONS
            ),
        ));
    }
    if conditions
        .iter()
        .any(|condition| matches!(condition, WaitCondition::All { .. }))
    {
        return Err(error(
            ErrorCode::InvalidRequest,
            "an all condition cannot contain another all condition",
        ));
    }
    Ok(conditions)
}

pub fn condition_kind(condition: &WaitCondition) -> &'static str {
    match condition {
        WaitCondition::Delay { .. } => "delay",
        WaitCondition::Element { .. } => "element",
        WaitCondition::Text { .. } => "text",
        WaitCondition::Value { .. } => "value",
        WaitCondition::Url { .. } => "url",
        WaitCondition::Document { .. } => "document",
        WaitCondition::NetworkQuiet { .. } => "networkQuiet",
        WaitCondition::All { .. } => "all",
    }
}

/// Poll until success or the deadline. The final observation is performed at
/// the deadline, including page text; evidence counts every actual poll.
pub async fn poll_until(
    command: &WaitForCommand,
    observer: &(impl WaitObserver + ?Sized),
) -> Result<Vec<Evidence>, CommandError> {
    if command.timeout_ms == 0 {
        return Err(error(
            ErrorCode::InvalidRequest,
            "wait timeout must be positive",
        ));
    }
    let leaves = leaf_conditions(&command.condition)?;
    if let WaitCondition::Delay { duration_ms } = command.condition {
        if duration_ms == 0 || duration_ms > command.timeout_ms {
            return Err(error(
                ErrorCode::InvalidRequest,
                "wait duration must be positive and within its timeout",
            ));
        }
        let started = Instant::now();
        tokio::time::sleep(Duration::from_millis(duration_ms)).await;
        return Ok(vec![Evidence::Wait {
            condition: command.condition.clone(),
            elapsed_ms: started.elapsed().as_millis() as u64,
            observations: 0,
            excluded_classes: Vec::new(),
            observed: None,
        }]);
    }
    for leaf in leaves {
        if let WaitCondition::Text { matcher, .. }
        | WaitCondition::Value { matcher, .. }
        | WaitCondition::Url { matcher } = leaf
        {
            text_matches(matcher, "")?;
        }
    }
    let started = Instant::now();
    let deadline = started
        .checked_add(Duration::from_millis(command.timeout_ms))
        .ok_or_else(|| {
            error(
                ErrorCode::InvalidRequest,
                "wait timeout exceeds the clock range",
            )
        })?;
    let mut windows: Vec<_> = leaves
        .iter()
        .map(|_| crate::policy::QuietWindow::default())
        .collect();
    let mut observations = 0;
    // A timeout names the value the last poll read, so the caller sees the
    // state the page reached; an `all` wait names each condition still unmet.
    let mut last_observed: Vec<Option<String>> = vec![None; leaves.len()];
    let mut met = vec![false; leaves.len()];
    let timed_out = |last_observed: &[Option<String>], met: &[bool]| {
        let mut message = format!(
            "wait condition was not satisfied within {}ms",
            command.timeout_ms
        );
        if !matches!(command.condition, WaitCondition::All { .. }) {
            if let Some(value) = &last_observed[0] {
                message.push_str(&format!("; last observed: {:?}", bound_observed(value)));
            }
        } else {
            let unmet: Vec<String> = leaves
                .iter()
                .enumerate()
                .filter(|(index, _)| !met[*index])
                .map(|(index, leaf)| match &last_observed[index] {
                    Some(value) => format!(
                        "{} {} (last observed {:?})",
                        index + 1,
                        condition_kind(leaf),
                        bound_observed(value)
                    ),
                    None => format!("{} {}", index + 1, condition_kind(leaf)),
                })
                .collect();
            message.push_str(&format!("; unmet: {}", unmet.join(", ")));
        }
        error(ErrorCode::WaitConditionTimedOut, message)
    };
    loop {
        observations += 1;
        let mut excluded_classes = Vec::new();
        let mut observed_now = None;
        for (index, leaf) in leaves.iter().enumerate() {
            let observation = tokio::time::timeout(
                deadline.saturating_duration_since(Instant::now()),
                observer.observe(leaf),
            )
            .await
            .map_err(|_| timed_out(&last_observed, &met))??;
            let poll = match_observation(leaf, observation, &mut windows[index])?;
            if poll.observed.is_some() {
                last_observed[index].clone_from(&poll.observed);
            }
            met[index] = poll.satisfied;
            excluded_classes.extend(poll.excluded_classes);
            observed_now = poll.observed;
        }
        if met.iter().all(|holds| *holds) {
            let observed = (leaves.len() == 1)
                .then_some(observed_now)
                .flatten()
                .map(|value| bound_observed(&value));
            return Ok(vec![Evidence::Wait {
                condition: command.condition.clone(),
                elapsed_ms: started.elapsed().as_millis() as u64,
                observations,
                excluded_classes,
                observed,
            }]);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(timed_out(&last_observed, &met));
        }
        tokio::time::sleep(remaining.min(Duration::from_millis(25))).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    struct SlowObserver;
    #[async_trait]
    impl WaitObserver for SlowObserver {
        async fn observe(&self, _: &WaitCondition) -> Result<WaitObservation, CommandError> {
            tokio::time::sleep(Duration::from_millis(100)).await;
            Ok(WaitObservation::Element(true))
        }
    }
    #[tokio::test]
    async fn slow_observation_cannot_succeed_after_the_wait_deadline() {
        let command = WaitForCommand {
            condition: WaitCondition::Element {
                target: Box::default(),
                state: types::ElementState::Attached,
            },
            timeout_ms: 10,
        };
        assert_eq!(
            poll_until(&command, &SlowObserver).await.unwrap_err().code,
            ErrorCode::WaitConditionTimedOut
        );
    }
    struct PageObserver;
    #[async_trait]
    impl WaitObserver for PageObserver {
        async fn observe(
            &self,
            condition: &WaitCondition,
        ) -> Result<WaitObservation, CommandError> {
            Ok(match condition {
                WaitCondition::Url { .. } => WaitObservation::Url("https://app.test/saved".into()),
                _ => WaitObservation::Text(vec!["Status: Active".into()]),
            })
        }
    }
    #[tokio::test]
    async fn all_holds_only_when_every_condition_holds_in_one_poll() {
        let url = WaitCondition::Url {
            matcher: TextMatch::Contains("/saved".into()),
        };
        let text = |value: &str| WaitCondition::Text {
            target: Box::default(),
            matcher: TextMatch::Exact(value.into()),
        };
        let met = WaitForCommand {
            condition: WaitCondition::All {
                conditions: vec![url.clone(), text("Status: Active")],
            },
            timeout_ms: 200,
        };
        let evidence = poll_until(&met, &PageObserver).await.unwrap();
        assert!(matches!(
            &evidence[0],
            Evidence::Wait {
                observations: 1,
                ..
            }
        ));
        let unmet = WaitForCommand {
            condition: WaitCondition::All {
                conditions: vec![url, text("Status: Archived")],
            },
            timeout_ms: 60,
        };
        let failure = poll_until(&unmet, &PageObserver).await.unwrap_err();
        assert_eq!(failure.code, ErrorCode::WaitConditionTimedOut);
        assert!(
            failure
                .message
                .ends_with(r#"unmet: 2 text (last observed "Status: Active")"#),
            "{}",
            failure.message
        );
        for conditions in [vec![], vec![met.condition.clone()]] {
            let invalid = WaitForCommand {
                condition: WaitCondition::All { conditions },
                timeout_ms: 60,
            };
            assert_eq!(
                poll_until(&invalid, &PageObserver).await.unwrap_err().code,
                ErrorCode::InvalidRequest
            );
        }
    }
    #[test]
    fn all_six_conditions_use_one_matching_contract() {
        let mut window = crate::policy::QuietWindow::default();
        let target = Box::default();
        let cases = [
            (
                WaitCondition::Element {
                    target,
                    state: types::ElementState::Visible,
                },
                WaitObservation::Element(true),
            ),
            (
                WaitCondition::Text {
                    target: Box::default(),
                    matcher: TextMatch::Contains("ready".into()),
                },
                WaitObservation::Text(vec!["wrong".into(), "ready now".into()]),
            ),
            (
                WaitCondition::Value {
                    target: Box::default(),
                    matcher: TextMatch::Exact("漢字".into()),
                },
                WaitObservation::Text(vec!["漢字".into()]),
            ),
            (
                WaitCondition::Url {
                    matcher: TextMatch::Regex("/done$".into()),
                },
                WaitObservation::Url("https://example.test/done".into()),
            ),
            (
                WaitCondition::Document {
                    ready: WaitUntil::Interactive,
                },
                WaitObservation::Document("complete".into()),
            ),
            (
                WaitCondition::NetworkQuiet {
                    idle_ms: 0,
                    max_in_flight: 0,
                    ignore_url_substrings: vec![],
                    ignore_resource_types: vec![],
                    ignore_long_lived: false,
                },
                WaitObservation::Network {
                    in_flight: 0,
                    excluded_classes: vec!["websocket".into()],
                },
            ),
        ];
        for (condition, observation) in cases {
            assert!(
                match_observation(&condition, observation, &mut window)
                    .unwrap()
                    .satisfied
            );
        }
        assert_eq!(
            text_matches(&TextMatch::Regex("[".into()), "")
                .unwrap_err()
                .code,
            ErrorCode::InvalidRequest
        );
        assert_eq!(
            text_matches(&TextMatch::Regex("x".repeat(257)), "")
                .unwrap_err()
                .code,
            ErrorCode::InvalidRequest
        );
        assert_eq!(
            bound_observed(&"漢".repeat(types::MAX_WAIT_OBSERVED_CHARS + 1))
                .chars()
                .count(),
            types::MAX_WAIT_OBSERVED_CHARS
        );
    }

    #[test]
    fn missing_reads_map_once() {
        assert!(matches!(
            element_observation(types::ElementState::Hidden, ElementProbe::Missing),
            WaitObservation::Element(true)
        ));
        assert!(matches!(
            element_observation(types::ElementState::Visible, ElementProbe::Missing),
            WaitObservation::Element(false)
        ));
        assert!(matches!(
            element_observation(types::ElementState::Attached, ElementProbe::Satisfied(true)),
            WaitObservation::Element(true)
        ));
        assert!(matches!(
            text_observation(TextProbe::Missing),
            WaitObservation::Pending
        ));
        assert!(matches!(
            text_observation(TextProbe::Values(vec![])),
            WaitObservation::Text(values) if values.is_empty()
        ));
    }

    #[test]
    fn unresolved_elements_satisfy_only_detached_and_hidden() {
        for state in [
            types::ElementState::Attached,
            types::ElementState::Visible,
            types::ElementState::Enabled,
            types::ElementState::Disabled,
        ] {
            assert!(!unresolved_element_satisfies(state));
        }
        assert!(unresolved_element_satisfies(types::ElementState::Detached));
        assert!(unresolved_element_satisfies(types::ElementState::Hidden));
    }

    #[test]
    fn element_state_expressions_share_one_visibility_body() {
        let visible = bound_element_state(types::ElementState::Visible);
        let hidden = bound_element_state(types::ElementState::Hidden);
        assert!(visible.contains(ELEMENT_VISIBILITY_SCRIPT));
        assert!(hidden.contains(ELEMENT_VISIBILITY_SCRIPT));
        assert!(visible.starts_with("Boolean(el)&&el.isConnected&&"));
        assert!(hidden.starts_with("!el||!el.isConnected||"));
        let query = "query(selector)";
        assert_eq!(
            queried_element_state(types::ElementState::Attached, query),
            "Boolean(query(selector))"
        );
        assert_eq!(
            queried_element_state(types::ElementState::Detached, query),
            "!query(selector)"
        );
        assert!(queried_element_state(types::ElementState::Visible, query)
            .contains(&format!("const el={query};return {visible}")));
        assert_eq!(
            queried_element_state(types::ElementState::Enabled, query),
            "(()=>{const el=query(selector);return Boolean(el)&&el.isConnected&&!el.matches(':disabled,[aria-disabled=\"true\"]');})()"
        );
        assert_eq!(
            text_read_expression(query, false),
            "(()=>{const el=query(selector);return el?(el.innerText??''):null;})()"
        );
        assert_eq!(
            text_read_expression(query, true),
            "(()=>{const el=query(selector);return el?(el.isContentEditable?(el.innerText||''):(el.value??'')):null;})()"
        );
    }
}
