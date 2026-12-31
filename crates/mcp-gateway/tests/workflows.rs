//! Workflow files: the `bobby://workflows` listing, the schema resource, and
//! the errors `workflow_run` answers before it runs any step.

use std::{path::Path, sync::Arc};

use interface_core::AuthorityStore;
use jiff::SignedDuration as Duration;
use mcp_gateway::Server;
use sdk_core::{AuthenticatedRuntime, RuntimeService};
use serde_json::{json, Value};
use types::{Capability, PrincipalId};
use uuid::uuid;

const SESSION: &str = "20000000-0000-4000-8000-000000000001";
const PAGE: &str = "20000000-0000-4000-8000-000000000002";

async fn server(dir: &Path) -> Server {
    let authority = AuthorityStore::with_capacity(1);
    let token = authority
        .issue(
            PrincipalId::from_uuid(uuid!("10000000-0000-0000-0000-000000000031")),
            vec![
                Capability::BrowserMutate,
                Capability::IntentExecute,
                Capability::SessionRead,
            ],
            types::WireTimestamp::now() + Duration::from_hours(1),
        )
        .await
        .unwrap();
    let handle = authority.verify(&token.expose_once()).await.unwrap();
    let runtime = Arc::new(AuthenticatedRuntime::new(RuntimeService::default(), handle));
    let server = Server::new(runtime)
        .with_startup_toolset(mcp_gateway::Toolset::Full)
        .with_workflow_dirs(vec![dir.to_path_buf()]);
    server
        .handle_message(request(
            1,
            "initialize",
            json!({"protocolVersion":"2025-11-25","capabilities":{},
                   "clientInfo":{"name":"test","version":"1"}}),
        ))
        .await;
    server
        .handle_message(json!({"jsonrpc":"2.0","method":"notifications/initialized","params":{}}))
        .await;
    server
}

fn request(id: u64, method: &str, params: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
}

fn write_files(dir: &Path) {
    std::fs::write(
        dir.join("contact.json"),
        r#"{"name":"contact","description":"Open the contact page.",
            "inputs":{"url":{"type":"string"}},
            "steps":[{"id":"open","tool":"navigate","args":{"url":{"$input":"url"}}}]}"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("probe.json"),
        r#"{"name":"probe","steps":[{"id":"x","tool":"no_such_tool"}]}"#,
    )
    .unwrap();
}

async fn read(server: &Server, uri: &str) -> Value {
    let read = server
        .handle_message(request(2, "resources/read", json!({"uri":uri})))
        .await
        .unwrap();
    let text = read["result"]["contents"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("{uri} read returned no text: {read}"));
    serde_json::from_str(text).unwrap()
}

async fn run(server: &Server, arguments: Value) -> Value {
    let mut arguments = arguments;
    arguments["sessionId"] = json!(SESSION);
    arguments["pageId"] = json!(PAGE);
    server
        .handle_message(request(
            3,
            "tools/call",
            json!({"name":"workflow_run","arguments":arguments}),
        ))
        .await
        .unwrap()
}

#[tokio::test]
async fn the_listing_names_built_ins_and_files_with_their_errors() {
    let dir = tempfile::tempdir().unwrap();
    write_files(dir.path());
    let server = server(dir.path()).await;

    let listed = server
        .handle_message(request(2, "resources/list", json!({})))
        .await
        .unwrap();
    let uris: Vec<&str> = listed["result"]["resources"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|resource| resource["uri"].as_str())
        .collect();
    assert!(uris.contains(&"bobby://workflows"), "{uris:?}");
    assert!(uris.contains(&"bobby://workflow-schema"), "{uris:?}");

    let listing = read(&server, "bobby://workflows").await;
    let by_name = |name: &str| {
        listing["workflows"]
            .as_array()
            .unwrap()
            .iter()
            .find(|workflow| workflow["name"] == name)
            .unwrap_or_else(|| panic!("{name} not listed: {listing}"))
            .clone()
    };
    for builtin in ["fillForm", "extractPage", "collectLinks"] {
        assert!(by_name(builtin)["inputs"].is_object(), "{listing}");
    }
    let contact = by_name("contact");
    assert_eq!(contact["description"], "Open the contact page.");
    assert_eq!(contact["inputs"]["url"]["type"], "string");
    assert!(contact.get("error").is_none(), "{contact}");
    assert_eq!(by_name("probe")["error"]["code"], "unknownTool");

    let schema = read(&server, "bobby://workflow-schema").await;
    let expected: Value = serde_json::from_str(mcp_gateway::workflows::WORKFLOW_SCHEMA).unwrap();
    assert_eq!(schema, expected);
}

