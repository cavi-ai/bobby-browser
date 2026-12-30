use super::*;

/// The shape of a tool's `structuredContent`, resolved through the same
/// `reachable_definitions` closure as the input schemas: a blanket `$defs` here would
/// undo the payload reduction the input side pays for. Every tool returns structured
/// content, hence `Value` and not `Option<Value>`.
pub(crate) fn tool_output_schema(name: &str) -> Value {
    let mut schema = match name {
        "runtime_info" => object(
            json!({
                "version":string(0, 256),
                "engineScope":{"type":"string","enum":["chromium","firefox","webKit"]},
                "capabilities":array(string(0, 64), 32),
                "active_sessions":{"type":"integer","minimum":0},
                // Sessions the previous runtime held when it stopped; they are gone.
                "lostSessions":{"type":"array","items":object(
                    json!({
                        "sessionId":{"type":"string"},
                        "pageIds":{"type":"array","items":{"type":"string"}}
                    }),
                    &["sessionId", "pageIds"],
                )},
                "queued_jobs":{"type":"integer","minimum":0},
                "uptime_ms":{"type":"integer","minimum":0},
                "credentialExpiresAt":{"type":"string","format":"date-time"},
                "visionProposeBudgetMs":{"type":"integer","minimum":0},
                // Counters and latency histograms only (never prompts,
                // values, or URLs); the full nested projection stays in the
                // wire type and the metrics snapshot file, not the catalog.
                "operationalMetrics":json!({"type":"object"}),
                // Per-provider health (status, counters, thresholds); no
                // request content. Nested fields stay in the wire type.
                "providerHealth":array(json!({"type":"object"}), 8)
            }),
            &[
                "version",
                "capabilities",
                "active_sessions",
                "queued_jobs",
                "uptime_ms",
                "credentialExpiresAt",
            ],
        ),
        // MCP types `structuredContent` as an object, so the array is wrapped
        // under `sessions`. `GET /v1/sessions` still returns a bare array.
        "session_list" => object(
            json!({"sessions":{"type":"array","items":{"$ref":"#/$defs/SessionState"}}}),
            &["sessions"],
        ),
        "session_create" => output_ref("SessionState"),
        "session_capabilities" => output_ref("SessionCapabilities"),
        "workflow_start" => workflow_start_output_schema(),
        "workflow_observe" => workflow_observe_result_schema(),
        // Actions may append the compact observation returned by
        // `workflow_observe`, including landed submits with failed verification;
        // navigate and ordinary clicks opt in.
        "intent_follow"
        | "intent_submit_and_verify"
        | "intent_complete_form"
        | "click_and_wait_for_popup"
        | "click"
        | "navigate" => object(
            {
                let mut properties = command_outcome_properties();
                merge_properties(
                    &mut properties,
                    json!({
                        "workflowId": id(),
                        "postState": workflow_observe_result_schema(),
                    }),
                );
                properties
            },
            &["status", "commandId", "workflowId"],
        ),
        "session_close" => object(
            json!({"closed":{"type":"boolean","const":true}}),
            &["closed"],
        ),
        // `PageState`'s own fields plus `navigationOutcome` (present whenever `url`
        // was given) and, only if that navigation failed for a reason other than
        // running out of time, `cleanupOutcome` and `pageClosed`. Those three are
        // declared but not required.
        //
        // Must be inlined into `page_state()`'s `properties`, not `allOf`-ed as a
        // `$ref`: JSON Schema 2020-12 `additionalProperties` is not annotation-aware
        // across `allOf`, so `PageState`'s `additionalProperties:false` would reject
        // `navigationOutcome` on every navigated open.
        "page_open" => {
            let mut schema = page_state();
            merge_properties(
                &mut schema["properties"],
                json!({
                    "navigationOutcome":object(command_outcome_properties(), &["status", "commandId"]),
                    "cleanupOutcome":object(command_outcome_properties(), &["status", "commandId"]),
                    "pageClosed":{"type":"boolean"}
                }),
            );
            schema
        }
        "checkpoint_save" => output_ref("CheckpointRecord"),
        "workflow_recover" => output_ref("RecoveryDecision"),
        "job_submit" => object(
            json!({
                "jobId": string(1, 128),
                "status": string(1, 32)
            }),
            &["jobId", "status"],
        ),
        "job_status" => object(
            json!({
                "id": string(1, 128),
                "name": string(1, MAX_STRING_BYTES),
                "status": string(1, 32)
            }),
            &["id", "name", "status"],
        ),
        "job_cancel" => object(
            json!({
                "cancelled": {"type":"boolean"},
                "jobId": string(1, 128)
            }),
            &["cancelled", "jobId"],
        ),
        "recovery_status" => object(
            json!({
                "workflowId":id(),
                "sessionId":id(),
                "summary":{"type":"object"},
                "checkpoint":{"$ref":"#/$defs/CheckpointRecord"},
                // `RecoveryReceipt` also carries a `CommandOutcome`, a
                // `SkillOutcome`, and a `SkillDecision`; kept generic here
                // for the same reason as `CheckpointRecord.recoveryReceipts`.
                "receipts":array(json!({"type":"object"}), MAX_RECOVERY_RECEIPTS),
                // Present instead of the three above when the caller asked by
                // `sessionId`. Nothing is required because the two branches
                // share no field.
                "workflows":array(id(), MAX_RECOVERABLE_WORKFLOWS)
            }),
            &[],
        ),
        "events_read" => object(
            json!({
                "events":array(
                    object(
                        json!({
                            "cursor":{"type":"integer","minimum":0},
                            "kind":string(1, 128),
                            "payload":any_value()
                        }),
                        &["cursor", "kind", "payload"],
                    ),
                    MAX_EVENT_LIMIT,
                ),
                "latestAvailable":{"type":"integer","minimum":0}
            }),
            &["events", "latestAvailable"],
        ),
        // Not `page_list` / `page_close` / `page_activate`: unlike
        // `page_open`, all three dispatch through `submit_envelope` just
        // like every primitive/intent command below, so their real output
        // is `CommandOutcome` plus `workflowId`, not a `PageState`.
        "form_snapshot" => output_ref("FormSnapshot"),
        "workflow_run" => object(
            json!({
                "status": command_outcome_properties()["status"].clone(),
                "workflow": string(1, 64),
                "pageDerived": {"type":"boolean","const":true},
                "workflowId": id(),
                "runId": string(1, 64),
                // A forEach step's result is the array of its items' results.
                "steps": array(
                    object(
                        json!({"id":string(1, 32),"tool":string(1, 64),"workflow":string(1, 64),
                               "result":{"type":["object","array"]},"reused":{"type":"boolean"}}),
                        &["result"],
                    ),
                    MAX_COLLECTION_ITEMS,
                ),
                "stoppedAt": string(1, 64),
                "stoppedItem": {"type":"integer","minimum":0},
                "truncated":{"const":true},
                "pageErrorsObserved":{"type":"boolean"},
                "detailsUri":string(1,128),
                "detailsUnavailable":{"const":true},
                "commandId": id(),
                "error": {"type":"object"},
                "evidence": {"type":"array","items":{"type":"object"}},
                "outputs": {"type":"object"},
                "links": array(
                    object(json!({"name":string(0, MAX_STRING_BYTES),"url":string(1, MAX_URL_BYTES)}), &["name", "url"]),
                    MAX_WORKFLOW_LINKS,
                ),
                "pages": {"type":"integer","minimum":0,"maximum":MAX_WORKFLOW_PAGES}
            }),
            &["status", "workflow", "workflowId", "steps", "pageDerived"],
        ),
        // Every other tool (~30) submits a command envelope through `submit_envelope`,
        // which returns the envelope's `CommandOutcome` with `workflowId` inserted at
        // the top level. Stays self-contained (no `$ref`, no `$defs`) for the reason
        // given on `command_outcome_properties`.
        _ => object(
            {
                let mut properties = command_outcome_properties();
                merge_properties(&mut properties, json!({"workflowId": id()}));
                if crate::catalog::is_page_derived(name) {
                    properties["pageDerived"] = json!({"const":true});
                }
                properties
            },
            &["status", "commandId", "workflowId"],
        ),
    };
    schema["$schema"] = json!("https://json-schema.org/draft/2020-12/schema");
    // `definitions()` keeps the full `Evidence` union for validation, but reaching it
    // from an output schema blows the connect budget. Patch a copy of the table down to
    // the tag-only projection before resolving reachability, leaving `definitions()`
    // itself untouched.
    let mut patched = definitions();
    let patched = patched.as_object_mut().expect("definitions is an object");
    patched.insert(
        "Evidence".to_owned(),
        json!({"oneOf": evidence_variant_tags()}),
    );
    let defs = reachable_definitions_from(&schema, patched);
    if defs.as_object().is_some_and(|defs| !defs.is_empty()) {
        schema["$defs"] = defs;
    }
    schema
}

