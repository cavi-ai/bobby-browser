use std::collections::BTreeSet;

use super::*;
use crate::catalog::{
    required_capabilities, required_operation, tool_annotations, tool_description, tool_title,
    WORKFLOW_OBSERVE_OPERATION, WORKFLOW_OBSERVE_REQUIRED_CAPABILITIES, WORKFLOW_START_OPERATION,
    WORKFLOW_START_REQUIRED_CAPABILITIES,
};
use crate::workflow_handles::{WorkflowScope, WORKFLOW_SCOPE_TOOLS};

#[test]
fn advertised_session_id_tools_require_a_uuid() {
    for name in ["session_capabilities", "page_list"] {
        let schema = advertised_tool_schema(name);
        assert_eq!(
            schema["properties"]["sessionId"]["format"], "uuid",
            "{name}"
        );
        assert_eq!(schema["properties"]["sessionId"]["minLength"], 36, "{name}");
        assert_eq!(schema["properties"]["sessionId"]["maxLength"], 36, "{name}");
    }
}

#[test]
fn advertised_wait_tools_reject_an_empty_condition_and_show_a_valid_call() {
    for name in ["wait_for", "intent_wait_for_state"] {
        let schema = advertised_tool_schema(name);
        assert!(
            validate_document(&schema, &json!({"condition":{},"timeoutMs":1})).is_err(),
            "{name} advertises an empty condition"
        );
        let condition = &schema["properties"]["condition"]["examples"][0];
        let call = json!({"condition": condition, "timeoutMs": 1});
        validate_document(&schema, &call)
            .unwrap_or_else(|error| panic!("{name} example: {error:?}"));
        let mut scoped = call;
        scoped["sessionId"] = json!("10000000-0000-4000-8000-000000000001");
        scoped["pageId"] = json!("10000000-0000-4000-8000-000000000002");
        scoped["workflowId"] = json!("10000000-0000-4000-8000-000000000003");
        validate_tool_arguments(name, &scoped)
            .unwrap_or_else(|error| panic!("{name} rejects its example: {error:?}"));
    }
}

#[test]
fn advertised_wait_for_requires_condition_with_timeout_or_duration_exclusively() {
    let wait_for = advertised_tool_schema("wait_for");
    assert_eq!(
        wait_for["properties"]["timeoutMs"]["examples"],
        json!([1000])
    );
    assert_eq!(wait_for["properties"]["timeoutMs"]["minimum"], json!(1));
    assert!(validate_document(
        &wait_for,
        &json!({
            "condition": {"kind": "document", "ready": "interactive"},
            "timeoutMs": 1000
        })
    )
    .is_ok());
    assert!(validate_document(&wait_for, &json!({"durationMs": 100})).is_ok());
    for rejected in [
        json!({}),
        json!({"condition": {"kind": "document", "ready": "interactive"}}),
        json!({"durationMs": 100, "timeoutMs": 1000}),
        json!({
            "condition": {"kind": "document", "ready": "interactive"},
            "timeoutMs": 1000,
            "durationMs": 100
        }),
    ] {
        assert!(
            validate_document(&wait_for, &rejected).is_err(),
            "wait_for advertised schema should reject {rejected}"
        );
    }

    let wait_for_state = advertised_tool_schema("intent_wait_for_state");
    assert_eq!(
        wait_for_state["properties"]["timeoutMs"]["examples"],
        json!([1000])
    );
    assert_eq!(
        wait_for_state["properties"]["timeoutMs"]["minimum"],
        json!(1)
    );
}

#[test]
fn advertised_recovery_status_requires_one_scope_id_and_uuid_session_format() {
    let schema = advertised_tool_schema("recovery_status");
    assert_eq!(schema["properties"]["sessionId"]["format"], json!("uuid"));
    assert!(validate_document(
        &schema,
        &json!({"sessionId": "10000000-0000-4000-8000-000000000001"})
    )
    .is_ok());
    assert!(validate_document(
        &schema,
        &json!({"workflowId": "10000000-0000-4000-8000-000000000002"})
    )
    .is_ok());
    assert!(validate_document(
        &schema,
        &json!({"workflowHandle": "wf_0123456789abcdef0123456789abcdef"})
    )
    .is_ok());
    assert!(validate_document(&schema, &json!({})).is_ok());
    for rejected in [
        json!({
            "sessionId": "10000000-0000-4000-8000-000000000001",
            "workflowId": "10000000-0000-4000-8000-000000000002"
        }),
        json!({
            "workflowHandle": "wf_0123456789abcdef0123456789abcdef",
            "sessionId": "10000000-0000-4000-8000-000000000001"
        }),
    ] {
        assert!(
            validate_document(&schema, &rejected).is_err(),
            "recovery_status advertised schema should reject {rejected}"
        );
    }
}

#[test]
fn job_submit_accepts_every_json_payload_type() {
    for payload in [
        json!({"ok": true}),
        json!([1, 2]),
        json!("message"),
        json!(1),
        json!(1.5),
        json!(false),
        Value::Null,
    ] {
        validate_tool_arguments("job_submit", &json!({"name":"echo","payload":payload}))
            .unwrap_or_else(|error| panic!("job_submit rejected {payload}: {error:?}"));
    }
}

#[test]
fn extraction_tools_accept_object_and_boolean_json_schemas() {
    let session_id = types::SessionId::new();
    let page_id = types::PageId::new();
    for schema in [json!({"type":"object"}), json!(true), json!(false)] {
        validate_tool_arguments(
            "extract_structured",
            &json!({"sessionId":session_id,"pageId":page_id,"schema":schema}),
        )
        .unwrap_or_else(|error| panic!("extract_structured rejected {schema}: {error:?}"));
        validate_tool_arguments(
            "command_execute",
            &json!({"envelope":{
                "schemaVersion":types::CommandEnvelope::SCHEMA_VERSION,
                "commandId":types::CommandId::new(),
                "workflowId":types::WorkflowId::new(),
                "attemptId":types::AttemptId::new(),
                "sessionId":session_id,
                "pageId":page_id,
                "deadline":"2030-01-01T00:00:00Z",
                "command":{"kind":"primitive","input":{
                    "kind":"extractStructured","input":{"schema":schema}
                }}
            }}),
        )
        .unwrap_or_else(|error| panic!("command_execute rejected {schema}: {error:?}"));
    }
}