#[tokio::test]
async fn workflow_run_names_why_a_workflow_cannot_start() {
    let dir = tempfile::tempdir().unwrap();
    write_files(dir.path());
    let server = server(dir.path()).await;
    let reason = |response: &Value| response["error"]["data"]["reason"].clone();

    let invalid = run(&server, json!({"workflow":"probe"})).await;
    assert_eq!(reason(&invalid), "workflowInvalid", "{invalid}");
    assert_eq!(
        invalid["error"]["data"]["workflowError"]["code"],
        "unknownTool"
    );
    assert_eq!(
        invalid["error"]["data"]["workflowError"]["pointer"],
        "/steps/0/tool"
    );

    let missing = run(&server, json!({"workflow":"absent"})).await;
    assert_eq!(reason(&missing), "workflowNotFound", "{missing}");

    let no_inputs = run(&server, json!({"workflow":"contact"})).await;
    assert_eq!(reason(&no_inputs), "workflowInputs", "{no_inputs}");
    let unknown_input = run(
        &server,
        json!({"workflow":"contact","inputs":{"url":"https://example.com","extra":1}}),
    )
    .await;
    assert_eq!(reason(&unknown_input), "workflowInputs", "{unknown_input}");

    let half_resume = run(
        &server,
        json!({"workflow":"contact","inputs":{"url":"https://example.com"},"runId":"r1"}),
    )
    .await;
    assert_eq!(reason(&half_resume), "workflowRun", "{half_resume}");
    let unknown_run = run(
        &server,
        json!({"workflow":"contact","inputs":{"url":"https://example.com"},
               "runId":"r1","from":"open"}),
    )
    .await;
    assert_eq!(reason(&unknown_run), "workflowRun", "{unknown_run}");
    let builtin_resume = run(
        &server,
        json!({"workflow":"fillForm","inputs":{"fields":[]},"runId":"r1","from":"open"}),
    )
    .await;
    assert_eq!(reason(&builtin_resume), "workflowRun", "{builtin_resume}");
}

#[tokio::test]
async fn workflow_run_preserves_schema_repair_in_failed_step_messages() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("probe.json"),
        r#"{"name":"probe","steps":[{"id":"open","tool":"navigate","args":{"url":false}}]}"#,
    )
    .unwrap();
    let server = server(dir.path()).await;
    let response = run(&server, json!({"workflow":"probe"})).await;
    let outcome = &response["result"]["structuredContent"];
    assert_eq!(outcome["status"], "failed", "{response}");
    let error = &outcome["error"];
    assert_eq!(error["code"], "invalidRequest", "{response}");
    assert_eq!(error["data"]["pointer"], "/url", "{response}");
    let repair = error["data"]["repair"]["action"].as_str().unwrap();
    let message = error["message"].as_str().unwrap();
    assert!(message.ends_with(repair), "{response}");
}

#[tokio::test]
async fn workflow_run_counts_once_with_an_internal_tool_call() {
    let dir = tempfile::tempdir().unwrap();
    write_files(dir.path());
    let server = server(dir.path()).await;
    let run = run(
        &server,
        json!({"workflow":"contact","inputs":{"url":"https://example.test/"}}),
    )
    .await;
    assert_eq!(
        run["result"]["structuredContent"]["steps"][0]["tool"], "navigate",
        "{run}"
    );

    let info = server
        .handle_message(request(
            4,
            "tools/call",
            json!({"name":"runtime_info","arguments":{}}),
        ))
        .await
        .unwrap();
    let calls = &info["result"]["structuredContent"]["operationalMetrics"]["workflowCalls"];
    assert_eq!(calls["compositeWorkflow"], 1, "{info}");
    assert_eq!(calls["mutation"], 0, "{info}");
}