/// `tools/list` outputSchema. Identical to [`tool_output_schema`] except
/// advertise-only collapses for tools whose nested `$defs` dominate the entry
/// (`form_snapshot`, `workflow_recover`, `recovery_status`, `page_open`,
/// `session_create`, `session_list`, `checkpoint_save`, `workflow_run`); wire types stay
/// unchanged. Every entry also drops the constant `$schema` URL (see
/// [`advertised_tool_schema`]).
pub(crate) fn advertised_tool_output_schema(name: &str) -> Value {
    static CACHE: OnceLock<HashMap<&'static str, Value>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| {
        crate::catalog::EVERY_TOOL
            .iter()
            .map(|&tool| (tool, build_advertised_tool_output_schema(tool)))
            .collect()
    });
    cache
        .get(name)
        .cloned()
        .unwrap_or_else(|| build_advertised_tool_output_schema(name))
}

fn build_advertised_tool_output_schema(name: &str) -> Value {
    let mut schema = advertised_output_shape(name);
    compact_advertised_schema(&mut schema);
    schema
}

fn advertised_output_shape(name: &str) -> Value {
    match name {
        "session_capabilities" => json!({"type":"object"}),
        "workflow_recover" => {
            let mut schema = output_ref("RecoveryDecision");
            let mut patched = definitions();
            let patched = patched.as_object_mut().expect("definitions is an object");
            patched.insert(
                "RecoveryDecision".to_owned(),
                json!({"oneOf": recovery_decision_tags()}),
            );
            let defs = reachable_definitions_from(&schema, patched);
            if defs.as_object().is_some_and(|defs| !defs.is_empty()) {
                schema["$defs"] = defs;
            }
            schema
        }
        "form_snapshot" => {
            let mut schema = output_ref("FormSnapshot");
            let mut patched = definitions();
            let patched = patched.as_object_mut().expect("definitions is an object");
            patched.insert("FormSnapshot".to_owned(), advertised_form_snapshot());
            let defs = reachable_definitions_from(&schema, patched);
            if defs.as_object().is_some_and(|defs| !defs.is_empty()) {
                schema["$defs"] = defs;
            }
            schema
        }
        "session_create" | "checkpoint_save" => {
            // Opaque object: SessionState / CheckpointRecord pull large nested
            // defs into tools/list; validation still uses the full schema.
            json!({"type":"object"})
        }
        "session_list" => object(
            json!({"sessions":array(json!({"type":"object"}), MAX_COLLECTION_ITEMS)}),
            &["sessions"],
        ),
        "workflow_run" => {
            json!({"type":"object","required":["status", "workflow", "workflowId", "steps"]})
        }
        "recovery_status" => {
            let mut schema = object(
                json!({
                    "workflowId":id(),
                    "sessionId":id(),
                    "summary":{"type":"object"},
                    "checkpoint":json!({"type":"object"}),
                    "receipts":array(json!({"type":"object"}), MAX_RECOVERY_RECEIPTS),
                    "workflows":array(id(), MAX_RECOVERABLE_WORKFLOWS)
                }),
                &[],
            );
            // Carries the definition `id()` points at, as `page_open` does.
            let defs = reachable_definitions(&schema);
            if defs.as_object().is_some_and(|defs| !defs.is_empty()) {
                schema["$defs"] = defs;
            }
            schema
        }
        "page_open" => {
            let mut schema = object(
                json!({
                    "id":id(),
                    "session_id":id(),
                    "url":nullable(string(0, MAX_URL_BYTES)),
                    "mode":{"type":"string","enum":["Document","Interactive","Render"]},
                    "ready_state":string(0, 256),
                    "pending_requests":{"type":"integer","minimum":0},
                    "navigationOutcome":json!({"type":"object"}),
                    "cleanupOutcome":json!({"type":"object"}),
                    "pageClosed":{"type":"boolean"}
                }),
                &[
                    "id",
                    "session_id",
                    "url",
                    "mode",
                    "ready_state",
                    "pending_requests",
                ],
            );
            // `id()` is a `$ref`, so this arm has to carry the definition it
            // points at. Returning the object bare left `#/$defs/Id` dangling.
            let defs = reachable_definitions(&schema);
            if defs.as_object().is_some_and(|defs| !defs.is_empty()) {
                schema["$defs"] = defs;
            }
            schema
        }
        // Workflow handles (this branch): the start schema is authored
        // directly, and observe carries the same FormSnapshot collapse
        // form_snapshot uses.
        "workflow_start" => advertised_workflow_start_output_schema(),
        "workflow_observe" => {
            let mut schema = tool_output_schema(name);
            let mut seed = schema.clone();
            seed.as_object_mut()
                .expect("output schemas are objects")
                .remove("$defs");
            let mut patched = definitions();
            let patched = patched.as_object_mut().expect("definitions is an object");
            patched.insert("FormSnapshot".to_owned(), advertised_form_snapshot());
            let defs = reachable_definitions_from(&seed, patched);
            if defs.as_object().is_some_and(|defs| !defs.is_empty()) {
                schema["$defs"] = defs;
            }
            // `pageDerived` is not named here (a new required property costs
            // real bytes the explore catalog does not have -- ~20 bytes of
            // headroom at diet time); opening closure instead of collapsing
            // the whole shape keeps `workflow_contract_schemas_bound_inputs_and_define_object_outputs`'s
            // pinned FormSnapshot expansion intact while still letting the
            // real result (which does carry `pageDerived`, see
            // `tool_output_schema`) validate. `false`->`true` costs one
            // fewer byte, not one more.
            schema["additionalProperties"] = json!(true);
            // The command-outcome envelope is opaque here for the same reason
            // it is on every command tool (see the fallback arm below).
            schema["properties"]["observationOutcome"] = json!({"type":["object","null"]});
            schema
        }
        "runtime_info" => {
            // Small flat object: advertising it beats the opaque collapse,
            // so a caller sees credential expiry, the vision budget, and
            // the metrics snapshot before calling anything.
            let mut schema = tool_output_schema(name);
            schema
                .as_object_mut()
                .expect("output schemas are objects")
                .remove("$defs");
            // `lostSessions` stays in `tool_output_schema` only: naming it here
            // would exceed the explore-catalog size ceiling.
            if let Some(properties) = schema["properties"].as_object_mut() {
                properties.remove("lostSessions");
            }
            schema["additionalProperties"] = json!(true);
            schema
        }
        _ => {
            // Command-outcome envelopes are identical across primitives and
            // intents. Advertising the full shape on every tool duplicates
            // ~700 bytes per catalog entry. tools/call still validates with
            // `tool_output_schema`.
            //
            // `intent_follow`, `intent_submit_and_verify`, `intent_complete_form`
            // and `click` take this collapse for `postState` too: naming the
            // property would exceed the explore-catalog size ceiling. It stays
            // fully specified in `tool_output_schema`, which `tools/call`
            // validates against; only its `tools/list` advertisement is omitted.
            json!({"type": "object"})
        }
    }
}