#[test]
fn click_accepts_a_snapshot_ref_target() {
    validate_tool_arguments(
        "click",
        &json!({
            "sessionId": "10000000-0000-4000-8000-000000000001",
            "pageId": "10000000-0000-4000-8000-000000000002",
            "target": {"snapshotRef": "e1"}
        }),
    )
    .expect("click must accept a snapshot ref from the latest accessibility snapshot");
}

#[test]
fn click_modifier_schema_rejects_duplicates() {
    let violation = validate_tool_arguments(
        "click",
        &json!({
            "sessionId": "10000000-0000-4000-8000-000000000001",
            "pageId": "10000000-0000-4000-8000-000000000002",
            "selector": "#range-end",
            "modifiers": ["shift", "shift"]
        }),
    )
    .expect_err("duplicate modifiers must fail schema validation");
    assert_eq!(violation.pointer, "/modifiers");
    assert_eq!(violation.constraint, "uniqueItems");
}

#[test]
fn intent_extract_fields_do_not_require_a_value_kind() {
    validate_tool_arguments(
        "intent_extract",
        &json!({
            "sessionId": "10000000-0000-4000-8000-000000000001",
            "pageId": "10000000-0000-4000-8000-000000000002",
            "purpose": "read the saved status",
            "fields": [{
                "name": "status",
                "purpose": "saved confirmation text"
            }]
        }),
    )
    .expect("extract fields default to text when value is omitted");
}

#[test]
fn intent_follow_accepts_expected_state_alias() {
    let scope = json!({
        "sessionId": "10000000-0000-4000-8000-000000000001",
        "pageId": "10000000-0000-4000-8000-000000000002",
        "purpose": "generate the report"
    });
    let wait = json!({
        "condition": {"kind":"url","matcher":{"kind":"contains","value":"/reports"}},
        "timeoutMs": 30_000
    });
    let mut aliased = scope.clone();
    aliased["expectedState"] = wait.clone();
    validate_tool_arguments("intent_follow", &aliased)
        .expect("expectedState is accepted for action verification");
    let properties = &tool_schema("intent_follow")["properties"];
    let waits = crate::argument_contracts::follow_wait_properties();
    for (field, schema) in waits.as_object().expect("wait properties") {
        assert_eq!(&properties[field], schema, "{field}");
    }
    assert!(properties["evidenceDetail"].is_object());
}

#[test]
fn follow_wire_command_reads_the_contract() {
    let follow = intent_input(&definitions(), "follow");
    assert_eq!(
        &follow["properties"][crate::argument_contracts::EXPECTED_DESTINATION],
        &crate::argument_contracts::follow_wait_property()
    );
    let required: Vec<&str> = follow["required"]
        .as_array()
        .unwrap()
        .iter()
        .map(|field| field.as_str().unwrap())
        .collect();
    assert_eq!(required, crate::argument_contracts::FOLLOW_WIRE_REQUIRED);
}

#[test]
fn credential_fill_sites_reference_the_contract() {
    let defs = definitions();
    let canonical = crate::argument_contracts::credential_fill_schema(string(
        crate::argument_contracts::CREDENTIAL_NAME_MIN,
        crate::argument_contracts::CREDENTIAL_NAME_MAX,
    ));
    assert_eq!(defs["CredentialFill"], canonical);
    let reference = crate::argument_contracts::credential_fill_ref();
    assert_eq!(credential_branch(&defs["ControlActionKind"]), &reference);
    assert_eq!(credential_branch(&defs["FillValue"]), &reference);
    let input = control_action_input(&defs);
    assert_eq!(
        credential_branch(&input["properties"]["action"]),
        &reference
    );
    assert_credential_shapes(&defs, &canonical);
}

fn intent_input(defs: &Value, kind: &str) -> Value {
    command_input(defs, "IntentCommand", kind)
}

fn control_action_input(defs: &Value) -> Value {
    command_input(defs, "PrimitiveCommand", "controlAction")
}

fn command_input(defs: &Value, union: &str, kind: &str) -> Value {
    defs[union]["oneOf"]
        .as_array()
        .unwrap()
        .iter()
        .find(|variant| variant["properties"]["kind"]["const"] == kind)
        .unwrap_or_else(|| panic!("{union} missing {kind}"))["properties"]["input"]
        .clone()
}

fn credential_branch(schema: &Value) -> &Value {
    schema["oneOf"]
        .as_array()
        .expect("credential union")
        .iter()
        .find(|branch| {
            branch["$ref"] == crate::argument_contracts::CREDENTIAL_FILL_REF
                || branch["properties"]["kind"]["const"]
                    == crate::argument_contracts::CREDENTIAL_KIND
        })
        .expect("credential branch")
}

fn assert_credential_shapes(value: &Value, canonical: &Value) {
    if value["properties"]["kind"]["const"] == crate::argument_contracts::CREDENTIAL_KIND {
        assert_eq!(value, canonical, "inlined credential shape drifted");
    }
    match value {
        Value::Object(fields) => {
            for field in fields.values() {
                assert_credential_shapes(field, canonical);
            }
        }
        Value::Array(items) => {
            for item in items {
                assert_credential_shapes(item, canonical);
            }
        }
        _ => {}
    }
}

#[test]
fn explore_loop_descriptions_name_the_workflow_handle() {
    for name in ["click", "intent_complete_form", "intent_submit_and_verify"] {
        let description = tool_description(name);
        assert!(
            description.contains("workflowHandle"),
            "{name} must name the handle-only path: {description}"
        );
    }
}

