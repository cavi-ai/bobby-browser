//! Firefox inspect path: observation, truncation, and listed form values.
use super::*;

impl FirefoxCompanionWorker {
    pub(super) async fn inspect_page(
        &self,
        page_id: &PageId,
        command: &InspectCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        if !self.current_lease().capabilities.observe {
            return Err(capability_error("extension observation"));
        }
        let context = self.context(page_id).await?;
        self.transport
            .send(
                "script.evaluate",
                json!({
                    "expression": "Boolean(globalThis.document)",
                    "target": {"context": context, "sandbox": COMPANION_SANDBOX},
                    "awaitPromise": false,
                    "resultOwnership": "none",
                }),
            )
            .await?;
        if let Some(selector) = command.selector.as_deref() {
            let selector_json = serde_json::to_string(selector).map_err(|error| {
                driver_error(ErrorCode::InvalidRequest, error.to_string(), false)
            })?;
            let response = self
                .transport
                .send(
                    "script.evaluate",
                    json!({
                        "expression": format!("(()=>{{const node={COMPOSED_QUERY}({selector_json});return node instanceof HTMLScriptElement && node.type==='application/json' ? node.textContent : null;}})()"),
                        "target": {"context": context, "sandbox": COMPANION_SANDBOX},
                        "awaitPromise": false,
                        "resultOwnership": "none",
                    }),
                )
                .await?;
            if let Some(text) = response.pointer("/result/value").and_then(Value::as_str) {
                if text.len() > MAX_VISIBLE_TEXT_BYTES || unsafe_observation_text(text) {
                    return Err(driver_error(
                        ErrorCode::BrowserCommandFailed,
                        "inert JSON inspection failed its content safety bound",
                        false,
                    ));
                }
                return Ok(vec![
                    Evidence::Inspection {
                        selector: Some(selector.to_owned()),
                        url: String::new(),
                        title: String::new(),
                        text: text.to_owned(),
                        html: None,
                        truncated: false,
                    },
                    self.evidence(InteractionPath::EngineNative),
                ]);
            }
        }
        if let Some(target) = command
            .target
            .as_ref()
            .filter(|target| !target.frame_path.is_empty())
        {
            if command.include_html {
                return Err(driver_error(
                    ErrorCode::PolicyDenied,
                    "Firefox frame inspection cannot return unsanitized HTML",
                    false,
                ));
            }
            let (frame_context, selector) = self
                .resolve_input_target(page_id, &context, "", Some(target))
                .await?;
            let selector_json = serde_json::to_string(&selector).map_err(|error| {
                driver_error(ErrorCode::InvalidRequest, error.to_string(), false)
            })?;
            let response = self.transport.send("script.evaluate", json!({
                "expression": format!("(()=>{{const el={COMPOSED_QUERY}({selector_json});if(!el)return null;if(el instanceof HTMLInputElement||el instanceof HTMLTextAreaElement||el instanceof HTMLSelectElement)return '[redacted]';const value=String(el.innerText||el.textContent||'');const secret=/(?:authorization|authentication|bearer|token|secret|password|passwd|api[-_]?key|credential|card|cvc|cvv|otp|one[-_]?time|expiry|challenge|code)/i;const credentialShape=/(?:\\d[ -]?){{12,19}}|[a-zA-Z0-9_-]{{32,}}/;const sensitive=Array.from(el.attributes).some(attribute=>secret.test(attribute.name)||secret.test(attribute.value)||credentialShape.test(attribute.value))||credentialShape.test(value);return sensitive?'[redacted]':value.slice(0,8192);}})()"),
                "target": {"context": frame_context, "sandbox": COMPANION_SANDBOX},
                "awaitPromise": false,
                "resultOwnership": "none",
            })).await?;
            let text = response
                .pointer("/result/value")
                .and_then(Value::as_str)
                .filter(|text| text.len() <= MAX_VISIBLE_TEXT_BYTES)
                .ok_or_else(|| {
                    driver_error(
                        ErrorCode::TargetNotFound,
                        "Firefox frame inspection target was unavailable",
                        false,
                    )
                })?;
            // The browser-side probe redacts before serialization. Also
            // redact at this boundary when the requested field itself is
            // sensitive, so a malformed or older probe cannot echo it.
            let text = if is_framed_form_control_selector(&selector)
                || sensitive_frame_inspection_target(target, &selector)
                || !safe_frame_candidate_metadata(text)
            {
                "[redacted]"
            } else {
                text
            };
            return Ok(vec![
                Evidence::Inspection {
                    selector: Some(selector),
                    url: String::new(),
                    title: String::new(),
                    text: text.to_owned(),
                    html: None,
                    truncated: false,
                },
                self.evidence(InteractionPath::EngineNative),
            ]);
        }
        if let Some(target) = command
            .target
            .as_ref()
            .filter(|target| is_text_only_inspect_target(target))
        {
            let matcher = target.text.as_ref().expect("text-only inspect target");
            let mut observation = self
                .observer
                .observe(
                    &self.current_lease(),
                    page_id,
                    &InspectCommand {
                        selector: None,
                        target: None,
                        include_html: command.include_html,
                    },
                )
                .await?;
            if !command.include_html {
                observation.html = None;
            }
            self.note_redactions(&observation);
            if !bounded_text_matches(matcher, &observation.visible_text)? {
                return Err(driver_error(
                    ErrorCode::TargetNotFound,
                    "Firefox semantic target was not found",
                    false,
                ));
            }
            let (text, truncated) = worker_pool::inspect::finish_text(
                observation.visible_text,
                observation.visible_text_truncated,
            );
            return Ok(self.with_redaction_diagnostics(vec![
                Evidence::Inspection {
                    selector: None,
                    url: observation.url,
                    title: observation.title,
                    text,
                    html: observation.html,
                    truncated,
                },
                self.evidence(InteractionPath::ExtensionApi),
            ]));
        }
        let semantic_target = command
            .target
            .as_ref()
            .is_some_and(|target| target.css.is_none());
        let effective;
        let command = if semantic_target {
            let context = self.context(page_id).await?;
            let (_, selector) = self
                .resolve_input_target(page_id, &context, "", command.target.as_ref())
                .await?;
            effective = InspectCommand {
                selector: Some(selector),
                target: None,
                include_html: command.include_html,
            };
            &effective
        } else {
            command
        };
        let mut observation = self
            .observer
            .observe(&self.current_lease(), page_id, command)
            .await?;
        if !command.include_html {
            observation.html = None;
        }
        self.note_redactions(&observation);
        let scoped_control_value = (semantic_target || command.selector.is_some())
            .then(|| {
                observation
                    .controls
                    .first()
                    .and_then(|control| control.value.clone())
            })
            .flatten();
        let text = if let Some(value) = scoped_control_value {
            value
        } else if observation.visible_text.is_empty()
            && (semantic_target || command.selector.is_some())
        {
            observation
                .controls
                .first()
                .and_then(|control| control.name.clone())
                .unwrap_or_else(|| observation.visible_text.clone())
        } else {
            observation.visible_text.clone()
        };
        let (text, truncated) =
            worker_pool::inspect::finish_text(text, observation.visible_text_truncated);
        let text = if command.selector.is_none() && command.target.is_none() {
            append_firefox_form_values(text, &observation.controls)
        } else {
            text
        };
        Ok(self.with_redaction_diagnostics(vec![
            Evidence::Inspection {
                selector: command.selector.clone().or_else(|| {
                    command
                        .target
                        .as_ref()
                        .and_then(|target| target.css.clone())
                }),
                url: observation.url,
                title: observation.title,
                text,
                html: observation.html,
                truncated,
            },
            self.evidence(InteractionPath::ExtensionApi),
        ]))
    }
}