#[tokio::test]
async fn http_workflow_runs_can_resume_from_their_saved_prefix() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("contact.json"),
        r#"{"name":"contact","inputs":{"visit":{"type":"boolean"}},"steps":[
            {"id":"first","tool":"navigate","when":{"$input":"visit"},"args":{"url":"https://example.test/"}},
            {"id":"second","tool":"navigate","when":{"$input":"visit"},"args":{"url":"https://example.test/"}}
        ]}"#,
    ).unwrap();
    let server = server(dir.path()).await;
    let context = types::RequestContext::new_for_test(
        PrincipalId::from_uuid(uuid!("10000000-0000-0000-0000-000000000031")),
        [
            Capability::BrowserMutate,
            Capability::IntentExecute,
            Capability::SessionRead,
        ],
        types::WireTimestamp::now() + Duration::from_mins(1),
    );
    let mut arguments = json!({
        "sessionId": SESSION, "pageId": PAGE, "workflow": "contact", "inputs": {"visit": false}
    });
    let first = server
        .run_http_workflow(context.clone(), arguments.clone())
        .await
        .unwrap();
    assert_eq!(first["status"], "completed", "{first}");
    assert!(first["runId"].is_string());
    server
        .handle_message(request(
            9,
            "initialize",
            json!({"protocolVersion":"2025-11-25","capabilities":{},
               "clientInfo":{"name":"test","version":"1"}}),
        ))
        .await
        .unwrap();
    arguments["runId"] = first["runId"].clone();
    arguments["from"] = json!("second");
    let resumed = server.run_http_workflow(context, arguments).await.unwrap();
    assert_eq!(resumed["runId"], first["runId"]);
    assert_eq!(resumed["steps"][0]["reused"], true);
    assert_eq!(resumed["steps"][0]["result"], first["steps"][0]["result"]);
    assert_eq!(resumed["steps"][1], first["steps"][1]);
}

// A single 50-item step with nested, skipped actions. Its structured result
// fits one frame but mirroring the same evidence as text does not.
fn large_batch(dir: &Path) -> Value {
    let write = |name: &str, file: Value| {
        std::fs::write(dir.join(format!("{name}.json")), file.to_string()).unwrap()
    };
    let steps = (0..20)
        .map(|index| {
            json!({
                "id":format!("open{index}"),"tool":"navigate",
                "when":{"$input":"visit"},"args":{"url":"https://example.com"}
            })
        })
        .collect::<Vec<_>>();
    write(
        "leaf",
        json!({"name":"leaf","inputs":{"visit":{"type":"boolean","default":false}},
          "steps":steps}),
    );
    write(
        "group",
        json!({"name":"group","inputs":{"values":{"type":"array","default":[1,2,3,4,5,6,7,8]}},
        "steps":[{"id":"group","workflow":"leaf","forEach":{"$input":"values"}}]}),
    );
    write(
        "large",
        json!({"name":"large","inputs":{"items":{"type":"array"}},
        "steps":[{"id":"batch","workflow":"group","forEach":{"$input":"items"}},
                 {"id":"bad","tool":"navigate"}],
        "outputs":{"last":{"$step":"batch","pointer":"/49/status"}}}),
    );
    json!({"workflow":"large","sessionId":SESSION,"pageId":PAGE,"inputs":{"items":vec![0;50]}})
}

#[tokio::test]
async fn a_large_workflow_still_returns_a_recoverable_receipt_over_stdio() {
    let dir = tempfile::tempdir().unwrap();
    let args = large_batch(dir.path());
    let server = server(dir.path()).await;
    let request = request(
        2,
        "tools/call",
        json!({"name":"workflow_run","arguments":args}),
    );
    let input = format!("{request}\n");
    let mut output = Vec::new();
    server.serve(input.as_bytes(), &mut output).await.unwrap();
    let response: Value = serde_json::from_slice(&output).unwrap();
    eprintln!("wire_bytes={}", output.len());
    assert!(output.len() <= 1024 * 1024);
    let result = &response["result"]["structuredContent"];
    assert_eq!(result["status"], "failed", "{}", response["error"]);
    assert_eq!(result["stoppedAt"], "bad");
    assert!(result["runId"].is_string());
    assert_eq!(result["truncated"], true);
    assert_eq!(result["pageDerived"], true);
    assert!(result["error"]["repair"]["action"].is_string());
    assert_eq!(response["result"]["isError"], true);
    let text = response["result"]["content"][0]["text"].as_str().unwrap();
    assert_eq!(serde_json::from_str::<Value>(text).unwrap(), *result);
}