#[test]
fn advertised_click_example_uses_a_workflow_handle() {
    let example = &advertised_tool_schema("click")["examples"][0];
    assert_eq!(
        example["workflowHandle"],
        "wf_0123456789abcdef0123456789abcdef"
    );
    assert!(example.get("sessionId").is_none());
    assert!(example.get("pageId").is_none());
}

#[test]
fn advertised_workflow_handle_is_an_inline_bounded_string() {
    let schema = advertised_tool_schema("click");
    let handle = &schema["properties"]["workflowHandle"];
    assert_eq!(handle["type"], "string");
    assert_eq!(handle["minLength"], 35);
    assert_eq!(handle["maxLength"], 35);
    assert!(handle.get("$ref").is_none());
    assert!(schema.get("$defs").and_then(|defs| defs.get("H")).is_none());
}

#[test]
fn advertised_challenge_intents_accept_a_workflow_handle() {
    for name in ["intent_detect_challenge", "intent_solve_challenge"] {
        let schema = advertised_tool_schema(name);
        assert_eq!(
            schema["dependentSchemas"]["workflowHandle"]["properties"]["sessionId"],
            Value::Bool(false)
        );
    }
}

fn accepts(schema: &Value, instance: &Value) -> bool {
    jsonschema::validator_for(schema)
        .expect("schema compiles")
        .is_valid(instance)
}

#[test]
fn intent_fill_snapshot_ref_matches_the_advertised_schema() {
    let mut input = json!({
        "sessionId":"10000000-0000-4000-8000-000000000001",
        "pageId":"10000000-0000-4000-8000-000000000002",
        "workflowId":"10000000-0000-4000-8000-000000000003",
        "purpose":"set priority",
        "value":{"kind":"setText","value":"high"},
        "hints":{"snapshotRef":"e1"}
    });
    let advertised = advertised_tool_schema("intent_fill");
    for (reference, valid) in [
        (json!("e1"), true),
        (Value::Null, true),
        (json!(""), false),
        (json!("e".repeat(33)), false),
        (json!(1), false),
    ] {
        input["hints"]["snapshotRef"] = reference;
        assert_eq!(accepts(&advertised, &input), valid, "{input}");
        assert_eq!(
            validate_tool_arguments("intent_fill", &input).is_ok(),
            valid,
            "{input}"
        );
    }
}

#[test]
fn hints_take_any_accessible_name_a_target_can_carry() {
    let limit = definitions()["ControlTarget"]["properties"]["accessibleName"]["maxLength"]
        .as_u64()
        .expect("target name limit") as usize;
    let hints = json!({"role":"checkbox","accessibleName":"n".repeat(limit)});
    let scope = json!({
        "sessionId":"10000000-0000-4000-8000-000000000001",
        "pageId":"10000000-0000-4000-8000-000000000002"
    });
    let mut form = json!({
        "sessionId":scope["sessionId"],
        "pageId":scope["pageId"],
        "purpose":"answer the consent question",
        "fields":[{"name":"consent","purpose":"consent","value":{"kind":"setChecked","checked":true},"hints":hints}]
    });
    validate_tool_arguments("intent_complete_form", &form).expect("form hints validate");
    form["fields"][0]["revealedBy"] = form["fields"][0]["hints"].clone();
    validate_tool_arguments("intent_complete_form", &form).expect("revealedBy validates");
    let fill = json!({
        "sessionId":scope["sessionId"],
        "pageId":scope["pageId"],
        "purpose":"consent",
        "value":{"kind":"setChecked","checked":true},
        "hints":form["fields"][0]["hints"].clone()
    });
    validate_tool_arguments("intent_fill", &fill).expect("fill hints validate");
    form["fields"][0]["hints"]["accessibleName"] = json!("n".repeat(limit + 1));
    let violation = validate_tool_arguments("intent_complete_form", &form)
        .expect_err("a name past the target limit is rejected");
    assert_eq!(violation.pointer, "/fields/0/hints/accessibleName");
}

#[test]
fn follow_target_wait_is_optional_bounded_and_excludes_boundary_actions() {
    let schema = advertised_tool_schema("intent_follow");
    let mut follow = json!({
        "workflowHandle":"wf_0123456789abcdef0123456789abcdef",
        "purpose":"Details",
        "expectedState":{"condition":{"kind":"url","matcher":{"kind":"contains","value":"/details"}},"timeoutMs":10000}
    });
    for value in [0, 250, 5000] {
        follow["targetWaitMs"] = json!(value);
        assert!(accepts(&schema, &follow), "{follow}");
    }
    for value in [json!(-1), json!(0.5), json!(5001), json!(false)] {
        follow["targetWaitMs"] = value;
        assert!(!accepts(&schema, &follow), "{follow}");
    }
    follow["targetWaitMs"] = json!(0);
    follow["boundary"] = json!(true);
    assert!(!accepts(&schema, &follow));
    follow.as_object_mut().unwrap().remove("targetWaitMs");
    assert!(accepts(&schema, &follow));
}