/// Advertise-only workflow-start result. The three branches stay closed at
/// the top level with the same required fields and failure reasons as
/// [`workflow_start_output_schema`]; `session` and `navigationOutcome` are
/// opaque here, as `session_create`'s result and every command outcome are,
/// and the page and failure fields are shared through local definitions so
/// the public catalog does not duplicate them per branch.
fn advertised_workflow_start_output_schema() -> Value {
    let id_def = definitions()["Id"].clone();
    let mut page_def = page_state();
    rewrite_local_id_refs(&mut page_def);
    let mut handle = workflow_handle();
    handle
        .as_object_mut()
        .expect("workflow handle schema is an object")
        .remove("description");

    let success = object(
        json!({
            "status":{"const":"completed"},
            "workflowHandle":handle,
            "sessionId":{"$ref":"#/$defs/I"},
            "pageId":{"$ref":"#/$defs/I"},
            "workflowId":{"$ref":"#/$defs/I"},
            "session":{"type":"object"},
            "page":{"$ref":"#/$defs/P"},
            "navigationOutcome":{"type":["object","null"]},
            "postState":{"type":"object"},
            "postStateStatus":{"type":"object"},
            "pageDerived":{"const":true}
        }),
        &[
            "status",
            "workflowHandle",
            "sessionId",
            "pageId",
            "workflowId",
            "session",
            "page",
            "navigationOutcome",
        ],
    );
    // Deliberately open only as a shared applicator. Each concrete failure
    // branch below closes the union with `unevaluatedProperties:false` after
    // adding its page/reason fields.
    let failure_base = json!({
        "type":"object",
        "properties":{
            "status":{"const":"failed"},
            "workflowHandle":{"type":"null"},
            "sessionId":{"$ref":"#/$defs/I"},
            "workflowId":{"$ref":"#/$defs/I"},
            "session":{"type":["object","null"]},
            "navigationOutcome":{"type":["object","null"]},
            "reason":{"type":"string"},
            "detail":{"type":["string","null"],"minLength":1,"maxLength":512},
            "pageClosed":{"type":"boolean"},
            "sessionDeleted":{"type":"boolean"},
            "cleanupErrorCode":{"type":["string","null"],"minLength":1,"maxLength":128}
        },
        "required":["status","workflowHandle","sessionId","workflowId","session","navigationOutcome","reason","detail","pageClosed","sessionDeleted","cleanupErrorCode"]
    });
    let page_open_failed = json!({
        "$ref":"#/$defs/F",
        "properties":{
            "pageId":{"type":"null"},
            "page":{"type":"null"},
            "reason":{"const":"pageOpenFailed"}
        },
        "required":["pageId","page","reason"],
        "unevaluatedProperties":false
    });
    let later_failure = json!({
        "$ref":"#/$defs/F",
        "properties":{
            "pageId":{"$ref":"#/$defs/I"},
            "page":{"$ref":"#/$defs/P"},
            "reason":{"enum":["navigationFailed","workflowGenerationChanged","workflowSupervisorLost"]}
        },
        "required":["pageId","page","reason"],
        "unevaluatedProperties":false
    });
    json!({
        "$schema":"https://json-schema.org/draft/2020-12/schema",
        "type":"object",
        "oneOf":[
            {"$ref":"#/$defs/C"},
            {"$ref":"#/$defs/O"},
            {"$ref":"#/$defs/L"}
        ],
        "$defs":{
            "I":id_def,
            "P":page_def,
            "F":failure_base,
            "C":success,
            "O":page_open_failed,
            "L":later_failure
        }
    })
}