#[tokio::test]
async fn workflow_provenance_survives_all_text_modes() {
    let dir = tempfile::tempdir().unwrap();
    write_files(dir.path());
    let server = server(dir.path()).await;
    for meta in [
        json!({}),
        json!({"cavi-ai.xyz/compactToolText":true}),
        json!({"cavi-ai.xyz/structuredOnly":true}),
    ] {
        let response = Box::pin(server.handle_message(request(
            3,
            "tools/call",
            json!({
                "name":"workflow_run","_meta":meta,"arguments":{"sessionId":SESSION,"pageId":PAGE,
                "workflow":"contact","inputs":{"url":"https://example.com"}}
            }),
        )))
        .await
        .unwrap();
        let result = &response["result"];
        assert_eq!(
            result["structuredContent"]["pageDerived"], true,
            "{response}"
        );
        if meta["cavi-ai.xyz/structuredOnly"] == true {
            assert_eq!(result["content"], json!([]));
        } else if meta["cavi-ai.xyz/compactToolText"] == true {
            assert!(result["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("structuredContent"));
        } else {
            let text: Value =
                serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
            assert_eq!(text["pageDerived"], true);
        }
    }
}

#[tokio::test]
async fn rerun_checks_scope_and_the_executed_prefix_before_dispatch() {
    let dir = tempfile::tempdir().unwrap();
    let write = |name: &str, value: Value| {
        std::fs::write(dir.path().join(format!("{name}.json")), value.to_string()).unwrap()
    };
    let child = json!({"name":"child","inputs":{"visit":{"type":"boolean"}},
        "steps":[{"id":"visit","tool":"navigate","when":{"$input":"visit"},"args":{"url":"https://example.com"}}]});
    let parent = json!({"name":"parent","inputs":{"visit":{"type":"boolean"},"finish":{"type":"boolean","default":false}},
        "steps":[{"id":"open","workflow":"child","args":{"visit":{"$input":"visit"}}},
                 {"id":"finish","tool":"navigate","when":{"$input":"finish"},"args":{"url":"https://example.com"}}]});
    write("child", child.clone());
    write("parent", parent.clone());
    let server = server(dir.path()).await;
    let mut args = json!({"workflow":"parent","inputs":{"visit":false}});
    let start = run(&server, args.clone()).await;
    let result = &start["result"]["structuredContent"];
    assert_eq!(result["status"], "completed", "{start}");
    args["runId"] = result["runId"].clone();
    args["from"] = json!("finish");
    args["pageId"] = json!(PAGE);
    args["sessionId"] = json!(SESSION);
    let refused = |response: Value| {
        assert_eq!(
            response["error"]["data"]["reason"], "workflowRun",
            "{response}"
        )
    };
    for field in ["pageId", "sessionId", "workflowId"] {
        let mut wrong = args.clone();
        wrong[field] = json!("40000000-0000-4000-8000-000000000004");
        refused(
            Box::pin(server.handle_message(request(
                3,
                "tools/call",
                json!({"name":"workflow_run","arguments":wrong}),
            )))
            .await
            .unwrap(),
        );
    }
    let mut changed = args.clone();
    changed["inputs"]["visit"] = json!(true);
    refused(run(&server, changed).await);
    let mut changed = parent.clone();
    changed["steps"][0]["continueOn"] = json!(["targetNotFound"]);
    write("parent", changed);
    refused(run(&server, args.clone()).await);
    write("parent", parent);
    let mut changed = child.clone();
    changed["steps"][0]["args"]["url"] = json!("https://example.com/new");
    write("child", changed);
    refused(run(&server, args.clone()).await);
    write("child", child);
    let repaired = run(&server, args.clone()).await;
    let repaired = &repaired["result"]["structuredContent"];
    assert_eq!(repaired["steps"][0]["reused"], true, "{repaired}");
    assert_eq!(repaired["workflowId"], result["workflowId"]);
    Box::pin(server.handle_message(request(4,"initialize",json!({"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"test","version":"1"}})))).await;
    refused(run(&server, args).await);
}

#[tokio::test]
async fn workflow_details_are_connection_local_paged_and_byte_bounded() {
    let dir = tempfile::tempdir().unwrap();
    let args = large_batch(dir.path());
    let connection = server(dir.path()).await;
    let first = run(&connection, args.clone()).await;
    let receipt = &first["result"]["structuredContent"];
    assert_eq!(receipt["outputs"]["last"], "completed");
    let uri = receipt["detailsUri"].as_str().unwrap();
    let lookup = request(3, "resources/read", json!({"uri":uri}));
    let other = server(dir.path()).await;
    assert!(other
        .handle_message(lookup.clone())
        .await
        .unwrap()
        .get("error")
        .is_some());
    let mut next = Some(uri.to_owned());
    let mut full = String::new();
    let mut pages = 0;
    while let Some(uri) = next {
        let page = read(&connection, &uri).await;
        assert_eq!(page["pageDerived"], true);
        full.push_str(page["chunk"].as_str().unwrap());
        next = page["nextUri"].as_str().map(str::to_owned);
        pages += 1;
        assert!(pages < 16);
    }
    let details: Value = serde_json::from_str(&full).unwrap();
    assert!(pages > 1);
    assert_eq!(details["runId"], receipt["runId"]);
    assert_eq!(details["steps"][0]["result"].as_array().unwrap().len(), 50);
    assert_eq!(
        details["steps"][1]["result"]["error"]["code"],
        receipt["error"]["code"]
    );
    let structured = request(
        4,
        "tools/call",
        json!({
        "name":"workflow_run","arguments":args,"_meta":{"cavi-ai.xyz/structuredOnly":true}}),
    );
    let reply = connection.handle_message(structured).await.unwrap();
    let result = &reply["result"]["structuredContent"];
    assert!(result.get("truncated").is_none());
    assert_eq!(result["steps"][0]["result"].as_array().unwrap().len(), 50);
    assert_eq!(result["outputs"], details["outputs"]);
    let runs = 8 * 1024 * 1024 / full.len();
    assert!(runs < 16);
    for _ in 2..runs {
        let next = run(&connection, args.clone()).await;
        assert!(next["result"]["structuredContent"]["detailsUri"].is_string());
    }
    assert!(connection
        .handle_message(lookup.clone())
        .await
        .unwrap()
        .get("result")
        .is_some());
    eprintln!(
        "retained_runs={runs} retained_content_bytes={}",
        runs * full.len()
    );
    let next = run(&connection, args).await;
    assert!(next["result"]["structuredContent"]["detailsUri"].is_string());
    assert!(connection
        .handle_message(lookup)
        .await
        .unwrap()
        .get("error")
        .is_some());
}

#[tokio::test]
async fn a_partially_executed_loop_cannot_restart_at_item_zero() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("item.json"),
        json!({"name":"item","inputs":{"visit":{"type":"boolean"}},
        "steps":[{"id":"open","tool":"navigate","when":{"$input":"visit"}}]})
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        dir.path().join("loop.json"),
        json!({"name":"loop","inputs":{"items":{"type":"array"}},
        "steps":[{"id":"send","workflow":"item","forEach":{"$input":"items"},
                  "args":{"visit":{"$item":""}}}]})
        .to_string(),
    )
    .unwrap();
    let server = server(dir.path()).await;
    let mut args = json!({"workflow":"loop","inputs":{"items":[false,true,false]}});
    let result = run(&server, args.clone()).await;
    let receipt = &result["result"]["structuredContent"];
    assert_eq!(receipt["steps"][0]["result"][0]["status"], "completed");
    assert_eq!(receipt["stoppedItem"], 1, "{result}");
    args["runId"] = receipt["runId"].clone();
    args["from"] = json!("send");
    let refused = run(&server, args).await;
    assert_eq!(
        refused["error"]["data"]["reason"], "workflowRun",
        "{refused}"
    );
}