#[test]
fn advertised_action_guidance_names_required_nested_fields() {
    let handle = json!({"workflowHandle":"wf_0123456789abcdef0123456789abcdef"});
    let mut action = handle.clone();
    action["target"] = json!({"role":"combobox","accessibleName":"Priority"});
    action["action"] = json!({"kind":"selectOne","value":"high"});
    let schema = advertised_tool_schema("control_action");
    assert!(accepts(&schema, &action));
    assert!(schema["properties"]["action"]["description"]
        .as_str()
        .unwrap()
        .contains("kind:selectOne,value:string"));
    action["action"] = json!({"kind":"selectOne"});
    action.as_object_mut().unwrap().remove("workflowHandle");
    action["sessionId"] = json!("10000000-0000-4000-8000-000000000001");
    action["pageId"] = json!("10000000-0000-4000-8000-000000000002");
    assert!(validate_tool_arguments("control_action", &action).is_err());

    let mut follow = handle;
    follow["purpose"] = json!("Generate report");
    let schema = advertised_tool_schema("intent_follow");
    assert_eq!(
        schema["if"],
        crate::argument_contracts::invalid_follow_combinations()
    );
    assert_eq!(schema["then"], json!(false));
    assert_eq!(
        schema["properties"]["expectedState"]["description"],
        json!(crate::argument_contracts::FOLLOW_WAIT_DESCRIPTION)
    );
    assert_eq!(
        schema["properties"]["expectedDestination"]["description"],
        json!(crate::argument_contracts::FOLLOW_WAIT_DESCRIPTION)
    );
    assert!(
        !accepts(&schema, &follow),
        "follow needs a verification condition"
    );
    follow["expectedState"] = json!({"condition":{"kind":"text","target":{"role":"status"},"matcher":{"kind":"contains","value":"Ready"}},"timeoutMs":10000});
    assert!(accepts(&schema, &follow));
    follow["expectedDestination"] = follow["expectedState"].clone();
    assert!(
        !accepts(&schema, &follow),
        "follow accepts exactly one verification condition"
    );
    follow
        .as_object_mut()
        .unwrap()
        .remove("expectedDestination");
    follow["expectedState"]["condition"]
        .as_object_mut()
        .unwrap()
        .remove("target");
    let mut explicit = follow.clone();
    explicit.as_object_mut().unwrap().remove("workflowHandle");
    explicit["sessionId"] = json!("10000000-0000-4000-8000-000000000001");
    explicit["pageId"] = json!("10000000-0000-4000-8000-000000000002");
    explicit["workflowId"] = json!("10000000-0000-4000-8000-000000000003");
    assert!(validate_tool_arguments("intent_follow", &explicit).is_err());
    follow["expectedState"]
        .as_object_mut()
        .unwrap()
        .remove("timeoutMs");
    assert!(
        !accepts(&schema, &follow),
        "wait wrappers require a timeout"
    );
}

#[test]
fn wait_enum_guidance_matches_the_dispatch_contract() {
    let schema = advertised_wait_condition();
    let description = schema["description"].as_str().unwrap();
    let ready_values = description
        .split_once("document:ready=")
        .unwrap()
        .1
        .split_once("; ")
        .unwrap()
        .0;
    assert_eq!(
        ready_values,
        "commit|domContentLoaded|interactive|networkIdle"
    );
    for ready in ready_values.split('|') {
        let input = json!({
            "sessionId":"10000000-0000-4000-8000-000000000001",
            "pageId":"10000000-0000-4000-8000-000000000002",
            "condition":{"kind":"document","ready":ready},"timeoutMs":1000
        });
        validate_tool_arguments("wait_for", &input).unwrap();
    }
}

#[test]
fn delays_are_standalone_waits_and_cannot_verify_code_entry() {
    let scope = json!({
        "sessionId":"10000000-0000-4000-8000-000000000001",
        "pageId":"10000000-0000-4000-8000-000000000002",
        "workflowId":"10000000-0000-4000-8000-000000000003"
    });
    let mut wait = scope.clone();
    wait["durationMs"] = json!(10);
    validate_tool_arguments("wait_for", &wait).unwrap();

    let mut verification = scope;
    verification["code"] = json!("123456");
    verification["expectedState"] =
        json!({"condition":{"kind":"delay","durationMs":10},"timeoutMs":10});
    assert!(validate_tool_arguments("intent_enter_code", &verification).is_err());
}

#[test]
fn wait_enum_repair_exposes_allowed_values_without_the_supplied_value() {
    let root = json!({"$defs":definitions()});
    for ready in [json!(true), json!("private-invalid-value")] {
        let repair = union_repair_at(
            &root,
            &root["$defs"]["WaitCondition"],
            &json!({"kind":"document","ready":ready}),
            false,
        )
        .unwrap();
        for value in ["commit", "domContentLoaded", "interactive", "networkIdle"] {
            assert!(repair.hint.contains(value), "{}", repair.hint);
        }
        assert!(!repair.hint.contains("private-invalid-value"));
    }
}

#[test]
fn follow_parameter_examples_match_the_dispatch_contract() {
    let advertised = advertised_tool_schema("intent_follow");
    for parameter in ["expectedState", "expectedDestination"] {
        let description = advertised["properties"][parameter]["description"]
            .as_str()
            .unwrap();
        let (_, example) = description.split_once("Example: ").unwrap();
        let wait: Value =
            serde_json::from_str(example).expect("description contains a JSON example");
        let input = json!({
            "sessionId":"10000000-0000-4000-8000-000000000001",
            "pageId":"10000000-0000-4000-8000-000000000002",
            "workflowId":"10000000-0000-4000-8000-000000000003",
            "purpose":"Generate report", parameter:wait
        });
        assert!(accepts(&advertised, &input));
        validate_tool_arguments("intent_follow", &input).unwrap();
    }
}

#[test]
fn advertised_inputs_keep_object_fields_visible_to_type_renderers() {
    for name in crate::toolset::EVERY_TOOL {
        let schema = advertised_tool_schema(name);
        assert_eq!(schema["type"], "object", "{name}");
        for union in ["oneOf", "anyOf", "allOf", "not"] {
            assert!(
                schema.get(union).is_none(),
                "{name}: a root {union} can hide sibling properties from type renderers"
            );
        }
    }
}

#[test]
fn conditional_scope_and_locator_validation_matches_json_schema() {
    let schema = advertised_tool_schema("type_text");
    let mut input = json!({"workflowHandle":"wf_0123456789abcdef0123456789abcdef","value":"hello","target":{"role":"textbox"}});
    for _ in 0..4 {
        assert_eq!(
            validate(&schema, &schema, &input).is_ok(),
            accepts(&schema, &input),
            "{input}"
        );
        if input.get("target").is_some() {
            input.as_object_mut().unwrap().remove("target");
        } else if input.get("selector").is_none() {
            input["selector"] = json!("#name");
        } else {
            input["sessionId"] = json!("10000000-0000-4000-8000-000000000001");
        }
    }
}