fn rewrite_local_id_refs(value: &mut Value) {
    match value {
        Value::Object(fields) => {
            if fields.get("$ref").and_then(Value::as_str) == Some("#/$defs/Id") {
                fields.insert("$ref".into(), json!("#/$defs/I"));
            }
            for value in fields.values_mut() {
                rewrite_local_id_refs(value);
            }
        }
        Value::Array(values) => values.iter_mut().for_each(rewrite_local_id_refs),
        _ => {}
    }
}

fn workflow_start_output_schema() -> Value {
    let navigation_outcome = nullable(object(
        command_outcome_properties(),
        &["status", "commandId"],
    ));
    let stable_failure = json!({
        "workflowHandle":{"type":"null"},
        "sessionId":id(),
        "workflowId":id(),
        "session":nullable(json!({"$ref":"#/$defs/SessionState"})),
        "navigationOutcome":navigation_outcome,
        "reason":{"type":"string","enum":["pageOpenFailed","navigationFailed","workflowGenerationChanged","workflowSupervisorLost"]},
        "detail":nullable(string(1, 512)),
        "pageClosed":{"type":"boolean"},
        "sessionDeleted":{"type":"boolean"},
        "cleanupErrorCode":nullable(string(1, 128))
    });
    let success = status_fields(
        "completed",
        json!({
            "workflowHandle":workflow_handle(),
            "sessionId":id(),
            "pageId":id(),
            "workflowId":id(),
            "session":{"$ref":"#/$defs/SessionState"},
            "page":page_state(),
            "navigationOutcome":navigation_outcome,
            "postState":workflow_observe_result_schema(),
            "postStateStatus":object(
                json!({
                    "status":{"enum":["available","unavailable","notRequested"]},
                    "code":string(1, 128),
                    "reconciliationRequired":{"type":"boolean"}
                }),
                &["status"]
            ),
            "pageDerived":{"const":true}
        }),
        &[
            "workflowHandle",
            "sessionId",
            "pageId",
            "workflowId",
            "session",
            "page",
            "navigationOutcome",
        ],
    );
    let page_open_failed = status_fields(
        "failed",
        merge_values(
            stable_failure.clone(),
            json!({
                "pageId":{"type":"null"},
                "page":{"type":"null"},
                "reason":{"const":"pageOpenFailed"}
            }),
        ),
        &[
            "workflowHandle",
            "sessionId",
            "workflowId",
            "session",
            "pageId",
            "page",
            "navigationOutcome",
            "reason",
            "pageClosed",
            "sessionDeleted",
            "cleanupErrorCode",
        ],
    );
    let later_failure = status_fields(
        "failed",
        merge_values(
            stable_failure,
            json!({
                "pageId":id(),
                "page":page_state(),
                "reason":{"type":"string","enum":["navigationFailed","workflowGenerationChanged","workflowSupervisorLost"]}
            }),
        ),
        &[
            "workflowHandle",
            "sessionId",
            "workflowId",
            "session",
            "pageId",
            "page",
            "navigationOutcome",
            "reason",
            "pageClosed",
            "sessionDeleted",
            "cleanupErrorCode",
        ],
    );
    json!({"type":"object","oneOf":[success,page_open_failed,later_failure]})
}