fn append_firefox_form_values(mut text: String, controls: &[ExtensionControl]) -> String {
    let mut lines = Vec::new();
    for control in controls {
        if lines.len() == 50 {
            break;
        }
        let Some(value) = control
            .value
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        else {
            continue;
        };
        if value == "[redacted]" {
            continue;
        }
        let kind = control
            .attributes
            .get("type")
            .map(|value| value.to_ascii_lowercase())
            .unwrap_or_default();
        if matches!(kind.as_str(), "password" | "hidden" | "file") {
            continue;
        }
        let name = control
            .name
            .as_deref()
            .or(control.label.as_deref())
            .unwrap_or("")
            .trim();
        if name.is_empty() || names_credential_field(name) {
            continue;
        }
        if worker_pool::secret_material::contains_secret_material(value) {
            continue;
        }
        lines.push(format!("{name}: \"{value}\""));
    }
    if lines.is_empty() {
        return text;
    }
    if !text.is_empty() {
        text.push_str(if text.ends_with('\n') { "\n" } else { "\n\n" });
    }
    text.push_str(worker_pool::inspect::form_values_heading());
    for line in lines {
        text.push('\n');
        text.push_str(&line);
    }
    text
}

/// Whether a target descriptor names a credential field (as opposed to page
/// text that merely uses the word).
pub(super) fn names_credential_field(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    [
        "authorization",
        "bearer ",
        "token",
        "secret",
        "password",
        "passwd",
        "api-key",
        "api_key",
        "credential",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

/// Page text the companion must not forward: disclosed secret material, or
/// markup that was supposed to be sanitized away. A word like "password" is
/// not a disclosure; a password FIELD's value is withheld at the control
/// level by the content script.
pub(super) fn unsafe_observation_text(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    worker_pool::secret_material::contains_secret_material(value)
        || ["<script", " onclick=", " onload="]
            .iter()
            .any(|marker| lower.contains(marker))
}

pub(super) fn safe_frame_candidate_metadata(value: &str) -> bool {
    if matches!(
        value,
        "Password"
            | "Authentication code"
            | "Card details"
            | "Card number"
            | "Expiry"
            | "CVC"
            | "3-D Secure challenge"
            | "Challenge code"
    ) {
        return true;
    }
    let lower = value.to_ascii_lowercase();
    !unsafe_observation_text(value)
        && !((lower.contains("card")
            || lower.contains("cvc")
            || lower.contains("cvv")
            || lower.contains("otp")
            || lower.contains("expiry")
            || lower.contains("code"))
            && value.chars().filter(char::is_ascii_digit).count() >= 3)
        && value
            .split(|character: char| !character.is_ascii_alphanumeric() && character != '_')
            .all(|token| token.len() < 32)
        && value.chars().filter(char::is_ascii_digit).count() < 12
}

pub(super) fn sensitive_frame_inspection_target(target: &TargetSpec, selector: &str) -> bool {
    let sensitive = |value: &str| {
        let lower = value.to_ascii_lowercase();
        inspect::names_credential_field(value)
            || [
                "authentication",
                "card",
                "cvc",
                "cvv",
                "otp",
                "expiry",
                "challenge code",
                "verification code",
                "security code",
            ]
            .iter()
            .any(|marker| lower.contains(marker))
    };
    [
        Some(selector),
        target.css.as_deref(),
        target.test_id.as_deref(),
        target.accessible_name.as_deref(),
        target.label.as_deref(),
    ]
    .into_iter()
    .flatten()
    .any(sensitive)
        || target
            .attributes
            .iter()
            .any(|(name, value)| sensitive(name) || sensitive(value))
}

pub(super) fn is_framed_form_control_selector(selector: &str) -> bool {
    let last = selector.rsplit('>').next().unwrap_or(selector).trim_start();
    ["input", "textarea", "select"].into_iter().any(|tag| {
        last.strip_prefix(tag).is_some_and(|rest| {
            rest.is_empty() || matches!(rest.as_bytes()[0], b':' | b'[' | b'.' | b'#' | b' ')
        })
    })
}

pub(super) fn nonempty_field(value: &Option<String>) -> Option<&str> {
    value
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

pub(super) fn is_text_only_inspect_target(target: &types::TargetSpec) -> bool {
    target.text.is_some()
        && nonempty_field(&target.css).is_none()
        && nonempty_field(&target.test_id).is_none()
        && nonempty_field(&target.role).is_none()
        && nonempty_field(&target.accessible_name).is_none()
        && nonempty_field(&target.label).is_none()
        && target.attributes.is_empty()
        && target.frame_path.is_empty()
        && target.shadow_path.is_empty()
}