#[test]
fn locator_tools_require_a_selector_or_non_null_target() {
    for name in [
        "click",
        "type_text",
        "upload_files",
        "click_and_wait_for_popup",
        "click_and_wait_for_download",
    ] {
        let mut input = json!({
            "sessionId":"10000000-0000-4000-8000-000000000001",
            "pageId":"10000000-0000-4000-8000-000000000002"
        });
        if name == "type_text" {
            input["value"] = json!("hello");
        }
        if name == "upload_files" {
            input["paths"] = json!(["/uploads/example.txt"]);
        }
        assert!(
            validate_tool_arguments(name, &input).is_err(),
            "{name} must reject a missing locator"
        );
        input["target"] = Value::Null;
        assert!(
            validate_tool_arguments(name, &input).is_err(),
            "{name} must reject a null target without a selector"
        );
        input["target"] = json!({"role":"button","accessibleName":"Continue"});
        validate_tool_arguments(name, &input).expect("semantic targets remain supported");
        input.as_object_mut().unwrap().remove("target");
        input["selector"] = json!("#continue");
        validate_tool_arguments(name, &input).expect("CSS selectors remain supported");
        input.as_object_mut().unwrap().remove("sessionId");
        input.as_object_mut().unwrap().remove("pageId");
        input["workflowHandle"] = json!("wf_0123456789abcdef0123456789abcdef");
        let advertised = advertised_tool_schema(name);
        assert!(
            accepts(&advertised, &input),
            "{name} must advertise selector calls"
        );
        input.as_object_mut().unwrap().remove("selector");
        assert!(
            !accepts(&advertised, &input),
            "{name} must advertise its locator requirement"
        );
    }
}

#[test]
fn compaction_folds_only_nullables_that_cannot_match_null_themselves() {
    let mut schema = json!({
        "type":"object",
        "properties":{
            "text":{"oneOf":[{"type":"string","maxLength":3},{"type":"null"}]},
            "nullFirst":{"oneOf":[{"type":"null"},{"type":"integer","minimum":1}]},
            "choice":{"oneOf":[{"type":"string","enum":["a"]},{"type":"null"}]},
            "pinned":{"oneOf":[{"type":"string","const":"a"},{"type":"null"}]},
            "described":{"oneOf":[{"type":"string"},{"type":"null"}],"description":"kept"}
        },
        "examples":[{"text":{"oneOf":[{"type":"string"},{"type":"null"}]}}]
    });
    let original = schema.clone();
    compact_advertised_schema(&mut schema);
    let properties = &schema["properties"];
    assert_eq!(
        properties["text"],
        json!({"type":["string","null"],"maxLength":3})
    );
    assert_eq!(
        properties["nullFirst"],
        json!({"type":["integer","null"],"minimum":1})
    );
    assert_eq!(
        properties["choice"],
        json!({"oneOf":[{"enum":["a"]},{"type":"null"}]})
    );
    assert_eq!(properties["pinned"], original["properties"]["pinned"]);
    assert_eq!(properties["described"], original["properties"]["described"]);
    assert_eq!(schema["examples"], original["examples"]);
    for instance in [
        json!({"text":null,"nullFirst":null}),
        json!({"text":"abc","nullFirst":1}),
        json!({"text":"abcd"}),
        json!({"text":1}),
        json!({"nullFirst":0}),
        json!({"choice":null}),
        json!({"choice":"b"}),
        json!({"pinned":"b"}),
    ] {
        assert_eq!(
            accepts(&schema, &instance),
            accepts(&original, &instance),
            "{instance}"
        );
    }
}

#[test]
fn compaction_removes_only_redundant_string_enum_types() {
    let mut schema = json!({
        "type":"object",
        "properties":{
            "choice":{"type":"string","enum":["a","long"],"maxLength":3},
            "mixed":{"type":"string","enum":["a",1]},
            "empty":{"type":"string","enum":[]}
        },
        "examples":[{"type":"string","enum":["a"]}],
        "default":{"type":"string","enum":["a"]}
    });
    let original = schema.clone();
    compact_advertised_node(&mut schema);
    assert_eq!(
        schema["properties"]["choice"],
        json!({"enum":["a","long"],"maxLength":3})
    );
    assert_eq!(
        schema["properties"]["mixed"],
        original["properties"]["mixed"]
    );
    assert_eq!(
        schema["properties"]["empty"],
        original["properties"]["empty"]
    );
    for key in ["examples", "default"] {
        assert_eq!(schema[key], original[key]);
    }
    let mut instance_data =
        json!({"const":{"type":"string","enum":["a"]},"enum":[{"type":"string","enum":["a"]}]});
    let original_data = instance_data.clone();
    compact_advertised_node(&mut instance_data);
    assert_eq!(instance_data, original_data);
    for instance in [
        json!({}),
        json!({"choice":"a"}),
        json!({"choice":"b"}),
        json!({"choice":"long"}),
        json!({"choice":1}),
        json!({"mixed":1}),
        json!({"mixed":"a"}),
    ] {
        assert_eq!(
            accepts(&schema, &instance),
            accepts(&original, &instance),
            "{instance}"
        );
    }
}