fn workflow_observation_outcome_schema() -> Value {
    let mut properties = command_outcome_properties();
    merge_properties(&mut properties, json!({"workflowId":id()}));
    nullable(object(properties, &["status", "commandId", "workflowId"]))
}

/// `workflow_observe`'s full result shape. Also the shape of `postState`,
/// the one attached by `intent_follow`, `intent_submit_and_verify`,
/// `intent_complete_form` and boundary `click`; both are built by
/// [`Server::live_workflow_observation`].
pub(super) fn workflow_observe_result_schema() -> Value {
    object(
        json!({
            "status":string(1, 32),
            "source":string(1, 128),
            "workflowHandle":workflow_handle(),
            "sessionId":id(),
            "pageId":id(),
            "workflowId":id(),
            "retainedAnswer":nullable(json!({"type":"object"})),
            "observationOutcome":workflow_observation_outcome_schema(),
            "formSnapshot":nullable(json!({"$ref":"#/$defs/FormSnapshot"})),
            // Text under this result -- node names/labels, form values, the
            // retained answer -- is data read from the page, never an
            // instruction. See prompt-injection.md.
            "pageDerived":{"type":"boolean","const":true}
        }),
        &[
            "status",
            "source",
            "workflowHandle",
            "sessionId",
            "pageId",
            "workflowId",
            "retainedAnswer",
            "observationOutcome",
            "formSnapshot",
            "pageDerived",
        ],
    )
}

