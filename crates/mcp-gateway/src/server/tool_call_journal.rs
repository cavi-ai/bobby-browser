//! One journal record per `tools/call` a client sends. Calls the gateway makes
//! itself, such as workflow steps, are part of the client's call.

use std::sync::OnceLock;
use std::time::Instant;

use super::*;

/// What a client's call says about itself before its response exists.
pub(super) struct ToolCallProbe {
    tool: Option<String>,
    started: Instant,
    lookup_hit: OnceLock<bool>,
    schema_pointer: OnceLock<String>,
    /// The session the call resolved to, set once its arguments are normalized.
    session: OnceLock<types::SessionId>,
}

impl ToolCallProbe {
    pub(super) fn new(params: &Value) -> Self {
        let name = params.get("name").and_then(Value::as_str);
        Self {
            tool: name.filter(|name| is_word(name)).map(str::to_owned),
            started: Instant::now(),
            lookup_hit: OnceLock::new(),
            schema_pointer: OnceLock::new(),
            session: OnceLock::new(),
        }
    }

    pub(super) fn resolved_session(&self, session: Option<&str>) {
        if let Some(session) = session.and_then(parse_id) {
            let _ = self.session.set(types::SessionId(session));
        }
    }

    pub(super) fn schema_violation(&self, violation: &crate::schema::SchemaViolation) {
        let _ = self
            .schema_pointer
            .set(generalized_pointer(violation.journal_pointer()));
    }

    pub(super) fn memory_lookup(&self, hit: bool) {
        let _ = self.lookup_hit.set(hit);
    }

    /// Status and size come from the wire response. IDs and lookups come from
    /// the dispatched outcome, which may be too large for the transport.
    pub(super) fn finish(
        self,
        connection_id: &str,
        response: &Value,
        outcome: &Value,
    ) -> workflow_journal::ToolCall {
        let result = &response["result"];
        let wire_outcome = &result["structuredContent"];
        let mut constraint = None;
        let mut pointer = None;
        let (status, reason) = match response.get("error") {
            Some(error) if error["code"] == REQUEST_CANCELLED => ("cancelled".to_owned(), None),
            Some(error) => {
                constraint = word(&error["data"]["constraint"]);
                if error["data"]["reason"] == "schemaViolation" {
                    pointer = self.schema_pointer.into_inner();
                }
                let reason = [
                    &error["data"]["reason"],
                    &error["data"]["interfaceError"]["code"],
                    &error["data"]["code"],
                ]
                .into_iter()
                .find_map(word)
                .unwrap_or_else(|| {
                    if error["code"] == METHOD_NOT_FOUND {
                        "unknownTool".to_owned()
                    } else {
                        "unspecified".to_owned()
                    }
                });
                ("rejected".to_owned(), Some(reason))
            }
            None => {
                if wire_outcome["reason"] == "schemaViolation" {
                    constraint = word(&wire_outcome["constraint"]);
                    pointer = self.schema_pointer.into_inner();
                }
                let status = word(&wire_outcome["status"]).unwrap_or_else(|| {
                    if result["isError"] == true {
                        "failed".to_owned()
                    } else {
                        "completed".to_owned()
                    }
                });
                (
                    status,
                    word(&wire_outcome["error"]["code"]).or_else(|| word(&wire_outcome["reason"])),
                )
            }
        };
        let lookup = self
            .lookup_hit
            .into_inner()
            .or_else(|| match self.tool.as_deref() {
                Some("context_ask" | "context_neighbors") => outcome["hit"].as_bool(),
                _ => None,
            });
        let command_id = match self.tool.as_deref() {
            Some("workflow_observe") => &outcome["observationOutcome"]["commandId"],
            _ => &outcome["commandId"],
        };
        workflow_journal::ToolCall {
            tool: self.tool,
            connection_id: connection_id.to_owned(),
            session_id: self
                .session
                .into_inner()
                .or_else(|| parse_id(outcome["sessionId"].as_str()?).map(types::SessionId)),
            command_id: command_id.as_str().and_then(parse_id).map(types::CommandId),
            status,
            reason,
            pointer,
            constraint,
            lookup: lookup.map(|hit| if hit { "hit" } else { "miss" }.to_owned()),
            duration_ms: u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX),
            result_bytes: crate::response_projection::serialized_bytes(
                response.get("error").unwrap_or(result),
            ),
            text_bytes: result["content"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|item| item["text"].as_str())
                .map(|text| text.len() as u64)
                .sum(),
        }
    }
}

fn parse_id(id: &str) -> Option<uuid::Uuid> {
    uuid::Uuid::parse_str(id).ok()
}

fn word(value: &Value) -> Option<String> {
    value
        .as_str()
        .filter(|word| is_word(word))
        .map(str::to_owned)
}