#[test]
fn compaction_inlines_small_shared_aliases_without_changing_validation() {
    let mut schema = json!({
        "type":"object",
        "properties":{
            "first":{"$ref":"#/$defs/Id"},
            "second":{"$ref":"#/$defs/Id"},
            "largeA":{"$ref":"#/$defs/Large"},
            "largeB":{"$ref":"#/$defs/Large"},
            "described":{"$ref":"#/$defs/Described","description":"Keep this guidance"},
            "optional":{"type":"object","properties":{"value":{"type":"boolean"}},"required":[]}
        },
        "required":["first"],
        "additionalProperties":false,
        "$defs":{
            "Id":{"type":"string"},
            "Described":{"type":"boolean"},
            "Large":{"type":"object","properties":{"value":{"type":"string","maxLength":128}},"required":["value"],"additionalProperties":false}
        },
        "examples":[{"required":[],"first":{"$ref":"#/$defs/Id"}}],
        "default":{"required":[]}
    });
    let original = schema.clone();
    compact_advertised_schema(&mut schema);
    assert_eq!(schema["properties"]["first"], json!({"type":"string"}));
    assert_eq!(schema["properties"]["second"], json!({"type":"string"}));
    assert!(schema["$defs"].get("Id").is_none());
    assert_eq!(schema["$defs"]["Large"], original["$defs"]["Large"]);
    assert_eq!(
        schema["properties"]["described"],
        original["properties"]["described"]
    );
    assert_eq!(schema["properties"]["optional"]["required"], json!([]));
    assert_eq!(schema["required"], original["required"]);
    assert_eq!(schema["examples"], original["examples"]);
    assert_eq!(schema["default"], original["default"]);
    assert!(schema.to_string().len() < original.to_string().len());
    for instance in [
        json!({"first":"a","second":"b","largeA":{"value":"ok"}}),
        json!({"first":"a","optional":{}}),
        json!({"first":"a","described":false}),
        json!({}),
        json!({"first":null}),
        json!({"first":1}),
        json!({"first":"a","second":false}),
        json!({"first":"a","extra":true}),
        json!({"first":"a","optional":{"value":1}}),
        json!({"first":"a","largeB":{"value":"x".repeat(129)}}),
        json!({"first":"a","described":"wrong"}),
    ] {
        assert_eq!(
            accepts(&schema, &instance),
            accepts(&original, &instance),
            "{instance}"
        );
        assert_eq!(
            validate(&schema, &schema, &instance).is_ok(),
            accepts(&original, &instance),
            "{instance}"
        );
    }
}

#[test]
fn compaction_preserves_definitions_with_schema_identity() {
    for keyword in [
        "$id",
        "$anchor",
        "$dynamicAnchor",
        "$dynamicRef",
        "$recursiveAnchor",
        "$recursiveRef",
    ] {
        let mut schema = json!({
            "properties":{
                "first":{"$ref":"#/$defs/LongSharedDefinitionName"},
                "second":{"$ref":"#/$defs/LongSharedDefinitionName"},
                "single":{"$ref":"#/$defs/Single"}
            },
            "$defs":{
                "LongSharedDefinitionName":{keyword:"x"},
                "Single":{"type":"object","properties":{"nested":{keyword:"x"}}}
            }
        });
        let original = schema.clone();
        compact_advertised_schema(&mut schema);
        assert_eq!(schema, original, "preserve {keyword} scope");
    }
}

#[test]
fn compaction_preserves_reference_siblings_and_recursive_definitions() {
    let mut schema = json!({
        "$schema":"https://json-schema.org/draft/2020-12/schema",
        "type":"object",
        "properties":{
            "once":{"$ref":"#/$defs/Once"},
            "twiceA":{"$ref":"#/$defs/Twice"},
            "twiceB":{"$ref":"#/$defs/Twice"},
            "described":{"$ref":"#/$defs/Described","description":"sibling"},
            "tree":{"$ref":"#/$defs/Tree"},
            "maybe":{"oneOf":[{"$ref":"#/$defs/Maybe"},{"type":"null"}]}
        },
        "$defs":{
            "Once":{"type":"string","maxLength":2},
            "Twice":{"type":"integer"},
            "Described":{"type":"boolean"},
            "Tree":{"type":"object","properties":{"child":{"$ref":"#/$defs/Tree"}}},
            "Maybe":{"type":"object","properties":{"id":{"type":"string"}},"required":["id"]}
        }
    });
    let original = schema.clone();
    compact_advertised_schema(&mut schema);
    assert!(schema.get("$schema").is_none());
    assert_eq!(
        schema["properties"]["once"],
        json!({"type":"string","maxLength":2})
    );
    assert_eq!(
        schema["properties"]["maybe"],
        json!({"type":["object","null"],"properties":{"id":{"type":"string"}},"required":["id"]})
    );
    let defs = schema["$defs"]
        .as_object()
        .expect("shared definitions stay");
    assert_eq!(
        defs.keys()
            .map(String::as_str)
            .collect::<std::collections::BTreeSet<_>>(),
        std::collections::BTreeSet::from(["Described", "Tree"])
    );
    for property in ["twiceA", "twiceB"] {
        assert_eq!(schema["properties"][property], json!({"type":"integer"}));
    }
    for instance in [
        json!({"once":"ab","twiceA":1,"maybe":null}),
        json!({"once":"abc"}),
        json!({"maybe":{}}),
        json!({"maybe":{"id":"x"}}),
        json!({"tree":{"child":{"child":{}}}}),
        json!({"tree":{"child":1}}),
        json!({"described":"no"}),
    ] {
        assert_eq!(
            accepts(&schema, &instance),
            accepts(&original, &instance),
            "{instance}"
        );
    }
}

#[test]
fn advertised_post_state_tools_collapse_to_the_opaque_form_but_wire_schema_keeps_post_state() {
    // Correction pass: the explore catalog has zero byte headroom, so
    // `tools/list` cannot name `postState` for these tools --
    // they fall through to the same opaque collapse as every other
    // command-outcome tool.
    for name in [
        "click",
        "click_and_wait_for_popup",
        "navigate",
        "intent_follow",
        "intent_submit_and_verify",
        "intent_complete_form",
    ] {
        assert_eq!(
            advertised_tool_output_schema(name),
            json!({"type": "object"}),
            "{name}'s advertised output schema must stay opaque"
        );
        assert_eq!(
            tool_output_schema(name)["properties"]["postState"],
            output::workflow_observe_result_schema(),
            "{name}'s wire output schema must still fully specify postState"
        );
    }
}