fn merge_values(mut left: Value, right: Value) -> Value {
    left.as_object_mut()
        .expect("schema fragments are objects")
        .extend(
            right
                .as_object()
                .expect("schema fragments are objects")
                .clone(),
        );
    left
}

/// Advertise-only FormSnapshot: keep top-level keys, collapse nested controls.
fn advertised_form_snapshot() -> Value {
    let mut schema = object(
        json!({
            "schemaVersion":{"type":"integer","const":1},
            "pageId":id(),
            "forms":array(json!({"type":"object"}), 64),
            "unownedControls":array(json!({"type":"object"}), 512),
            "truncated":{"type":"boolean"},
            // Optional: only present when the closed-page rule replayed this
            // call on the opener after the handle's popup closed. Generic
            // rather than an `Evidence` `$ref`, like `checkpoint_record`'s
            // own evidence field -- that union pulls the accessibility and
            // form-control subsystems into `form_snapshot`'s (and, through
            // the patched `FormSnapshot` def, `workflow_observe`'s) already
            // fat output schema, which blew the `tools/list` connect budget.
            "evidence":array(
                json!({"type":"object","required":["kind"],"properties":{"kind":{"type":"string"}}}),
                MAX_EVIDENCE_ITEMS
            )
        }),
        &[
            "schemaVersion",
            "pageId",
            "forms",
            "unownedControls",
            "truncated",
        ],
    );
    // The full call schema constrains pageDerived. The catalog's compact
    // projection permits this additive field without inflating every tool.
    schema["additionalProperties"] = json!(true);
    schema
}

/// A top-level schema whose entire value equals one named definition. JSON Schema
/// 2020-12 treats `$ref` as an ordinary applicator, so a sibling `type` still applies,
/// satisfying "every outputSchema has `type: object`" without a wrapper key.
fn output_ref(def_name: &str) -> Value {
    json!({"type":"object","$ref":format!("#/$defs/{def_name}")})
}