/// Shaped like a tool, field or code name. Page text and typed values that a
/// client puts where a name belongs mostly are not, and stay out of the record.
fn is_word(word: &str) -> bool {
    word.len() <= 64
        && word.starts_with(|first: char| first.is_ascii_alphabetic())
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

/// `/fields/3/hints` as `/fields/*/hints`, so one mistake is one finding
/// wherever in a list it happens. A key that is not a name is `?`.
fn generalized_pointer(pointer: &str) -> String {
    if pointer == "/" {
        return pointer.to_owned();
    }
    let tokens = pointer.split('/').skip(1).map(|token| {
        if token.bytes().all(|byte| byte.is_ascii_digit()) {
            "*"
        } else if is_word(token) {
            token
        } else {
            "?"
        }
    });
    tokens.fold(String::new(), |path, token| path + "/" + token)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn finish(params: Value, response: Value) -> workflow_journal::ToolCall {
        finish_probe(ToolCallProbe::new(&params), &response)
    }

    fn finish_probe(probe: ToolCallProbe, response: &Value) -> workflow_journal::ToolCall {
        probe.finish(
            "connection",
            response,
            &response["result"]["structuredContent"],
        )
    }

    #[test]
    fn a_rejection_keeps_the_reason_and_place_but_no_value() {
        let probe = ToolCallProbe::new(
            &json!({"name":"intent_complete_form","arguments":{"fields":[{"value":"hunter2"}]}}),
        );
        probe.schema_violation(&crate::schema::SchemaViolation::at(
            "/fields/12/hints",
            "required",
        ));
        let call = finish_probe(
            probe,
            &json!({"error":{"code":INVALID_PARAMS,"message":"hunter2","data":{
                "reason":"schemaViolation","pointer":"/fields/12/hints","constraint":"required"
            }}}),
        );
        assert_eq!(call.status, "rejected");
        assert_eq!(call.reason.as_deref(), Some("schemaViolation"));
        assert_eq!(call.pointer.as_deref(), Some("/fields/*/hints"));
        assert_eq!(call.constraint.as_deref(), Some("required"));
        assert!(!serde_json::to_string(&call).unwrap().contains("hunter2"));
    }

    #[test]
    fn text_where_a_name_belongs_is_not_recorded() {
        let call = finish(
            json!({"name":"Pay jane@example.com"}),
            json!({"error":{"code":METHOD_NOT_FOUND,"message":"Method not found"}}),
        );
        assert_eq!(call.tool, None);
        assert_eq!(call.reason.as_deref(), Some("unknownTool"));
        assert_eq!(generalized_pointer("/fields/jane@example.com"), "/fields/?");
        assert_eq!(generalized_pointer("/"), "/");
    }

    #[test]
    fn a_failure_names_its_code_command_and_session() {
        let (session, command) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        let call = finish(
            json!({"name":"click"}),
            json!({"result":{
                "content":[{"type":"text","text":"12345"}],
                "structuredContent":{
                    "status":"failed","sessionId":session,"commandId":command,
                    "error":{"code":"targetNotFound","message":"Secret page text"}
                },
                "isError":true
            }}),
        );
        assert_eq!(call.status, "failed");
        assert_eq!(call.reason.as_deref(), Some("targetNotFound"));
        assert_eq!(call.session_id, Some(types::SessionId(session)));
        assert_eq!(call.command_id, Some(types::CommandId(command)));
        assert_eq!(call.text_bytes, 5);
        assert!(call.result_bytes > call.text_bytes);
        assert_eq!(call.lookup, None);
        assert!(!serde_json::to_string(&call).unwrap().contains("Secret"));
    }

    #[test]
    fn memory_lookups_are_hits_or_misses() {
        let miss = json!({"result":{"structuredContent":{
            "hit":false,"answer":null,"reason":"notRemembered"
        }}});
        let call = finish(json!({"name":"context_ask"}), miss);
        assert_eq!(call.lookup.as_deref(), Some("miss"));
        assert_eq!(call.reason.as_deref(), Some("notRemembered"));

        let live = json!({"result":{"structuredContent":{"status":"completed","source":"live"}}});
        let retained =
            json!({"result":{"structuredContent":{"status":"completed","source":"retained"}}});
        let observe = json!({"name":"workflow_observe","arguments":{"goal":"Work email"}});
        let missed = ToolCallProbe::new(&observe);
        missed.memory_lookup(false);
        let found = ToolCallProbe::new(&observe);
        found.memory_lookup(true);
        assert_eq!(finish_probe(missed, &live).lookup.as_deref(), Some("miss"));
        assert_eq!(
            finish_probe(found, &retained).lookup.as_deref(),
            Some("hit")
        );
        assert_eq!(
            finish(json!({"name":"workflow_observe"}), live).lookup,
            None
        );
    }
}