#[test]
fn workflow_contract_schemas_bound_inputs_and_define_object_outputs() {
    let start = tool_schema("workflow_start");
    assert_eq!(start["required"], json!(["profile"]));
    assert_eq!(start["properties"]["profile"]["maxLength"], 128);
    assert!(!accepts(&start, &json!({})));
    assert!(accepts(&start, &json!({"profile":"default"})));
    assert_eq!(start["properties"]["url"]["maxLength"], MAX_URL_BYTES);

    let observe = tool_schema("workflow_observe");
    assert_eq!(observe["required"], json!(["sessionId", "pageId"]));
    assert_eq!(observe["properties"]["goal"]["maxLength"], 1024);
    assert_eq!(observe["properties"]["maxNodes"]["maximum"], 2048);
    assert_eq!(observe["properties"]["maxControls"]["maximum"], 512);

    for name in ["workflow_start", "workflow_observe"] {
        assert!(tool_title(name) != "Untitled tool", "{name}");
        assert_ne!(tool_description(name), "Runtime operation.", "{name}");
        assert!(tool_annotations(name).is_object(), "{name}");
        assert!(tool_schema(name).is_object(), "{name}");
        assert_eq!(tool_output_schema(name)["type"], "object", "{name}");
        jsonschema::validator_for(&tool_schema(name)).expect("input schema compiles");
        jsonschema::validator_for(&tool_output_schema(name)).expect("output schema compiles");
    }
    assert_eq!(
        required_capabilities("workflow_start"),
        Some(WORKFLOW_START_REQUIRED_CAPABILITIES)
    );
    assert_eq!(
        required_operation("workflow_start"),
        Some(WORKFLOW_START_OPERATION)
    );
    assert_eq!(
        required_capabilities("workflow_observe"),
        Some(WORKFLOW_OBSERVE_REQUIRED_CAPABILITIES)
    );
    assert_eq!(
        required_operation("workflow_observe"),
        Some(WORKFLOW_OBSERVE_OPERATION)
    );

    assert_eq!(
        tool_annotations("workflow_start"),
        json!({
            "readOnlyHint":false,
            "destructiveHint":false,
            "openWorldHint":true,
        })
    );
    assert_eq!(
        tool_annotations("workflow_observe"),
        json!({
            "readOnlyHint":true,
            "openWorldHint":false,
        })
    );
    // FormSnapshot has one use, so the advertisement inlines it into the
    // nullable `formSnapshot` property.
    let advertised_observe = advertised_tool_output_schema("workflow_observe");
    let form_snapshot = &advertised_observe["anyOf"][0]["properties"]["formSnapshot"];
    assert_eq!(form_snapshot["type"], json!(["object", "null"]));
    assert_eq!(
        form_snapshot["properties"]["forms"]["items"],
        json!({"type":"object"}),
    );
    assert_eq!(
        WORKFLOW_START_REQUIRED_CAPABILITIES,
        [
            types::Capability::SessionRead,
            types::Capability::SessionWrite,
            types::Capability::PageWrite,
        ]
    );
    assert_eq!(
        WORKFLOW_START_OPERATION,
        types::InterfaceOperation::CreateSession
    );
    assert_eq!(
        WORKFLOW_OBSERVE_REQUIRED_CAPABILITIES,
        [types::Capability::PageRead]
    );
    assert_eq!(
        WORKFLOW_OBSERVE_OPERATION,
        types::InterfaceOperation::ReadPage
    );
}

#[test]
fn workflow_observe_goal_uses_unicode_scalar_advertising_semantics() {
    let advertised = advertised_tool_schema("workflow_observe");
    let validator = jsonschema::validator_for(&advertised).expect("valid advertised schema");
    let accepted = json!({
        "workflowHandle":"wf_0123456789abcdef0123456789abcdef",
        "goal":"é".repeat(MAX_WORKFLOW_GOAL_SCALARS)
    });
    let rejected = json!({
        "workflowHandle":"wf_0123456789abcdef0123456789abcdef",
        "goal":"é".repeat(MAX_WORKFLOW_GOAL_SCALARS + 1)
    });
    assert!(validator.is_valid(&accepted));
    assert!(!validator.is_valid(&rejected));
    // Validation (`validate_tool_arguments`) sees post-normalization
    // arguments: the handle has been replaced by its binding ids, so the
    // handle-bearing call validates against the advertised scope constraints while
    // the normalized ids validate against the internal schema.
    assert!(validate_tool_arguments("workflow_observe", &accepted).is_err());
    // The explicit-id branch accepts the normalized shape too.
    let ids = json!({
        "sessionId":"00000000-0000-0000-0000-000000000001",
        "pageId":"00000000-0000-0000-0000-000000000002",
        "workflowId":"00000000-0000-0000-0000-000000000003",
        "goal":"é".repeat(MAX_WORKFLOW_GOAL_SCALARS)
    });
    assert!(validator.is_valid(&ids));
    assert!(validate_tool_arguments("workflow_observe", &ids).is_ok());
}

#[test]
fn workflow_scope_allowlist_is_sorted_and_exactly_matches_advertised_handle_schemas() {
    let expected = WORKFLOW_SCOPE_TOOLS
        .iter()
        .map(|(name, _)| *name)
        .collect::<Vec<_>>();
    assert!(expected.windows(2).all(|pair| pair[0] < pair[1]));
    assert_eq!(
        expected.len(),
        expected.iter().collect::<BTreeSet<_>>().len()
    );

    let observed = crate::toolset::EVERY_TOOL
        .iter()
        .filter(|name| advertised_tool_schema(name)["properties"]["workflowHandle"].is_object())
        .copied()
        .collect::<BTreeSet<_>>();
    assert_eq!(
        observed.into_iter().collect::<Vec<_>>(),
        expected,
        "workflowHandle advertising must exactly match the normalization table"
    );

    let id = "10000000-0000-4000-8000-000000000001";
    let handle = "wf_0123456789abcdef0123456789abcdef";
    for &(name, scope) in WORKFLOW_SCOPE_TOOLS {
        let schema = advertised_tool_schema(name);
        let validator = jsonschema::validator_for(&schema).expect("scope schema compiles");
        let mut arguments = tool_example_arguments(name).expect("scoped arguments");
        arguments["workflowHandle"] = json!(handle);
        assert!(validator.is_valid(&arguments), "{name} accepts a handle");

        let explicit_ids: &[&str] = match scope {
            WorkflowScope::SessionPage => &["sessionId", "pageId"],
            WorkflowScope::SessionPageWorkflow => &["sessionId", "pageId", "workflowId"],
            WorkflowScope::Workflow => &["workflowId"],
        };
        for field in explicit_ids {
            arguments[field] = json!(id);
        }
        assert!(
            !validator.is_valid(&arguments),
            "{name} rejects mixed scope"
        );
        arguments.as_object_mut().unwrap().remove("workflowHandle");
        assert!(
            validator.is_valid(&arguments),
            "{name} accepts explicit IDs"
        );
    }
}

#[test]
fn workflow_scope_branches_declare_business_properties_once_at_the_parent() {
    // Relation checks must leave the complete object visible to clients.
    for (name, business_property, required) in [
        ("navigate", "url", true),
        ("intent_fill", "value", true),
        ("wait_for", "condition", false),
        ("wait_for", "durationMs", false),
        ("wait_for", "timeoutMs", false),
    ] {
        let schema = advertised_tool_schema(name);
        assert!(
            schema["properties"][business_property].is_object(),
            "{name} declares {business_property} at the parent"
        );
        assert_eq!(
            schema["required"]
                .as_array()
                .expect("required array")
                .contains(&json!(business_property)),
            required,
            "{name} has the expected parent requirement for {business_property}"
        );
        assert!(
            schema["dependentSchemas"]["workflowHandle"]["properties"]
                .get(business_property)
                .is_none(),
            "{name} branch restates {business_property}, duplicating the parent schema"
        );
    }
    let wait = advertised_tool_schema("wait_for");
    assert!(accepts(
        &wait,
        &json!({
            "workflowHandle":"wf_0123456789abcdef0123456789abcdef",
            "condition":{"kind":"document","ready":"interactive"},
            "timeoutMs":1000
        }),
    ));
    assert!(accepts(
        &wait,
        &json!({"workflowHandle":"wf_0123456789abcdef0123456789abcdef","durationMs":10}),
    ));
}

#[test]
fn session_creation_policy_visibility_is_shared_by_deferred_workflow_start() {
    let unprivileged = types::CapabilitySet::new([]);
    let privileged = types::CapabilitySet::new([
        types::Capability::BrowserFingerprint,
        types::Capability::BrowserHumanize,
    ]);
    for name in ["session_create", "workflow_start"] {
        let hidden = advertised_tool_schema_for_capabilities(name, &unprivileged);
        let hidden = &hidden["properties"]["executionPolicy"]["properties"];
        assert!(hidden.get("fingerprint").is_none(), "{name}");
        assert!(hidden.get("humanize").is_none(), "{name}");

        let shown = advertised_tool_schema_for_capabilities(name, &privileged);
        let shown = &shown["properties"]["executionPolicy"]["properties"];
        assert!(shown.get("fingerprint").is_some(), "{name}");
        assert!(shown.get("humanize").is_some(), "{name}");
    }
}

#[test]
fn zigzagzig_visibility_requires_both_browser_capabilities() {
    let fingerprint_only = types::CapabilitySet::new([types::Capability::BrowserFingerprint]);
    let humanize_only = types::CapabilitySet::new([types::Capability::BrowserHumanize]);
    let both = types::CapabilitySet::new([
        types::Capability::BrowserFingerprint,
        types::Capability::BrowserHumanize,
    ]);
    for name in ["session_create", "workflow_start"] {
        for capabilities in [&fingerprint_only, &humanize_only] {
            let schema = advertised_tool_schema_for_capabilities(name, capabilities);
            assert!(
                schema["properties"].get("zigzagzig").is_none(),
                "{name} hides godmode from a principal missing one capability"
            );
        }
        let schema = advertised_tool_schema_for_capabilities(name, &both);
        assert!(
            schema["properties"].get("zigzagzig").is_some(),
            "{name} shows godmode to a principal holding both capabilities"
        );
    }
}

#[test]
fn union_without_kind_discriminator_gets_no_union_repair() {
    let root = json!({"$defs":{}});
    let node = json!({"oneOf":[{"type":"string"},{"type":"integer"}]});
    assert_eq!(union_repair_at(&root, &node, &json!(true), false), None);
    let node = json!({"oneOf":[
        discriminated_object("kind", "a", json!({}), &[]),
        {"type":"string"}
    ]});
    assert_eq!(union_repair_at(&root, &node, &json!({}), false), None);
}

#[test]
fn union_repair_names_kinds_in_schema_order_and_bounds_the_hint() {
    let variants: Vec<Value> = (0..60)
        .map(|index| discriminated_object("kind", &format!("variant{index}"), json!({}), &[]))
        .collect();
    let root = json!({"$defs":{}});
    let node = json!({"oneOf":variants});
    let repair =
        union_repair_at(&root, &node, &json!({"kind":"nope"}), false).expect("discriminated union");
    assert_eq!(repair.allowed_kinds.len(), 60);
    assert_eq!(repair.allowed_kinds[0], "variant0");
    assert!(repair.hint.len() <= MAX_UNION_HINT_BYTES, "{}", repair.hint);
    assert!(repair.hint.contains(" more)"), "{}", repair.hint);
}
