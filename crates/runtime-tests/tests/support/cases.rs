//! Browser behavior cases on minimal local pages, run against every engine
//! through the production MCP server.

use serde_json::{json, Value};

use super::rig::{assert_node, find_node, strings_under, targets_under, Live, Rig};
use test_site::{FixtureSite, Route};

/// Invokes `$each! { case, ... }` with every case both engines run, then any
/// engine-specific `$extra` cases. Each engine's suite expands this one list.
#[allow(unused_macros)]
macro_rules! every_case {
    ($each:ident $(, $extra:ident)* $(,)?) => {
        $each! {
            hidden_subtrees_do_not_spend_the_node_budget,
            snapshot_target_scopes_the_tree,
            workflow_start_reports_the_settled_page,
            observe_after_navigate_includes_late_content,
            accessible_names_are_computed,
            form_labels_exclude_their_own_control_contents,
            plain_click_reports_a_completed_download,
            secret_words_are_not_secrets,
            scheme_like_text_is_page_text,
            disclosed_credentials_are_withheld,
            large_dom_link_resolves_for_intent_follow,
            redacted_page_fields_do_not_block_actions,
            snapshot_budget_keeps_ancestors_of_kept_nodes,
            containers_are_not_named_from_content,
            type_text_reaches_the_visible_duplicate,
            intent_follow_clicks_the_visible_duplicate,
            snapshot_scopes_to_a_named_list,
            scoped_snapshot_targets_act_on_the_scoped_element,
            snapshot_scoped_behind_a_modal_reports_the_dialog,
            snapshot_targets_act_on_the_described_element,
            snapshot_targets_cover_widget_items,
            snapshot_target_types_into_a_slot_labelled_field,
            snapshot_targets_resolve_beside_a_modal_dialog,
            type_text_enter_reports_the_settled_page,
            type_text_types_into_a_field_that_takes_only_real_input,
            multi_line_controls_keep_typed_line_breaks,
            type_text_enter_accepts_a_reformatted_landed_field,
            intent_follow_post_state_shows_the_settled_page,
            type_text_enter_reports_the_rewritten_url,
            intent_follow_post_state_waits_for_fetched_content,
            intent_follow_waits_for_a_late_data_request,
            settles_beside_class_churn,
            settles_beside_text_churn,
            settles_beside_moving_children,
            settles_beside_combined_churn,
            settle_cap_trace_names_the_churn,
            network_tracking_survives_a_heavy_page,
            browser_events_survive_a_request_burst,
            type_text_enter_reports_a_late_title,
            type_text_enter_waits_for_a_landed_response,
            navigate_settles_on_a_polling_page,
            navigate_ignores_requests_the_navigation_cancelled,
            type_text_enter_reports_a_keydown_navigation_at_once,
            actions_wait_for_a_late_target,
            actions_fail_a_missing_target_within_one_bound,
            click_refuses_a_covered_target,
            typing_under_a_dialog_reports_obscured,
            locate_miss_marks_a_hidden_control,
            covered_intent_names_the_covering_dialog,
            omitted_controls_need_a_whole_tree,
            hidden_state_holds_for_a_removed_control,
            text_wait_follows_a_replaced_target,
            intent_follow_reports_a_dialog_that_opened,
            dismiss_completes_when_a_same_named_control_appears,
            unhinted_dismiss_names_the_open_dialog,
            shadow_root_controls_act_from_snapshot_targets,
            navigate_waits_for_late_scripts,
            page_titles_withhold_disclosed_credentials,
            observation_carries_each_text_once,
            compact_agent_evidence_preserves_journal_diagnostics,
            sign_in_fields_show_their_labels,
            placeholder_named_fields_get_snapshot_targets,
            concurrent_sessions_each_keep_their_own_page,
            a_page_stuck_navigating_closes,
            a_copied_control_resolves_apart_from_its_original,
            concurrent_scoped_snapshots_resolve_their_own_targets,
            fill_clears_controls_the_form_snapshot_cannot_name,
            typing_follows_focus_into_a_swapped_editor,
            type_text_rejects_noneditable_controls_before_dispatch,
            dismiss_closes_an_overlay_framed_from_another_site,
            snapshot_lists_controls_inside_a_frame_from_another_site,
            scoped_snapshot_reads_a_frame_from_another_site,
            intent_fill_types_inside_a_frame_from_another_site,
            wait_for_reaches_into_a_frame_from_another_site,
            form_snapshot_targets_reach_an_unnamed_frame,
            identical_frames_from_another_site_keep_their_own_targets,
            sandboxed_frames_list_and_act,
            a_main_frame_miss_names_the_frame_holding_the_target,
            a_click_lands_inside_a_bordered_frame_from_another_site,
            framed_pointer_checks_parent_overlays,
            framed_pointer_respects_frame_transforms,
            a_bounded_snapshot_lists_frames_in_document_order,
            snapshot_frame_owners_ignore_nested_frames_with_the_same_name,
            a_click_lands_inside_a_frame_from_another_site_below_the_fold,
            snapshot_lists_controls_inside_an_untitled_frame_from_another_site,
            download_starts_inside_a_frame_from_another_site,
            nested_frames_from_other_sites_list_and_act,
            a_download_from_a_covered_control_fails_obscured,
            a_submit_landing_on_a_code_field_asks_for_the_code,
            a_split_code_takes_one_character_per_box,
            a_wrong_code_fails_without_echoing_it,
            a_completed_form_and_submit_attach_a_compact_screenshot,
            screenshots_and_submits_carry_the_caller_key,
            iframe_scoped_targets_reach_the_second_frame,
            iframe_scoped_snapshot_descends_into_child_frames,
            scoped_snapshot_frame_targets_reach_the_second_frame,
            scoped_snapshot_targets_preserve_parent_frame_paths,
            scoped_snapshot_in_frame_descends_into_child_frames,
            password_manager_fill_never_touches_the_field,
            password_manager_fill_requires_the_session_opt_in,
            password_manager_fill_completes_on_a_field_the_manager_filled,
            password_manager_fill_keeps_distinct_form_owners_separate,
            set_text_closes_a_frame_menu_that_takes_the_fields_focus,
            a_split_code_with_one_named_box_takes_the_code,
            a_code_field_that_submits_itself_completes,
            a_fill_only_code_requires_readback,
            leaving_a_split_code_step_early_fails_verification,
            disappearing_unnamed_code_boxes_require_a_verified_outcome,
            named_dismissal_checks_its_own_dialog,
            named_dismissal_rejects_multiple_associated_dialogs,
            select_one_picks_the_exact_option_of_an_aria_combobox,
            editable_regions_read_back_their_typed_text,
            type_text_replaces_a_prefilled_value,
            an_exact_name_outranks_one_with_a_required_marker,
            complete_form_honors_a_field_ordinal,
            text_boxes_pick_a_suggestion_without_a_role,
            a_combobox_without_the_value_lists_its_options,
            select_one_does_not_submit_a_search_field,
            select_one_does_not_verify_an_uncommitted_search_result,
            select_one_refuses_ambiguous_roleless_live_rows,
            select_one_leaves_existing_shadow_controls_alone,
            a_phone_field_is_a_text_box,
            a_custom_select_reads_and_verifies_its_shown_value,
            a_checked_box_satisfies_its_required_group,
            a_file_slot_reports_the_file_its_row_shows,
            a_snapshot_target_survives_a_sibling_losing_its_name,
            activating_a_control_that_removes_itself_completes,
            activating_a_control_that_navigates_completes,
            a_shown_value_reads_back_with_its_own_spacing,
            a_combobox_waits_through_its_loading_row,
            a_combobox_presses_an_option_that_moves_as_it_is_read,
            concurrent_selections_on_one_page_land_their_own_options,
            an_unconfirmed_choice_reports_the_shown_value,
            a_chosen_button_reads_as_checked,
            screenshots_name_their_session_and_page,
            a_fill_form_workflow_fills_and_submits,
            an_extract_page_workflow_reads_the_fields,
            $($extra,)*
        }
    };
}
#[allow(unused_imports)]
pub(crate) use every_case;

const HIDDEN_NODES: usize = 3000;

/// A completed form fill or submit that asks for a screenshot carries one,
/// at most 1280 px on its longest side; one that does not ask carries none.
pub async fn a_completed_form_and_submit_attach_a_compact_screenshot(rig: &Rig) {
    let form = page(
        "Form",
        r#"<form method="post" action="/sent"><label>Name <input id="name"></label>
        <button type="submit">Send</button></form>"#,
    );
    let site = FixtureSite::spawn(vec![
        ("/form", Route::Html(form)),
        (
            "/sent",
            Route::Html(page("Sent", "<main><h1>Sent</h1></main>")),
        ),
    ])
    .await;
    let screenshots = |result: &Value| -> Vec<Value> {
        result["evidence"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|item| item["kind"] == "screenshot")
            .cloned()
            .collect()
    };
    let compact = |result: &Value| {
        assert_eq!(result["status"], "completed", "{result}");
        let shots = screenshots(result);
        assert_eq!(shots.len(), 1, "{result}");
        let (width, height) = (
            shots[0]["width"].as_u64().unwrap_or(0),
            shots[0]["height"].as_u64().unwrap_or(0),
        );
        assert!(
            width > 0 && height > 0 && width.max(height) <= 1280,
            "{width}x{height}"
        );
    };
    let fill = |screenshot: bool| {
        json!({"purpose":"enter the name","screenshot":screenshot,
               "fields":[{"name":"Name","purpose":"name",
                          "value":{"kind":"setText","value":"Ada"},
                          "hints":{"role":"textbox","accessibleName":"Name"}}]})
    };
    let live = Live::open(rig, &site.url("/form")).await;

    let plain = live.call("intent_complete_form", fill(false)).await;
    assert_eq!(plain["status"], "completed", "{plain}");
    assert!(screenshots(&plain).is_empty(), "{plain}");
    compact(&live.call("intent_complete_form", fill(true)).await);
    compact(
        &live
            .call(
                "intent_submit_and_verify",
                json!({"purpose":"send the form","screenshot":true,
                       "hints":{"role":"button","accessibleName":"Send"},
                       "expectedState":{"condition":{"kind":"url",
                           "matcher":{"kind":"contains","value":"/sent"}},"timeoutMs":5000}}),
            )
            .await,
    );
    live.close().await;
}

/// A `callerKey` given to `workflow_start` ties each screenshot and submit
/// result to the caller's job, with the page URL and the image digest.
pub async fn screenshots_and_submits_carry_the_caller_key(rig: &Rig) {
    let form = page(
        "Form",
        r#"<form method="post" action="/sent"><button type="submit">Send</button></form>"#,
    );
    let site = FixtureSite::spawn(vec![
        ("/form", Route::Html(form)),
        (
            "/sent",
            Route::Html(page("Sent", "<main><h1>Sent</h1></main>")),
        ),
    ])
    .await;
    let shot_of = |result: &Value| -> Value {
        result["evidence"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|item| item["kind"] == "screenshot")
            .cloned()
            .unwrap_or_else(|| panic!("no screenshot: {result}"))
    };
    let started = rig
        .tool(
            "workflow_start",
            json!({"profile":"site-regressions","url":site.url("/form"),"callerKey":"job-7"}),
        )
        .await;
    let live = Live::started(rig, started);

    let shot = live
        .call("screenshot", json!({"saveAs":"job-7-form.png"}))
        .await;
    assert_eq!(shot["status"], "completed", "{shot}");
    let evidence = shot_of(&shot);
    assert_eq!(
        shot["evidenceKey"],
        json!({"callerKey":"job-7","url":site.url("/form"),"sha256":evidence["sha256"]}),
        "{shot}"
    );
    assert_eq!(shot["savedTo"], "job-7-form.png", "{shot}");
    let saved = std::fs::read(rig.storage_root().join("downloads/job-7-form.png")).unwrap();
    assert_eq!(Some(saved.len() as u64), evidence["bytes"].as_u64());
    let again = live
        .call("screenshot", json!({"saveAs":"job-7-form.png"}))
        .await;
    assert_eq!(
        again["status"], "failed",
        "an existing file is kept: {again}"
    );

    let submitted = live
        .call(
            "intent_submit_and_verify",
            json!({"purpose":"send the form","screenshot":true,
                   "hints":{"role":"button","accessibleName":"Send"},
                   "expectedState":{"condition":{"kind":"url",
                       "matcher":{"kind":"contains","value":"/sent"}},"timeoutMs":5000}}),
        )
        .await;
    assert_eq!(submitted["status"], "completed", "{submitted}");
    assert_eq!(
        submitted["evidenceKey"],
        json!({"callerKey":"job-7","url":site.url("/sent"),"sha256":shot_of(&submitted)["sha256"]}),
        "{submitted}"
    );
    live.close().await;
}

pub async fn form_labels_exclude_their_own_control_contents(rig: &Rig) {
    let site = FixtureSite::spawn(vec![("/labels", Route::Html(page("Labels", r#"
        <label>Shipping method
          <select id="shipping"><option value="slow">Economy</option><option value="fast">Express</option></select>
        </label>
        <label for="team">Team</label><select id="team"><option value="one">Design</option><option value="two">Engineering</option></select>
        <label>Comment<textarea id="comment">Existing draft</textarea></label>
        <label for="person">Account</label><label for="person">owner</label><input id="person">
        <label>Delivery<br>window<select><option value="morning">Morning</option><option value="evening">Evening</option></select></label>
        <label>Case<span style="display:block">title</span><input></label>
    "#)))]).await;
    let live = Live::open(rig, &site.url("/labels")).await;
    let snapshot = live.call("form_snapshot", json!({})).await;
    let controls = snapshot["unownedControls"]
        .as_array()
        .expect("unowned controls")
        .clone();
    for (name, action) in [
        (
            "Shipping method",
            json!({"kind":"selectOne","value":"fast"}),
        ),
        ("Team", json!({"kind":"selectOne","value":"two"})),
        ("Comment", json!({"kind":"setText","value":"Updated note"})),
        ("Account owner", json!({"kind":"setText","value":"Riley"})),
        (
            "Delivery window",
            json!({"kind":"selectOne","value":"evening"}),
        ),
        ("Case title", json!({"kind":"setText","value":"Draft"})),
    ] {
        let control = controls
            .iter()
            .find(|c| c["accessibleName"] == name)
            .unwrap_or_else(|| panic!("missing label {name}: {snapshot}"));
        let result = live
            .call(
                "control_action",
                json!({"target":control["target"],"action":action}),
            )
            .await;
        assert_eq!(result["status"], "completed", "{name}: {result}");
    }
    live.close().await;
}

pub async fn plain_click_reports_a_completed_download(rig: &Rig) {
    let site = FixtureSite::spawn(vec![
        (
            "/exports",
            Route::Html(page(
                "Exports",
                r#"<a href="/export.txt" download="export.txt">Export notes</a>
                <a href="/revised.txt" download="export.txt">Export revised notes</a>"#,
            )),
        ),
        (
            "/export.txt",
            Route::Raw {
                content_type: "text/plain",
                body: "saved notes".into(),
            },
        ),
        (
            "/revised.txt",
            Route::Raw {
                content_type: "text/plain",
                body: "revised exported notes".into(),
            },
        ),
    ])
    .await;
    let live = Live::open(rig, &site.url("/exports")).await;
    for (name, content) in [
        ("Export notes", "saved notes"),
        ("Export revised notes", "revised exported notes"),
    ] {
        let result = live
            .call(
                "click",
                json!({"target":{"role":"link","accessibleName":name}}),
            )
            .await;
        assert_eq!(result["status"], "completed", "{result}");
        let download = result["evidence"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["kind"] == "download")
            .expect("completed download evidence");
        assert_eq!(download["filename"], "export.txt");
        assert_eq!(download["bytes"], content.len());
    }
    live.close().await;
}

fn page(title: &str, body: &str) -> String {
    format!("<!doctype html><html><head><meta charset=utf-8><title>{title}</title></head><body>{body}</body></html>")
}

/// Needs a runtime holding both engines: each session runs on the engine it
/// chose, and both keep answering while the other is open.
pub async fn sessions_run_on_the_engine_they_choose(rig: &Rig) {
    let site = FixtureSite::spawn(vec![(
        "/side",
        Route::Html(page("Side by side", "<h1>Side by side</h1>")),
    )])
    .await;
    let chromium = Live::open_on_engine(rig, &site.url("/side"), "chromium").await;
    let firefox = Live::open_on_engine(rig, &site.url("/side"), "firefox").await;
    for (live, engine) in [(&chromium, "chromium"), (&firefox, "firefox")] {
        let report = rig
            .tool("session_capabilities", json!({"sessionId":live.session_id}))
            .await;
        assert_eq!(report["engine"], engine, "{report}");
        assert_eq!(report["connection"], "connected", "{report}");
        let snapshot = live.snapshot(json!({})).await;
        assert_node(&snapshot, "heading", Some("Side by side"));
    }
    chromium.close().await;
    firefox.close().await;
}

fn hidden_menu() -> String {
    let mut menu = String::from(r#"<div style="display:none">"#);
    for index in 0..HIDDEN_NODES {
        menu.push_str(&format!(r##"<a href="#m{index}">Menu {index}</a>"##));
    }
    menu.push_str("</div>");
    menu
}

fn feed_page() -> String {
    let mut items = String::new();
    for index in 0..30 {
        items.push_str(&format!(
            r#"<li aria-label="Feed post"><p>Post {index}</p></li>"#
        ));
    }
    page(
        "Feed",
        &format!(
            r#"<header><nav aria-label="Primary"><a href="/home">Home</a></nav>{}</header><main><ul>{items}</ul></main>"#,
            hidden_menu()
        ),
    )
}

async fn feed_site() -> FixtureSite {
    FixtureSite::spawn(vec![("/feed", Route::Html(feed_page()))]).await
}

/// Hidden subtrees spend no node budget: the default `workflow_observe` and
/// a 120-node `a11y_snapshot` reach `main` and its list items.
pub async fn hidden_subtrees_do_not_spend_the_node_budget(rig: &Rig) {
    let site = feed_site().await;
    let live = Live::open(rig, &site.url("/feed")).await;
    let observed = live.observe(json!({})).await;
    assert_node(&observed, "main", None);
    assert_node(&observed, "listitem", Some("Feed post"));
    let snapshot = live.snapshot(json!({"maxNodes":120})).await;
    assert_node(&snapshot, "main", None);
    assert_node(&snapshot, "listitem", Some("Feed post"));
    live.close().await;
}

/// An `a11y_snapshot` scoped to `{role: main}` holds no `banner`, and a scope
/// naming no region fails `targetNotFound`.
pub async fn snapshot_target_scopes_the_tree(rig: &Rig) {
    let site = feed_site().await;
    let live = Live::open(rig, &site.url("/feed")).await;
    let scoped = live.snapshot(json!({"target":{"role":"main"}})).await;
    assert_eq!(scoped["status"], "completed", "scoped snapshot: {scoped}");
    assert_node(&scoped, "main", None);
    assert!(
        find_node(&scoped, "banner", None).is_none(),
        "a banner node leaked into the main-scoped snapshot: {scoped}"
    );
    let missing = live
        .snapshot(json!({"target":{"role":"main","accessibleName":"no-such-region"}}))
        .await;
    assert_eq!(
        missing["error"]["code"], "targetNotFound",
        "unknown target did not return targetNotFound: {missing}"
    );
    live.close().await;
}

/// A page that redirects to a login page which replaces itself back: the
/// `workflow_start` result reports the final URL and title.
pub async fn workflow_start_reports_the_settled_page(rig: &Rig) {
    let login = page(
        "Login",
        r#"<h1>Login</h1><script>setTimeout(() => location.replace("/feed"), 200);</script>"#,
    );
    let site = FixtureSite::spawn(vec![
        (
            "/feed",
            Route::RedirectOnce {
                to: "/login?next=/feed".into(),
                then: page("Feed", "<main><h1>Feed</h1></main>"),
            },
        ),
        ("/login", Route::Html(login)),
    ])
    .await;
    let live = Live::open(rig, &site.url("/feed")).await;
    let mut urls = Vec::new();
    let mut titles = Vec::new();
    strings_under(&live.started, "url", &mut urls);
    strings_under(&live.started, "title", &mut titles);
    assert!(
        urls.iter().any(|url| url.ends_with("/feed")),
        "workflow_start did not report the feed URL: {}",
        live.started
    );
    assert!(
        !urls.iter().any(|url| url.contains("/login")),
        "workflow_start reported the login URL: {}",
        live.started
    );
    assert!(
        titles.contains(&"Feed") && !titles.contains(&"Login"),
        "workflow_start did not report the feed title: {}",
        live.started
    );
    live.close().await;
}

/// A page's service worker installs, and a later navigation that starts the
/// stopped worker completes.
pub async fn a_navigation_that_starts_a_service_worker_completes(rig: &Rig) {
    const WORKER: &str = r#"const instance = crypto.randomUUID();
self.addEventListener("install", () => self.skipWaiting());
self.addEventListener("activate", (event) => event.waitUntil(self.clients.claim()));
self.addEventListener("fetch", (event) => {
    const path = new URL(event.request.url).pathname;
    if (path === "/worker-instance") {
        event.respondWith(new Response(instance));
    } else if (path === "/next" && event.request.mode === "navigate") {
        event.respondWith(new Response(`<!doctype html><title>Next</title>
            <main><h1></h1></main><script>
                const previous = sessionStorage.getItem("worker-instance");
                document.querySelector("h1").textContent =
                    previous && previous !== ${JSON.stringify(instance)}
                        ? "Worker restarted" : "Worker did not restart";
            </script>`, { headers: { "Content-Type": "text/html" } }));
    }
});"#;
    let host = page(
        "Host",
        r#"<p id="state">waiting</p><script>
            async function prepare() {
                await navigator.serviceWorker.register("/sw.js");
                if (!navigator.serviceWorker.controller) {
                    await new Promise((resolve) => {
                        navigator.serviceWorker.addEventListener("controllerchange", resolve, { once: true });
                    });
                }
                const response = await fetch("/worker-instance");
                if (!response.ok) throw new Error("worker instance unavailable");
                sessionStorage.setItem("worker-instance", await response.text());
                document.getElementById("state").textContent = "ready";
            }
            prepare().catch((error) => { document.getElementById("state").textContent = "failed: " + error; });
        </script>"#,
    );
    let site = FixtureSite::spawn(vec![
        ("/host", Route::Html(host)),
        (
            "/sw.js",
            Route::Raw {
                content_type: "text/javascript",
                body: WORKER.into(),
            },
        ),
    ])
    .await;
    let live = Live::open(rig, &site.url("/host")).await;
    let ready = live
        .call(
            "wait_for",
            json!({
                "condition":{"kind":"text","target":{"css":"#state"},
                             "matcher":{"kind":"exact","value":"ready"}},
                "timeoutMs":10000
            }),
        )
        .await;
    assert_eq!(
        ready["status"], "completed",
        "the page did not record its active worker: {ready}"
    );
    // Chromium stops a worker after 30 s idle, so the next navigation starts it.
    tokio::time::sleep(std::time::Duration::from_secs(35)).await;
    let next_url = site.url("/next");
    let navigated = live.call("navigate", json!({"url":next_url})).await;
    assert_eq!(navigated["status"], "completed", "navigate: {navigated}");
    let mut urls = Vec::new();
    strings_under(&navigated, "url", &mut urls);
    assert!(
        urls.contains(&next_url.as_str()),
        "navigate did not reach the worker's page: {navigated}"
    );
    let observed = live.observe(json!({})).await;
    assert_node(&observed, "heading", Some("Worker restarted"));
    live.close().await;
}

/// Content a script inserts after load is in the first `workflow_observe`
/// after `navigate`.
pub async fn observe_after_navigate_includes_late_content(rig: &Rig) {
    let late = page(
        "Late",
        r#"<div id="root"><p id="tick">loading</p></div><script>
            // A loader keeps mutating the document until the content lands.
            let ticks = 0;
            const loader = setInterval(() => {
              document.getElementById("tick").textContent = "loading " + ++ticks;
              if (ticks < 8) return;
              clearInterval(loader);
              document.getElementById("root").innerHTML =
                "<main><h1>Late content</h1><button>Late action</button></main>";
            }, 100);
        </script>"#,
    );
    let site = FixtureSite::spawn(vec![
        ("/blank", Route::Html(page("Blank", "<p>Blank</p>"))),
        ("/late", Route::Html(late)),
    ])
    .await;
    let live = Live::open(rig, &site.url("/blank")).await;
    let navigated = live
        .call("navigate", json!({"url":site.url("/late")}))
        .await;
    assert_eq!(navigated["status"], "completed", "navigate: {navigated}");
    let observed = live.observe(json!({})).await;
    assert_node(&observed, "button", Some("Late action"));
    assert_node(&observed, "heading", Some("Late content"));
    live.close().await;
}

/// Controls named only by an svg `<title>`, a two-id `aria-labelledby`, a
/// placeholder, nested spans or an image `alt` get that name and act by it.
pub async fn accessible_names_are_computed(rig: &Rig) {
    let body = r##"
        <button><svg width="16" height="16"><title>Close dialog</title><path d="M0 0h16v16z"/></svg></button>
        <span id="first">First</span> <span id="second">Second</span>
        <button aria-labelledby="first second"></button>
        <input placeholder="Search">
        <h1><span>Nested</span><span> heading</span></h1>
        <a href="#home"><img alt="Home page" width="16" height="16"src="data:image/gif;base64,R0lGODlhAQABAAAAACH5BAEKAAEALAAAAAABAAEAAAICTAEAOw=="></a>"##;
    let site = FixtureSite::spawn(vec![("/names", Route::Html(page("Names", body)))]).await;
    let live = Live::open(rig, &site.url("/names")).await;
    let snapshot = live.snapshot(json!({})).await;
    assert_node(&snapshot, "button", Some("Close dialog"));
    assert_node(&snapshot, "button", Some("First Second"));
    assert_node(&snapshot, "textbox", Some("Search"));
    assert_node(&snapshot, "heading", Some("Nested heading"));
    assert_node(&snapshot, "link", Some("Home page"));
    // Every target the snapshot returns resolves for the action that fits
    // its role. The page's controls are inert, so acting is harmless.
    let mut targets = Vec::new();
    targets_under(&snapshot, &mut targets);
    assert!(targets.len() >= 4, "snapshot targets: {snapshot}");
    for (role, target) in targets {
        let (tool, extra) = if role == "textbox" {
            (
                "type_text",
                json!({"target":target,"value":"x","clearFirst":true}),
            )
        } else {
            ("click", json!({"target":target}))
        };
        let result = live.call(tool, extra).await;
        assert_eq!(
            result["status"], "completed",
            "{tool} on the snapshot target {target}: {result}"
        );
    }
    let typed = live
        .call(
            "type_text",
            json!({"target":{"role":"textbox","accessibleName":"Search"},
                   "value":"bobby","clearFirst":true}),
        )
        .await;
    assert_eq!(typed["status"], "completed", "type_text: {typed}");
    live.close().await;
}

/// Words like "token", "credential" and "password" in page text are not
/// secret material: the page is observed and actions on it succeed.
pub async fn secret_words_are_not_secrets(rig: &Rig) {
    let body = r#"
        <p>Manage your token and credential settings.</p>
        <a href="/reset">Forgot password?</a>
        <input placeholder="Search">"#;
    let site = FixtureSite::spawn(vec![("/words", Route::Html(page("Words", body)))]).await;
    let live = Live::open(rig, &site.url("/words")).await;
    let snapshot = live.snapshot(json!({})).await;
    assert_node(&snapshot, "link", Some("Forgot password?"));
    let typed = live
        .call(
            "type_text",
            json!({"target":{"role":"textbox","accessibleName":"Search"},
                   "value":"bobby","clearFirst":true}),
        )
        .await;
    assert_eq!(typed["status"], "completed", "type_text: {typed}");
    live.close().await;
}

/// Page text shaped like `word: more words` is free text, not a URL with the
/// scheme `word:`: the snapshot reports it and the companion stays connected.
pub async fn scheme_like_text_is_page_text(rig: &Rig) {
    let body = "<main><h1>Notes</h1><p>note: read this</p><p>Status:online</p></main>";
    let site = FixtureSite::spawn(vec![("/note", Route::Html(page("Note", body)))]).await;
    let live = Live::open(rig, &site.url("/note")).await;
    for attempt in ["first", "second"] {
        let snapshot = live.snapshot(json!({})).await;
        assert_eq!(
            snapshot["status"], "completed",
            "{attempt} snapshot: {snapshot}"
        );
        let text = snapshot.to_string();
        assert!(
            text.contains("note: read this") && text.contains("Status:online"),
            "{attempt} snapshot lacks the page text: {snapshot}"
        );
    }
    live.close().await;
}

const BEARER_TOKEN: &str = "Zx9Kq2Lm7Rt4Vw8Yb3Nc6Hd1Jf5Gs0Ae2PuXo7Ti";
const PEM_BODY: &str = "MIIEowIBAAKCAQEAx7Qk2LmZr9VtW4YbNc6HdJf5GsAePuXo7TiKq";

/// Text that discloses a credential (a bearer header value, a PEM private
/// key) is never in a result.
pub async fn disclosed_credentials_are_withheld(rig: &Rig) {
    assert_eq!(BEARER_TOKEN.len(), 40);
    let body = format!(
        r#"<h2>Authorization: Bearer {BEARER_TOKEN}</h2>
        <pre>-----BEGIN RSA PRIVATE KEY-----
{PEM_BODY}
-----END RSA PRIVATE KEY-----</pre>
        <input placeholder="Search">"#
    );
    let site = FixtureSite::spawn(vec![("/leak", Route::Html(page("Leak", &body)))]).await;
    let live = Live::open(rig, &site.url("/leak")).await;
    let started = live.started.to_string();
    let snapshot = live.snapshot(json!({})).await;
    let observed = live.observe(json!({})).await;
    for (what, result) in [
        ("workflow_start", started),
        ("a11y_snapshot", snapshot.to_string()),
        ("workflow_observe", observed.to_string()),
    ] {
        assert!(
            !result.contains(BEARER_TOKEN),
            "{what} exposed the bearer token: {result}"
        );
        assert!(
            !result.contains(PEM_BODY),
            "{what} exposed the private key body: {result}"
        );
    }
    live.close().await;
}

fn large_page(visible: usize, after: &str) -> String {
    let mut body = String::from(r#"<div style="display:none">"#);
    for index in 0..HIDDEN_NODES {
        body.push_str(&format!(r##"<a href="#h{index}">Hidden {index}</a>"##));
    }
    body.push_str("</div><main>");
    for index in 0..visible {
        body.push_str(&format!("<button>Item {index}</button>"));
    }
    body.push_str(after);
    body.push_str("</main>");
    page("Large", &body)
}

/// `intent_follow` resolves a link that follows thousands of hidden and more
/// than 4096 visible nodes.
pub async fn large_dom_link_resolves_for_intent_follow(rig: &Rig) {
    let site = FixtureSite::spawn(vec![
        (
            "/jobs",
            Route::Html(large_page(4500, r#"<a href="/all">Show all</a>"#)),
        ),
        (
            "/all",
            Route::Html(page("All", "<main><h1>All jobs</h1></main>")),
        ),
    ])
    .await;
    let live = Live::open(rig, &site.url("/jobs")).await;
    let followed = live
        .call(
            "intent_follow",
            json!({
                "purpose":"Open the full collection",
                "hints":{"role":"link","accessibleName":"Show all"},
                "expectedDestination":{
                    "condition":{"kind":"url","matcher":{"kind":"contains","value":"/all"}},
                    "timeoutMs":15000
                }
            }),
        )
        .await;
    assert_eq!(followed["status"], "completed", "intent_follow: {followed}");
    live.close().await;
}

/// A target absent from a page larger than the Firefox candidate cap fails
/// `resourceExhausted` naming the truncation. Firefox only.
pub async fn oversized_page_reports_truncation_not_target_not_found(rig: &Rig) {
    let site = FixtureSite::spawn(vec![("/jobs", Route::Html(large_page(4500, "")))]).await;
    let live = Live::open(rig, &site.url("/jobs")).await;
    let followed = live
        .call(
            "intent_follow",
            json!({
                "purpose":"Open the full collection",
                "hints":{"role":"link","accessibleName":"Show all"},
                "expectedDestination":{
                    "condition":{"kind":"url","matcher":{"kind":"contains","value":"/all"}},
                    "timeoutMs":5000
                }
            }),
        )
        .await;
    assert_eq!(
        followed["error"]["code"], "resourceExhausted",
        "intent_follow on an oversized page: {followed}"
    );
    let message = followed["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("truncated"),
        "the error does not name the truncation: {followed}"
    );
    live.close().await;
}

const TRACKING_ID: &str = "Zx9Kq2Lm7Rt4Vw8Yb3Nc6Hd1Jf5Gs0Ae2PuXo7Ti9QaB4cDe";
const CSRF_TOKEN: &str = "Qm41ZzK2xP9vLr7TnW3bYc8Hd5Jf6GsA";

/// A page field that matches the secret rule is redacted, and actions on the
/// page proceed without exposing it.
pub async fn redacted_page_fields_do_not_block_actions(rig: &Rig) {
    assert_eq!(TRACKING_ID.len(), 48);
    let body = format!(
        r#"<main>
        <p>Tracking <span>{TRACKING_ID}</span></p>
        <p><span>Session token:</span><span>k8Qm41ZzK2</span></p>
        <form><input type="hidden" name="csrfToken" value="{CSRF_TOKEN}">
        <input placeholder="Search"></form>
        <a href="/all">Show all</a></main>"#
    );
    let site = FixtureSite::spawn(vec![
        ("/tracked", Route::Html(page("Tracked", &body))),
        (
            "/all",
            Route::Html(page("All", "<main><h1>All results</h1></main>")),
        ),
    ])
    .await;
    let live = Live::open(rig, &site.url("/tracked")).await;
    let typed = live
        .call(
            "type_text",
            json!({"target":{"role":"textbox","accessibleName":"Search"},
                   "value":"bobby","clearFirst":true}),
        )
        .await;
    assert_eq!(typed["status"], "completed", "type_text: {typed}");
    let typed_text = typed.to_string();
    for secret in [TRACKING_ID, CSRF_TOKEN, "k8Qm41ZzK2"] {
        assert!(
            !typed_text.contains(secret),
            "type_text exposed page secret material: {typed}"
        );
    }
    let followed = live
        .call(
            "intent_follow",
            json!({
                "purpose":"Open every result",
                "hints":{"role":"link","accessibleName":"Show all"},
                "expectedDestination":{
                    "condition":{"kind":"url","matcher":{"kind":"contains","value":"/all"}},
                    "timeoutMs":15000
                }
            }),
        )
        .await;
    assert_eq!(followed["status"], "completed", "intent_follow: {followed}");
    live.close().await;
}

/// A snapshot bounded by `maxNodes` keeps the ancestors of every node it
/// keeps and reports `truncated`.
pub async fn snapshot_budget_keeps_ancestors_of_kept_nodes(rig: &Rig) {
    let mut buttons = String::new();
    for index in 0..200 {
        buttons.push_str(&format!("<button>Item {index}</button>"));
    }
    let body =
        format!(r#"<header><a href="/home">Home</a></header><main><div>{buttons}</div></main>"#);
    let site = FixtureSite::spawn(vec![("/deep", Route::Html(page("Deep", &body)))]).await;
    let live = Live::open(rig, &site.url("/deep")).await;
    let snapshot = live.snapshot(json!({"maxNodes":60})).await;
    assert_node(&snapshot, "main", None);
    assert_node(&snapshot, "button", Some("Item 0"));
    assert!(
        find_node(&snapshot, "button", Some("Item 199")).is_none(),
        "the snapshot was not bounded by maxNodes: {snapshot}"
    );
    assert!(
        snapshot.to_string().contains(r#""truncated":true"#),
        "the snapshot does not report truncation: {snapshot}"
    );
    live.close().await;
}

fn nodes_with_role<'a>(value: &'a Value, role: &str, out: &mut Vec<&'a Value>) {
    match value {
        Value::Object(map) => {
            if map.get("role").and_then(Value::as_str) == Some(role) {
                out.push(value);
            }
            map.values()
                .for_each(|child| nodes_with_role(child, role, out));
        }
        Value::Array(items) => items
            .iter()
            .for_each(|child| nodes_with_role(child, role, out)),
        _ => {}
    }
}

/// Landmarks, lists and forms are not named from their content; list items
/// keep their text.
pub async fn containers_are_not_named_from_content(rig: &Rig) {
    let body = r#"<header>Site banner text</header>
        <nav>Navigation words <a href="/a">Alpha</a></nav>
        <main><p>Main body words</p>
          <form>Form words <input placeholder="Search"></form>
          <ul><li>First post text</li><li>Second post text</li></ul>
        </main>
        <footer>Footer words</footer>"#;
    let site = FixtureSite::spawn(vec![("/names", Route::Html(page("Containers", body)))]).await;
    let live = Live::open(rig, &site.url("/names")).await;
    let snapshot = live.snapshot(json!({})).await;
    for role in [
        "banner",
        "main",
        "navigation",
        "form",
        "list",
        "contentinfo",
    ] {
        let mut nodes = Vec::new();
        nodes_with_role(&snapshot, role, &mut nodes);
        assert!(!nodes.is_empty(), "no {role} node: {snapshot}");
        for node in nodes {
            assert!(
                node.get("name").is_none_or(|name| name.is_null()),
                "{role} is named from its content: {node}"
            );
        }
    }
    // Chromium reports the item text as its StaticText child; the Firefox
    // companion names the listitem itself.
    let item_role = if rig.is_firefox() {
        "listitem"
    } else {
        "StaticText"
    };
    assert_node(&snapshot, item_role, Some("First post text"));
    assert_node(&snapshot, item_role, Some("Second post text"));
    assert_node(&snapshot, "link", Some("Alpha"));
    live.close().await;
}

/// The value of the first `textbox` node named `name`.
fn textbox_value<'a>(snapshot: &'a Value, name: &str) -> Option<&'a str> {
    find_node(snapshot, "textbox", Some(name)).and_then(|node| node["value"].as_str())
}

/// `type_text` reaches the visible textbox when a hidden duplicate shares its
/// identifying attribute, and reaches a textbox below the fold.
pub async fn type_text_reaches_the_visible_duplicate(rig: &Rig) {
    let body = r#"<header>
        <div style="display:none"><input name="keywords" placeholder="I'm looking for…"></div>
        <input name="keywords" placeholder="I'm looking for…"></header>
        <main><div style="height:3000px"></div><input name="later" placeholder="Below the fold"></main>"#;
    let site = FixtureSite::spawn(vec![("/feed", Route::Html(page("Feed", body)))]).await;
    let live = Live::open(rig, &site.url("/feed")).await;
    for (name, value) in [
        ("I'm looking for…", "rust engineer"),
        ("Below the fold", "later text"),
    ] {
        let typed = live
            .call(
                "type_text",
                json!({"target":{"role":"textbox","accessibleName":name},
                       "value":value,"clearFirst":true}),
            )
            .await;
        assert_eq!(typed["status"], "completed", "type_text {name}: {typed}");
        let snapshot = live.snapshot(json!({})).await;
        assert_eq!(
            textbox_value(&snapshot, name),
            Some(value),
            "the visible {name} textbox did not take the text: {snapshot}"
        );
    }
    live.close().await;
}

/// `intent_follow` clicks the visible link when hidden copies and a non-link
/// element share its identifying attribute.
pub async fn intent_follow_clicks_the_visible_duplicate(rig: &Rig) {
    let body = r#"<nav><div role="menu" style="display:none">
          <a href="/jobs/wrong-menu" data-test="show-all">Show all</a></div>
          <span data-test="show-all">Top picks</span></nav>
        <main><section><div style="display:none">
          <a href="/jobs/wrong-hidden" data-test="show-all">Show all</a></div>
          <a href="/jobs/collections/recommended" data-test="show-all">Show all</a></section></main>"#;
    let site = FixtureSite::spawn(vec![
        ("/jobs", Route::Html(page("Jobs", body))),
        (
            "/jobs/collections/recommended",
            Route::Html(page("Collection", "<main><h1>Collection</h1></main>")),
        ),
    ])
    .await;
    let live = Live::open(rig, &site.url("/jobs")).await;
    let followed = live
        .call(
            "intent_follow",
            json!({
                "purpose":"Open the full collection",
                "hints":{"role":"link","accessibleName":"Show all"},
                "expectedDestination":{
                    "condition":{"kind":"url","matcher":{"kind":"contains","value":"/jobs/collections"}},
                    "timeoutMs":15000
                }
            }),
        )
        .await;
    assert_eq!(followed["status"], "completed", "intent_follow: {followed}");
    live.close().await;
}

/// A link in a list shares its name with a link before the list: a snapshot
/// scoped to the list gives a target that clicks the list's link.
pub async fn scoped_snapshot_targets_act_on_the_scoped_element(rig: &Rig) {
    let body = r#"<header><a href="/top" data-id="top">Home</a></header>
        <main><ul aria-label="Results"><li><a href="/item" data-id="item">Home</a></li></ul>
        <p role="status" aria-label="idle" id="status"></p></main>
        <script>
          document.addEventListener("click", (event) => {
            const reached = event.target.closest("[data-id]");
            if (reached) document.getElementById("status").setAttribute("aria-label", "acted " + reached.dataset.id);
            event.preventDefault();
          }, true);
        </script>"#;
    let site = FixtureSite::spawn(vec![("/links", Route::Html(page("Links", body)))]).await;
    let live = Live::open(rig, &site.url("/links")).await;
    let scoped = live
        .snapshot(json!({"target":{"role":"list","accessibleName":"Results"}}))
        .await;
    let mut targets = Vec::new();
    targets_under(&scoped, &mut targets);
    let link = targets
        .iter()
        .find(|(role, target)| *role == "link" && target["accessibleName"] == "Home")
        .map(|(_, target)| (*target).clone())
        .unwrap_or_else(|| panic!("no Home link target in the scoped snapshot: {scoped}"));
    let clicked = live.call("click", json!({"target":link})).await;
    assert_eq!(clicked["status"], "completed", "click {link}: {clicked}");
    let after = live.snapshot(json!({})).await;
    assert!(
        find_node(&after, "status", Some("acted item")).is_some(),
        "the scoped target {link} clicked another link: {after}"
    );
    live.close().await;
}

/// A child target from a scoped iframe snapshot keeps the page-wide frame hop,
/// so same-name frames outside the scope cannot receive the action.
pub async fn scoped_snapshot_frame_targets_reach_the_second_frame(rig: &Rig) {
    scoped_frame_targets_reach_the_second_frame(
        rig,
        &["#second-widget", "#second-frame"],
        "Widget frame",
    )
    .await;
}

/// Targets from scopes inside frames keep every resolved ancestor hop.
pub async fn scoped_snapshot_targets_preserve_parent_frame_paths(rig: &Rig) {
    for name in ["Widget frame", ""] {
        let body = format!(
            r#"<button>Frame action</button>
            <iframe title="{name}" src="/outer"></iframe>
            <iframe id="outer-second" title="{name}" src="/outer"></iframe>
            <p role="status" aria-label="idle" id="status"></p>"#
        );
        let outer = format!(
            r#"<section id="scope"><button onclick="top.document.getElementById('status').setAttribute('aria-label', 'acted outer')">Frame action</button></section>
            <iframe title="{name}" src="/inner-first"></iframe>
            <iframe id="inner-second" title="{name}" src="/inner-second"></iframe>"#
        );
        let first = r#"<section id="scope"><button onclick="top.document.getElementById('status').setAttribute('aria-label', 'acted inner first')">Frame action</button></section>"#;
        let second = r#"<section id="scope"><button onclick="top.document.getElementById('status').setAttribute('aria-label', 'acted inner second')">Frame action</button></section>"#;
        let site = FixtureSite::spawn(vec![
            ("/frames", Route::Html(page("Parent frame scopes", &body))),
            ("/outer", Route::Html(page("Outer frame", &outer))),
            (
                "/inner-first",
                Route::Html(page("First inner frame", first)),
            ),
            (
                "/inner-second",
                Route::Html(page("Second inner frame", second)),
            ),
        ])
        .await;
        let live = Live::open(rig, &site.url("/frames")).await;
        for (scope, depth, status) in [
            (
                json!({"css":"#scope","framePath":[{"css":"#outer-second"}]}),
                1,
                "acted outer",
            ),
            (
                json!({"css":"#inner-second","framePath":[{"css":"#outer-second"}]}),
                2,
                "acted inner second",
            ),
            (
                json!({"css":"#scope","framePath":[{"css":"#outer-second"},{"css":"#inner-second"}]}),
                2,
                "acted inner second",
            ),
        ] {
            let scoped = live.snapshot(json!({"target":scope})).await;
            let mut targets = Vec::new();
            targets_under(&scoped, &mut targets);
            let actions: Vec<_> = targets
                .iter()
                .filter(|(role, target)| {
                    *role == "button" && target["accessibleName"] == "Frame action"
                })
                .collect();
            assert_eq!(actions.len(), 1, "scoped targets: {scoped}");
            let target = actions[0].1;
            let hop = json!({"role":"iframe","accessibleName":name,"ordinal":1});
            assert_eq!(
                target["framePath"],
                json!(vec![hop; depth]),
                "parent frame path: {scoped}"
            );
            let clicked = live.call("click", json!({"target":target})).await;
            assert_eq!(clicked["status"], "completed", "click {target}: {clicked}");
            let after = live.snapshot(json!({})).await;
            assert!(
                find_node(&after, "status", Some(status)).is_some(),
                "wrong frame action: {after}"
            );
        }
        live.close().await;
    }
}

/// A subtree scope inside a frame includes only its own child frame controls.
pub async fn scoped_snapshot_in_frame_descends_into_child_frames(rig: &Rig) {
    for name in ["Widget frame", ""] {
        let body = format!(
            r#"<iframe title="{name}" src="/outer-first"></iframe>
            <iframe id="outer-second" title="{name}" src="/outer-second"></iframe>
            <p role="status" aria-label="idle" id="status"></p>"#
        );
        let outer = format!(
            r#"<iframe title="{name}" src="/inner-first"></iframe>
            <section id="scope"><iframe title="{name}" src="/inner-second"></iframe></section>"#
        );
        let child = r#"<button onclick="top.document.getElementById('status').setAttribute('aria-label', 'acted ' + parent.location.pathname + ' ' + location.pathname)">Frame action</button>"#;
        let site = FixtureSite::spawn(vec![
            ("/frames", Route::Html(page("Scoped child frames", &body))),
            (
                "/outer-first",
                Route::Html(page("First outer frame", &outer)),
            ),
            (
                "/outer-second",
                Route::Html(page("Second outer frame", &outer)),
            ),
            (
                "/inner-first",
                Route::Html(page("First child frame", child)),
            ),
            (
                "/inner-second",
                Route::Html(page("Second child frame", child)),
            ),
        ])
        .await;
        let live = Live::open(rig, &site.url("/frames")).await;
        let scope = json!({"css":"#scope","framePath":[{"css":"#outer-second"}]});
        let scoped = live.snapshot(json!({"target":scope})).await;
        let mut targets = Vec::new();
        targets_under(&scoped, &mut targets);
        let actions: Vec<_> = targets
            .iter()
            .filter(|(role, target)| {
                *role == "button" && target["accessibleName"] == "Frame action"
            })
            .collect();
        assert_eq!(actions.len(), 1, "scoped child frame controls: {scoped}");
        let target = actions[0].1;
        let hop = json!({"role":"iframe","accessibleName":name,"ordinal":1});
        assert_eq!(
            target["framePath"],
            json!([hop.clone(), hop]),
            "child frame path: {scoped}"
        );
        let clicked = live.call("click", json!({"target":target})).await;
        assert_eq!(clicked["status"], "completed", "click {target}: {clicked}");
        let after = live.snapshot(json!({})).await;
        assert!(
            find_node(&after, "status", Some("acted /outer-second /inner-second")).is_some(),
            "wrong child frame action: {after}"
        );
        live.close().await;
    }
}

/// Descended controls never require more than the supported eight frame hops.
pub async fn scoped_frame_descent_respects_target_path_depth(rig: &Rig) {
    let paths = [
        "/level0", "/level1", "/level2", "/level3", "/level4", "/level5", "/level6", "/level7",
        "/level8", "/level9",
    ];
    let routes = paths
        .iter()
        .enumerate()
        .map(|(index, path)| {
            let child = paths.get(index + 1).map_or(String::new(), |path| {
                format!(
                    r#"<iframe id="next" title="Level {}" src="{path}"></iframe>"#,
                    index + 1
                )
            });
            (
                *path,
                Route::Html(page(
                    "Frame depth",
                    &format!(
                        r#"<section id="scope"><button>Action {index}</button>{child}</section>"#
                    ),
                )),
            )
        })
        .collect();
    let site = FixtureSite::spawn(routes).await;
    let live = Live::open(rig, &site.url(paths[0])).await;
    for (css, depth, expected_count, truncated) in [
        ("#scope", 7, 2, false),
        ("#scope", 8, 1, true),
        ("#next", 7, 1, true),
        ("#next", 8, 0, true),
    ] {
        let frame_path = vec![json!({"css":"#next"}); depth];
        let snapshot = live
            .snapshot(json!({"target":{"css":css,"framePath":frame_path}}))
            .await;
        let mut targets = Vec::new();
        targets_under(&snapshot, &mut targets);
        assert_eq!(
            targets.len(),
            expected_count,
            "frame depth targets: {snapshot}"
        );
        assert!(
            targets.iter().all(|(_, target)| target["framePath"]
                .as_array()
                .is_some_and(|path| path.len() <= 8)),
            "target exceeds frame depth: {snapshot}"
        );
        if expected_count > 0 {
            assert!(
                targets
                    .iter()
                    .any(|(_, target)| target["accessibleName"] == "Action 8"
                        && target["framePath"]
                            .as_array()
                            .is_some_and(|path| path.len() == 8)),
                "missing deepest supported target: {snapshot}"
            );
        }
        let tree = snapshot["evidence"]
            .as_array()
            .unwrap()
            .iter()
            .find(|evidence| evidence["kind"] == "accessibilitySnapshot")
            .unwrap();
        assert_eq!(
            tree["truncated"], truncated,
            "frame depth truncation: {snapshot}"
        );
    }
    live.close().await;
}

/// A scope on an iframe includes its own immediate child frame controls.
pub async fn iframe_scoped_snapshot_descends_into_child_frames(rig: &Rig) {
    for name in ["Widget frame", ""] {
        let body = r#"<iframe id="outer" title="Outer" src="/outer"></iframe><p role="status" aria-label="idle" id="status"></p>"#;
        let outer = format!(
            r#"<iframe title="{name}" src="/inner-first"></iframe><iframe title="{name}" src="/inner-second"></iframe>"#
        );
        let child = r#"<button onclick="top.document.getElementById('status').setAttribute('aria-label', 'acted ' + location.pathname)">Frame action</button>"#;
        let site = FixtureSite::spawn(vec![
            ("/frames", Route::Html(page("Iframe scope", body))),
            ("/outer", Route::Html(page("Outer frame", &outer))),
            (
                "/inner-first",
                Route::Html(page("First child frame", child)),
            ),
            (
                "/inner-second",
                Route::Html(page("Second child frame", child)),
            ),
        ])
        .await;
        let live = Live::open(rig, &site.url("/frames")).await;
        let snapshot = live.snapshot(json!({"target":{"css":"#outer"}})).await;
        let mut targets = Vec::new();
        targets_under(&snapshot, &mut targets);
        let actions: Vec<_> = targets
            .iter()
            .filter(|(role, target)| {
                *role == "button" && target["accessibleName"] == "Frame action"
            })
            .collect();
        assert_eq!(actions.len(), 2, "iframe scope child controls: {snapshot}");
        for ordinal in [0, 1] {
            let path = json!([
                {"role":"iframe","accessibleName":"Outer","ordinal":null},
                {"role":"iframe","accessibleName":name,"ordinal":ordinal}
            ]);
            let target = actions
                .iter()
                .find(|(_, target)| target["framePath"] == path)
                .unwrap_or_else(|| panic!("child frame target with exact path: {snapshot}"))
                .1;
            let clicked = live.call("click", json!({"target":target})).await;
            assert_eq!(clicked["status"], "completed", "click {target}: {clicked}");
            let after = live.snapshot(json!({})).await;
            let status = if ordinal == 0 {
                "acted /inner-first"
            } else {
                "acted /inner-second"
            };
            assert!(
                find_node(&after, "status", Some(status)).is_some(),
                "wrong child frame action: {after}"
            );
        }
        live.close().await;
    }
}

pub async fn iframe_scoped_targets_reach_the_second_frame(rig: &Rig) {
    for name in ["Widget frame", ""] {
        scoped_frame_targets_reach_the_second_frame(rig, &["#second-frame"], name).await;
    }
}

async fn scoped_frame_targets_reach_the_second_frame(rig: &Rig, scopes: &[&str], name: &str) {
    let body = format!(
        r#"<iframe title="{name}" src="/first"></iframe>
        <section id="second-widget"><iframe id="second-frame" title="{name}" src="/second"></iframe></section>
        <p role="status" aria-label="idle" id="status"></p>"#
    );
    let first = r#"<button onclick="parent.document.getElementById('status').setAttribute('aria-label', 'acted first')">Frame action</button>"#;
    let second = r#"<button onclick="parent.document.getElementById('status').setAttribute('aria-label', 'acted second')">Frame action</button>"#;
    let site = FixtureSite::spawn(vec![
        ("/frames", Route::Html(page("Scoped frames", &body))),
        ("/first", Route::Html(page("First frame", first))),
        ("/second", Route::Html(page("Second frame", second))),
    ])
    .await;
    let live = Live::open(rig, &site.url("/frames")).await;
    for css in scopes {
        let scoped = live.snapshot(json!({"target":{"css":css}})).await;
        let mut targets = Vec::new();
        targets_under(&scoped, &mut targets);
        let actions: Vec<_> = targets
            .iter()
            .filter(|(role, target)| {
                *role == "button" && target["accessibleName"] == "Frame action"
            })
            .collect();
        assert_eq!(actions.len(), 1, "scoped frame targets: {scoped}");
        let target = actions[0].1;
        assert_eq!(
            target["framePath"],
            json!([{
                "role":"iframe", "accessibleName":name, "ordinal":1
            }]),
            "scoped frame hop: {scoped}"
        );
        let clicked = live.call("click", json!({"target":target})).await;
        assert_eq!(clicked["status"], "completed", "click {target}: {clicked}");
        let after = live.snapshot(json!({})).await;
        assert!(
            find_node(&after, "status", Some("acted second")).is_some(),
            "scoped frame target {target} reached another frame: {after}"
        );
    }
    live.close().await;
}

/// A snapshot scoped to a region an open modal dialog hides fails
/// targetObscured saying a modal dialog is in the way, not targetNotFound.
pub async fn snapshot_scoped_behind_a_modal_reports_the_dialog(rig: &Rig) {
    let body = r#"<main aria-hidden="true"><h1>Page</h1></main>
        <div role="dialog" aria-modal="true" aria-label="Notice"
             style="position:fixed;inset:0;background:#fff"><button>Close</button></div>"#;
    let site = FixtureSite::spawn(vec![("/modal", Route::Html(page("Modal", body)))]).await;
    let live = Live::open(rig, &site.url("/modal")).await;
    let scoped = live.snapshot(json!({"target":{"role":"main"}})).await;
    assert_eq!(
        scoped["error"]["code"], "targetObscured",
        "scoped snapshot behind a modal: {scoped}"
    );
    assert!(
        scoped["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("modal dialog")),
        "the error does not say a modal dialog is in the way: {scoped}"
    );
    live.close().await;
}

/// A snapshot scoped to a list named by `aria-label` returns that list, not
/// a hidden list of the same name.
pub async fn snapshot_scopes_to_a_named_list(rig: &Rig) {
    let mut items = String::new();
    for index in 0..40 {
        items.push_str(&format!(
            r##"<li><a href="#c{index}">Conversation {index}</a></li>"##
        ));
    }
    let body = format!(
        r#"<header><nav aria-label="Primary"><a href="/feed">Home</a></nav></header>
        <div style="display:none"><ul aria-label="Conversation List"><li>Stale</li></ul></div>
        <main><div><h2>Messaging</h2><ul aria-label="Conversation List">{items}</ul></div></main>"#
    );
    let site =
        FixtureSite::spawn(vec![("/messaging", Route::Html(page("Messaging", &body)))]).await;
    let live = Live::open(rig, &site.url("/messaging")).await;
    let full = live.snapshot(json!({})).await;
    assert_node(&full, "list", Some("Conversation List"));
    let scoped = live
        .snapshot(json!({"target":{"role":"list","accessibleName":"Conversation List"}}))
        .await;
    assert_eq!(scoped["status"], "completed", "scoped snapshot: {scoped}");
    assert_node(&scoped, "link", Some("Conversation 39"));
    assert!(
        find_node(&scoped, "navigation", None).is_none(),
        "the scoped snapshot leaked the page navigation: {scoped}"
    );
    let missing = live
        .snapshot(json!({"target":{"role":"list","accessibleName":"Missing List"}}))
        .await;
    assert_eq!(
        missing["error"]["code"], "targetNotFound",
        "a missing scope is not targetNotFound: {missing}"
    );
    if rig.is_firefox() {
        let message = missing["error"]["message"].as_str().unwrap_or_default();
        assert!(
            message.contains("(targetNotFound): the target was not found on the page"),
            "the failure does not carry the content script's reason: {missing}"
        );
        assert!(
            !message.contains("Missing List"),
            "the failure echoed the caller's value: {missing}"
        );
    }
    live.close().await;
}

/// Every action target an `a11y_snapshot` returns resolves to the element
/// the snapshot described, on a page whose hidden duplicates share an id, a
/// name, or a test id with the visible controls, and whose visible
/// duplicates are told apart by ordinal. Each click names the element it
/// reached in the status region.
pub async fn snapshot_targets_act_on_the_described_element(rig: &Rig) {
    let body = r##"<div style="display:none">
          <button id="save" data-id="hidden-save">Save</button>
          <button name="apply" data-id="hidden-apply">Apply</button>
          <a href="#" data-testid="more" data-id="hidden-more">More</a></div>
        <main>
          <button id="save" data-id="save">Save</button>
          <button name="apply" data-id="apply-0">Apply</button>
          <button data-id="apply-1">Apply</button>
          <a href="#" data-testid="more" data-id="more">More</a>
          <p role="status" aria-label="idle" id="status"></p></main>
        <script>
          document.addEventListener("click", (event) => {
            const reached = event.target.closest("[data-id]");
            if (reached) document.getElementById("status").setAttribute("aria-label", "acted " + reached.dataset.id);
            event.preventDefault();
          }, true);
        </script>"##;
    let site = FixtureSite::spawn(vec![("/dups", Route::Html(page("Duplicates", body)))]).await;
    let live = Live::open(rig, &site.url("/dups")).await;
    let snapshot = live.snapshot(json!({})).await;
    let mut targets = Vec::new();
    targets_under(&snapshot, &mut targets);
    let mut expected = Vec::new();
    for (_, target) in &targets {
        let name = target["accessibleName"].as_str().unwrap_or_default();
        let ordinal = target["ordinal"].as_u64();
        let reached = match (name, ordinal) {
            ("Save", None) => "save",
            ("Apply", Some(0)) => "apply-0",
            ("Apply", Some(1)) => "apply-1",
            ("More", None) => "more",
            _ => panic!("unexpected snapshot target {target}: {snapshot}"),
        };
        expected.push(((*target).clone(), reached));
    }
    assert_eq!(expected.len(), 4, "snapshot targets: {snapshot}");
    for (target, reached) in expected {
        let clicked = live.call("click", json!({"target":target})).await;
        assert_eq!(clicked["status"], "completed", "click {target}: {clicked}");
        let after = live.snapshot(json!({})).await;
        let status = format!("acted {reached}");
        assert!(
            find_node(&after, "status", Some(&status)).is_some(),
            "click {target} did not reach {reached}: {after}"
        );
    }
    live.close().await;
}

/// A text field inside a shadow root, labelled through a slotted element
/// that carries its own name: the snapshot's target for the field types into it.
pub async fn snapshot_target_types_into_a_slot_labelled_field(rig: &Rig) {
    let body = r#"<main><search-field><span slot="scope" aria-label="Within this section"></span></search-field></main>
        <script>
          customElements.define("search-field", class extends HTMLElement {
            constructor() {
              super();
              this.attachShadow({mode: "open"}).innerHTML =
                '<label><slot name="scope"></slot><textarea rows="1" placeholder="Search"></textarea></label>';
            }
          });
        </script>"#;
    let site = FixtureSite::spawn(vec![("/field", Route::Html(page("Field", body)))]).await;
    let live = Live::open(rig, &site.url("/field")).await;
    let snapshot = live.snapshot(json!({})).await;
    let mut targets = Vec::new();
    targets_under(&snapshot, &mut targets);
    let field = targets
        .iter()
        .find(|(role, _)| *role == "textbox")
        .map(|(_, target)| (*target).clone())
        .unwrap_or_else(|| panic!("no textbox target in the snapshot: {snapshot}"));
    let typed = live
        .call("type_text", json!({"target":field,"value":"query"}))
        .await;
    assert_eq!(typed["status"], "completed", "type_text {field}: {typed}");
    let located = live
        .call(
            "intent_locate",
            json!({"purpose":"Find the search field",
                   "hints":{"role":field["role"],"accessibleName":field["accessibleName"]}}),
        )
        .await;
    assert_eq!(
        located["status"], "completed",
        "intent_locate {field}: {located}"
    );
    live.close().await;
}

/// A modal dialog over a page, hidden from assistive technology, that has a
/// control with the same role and name: the snapshot's targets for that name
/// resolve, and one reaches the dialog's.
pub async fn snapshot_targets_resolve_beside_a_modal_dialog(rig: &Rig) {
    let body = r#"<main aria-hidden="true"><button data-id="page">Close</button></main>
        <div role="dialog" aria-modal="true" aria-label="Notice"
             style="position:fixed;inset:0;background:#fff">
          <button data-id="dialog">Close</button>
          <p role="status" aria-label="idle" id="status"></p>
        </div>
        <script>
          document.addEventListener("click", (event) => {
            const reached = event.target.closest("[data-id]");
            if (reached) document.getElementById("status").setAttribute("aria-label", "acted " + reached.dataset.id);
          }, true);
        </script>"#;
    let site = FixtureSite::spawn(vec![("/modal", Route::Html(page("Modal", body)))]).await;
    let live = Live::open(rig, &site.url("/modal")).await;
    let snapshot = live.snapshot(json!({})).await;
    let mut targets = Vec::new();
    targets_under(&snapshot, &mut targets);
    let closes: Vec<Value> = targets
        .iter()
        .filter(|(role, target)| *role == "button" && target["accessibleName"] == "Close")
        .map(|(_, target)| (*target).clone())
        .collect();
    assert!(
        !closes.is_empty(),
        "no Close target in the snapshot: {snapshot}"
    );
    let mut reached_dialog = false;
    for target in closes {
        let clicked = live.call("click", json!({"target":target})).await;
        let code = clicked["error"]["code"].as_str().unwrap_or_default();
        assert!(
            code != "targetAmbiguous" && code != "targetNotFound",
            "snapshot target {target} did not resolve: {clicked}"
        );
        let after = live.snapshot(json!({})).await;
        reached_dialog |= find_node(&after, "status", Some("acted dialog")).is_some();
    }
    assert!(
        reached_dialog,
        "no Close target reached the dialog's button"
    );
    live.close().await;
}

/// Every object under `value` whose `kind` is `kind`.
fn objects_of_kind<'a>(value: &'a Value, kind: &str, out: &mut Vec<&'a Value>) {
    match value {
        Value::Object(map) => {
            if map.get("kind").and_then(Value::as_str) == Some(kind) {
                out.push(value);
            }
            for child in map.values() {
                objects_of_kind(child, kind, out);
            }
        }
        Value::Array(items) => {
            for item in items {
                objects_of_kind(item, kind, out);
            }
        }
        _ => {}
    }
}

/// A text area with no id keeps its own value, taken only from real typing,
/// and submits on Enter: type_text types into it and Enter submits.
pub async fn type_text_types_into_a_field_that_takes_only_real_input(rig: &Rig) {
    let body = r#"<main><textarea rows="1" aria-label="Query"></textarea>
        <p role="status" aria-label="idle" id="status"></p></main>
        <script>
          const area = document.querySelector("textarea");
          const status = document.getElementById("status");
          let typed = "";
          area.addEventListener("input", (event) => {
            if (event instanceof InputEvent) typed = area.value;
            area.value = typed;
          });
          area.addEventListener("keydown", (event) => {
            if (event.key !== "Enter") return;
            event.preventDefault();
            status.setAttribute("aria-label", "submitted " + typed);
          });
        </script>"#;
    let site = FixtureSite::spawn(vec![("/field", Route::Html(page("Field", body)))]).await;
    let live = Live::open(rig, &site.url("/field")).await;
    let typed = live
        .call(
            "type_text",
            json!({"target":{"role":"textbox","accessibleName":"Query"},"value":"query\n"}),
        )
        .await;
    assert_eq!(typed["status"], "completed", "type_text: {typed}");
    let after = live.snapshot(json!({})).await;
    assert!(
        find_node(&after, "status", Some("submitted query")).is_some(),
        "the field did not take the typed text and Enter: {after}"
    );
    live.close().await;
}

/// Line breaks typed into a multi-line control are text: the call completes
/// and the control keeps every line.
pub async fn multi_line_controls_keep_typed_line_breaks(rig: &Rig) {
    let body = r#"<main><textarea aria-label="Notes"></textarea>
        <div contenteditable="true" role="textbox" aria-multiline="true" aria-label="Draft"></div></main>"#;
    let site = FixtureSite::spawn(vec![("/field", Route::Html(page("Field", body)))]).await;
    let live = Live::open(rig, &site.url("/field")).await;
    for name in ["Notes", "Draft"] {
        let typed = live
            .call(
                "type_text",
                json!({"target":{"role":"textbox","accessibleName":name},"value":"first line\nsecond line"}),
            )
            .await;
        assert_eq!(typed["status"], "completed", "type_text {name}: {typed}");
        assert!(
            typed.to_string().contains(r"first line\nsecond line"),
            "{name} did not keep the line break: {typed}"
        );
    }
    live.close().await;
}

/// Enter in a single-line input that pushState-navigates to a URL with a
/// query and renders later: type_text evidence reports only the settled URL
/// and title, the ones page_list shows.
pub async fn type_text_enter_reports_the_settled_page(rig: &Rig) {
    let home = page(
        "Home",
        r#"<header><input id="q" aria-label="Search"></header><main id="main"><h1>Home</h1></main>
        <script>
            document.getElementById("q").addEventListener("keydown", (event) => {
              if (event.key !== "Enter") return;
              event.preventDefault();
              const value = event.target.value;
              history.pushState({}, "", "/results?q=" + encodeURIComponent(value) + "&from=header");
              const main = document.getElementById("main");
              main.innerHTML = "<p id='tick'>loading</p>";
              let ticks = 0;
              const loader = setInterval(() => {
                document.getElementById("tick").textContent = "loading " + ++ticks;
                if (ticks < 25) return;
                clearInterval(loader);
                document.title = "Results";
                main.innerHTML = "<h1>Results</h1>";
              }, 100);
            });
        </script>"#,
    );
    let site = FixtureSite::spawn(vec![("/home", Route::Html(home))]).await;
    let live = Live::open(rig, &site.url("/home")).await;
    let typed = live
        .call(
            "type_text",
            json!({"target":{"role":"textbox","accessibleName":"Search"},
                   "value":"query terms\n","clearFirst":true}),
        )
        .await;
    assert_eq!(typed["status"], "completed", "type_text: {typed}");
    let mut navigations = Vec::new();
    objects_of_kind(&typed, "navigation", &mut navigations);
    let expected_url = site.url("/results?q=query%20terms&from=header");
    assert!(
        navigations
            .iter()
            .any(|item| item["url"] == expected_url.as_str() && item["title"] == "Results"),
        "type_text did not report the settled page {expected_url} titled \"Results\": {typed}"
    );
    // One call reports one page: every page field in the evidence is the
    // page `page_list` shows.
    let (listed_url, listed_title) = listed_page(&live).await;
    for (key, listed) in [("url", &listed_url), ("title", &listed_title)] {
        let mut reported = Vec::new();
        strings_under(&typed["evidence"], key, &mut reported);
        for value in reported.into_iter().filter(|value| !value.is_empty()) {
            assert_eq!(
                value,
                listed.as_str(),
                "type_text evidence {key} is not the page page_list shows: {typed}"
            );
        }
    }
    live.close().await;
}

/// Enter submits a GET form and the landed page shows the query, reformatted,
/// in its own search box: type_text completes and reports the landed page.
pub async fn type_text_enter_accepts_a_reformatted_landed_field(rig: &Rig) {
    let search = r#"<form action="/results"><input name="q" aria-label="Search"></form>"#;
    let home = page("Home", &format!("{search}<main><h1>Home</h1></main>"));
    let results = page(
        "Results",
        &format!(
            r#"{search}<main><h1>Results</h1></main>
            <script>
                const query = new URLSearchParams(location.search).get("q") || "";
                document.querySelector("input").value =
                    query.replace(/\b\w/g, (letter) => letter.toUpperCase());
            </script>"#
        ),
    );
    let site = FixtureSite::spawn(vec![
        ("/home", Route::Html(home)),
        ("/results", Route::Html(results)),
    ])
    .await;
    let live = Live::open(rig, &site.url("/home")).await;
    let typed = live
        .call(
            "type_text",
            json!({"target":{"role":"textbox","accessibleName":"Search"},
                   "value":"query terms\n","clearFirst":true}),
        )
        .await;
    assert_eq!(typed["status"], "completed", "type_text: {typed}");
    let mut navigations = Vec::new();
    objects_of_kind(&typed, "navigation", &mut navigations);
    let expected_url = site.url("/results?q=query+terms");
    assert!(
        navigations
            .iter()
            .any(|item| item["url"] == expected_url.as_str() && item["title"] == "Results"),
        "type_text did not report the landed page {expected_url}: {typed}"
    );
    live.close().await;
}

/// The URL and title `page_list` reports for the live page.
async fn listed_page(live: &Live<'_>) -> (String, String) {
    let listed = live
        .rig
        .tool("page_list", json!({"sessionId":live.session_id}))
        .await;
    let mut pages = Vec::new();
    objects_with_page_id(&listed, &live.page_id, &mut pages);
    let page = pages
        .into_iter()
        .find(|page| page.get("url").is_some())
        .unwrap_or_else(|| panic!("page_list does not list the page: {listed}"));
    (
        page["url"].as_str().unwrap_or_default().to_owned(),
        page["title"].as_str().unwrap_or_default().to_owned(),
    )
}

fn objects_with_page_id<'a>(value: &'a Value, page_id: &Value, out: &mut Vec<&'a Value>) {
    match value {
        Value::Object(map) => {
            if map.get("pageId") == Some(page_id) {
                out.push(value);
            }
            for child in map.values() {
                objects_with_page_id(child, page_id, out);
            }
        }
        Value::Array(items) => {
            for item in items {
                objects_with_page_id(item, page_id, out);
            }
        }
        _ => {}
    }
}

/// A link that pushState-navigates and renders its content in later ticks:
/// intent_follow completes once the page settles, so postState is rendered.
pub async fn intent_follow_post_state_shows_the_settled_page(rig: &Rig) {
    let start = page(
        "Start",
        r#"<main id="main"><a id="go" href="/items/list">Item list</a></main>
        <script>
            document.getElementById("go").addEventListener("click", (event) => {
              event.preventDefault();
              history.pushState({}, "", "/items/list");
              const main = document.getElementById("main");
              main.innerHTML = "<div role='presentation'></div>".repeat(19);
              let ticks = 0;
              const loader = setInterval(() => {
                main.firstChild.setAttribute("data-tick", String(++ticks));
                if (ticks < 15) return;
                clearInterval(loader);
                document.title = "Item list";
                main.innerHTML = "<h1>Item list</h1><ul><li><a href='/items/1'>Item 1</a></li></ul>";
              }, 100);
            });
        </script>"#,
    );
    let site = FixtureSite::spawn(vec![("/start", Route::Html(start))]).await;
    let live = Live::open(rig, &site.url("/start")).await;
    let followed = live
        .call(
            "intent_follow",
            json!({
                "purpose":"Open the item list",
                "hints":{"role":"link","accessibleName":"Item list"},
                "expectedState":{
                    "condition":{"kind":"url","matcher":{"kind":"contains","value":"/items/"}},
                    "timeoutMs":15000
                }
            }),
        )
        .await;
    assert_eq!(followed["status"], "completed", "intent_follow: {followed}");
    assert!(
        find_node(&followed["postState"], "heading", Some("Item list")).is_some(),
        "intent_follow postState is not the rendered page: {followed}"
    );
    live.close().await;
}

/// Enter pushState-navigates to a URL with a query, replaceState adds a
/// parameter once the results render, the DOM never stops changing, and the
/// page is busy past the settle cap: type_text reports the rewritten URL and
/// the rendered title.
pub async fn type_text_enter_reports_the_rewritten_url(rig: &Rig) {
    let home = page(
        "Home",
        r#"<header><input id="q" aria-label="Search"></header><main id="main"><h1>Home</h1></main>
        <script>
            document.getElementById("q").addEventListener("keydown", (event) => {
              if (event.key !== "Enter") return;
              event.preventDefault();
              const path = "/results/all/?q=" + encodeURIComponent(event.target.value) + "&from=header";
              history.pushState({}, "", path);
              const main = document.getElementById("main");
              main.innerHTML = "<p id='clock'>0</p>";
              let ticks = 0;
              setInterval(() => {
                document.getElementById("clock").textContent = String(++ticks);
              }, 100);
              setTimeout(() => {
                history.replaceState({}, "", path + "&ref=a1");
                document.title = "Results";
                main.insertAdjacentHTML("beforeend", "<h1>Results</h1>");
              }, 1500);
              setTimeout(() => {
                const end = Date.now() + 4000;
                while (Date.now() < end) {}
              }, 4500);
            });
        </script>"#,
    );
    let site = FixtureSite::spawn(vec![("/home", Route::Html(home))]).await;
    let live = Live::open(rig, &site.url("/home")).await;
    let typed = live
        .call(
            "type_text",
            json!({"target":{"role":"textbox","accessibleName":"Search"},
                   "value":"query terms\n","clearFirst":true}),
        )
        .await;
    assert_eq!(typed["status"], "completed", "type_text: {typed}");
    let mut navigations = Vec::new();
    objects_of_kind(&typed, "navigation", &mut navigations);
    let expected_url = site.url("/results/all/?q=query%20terms&from=header&ref=a1");
    assert!(
        navigations
            .iter()
            .any(|item| item["url"] == expected_url.as_str() && item["title"] == "Results"),
        "type_text did not report {expected_url} titled \"Results\": {typed}"
    );
    live.close().await;
}

/// A link pushState-navigates, renders an empty skeleton, and fills it from a
/// fetch that outlasts the quiet window: intent_follow's postState shows the
/// fetched content.
pub async fn intent_follow_post_state_waits_for_fetched_content(rig: &Rig) {
    let start = page(
        "Start",
        r#"<main id="main"><a id="go" href="/listings/search?kw=all">Open listings</a></main>
        <script>
            document.getElementById("go").addEventListener("click", (event) => {
              event.preventDefault();
              history.pushState({}, "", "/listings/search?kw=all&from=nav");
              const main = document.getElementById("main");
              main.innerHTML = "<div role='presentation'></div>".repeat(19);
              fetch("/api/listings")
                .then((response) => response.json())
                .then((names) => {
                  document.title = "Listings";
                  main.innerHTML = "<h1>Listings</h1><ul>" +
                    names.map((name) => "<li>" + name + "</li>").join("") + "</ul>";
                });
            });
        </script>"#,
    );
    let site = FixtureSite::spawn(vec![
        ("/start", Route::Html(start)),
        (
            "/api/listings",
            Route::Delayed {
                delay: std::time::Duration::from_millis(1_500),
                content_type: "application/json",
                body: r#"["First listing","Second listing"]"#.to_owned(),
            },
        ),
    ])
    .await;
    let live = Live::open(rig, &site.url("/start")).await;
    let followed = live
        .call(
            "intent_follow",
            json!({
                "purpose":"Open the listings",
                "hints":{"role":"link","accessibleName":"Open listings"},
                "expectedState":{
                    "condition":{"kind":"url","matcher":{"kind":"contains","value":"/listings/"}},
                    "timeoutMs":15000
                }
            }),
        )
        .await;
    assert_eq!(followed["status"], "completed", "intent_follow: {followed}");
    assert!(
        find_node(&followed["postState"], "heading", Some("Listings")).is_some(),
        "intent_follow postState is not the fetched page: {followed}"
    );
    live.close().await;
}

/// Runs of each timing-dependent case; every run must pass.
const SETTLE_RUNS: usize = 20;

/// The "Open results" link pushState-navigates and renders a skeleton into
/// `#main`, then starts its data request 0-800 ms later; the request takes
/// 600-1500 ms.
const LATE_DATA_SCRIPT: &str = r#"<script>
    document.getElementById("go").addEventListener("click", (event) => {
      event.preventDefault();
      history.pushState({}, "", "/results/list");
      const main = document.getElementById("main");
      main.innerHTML = "<div role='presentation'></div>".repeat(19);
      setTimeout(() => {
        fetch("/api/rows?ms=" + (600 + Math.floor(Math.random() * 901)))
          .then((response) => response.json())
          .then((rows) => {
            main.innerHTML = "<h1>Results</h1><ul>" +
              rows.map((row) => "<li>" + row + "</li>").join("") + "</ul>";
          });
      }, Math.floor(Math.random() * 801));
    });
</script>"#;

/// The data request [`LATE_DATA_SCRIPT`] makes.
fn rows_route() -> (&'static str, Route) {
    (
        "/api/rows",
        Route::QueryDelayed {
            content_type: "application/json",
            body: r#"["First row","Second row"]"#.to_owned(),
        },
    )
}

/// A start page with the late-data link.
fn late_data_routes() -> Vec<(&'static str, Route)> {
    let start = page(
        "Start",
        &format!(
            r#"<main id="main"><a id="go" href="/results/list">Open results</a></main>
        {LATE_DATA_SCRIPT}"#
        ),
    );
    vec![("/start", Route::Html(start)), rows_route()]
}

/// Loads the late-data start page and follows its link. `None` when
/// intent_follow's postState shows the fetched content.
async fn follow_late_data_link(live: &Live<'_>, site: &FixtureSite) -> Option<String> {
    let loaded = live
        .call("navigate", json!({"url":site.url("/start")}))
        .await;
    assert_eq!(loaded["status"], "completed", "navigate: {loaded}");
    follow_results_link(live).await
}

/// Follows the late-data link on the current page. `None` when
/// intent_follow's postState shows the fetched content.
async fn follow_results_link(live: &Live<'_>) -> Option<String> {
    let followed = live
        .call(
            "intent_follow",
            json!({
                "purpose":"Open the results",
                "hints":{"role":"link","accessibleName":"Open results"},
                "expectedState":{
                    "condition":{"kind":"url","matcher":{"kind":"contains","value":"/results/"}},
                    "timeoutMs":15000
                }
            }),
        )
        .await;
    if followed["status"] != "completed" {
        Some(format!("status {}", followed["status"]))
    } else if find_node(&followed["postState"], "heading", Some("Results")).is_none() {
        Some("postState is not the fetched page".to_owned())
    } else {
        None
    }
}

/// Every intent_follow on the late-data start page shows the fetched content.
pub async fn intent_follow_waits_for_a_late_data_request(rig: &Rig) {
    let site = FixtureSite::spawn(late_data_routes()).await;
    let live = Live::open(rig, &site.url("/start")).await;
    let mut failures = Vec::new();
    for run in 1..=SETTLE_RUNS {
        if let Some(failure) = follow_late_data_link(&live, &site).await {
            failures.push(format!("run {run}: {failure}"));
        }
    }
    live.close().await;
    assert!(
        failures.is_empty(),
        "{} of {SETTLE_RUNS} runs failed: {failures:?}",
        failures.len()
    );
}

/// Placeholders that toggle a class every 100 ms.
const SHIMMER: &str = r#"<div class="placeholder"></div><div class="placeholder"></div>
<script>
  setInterval(() => {
    for (const node of document.querySelectorAll(".placeholder")) node.classList.toggle("dim");
  }, 100);
</script>"#;
/// A counter whose text changes every 200 ms.
const COUNTER: &str = r#"<p>Viewers <span id="count">0</span></p>
<script>
  {
    const count = document.getElementById("count").firstChild;
    let value = 0;
    setInterval(() => { count.data = String(++value); }, 200);
  }
</script>"#;
/// A carousel that moves its first slide to the end every second.
const CAROUSEL: &str = r#"<ul id="slides"><li>Slide one</li><li>Slide two</li><li>Slide three</li></ul>
<script>
  {
    const slides = document.getElementById("slides");
    setInterval(() => slides.appendChild(slides.firstElementChild), 1000);
  }
</script>"#;

/// Runs of each churn case; every run must pass.
const CHURN_RUNS: usize = 10;

/// The `exit` of each settle logged after the first `seen` captured events.
fn settle_exits(
    capture: Option<&observability::test_support::CaptureSink>,
    seen: usize,
) -> Vec<String> {
    capture.map_or_else(Vec::new, |capture| {
        capture.events()[seen..]
            .iter()
            .filter(|event| event["fields"]["message"] == "navigation settle")
            .map(|event| event["fields"]["exit"].as_str().unwrap_or("").to_owned())
            .collect()
    })
}

/// A page with the late-data link next to `widgets`, which never stop
/// changing the DOM. Every navigate to it settles quiet within 2.5 s; every
/// intent_follow of its link settles quiet and its postState shows the
/// fetched content.
async fn settles_beside_churn(rig: &Rig, widgets: &str) {
    let feed = page(
        "Feed",
        &format!(
            r#"<main><div id="main"><h1>Feed</h1><a id="go" href="/results/list">Open results</a></div>
        {widgets}</main>{LATE_DATA_SCRIPT}"#
        ),
    );
    let site = FixtureSite::spawn(vec![("/feed", Route::Html(feed)), rows_route()]).await;
    // `RUST_LOG` installs the stdio subscriber instead; settle exits then go unchecked.
    let capture = std::env::var_os("RUST_LOG")
        .is_none()
        .then(observability::test_support::CaptureSink::install);
    let live = Live::open(rig, &site.url("/feed")).await;
    let quiet = |exits: &[String]| {
        capture.is_none() || (!exits.is_empty() && exits.iter().all(|exit| exit == "quiet"))
    };
    let mut times = Vec::new();
    let mut failures = Vec::new();
    for run in 1..=CHURN_RUNS {
        let seen = capture.as_ref().map_or(0, |capture| capture.events().len());
        let started = std::time::Instant::now();
        let loaded = live
            .call("navigate", json!({"url":site.url("/feed")}))
            .await;
        let navigated = started.elapsed();
        assert_eq!(loaded["status"], "completed", "navigate: {loaded}");
        let navigate_exits = settle_exits(capture.as_ref(), seen);
        let seen = capture.as_ref().map_or(0, |capture| capture.events().len());
        let started = std::time::Instant::now();
        let followed = follow_results_link(&live).await;
        let follow = started.elapsed();
        let follow_exits = settle_exits(capture.as_ref(), seen);
        times.push((navigated.as_millis(), follow.as_millis()));
        if navigated > std::time::Duration::from_millis(2_500) || !quiet(&navigate_exits) {
            failures.push(format!(
                "run {run}: navigate took {} ms, settle exits {navigate_exits:?}",
                navigated.as_millis()
            ));
        }
        if followed.is_some() || follow > std::time::Duration::from_secs(5) || !quiet(&follow_exits)
        {
            failures.push(format!(
                "run {run}: intent_follow took {} ms, settle exits {follow_exits:?}: {followed:?}",
                follow.as_millis()
            ));
        }
    }
    live.close().await;
    eprintln!("settle beside churn, (navigate ms, intent_follow ms): {times:?}");
    assert!(
        failures.is_empty(),
        "{} failures in {CHURN_RUNS} runs: {failures:?}",
        failures.len()
    );
}

pub async fn settles_beside_class_churn(rig: &Rig) {
    settles_beside_churn(rig, SHIMMER).await;
}

pub async fn settles_beside_text_churn(rig: &Rig) {
    settles_beside_churn(rig, COUNTER).await;
}

pub async fn settles_beside_moving_children(rig: &Rig) {
    settles_beside_churn(rig, CAROUSEL).await;
}

pub async fn settles_beside_combined_churn(rig: &Rig) {
    settles_beside_churn(rig, &[SHIMMER, COUNTER, CAROUSEL].concat()).await;
}

/// A bar inside `main` rewrites its `data-progress` attribute every 50 ms, so
/// navigating to it settles at the cap. That settle's trace names
/// `data-progress` with a nonzero count and places the churn inside `main`.
pub async fn settle_cap_trace_names_the_churn(rig: &Rig) {
    if std::env::var_os("RUST_LOG").is_some() {
        eprintln!("settle_cap_trace_names_the_churn skipped: RUST_LOG replaces the capture sink");
        return;
    }
    let progress = page(
        "Progress",
        r#"<main><h1>Progress</h1><div id="bar" data-progress="0"></div></main>
        <script>
            {
                const bar = document.getElementById("bar");
                let value = 0;
                setInterval(() => bar.setAttribute("data-progress", String(++value)), 50);
            }
        </script>"#,
    );
    let site = FixtureSite::spawn(vec![("/progress", Route::Html(progress))]).await;
    let capture = observability::test_support::CaptureSink::install();
    let live = Live::open(rig, &site.url("/progress")).await;
    let seen = capture.events().len();
    let loaded = live
        .call("navigate", json!({"url":site.url("/progress")}))
        .await;
    live.close().await;
    assert_eq!(loaded["status"], "completed", "navigate: {loaded}");
    let settles: Vec<Value> = capture.events()[seen..]
        .iter()
        .filter(|event| event["fields"]["message"] == "navigation settle")
        .cloned()
        .collect();
    assert!(
        !settles.is_empty() && settles.iter().all(|event| event["fields"]["exit"] == "cap"),
        "every settle ends at the cap: {settles:?}"
    );
    for event in &settles {
        let fields = &event["fields"];
        let progress = fields["top_attributes"]
            .as_str()
            .unwrap_or_default()
            .split(' ')
            .find_map(|pair| pair.strip_prefix("data-progress="))
            .and_then(|count| count.parse::<u64>().ok());
        assert!(
            progress.is_some_and(|count| count > 0),
            "cap trace names data-progress: {event}"
        );
        assert_eq!(
            fields["inside_main"], true,
            "cap trace places the churn in main: {event}"
        );
    }
    eprintln!("settle cap trace: {settles:?}");
}

/// Requests the heavy page fires at once, more than a tracker holds.
const HEAVY_REQUESTS: usize = 5_000;
/// Late-data navigations after the heavy page.
const RUNS_AFTER_HEAVY_PAGE: usize = 10;

/// A page fires 5,000 requests and one with a 20 KB URL; the same session
/// then follows the late-data link ten times. Network tracking is never lost
/// and every intent_follow's postState shows the fetched content.
pub async fn network_tracking_survives_a_heavy_page(rig: &Rig) {
    let heavy = page(
        "Heavy",
        &format!(
            r#"<main><h1>Heavy</h1></main>
        <script>
            addEventListener("load", async () => {{
              fetch("/api/item?pad=" + "a".repeat(20 * 1024));
              for (let index = 0; index < {HEAVY_REQUESTS}; index += 100) {{
                const batch = [];
                for (let item = index; item < index + 100; item++) batch.push(fetch("/api/item?i=" + item));
                await Promise.all(batch);
              }}
            }});
        </script>"#
        ),
    );
    let mut routes = late_data_routes();
    routes.push(("/heavy", Route::Html(heavy)));
    routes.push((
        "/api/item",
        Route::Raw {
            content_type: "application/json",
            body: "{}".to_owned(),
        },
    ));
    let site = FixtureSite::spawn(routes).await;
    // `RUST_LOG` installs the stdio subscriber instead; tracking losses then go unchecked.
    let capture = std::env::var_os("RUST_LOG")
        .is_none()
        .then(observability::test_support::CaptureSink::install);
    let live = Live::open(rig, &site.url("/heavy")).await;
    let wait = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while site.hits("/api/item") <= HEAVY_REQUESTS {
        assert!(
            std::time::Instant::now() < wait,
            "the heavy page sent {} of {} requests",
            site.hits("/api/item"),
            HEAVY_REQUESTS + 1
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let mut failures = Vec::new();
    for run in 1..=RUNS_AFTER_HEAVY_PAGE {
        if let Some(failure) = follow_late_data_link(&live, &site).await {
            failures.push(format!("run {run}: {failure}"));
        }
    }
    let losses: Vec<String> = capture.as_ref().map_or_else(Vec::new, |capture| {
        capture
            .events()
            .iter()
            .filter(|event| {
                event["fields"]["message"]
                    .as_str()
                    .is_some_and(|message| message.contains("tracking lost"))
            })
            .map(|event| event["fields"].to_string())
            .collect()
    });
    live.close().await;
    assert!(
        failures.is_empty() && losses.is_empty(),
        "{} of {RUNS_AFTER_HEAVY_PAGE} runs failed: {failures:?}; tracking losses: {losses:?}",
        failures.len()
    );
}

/// Requests the burst page fires.
const BURST_REQUESTS: usize = 5_000;
/// Fetches the burst page keeps in flight. Chromium refuses a page's fetches
/// past roughly 1,350 in flight.
const BURST_IN_FLIGHT: usize = 1_000;

/// Navigate settles while a page fires 5,000 logged fetches, 1,000 in flight;
/// no browser event is dropped and the next intent_follow's postState shows the
/// fetched content.
pub async fn browser_events_survive_a_request_burst(rig: &Rig) {
    let burst = page(
        "Burst",
        &format!(
            r#"<main><h1>Burst</h1><p id="rejected">rejected 0</p></main>
        <script>
            let next = 0;
            let rejected = 0;
            let firstError = "";
            const send = () => {{
              if (next >= {BURST_REQUESTS}) return;
              const index = next++;
              fetch("/api/burst?i=" + index)
                .then((response) => console.log("item", index, response.status))
                .catch((error) => {{
                  rejected += 1;
                  firstError = firstError || String(error);
                  document.getElementById("rejected").textContent =
                    "rejected " + rejected + ": " + firstError;
                }})
                .finally(send);
            }};
            for (let lane = 0; lane < {BURST_IN_FLIGHT}; lane++) send();
        </script>"#
        ),
    );
    let mut routes = late_data_routes();
    routes.push(("/burst", Route::Html(burst)));
    routes.push((
        "/api/burst",
        Route::Raw {
            content_type: "application/json",
            body: "{}".to_owned(),
        },
    ));
    let site = FixtureSite::spawn(routes).await;
    // `RUST_LOG` installs the stdio subscriber instead; dropped events then go unchecked.
    let capture = std::env::var_os("RUST_LOG")
        .is_none()
        .then(observability::test_support::CaptureSink::install);
    let live = Live::open(rig, &site.url("/start")).await;
    let loaded = live
        .call("navigate", json!({"url":site.url("/burst")}))
        .await;
    assert_eq!(loaded["status"], "completed", "navigate: {loaded}");
    let wait = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while site.hits("/api/burst") < BURST_REQUESTS {
        if std::time::Instant::now() >= wait {
            // The page counts the fetches the browser itself refused.
            let mut texts = Vec::new();
            let snapshot = live.snapshot(json!({})).await;
            strings_under(&snapshot, "name", &mut texts);
            panic!(
                "the burst page sent {} of {BURST_REQUESTS} requests; page reports {:?}",
                site.hits("/api/burst"),
                texts.iter().find(|text| text.starts_with("rejected"))
            );
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let followed = follow_late_data_link(&live, &site).await;
    let dropped: Vec<String> = capture.as_ref().map_or_else(Vec::new, |capture| {
        capture
            .events()
            .iter()
            .filter(|event| {
                let fields = &event["fields"];
                let message = fields["message"].as_str().unwrap_or_default();
                (message.contains("tracking lost") && fields["reason"] == "lagged")
                    || message.contains("event stream lost events")
            })
            .map(|event| event["fields"].to_string())
            .collect()
    });
    live.close().await;
    assert!(
        followed.is_none() && dropped.is_empty(),
        "intent_follow: {followed:?}; dropped events: {dropped:?}"
    );
}

/// Enter pushState-navigates and fetches the results (600-1500 ms), renders
/// them, and sets the title 0-800 ms later. Every type_text reports the new
/// title.
pub async fn type_text_enter_reports_a_late_title(rig: &Rig) {
    let home = page(
        "Home",
        r#"<header><input id="q" aria-label="Search"></header><main id="main"><h1>Home</h1></main>
        <script>
            document.getElementById("q").addEventListener("keydown", (event) => {
              if (event.key !== "Enter") return;
              event.preventDefault();
              history.pushState({}, "", "/search?q=" + encodeURIComponent(event.target.value));
              const main = document.getElementById("main");
              main.innerHTML = "<p>Loading</p>";
              fetch("/api/results?ms=" + (600 + Math.floor(Math.random() * 901)))
                .then((response) => response.json())
                .then((rows) => {
                  main.innerHTML = "<h1>Search results</h1><ul>" +
                    rows.map((row) => "<li>" + row + "</li>").join("") + "</ul>";
                  setTimeout(() => {
                    document.title = "Search results";
                  }, Math.floor(Math.random() * 801));
                });
            });
        </script>"#,
    );
    let site = FixtureSite::spawn(vec![
        ("/home", Route::Html(home)),
        (
            "/api/results",
            Route::QueryDelayed {
                content_type: "application/json",
                body: r#"["First result","Second result"]"#.to_owned(),
            },
        ),
    ])
    .await;
    let live = Live::open(rig, &site.url("/home")).await;
    let expected_url = site.url("/search?q=query%20terms");
    let mut failures = Vec::new();
    for run in 1..=SETTLE_RUNS {
        let loaded = live
            .call("navigate", json!({"url":site.url("/home")}))
            .await;
        assert_eq!(loaded["status"], "completed", "navigate: {loaded}");
        let typed = live
            .call(
                "type_text",
                json!({"target":{"role":"textbox","accessibleName":"Search"},
                       "value":"query terms\n","clearFirst":true}),
            )
            .await;
        let mut navigations = Vec::new();
        objects_of_kind(&typed, "navigation", &mut navigations);
        if typed["status"] != "completed" {
            failures.push(format!("run {run}: status {}", typed["status"]));
        } else if !navigations
            .iter()
            .any(|item| item["url"] == expected_url.as_str() && item["title"] == "Search results")
        {
            let reported: Vec<_> = navigations.iter().map(|item| &item["title"]).collect();
            failures.push(format!("run {run}: reported titles {reported:?}"));
        }
    }
    live.close().await;
    assert!(
        failures.is_empty(),
        "{} of {SETTLE_RUNS} runs failed: {failures:?}",
        failures.len()
    );
}

/// Enter pushState-navigates, the results request lands inside the quiet
/// window, and the page renders 300 ms after it lands. Every type_text reports
/// the rendered title.
pub async fn type_text_enter_waits_for_a_landed_response(rig: &Rig) {
    let home = page(
        "Home",
        r#"<header><input id="q" aria-label="Search"></header><main id="main"><h1>Home</h1></main>
        <script>
            document.getElementById("q").addEventListener("keydown", (event) => {
              if (event.key !== "Enter") return;
              event.preventDefault();
              history.pushState({}, "", "/search?q=" + encodeURIComponent(event.target.value));
              const main = document.getElementById("main");
              main.innerHTML = "<p>Loading</p>";
              setTimeout(() => { main.innerHTML = "<p>Still loading</p>"; }, 400);
              fetch("/api/results?ms=1250")
                .then((response) => response.json())
                .then((rows) => setTimeout(() => {
                  document.title = "Search results";
                  main.innerHTML = "<h1>Search results</h1><ul>" +
                    rows.map((row) => "<li>" + row + "</li>").join("") + "</ul>";
                }, 300));
            });
        </script>"#,
    );
    let site = FixtureSite::spawn(vec![
        ("/home", Route::Html(home)),
        (
            "/api/results",
            Route::QueryDelayed {
                content_type: "application/json",
                body: r#"["First result","Second result"]"#.to_owned(),
            },
        ),
    ])
    .await;
    let live = Live::open(rig, &site.url("/home")).await;
    let expected_url = site.url("/search?q=query%20terms");
    let mut failures = Vec::new();
    for run in 1..=LANDED_RUNS {
        let loaded = live
            .call("navigate", json!({"url":site.url("/home")}))
            .await;
        assert_eq!(loaded["status"], "completed", "navigate: {loaded}");
        let typed = live
            .call(
                "type_text",
                json!({"target":{"role":"textbox","accessibleName":"Search"},
                       "value":"query terms\n","clearFirst":true}),
            )
            .await;
        let mut navigations = Vec::new();
        objects_of_kind(&typed, "navigation", &mut navigations);
        if typed["status"] != "completed" {
            failures.push(format!("run {run}: status {}", typed["status"]));
        } else if !navigations
            .iter()
            .any(|item| item["url"] == expected_url.as_str() && item["title"] == "Search results")
        {
            let reported: Vec<_> = navigations.iter().map(|item| &item["title"]).collect();
            failures.push(format!("run {run}: reported titles {reported:?}"));
        }
    }
    live.close().await;
    assert!(
        failures.is_empty(),
        "{} of {LANDED_RUNS} runs failed: {failures:?}",
        failures.len()
    );
}

const LANDED_RUNS: usize = 5;

/// A page polls a fetch every 300 ms without changing the document. Every
/// navigate to it settles within 2.5 s.
pub async fn navigate_settles_on_a_polling_page(rig: &Rig) {
    let polling = page(
        "Polling",
        r#"<main><h1>Polling</h1></main>
        <script>
            setInterval(() => { fetch("/api/poll?ms=20"); }, 300);
        </script>"#,
    );
    let site = FixtureSite::spawn(vec![
        ("/polling", Route::Html(polling)),
        (
            "/api/poll",
            Route::QueryDelayed {
                content_type: "application/json",
                body: "[]".to_owned(),
            },
        ),
    ])
    .await;
    let live = Live::open(rig, &site.url("/polling")).await;
    let mut failures = Vec::new();
    for run in 1..=LANDED_RUNS {
        let started = std::time::Instant::now();
        let loaded = live
            .call("navigate", json!({"url":site.url("/polling")}))
            .await;
        let elapsed = started.elapsed();
        assert_eq!(loaded["status"], "completed", "navigate: {loaded}");
        if elapsed > std::time::Duration::from_millis(2_500) {
            failures.push(format!(
                "run {run}: navigate took {} ms",
                elapsed.as_millis()
            ));
        }
    }
    live.close().await;
    assert!(
        failures.is_empty(),
        "{} of {LANDED_RUNS} runs failed: {failures:?}",
        failures.len()
    );
}

/// A page starts a 2-3 s data request after it settles, and the agent
/// navigates to a static page while that request is in flight. Every navigate
/// settles quiet within 2 s.
pub async fn navigate_ignores_requests_the_navigation_cancelled(rig: &Rig) {
    let source = page(
        "Source",
        r#"<main><h1>Source</h1></main>
        <script>
            addEventListener("load", () => setTimeout(() => {
              fetch("/api/slow?ms=" + (2000 + Math.floor(Math.random() * 1001)));
            }, 800));
        </script>"#,
    );
    let site = FixtureSite::spawn(vec![
        ("/source", Route::Html(source)),
        (
            "/target",
            Route::Html(page("Target", "<main><h1>Target</h1></main>")),
        ),
        (
            "/api/slow",
            Route::QueryDelayed {
                content_type: "application/json",
                body: "[]".to_owned(),
            },
        ),
    ])
    .await;
    let live = Live::open(rig, &site.url("/target")).await;
    // `RUST_LOG` installs the stdio subscriber instead; settle exits then go unchecked.
    let capture = std::env::var_os("RUST_LOG")
        .is_none()
        .then(observability::test_support::CaptureSink::install);
    let mut failures = Vec::new();
    for run in 1..=SETTLE_RUNS {
        let requests = site.hits("/api/slow");
        let loaded = live
            .call("navigate", json!({"url":site.url("/source")}))
            .await;
        assert_eq!(loaded["status"], "completed", "navigate: {loaded}");
        let wait = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while site.hits("/api/slow") == requests {
            assert!(
                std::time::Instant::now() < wait,
                "run {run}: the data request never started"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let seen = capture.as_ref().map_or(0, |capture| capture.events().len());
        let started = std::time::Instant::now();
        let moved = live
            .call("navigate", json!({"url":site.url("/target")}))
            .await;
        let elapsed = started.elapsed();
        assert_eq!(moved["status"], "completed", "navigate: {moved}");
        let exits: Vec<String> = capture.as_ref().map_or_else(Vec::new, |capture| {
            capture.events()[seen..]
                .iter()
                .filter(|event| event["fields"]["message"] == "navigation settle")
                .map(|event| event["fields"]["exit"].as_str().unwrap_or("").to_owned())
                .collect()
        });
        let exits_quiet =
            capture.is_none() || (!exits.is_empty() && exits.iter().all(|exit| exit == "quiet"));
        if elapsed > std::time::Duration::from_secs(2) || !exits_quiet {
            failures.push(format!(
                "run {run}: navigate took {} ms, settle exits {exits:?}",
                elapsed.as_millis()
            ));
        }
    }
    live.close().await;
    assert!(
        failures.is_empty(),
        "{} of {SETTLE_RUNS} runs failed: {failures:?}",
        failures.len()
    );
}

/// Enter pushState-navigates inside its own keydown and renders the results:
/// every type_text reports the pushed URL and title within the settle window.
pub async fn type_text_enter_reports_a_keydown_navigation_at_once(rig: &Rig) {
    let home = page(
        "Home",
        r#"<header><input id="q" aria-label="Search"></header><main id="main"><h1>Home</h1></main>
        <script>
            document.getElementById("q").addEventListener("keydown", (event) => {
              if (event.key !== "Enter") return;
              event.preventDefault();
              history.pushState({}, "", "/search?q=" + encodeURIComponent(event.target.value) +
                "&at=" + Date.now());
              document.title = "Search results";
              document.getElementById("main").innerHTML =
                "<h1>Search results</h1><ul><li>First result</li><li>Second result</li></ul>";
            });
        </script>"#,
    );
    let site = FixtureSite::spawn(vec![("/home", Route::Html(home))]).await;
    let live = Live::open(rig, &site.url("/home")).await;
    let pushed = site.url("/search?q=query&at=");
    // One same-document settle; any slower settle path waits at least the
    // redirected quiet window.
    let bound_ms = worker_pool::navigation_settle::REDIRECTED_QUIET_MS;
    let mut failures = Vec::new();
    for run in 1..=10 {
        let loaded = live
            .call("navigate", json!({"url":site.url("/home")}))
            .await;
        assert_eq!(loaded["status"], "completed", "navigate: {loaded}");
        let typed = live
            .call(
                "type_text",
                json!({"target":{"role":"textbox","accessibleName":"Search"},
                       "value":"query\n","clearFirst":true}),
            )
            .await;
        let returned_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock after epoch")
            .as_millis();
        let mut navigations = Vec::new();
        objects_of_kind(&typed, "navigation", &mut navigations);
        let reported = navigations.iter().find_map(|item| {
            let at = item["url"].as_str()?.strip_prefix(pushed.as_str())?;
            (item["title"] == "Search results").then(|| at.parse::<u128>().ok())?
        });
        match reported {
            _ if typed["status"] != "completed" => {
                failures.push(format!("run {run}: status {}", typed["status"]));
            }
            None => failures.push(format!("run {run}: reported {navigations:?}")),
            Some(at) if returned_ms.saturating_sub(at) >= u128::from(bound_ms) => {
                failures.push(format!(
                    "run {run}: returned {} ms after Enter, bound {bound_ms} ms",
                    returned_ms.saturating_sub(at)
                ));
            }
            Some(_) => {}
        }
    }
    live.close().await;
    assert!(
        failures.is_empty(),
        "{} of 10 runs failed: {failures:?}",
        failures.len()
    );
}

/// Controls rendered a few seconds after load: every action and intent waits
/// for its target to appear instead of failing targetNotFound at once.
pub async fn actions_wait_for_a_late_target(rig: &Rig) {
    let late = page(
        "Late",
        r#"<main><h1>Late controls</h1><p role="status" id="status">waiting</p><div id="slot"></div></main>
        <script>
            setTimeout(() => {
              document.getElementById("slot").innerHTML =
                "<button id='late-button'>Late button</button>" +
                "<input aria-label='Late field'>" +
                "<label><input type='checkbox'> Late option</label>" +
                "<a href='/more'>More results</a>";
              document.getElementById("late-button").addEventListener("click", () => {
                document.getElementById("status").textContent = "clicked";
              });
            }, 3000);
        </script>"#,
    );
    let site = FixtureSite::spawn(vec![
        ("/late", Route::Html(late)),
        (
            "/more",
            Route::Html(page("More", "<main><h1>More results</h1></main>")),
        ),
    ])
    .await;
    let live = Live::open(rig, &site.url("/more")).await;
    let actions = [
        (
            "click",
            json!({"target":{"role":"button","accessibleName":"Late button"}}),
        ),
        (
            "type_text",
            json!({"target":{"role":"textbox","accessibleName":"Late field"},
                   "value":"late text","clearFirst":true}),
        ),
        (
            "control_action",
            json!({"target":{"role":"checkbox","accessibleName":"Late option"},
                   "action":{"kind":"setChecked","checked":true}}),
        ),
        (
            "intent_follow",
            json!({
                "purpose":"Show more results",
                "hints":{"role":"link","accessibleName":"More results"},
                "expectedState":{
                    "condition":{"kind":"url","matcher":{"kind":"contains","value":"/more"}},
                    "timeoutMs":15000
                }
            }),
        ),
        (
            "intent_complete_form",
            json!({"purpose":"Fill the late field",
                   "fields":[{"name":"Late field","purpose":"late field",
                              "value":{"kind":"setText","value":"late text"},
                              "hints":{"role":"textbox"}}]}),
        ),
        (
            "intent_submit_and_verify",
            json!({
                "purpose":"Press the late button",
                "hints":{"role":"button","accessibleName":"Late button"},
                "expectedState":{
                    "condition":{"kind":"text","target":{"css":"#status"},
                                 "matcher":{"kind":"contains","value":"clicked"}},
                    "timeoutMs":5000
                }
            }),
        ),
    ];
    let mut failures = Vec::new();
    for (tool, arguments) in actions {
        let loaded = live
            .call("navigate", json!({"url":site.url("/late")}))
            .await;
        assert_eq!(loaded["status"], "completed", "navigate: {loaded}");
        let acted = live.call(tool, arguments).await;
        if acted["status"] != "completed" {
            failures.push(format!("{tool}: {acted}"));
        }
    }
    assert!(
        failures.is_empty(),
        "actions did not wait for their late target: {failures:#?}"
    );
    live.close().await;
}

/// The one wait for a target that never appears: each action fails with
/// targetNotFound after the 5 s target wait, not sooner and not after
/// stacked per-tool retries.
pub async fn actions_fail_a_missing_target_within_one_bound(rig: &Rig) {
    let site = FixtureSite::spawn(vec![(
        "/empty",
        Route::Html(page("Empty", "<main><h1>Nothing here</h1></main>")),
    )])
    .await;
    let live = Live::open(rig, &site.url("/empty")).await;
    let actions = [
        (
            "click",
            json!({"target":{"role":"button","accessibleName":"Never"}}),
        ),
        (
            "type_text",
            json!({"target":{"role":"textbox","accessibleName":"Never"},"value":"x"}),
        ),
        (
            "control_action",
            json!({"target":{"role":"checkbox","accessibleName":"Never"},
                   "action":{"kind":"setChecked","checked":true}}),
        ),
        (
            "intent_follow",
            json!({
                "purpose":"Open the missing link",
                "hints":{"role":"link","accessibleName":"Never"},
                "expectedState":{
                    "condition":{"kind":"url","matcher":{"kind":"contains","value":"/never"}},
                    "timeoutMs":5000
                }
            }),
        ),
        (
            "intent_complete_form",
            json!({"purpose":"Fill the missing field",
                   "fields":[{"name":"Never","purpose":"missing field",
                              "value":{"kind":"setText","value":"x"},
                              "hints":{"role":"textbox"}}]}),
        ),
        (
            "intent_submit_and_verify",
            json!({
                "purpose":"Press the missing button",
                "hints":{"role":"button","accessibleName":"Never"},
                "expectedState":{
                    "condition":{"kind":"url","matcher":{"kind":"contains","value":"/never"}},
                    "timeoutMs":5000
                }
            }),
        ),
    ];
    let mut failures = Vec::new();
    for (tool, arguments) in actions {
        let started = std::time::Instant::now();
        let acted = live.call(tool, arguments).await;
        let elapsed = started.elapsed();
        if acted["error"]["code"] != "targetNotFound" {
            failures.push(format!("{tool} did not fail targetNotFound: {acted}"));
        } else if elapsed < std::time::Duration::from_millis(4_500)
            || elapsed > std::time::Duration::from_millis(8_000)
        {
            failures.push(format!("{tool} failed after {elapsed:?}, not one 5 s wait"));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
    live.close().await;
}

/// Controls inside open shadow roots, one nested in another: the snapshot
/// lists them and its targets type, click and follow as on any other control.
pub async fn shadow_root_controls_act_from_snapshot_targets(rig: &Rig) {
    let home = page(
        "Home",
        r#"<main><outer-part></outer-part><p role="status" aria-label="idle" id="status"></p></main>
        <script>
          customElements.define("inner-part", class extends HTMLElement {
            constructor() {
              super();
              this.attachShadow({mode: "open"}).innerHTML =
                '<button data-id="deep">Deep button</button>';
            }
          });
          customElements.define("outer-part", class extends HTMLElement {
            constructor() {
              super();
              this.attachShadow({mode: "open"}).innerHTML =
                '<a href="/inside">Inside link</a><input aria-label="Inside field"><inner-part></inner-part>';
            }
          });
          document.addEventListener("click", (event) => {
            const reached = event.composedPath()[0];
            if (reached.dataset && reached.dataset.id) {
              document.getElementById("status").setAttribute("aria-label", "acted " + reached.dataset.id);
            }
          }, true);
        </script>"#,
    );
    let site = FixtureSite::spawn(vec![
        ("/home", Route::Html(home)),
        ("/inside", Route::Html(page("Inside", "<h1>Inside</h1>"))),
    ])
    .await;
    let live = Live::open(rig, &site.url("/home")).await;
    let snapshot = live.snapshot(json!({})).await;
    let mut targets = Vec::new();
    targets_under(&snapshot, &mut targets);
    let target = |role: &str, name: &str| {
        targets
            .iter()
            .find(|(found, target)| *found == role && target["accessibleName"] == name)
            .map(|(_, target)| (*target).clone())
            .unwrap_or_else(|| panic!("no {role} \"{name}\" target in the snapshot: {snapshot}"))
    };
    let field = target("textbox", "Inside field");
    let deep = target("button", "Deep button");
    let link = target("link", "Inside link");
    let typed = live
        .call("type_text", json!({"target":field,"value":"query"}))
        .await;
    assert_eq!(typed["status"], "completed", "type_text {field}: {typed}");
    let clicked = live.call("click", json!({"target":deep})).await;
    assert_eq!(clicked["status"], "completed", "click {deep}: {clicked}");
    let after = live.snapshot(json!({})).await;
    assert!(
        find_node(&after, "status", Some("acted deep")).is_some(),
        "the click did not reach the nested button: {after}"
    );
    let followed = live
        .call(
            "intent_follow",
            json!({"purpose":"Open the inside page","hints":link,
                   "expectedState":{"condition":{"kind":"url","matcher":{"kind":"contains","value":"/inside"}},
                                    "timeoutMs":10000}}),
        )
        .await;
    assert_eq!(
        followed["status"], "completed",
        "intent_follow {link}: {followed}"
    );
    live.close().await;
}

/// A link drawn under another link that covers its whole container: click
/// fails targetObscured and never follows the covering link.
pub async fn click_refuses_a_covered_target(rig: &Rig) {
    let home = page(
        "Home",
        r#"<main><div style="position:relative;width:480px;height:120px">
            <a href="/over" aria-label="Over" style="position:absolute;inset:0;z-index:2"></a>
            <a href="/under" style="position:relative;z-index:1">Under</a>
        </div></main>"#,
    );
    let site = FixtureSite::spawn(vec![
        ("/home", Route::Html(home)),
        ("/over", Route::Html(page("Over", "<h1>Over</h1>"))),
        ("/under", Route::Html(page("Under", "<h1>Under</h1>"))),
    ])
    .await;
    let live = Live::open(rig, &site.url("/home")).await;
    let clicked = live
        .call(
            "click",
            json!({"target":{"role":"link","accessibleName":"Under"}}),
        )
        .await;
    assert_eq!(
        clicked["error"]["code"], "targetObscured",
        "click on a covered link: {clicked}"
    );
    let (listed_url, _) = listed_page(&live).await;
    assert_eq!(
        listed_url,
        site.url("/home").as_str(),
        "the click followed another link"
    );
    live.close().await;
}

/// A text field an open dialog covers: typing into it fails targetObscured,
/// and a field inside the dialog still takes text.
pub async fn typing_under_a_dialog_reports_obscured(rig: &Rig) {
    let body = r#"<main><input aria-label="Keywords"></main>
        <div role="dialog" aria-label="Notice"
             style="position:fixed;inset:0;background:#fff"><input aria-label="Email"></div>"#;
    let site = FixtureSite::spawn(vec![("/home", Route::Html(page("Home", body)))]).await;
    let live = Live::open(rig, &site.url("/home")).await;
    let covered = live
        .call(
            "type_text",
            json!({"target":{"role":"textbox","accessibleName":"Keywords"},"value":"rust"}),
        )
        .await;
    assert_eq!(
        covered["error"]["code"], "targetObscured",
        "typing under a dialog: {covered}"
    );
    let inside = live
        .call(
            "type_text",
            json!({"target":{"role":"textbox","accessibleName":"Email"},"value":"ada"}),
        )
        .await;
    assert_eq!(
        inside["status"], "completed",
        "typing inside the dialog: {inside}"
    );
    live.close().await;
}

/// A link whose click opens a dialog instead of its destination: the follow
/// fails `obstructionSuspected` and its evidence names the dialog.
pub async fn intent_follow_reports_a_dialog_that_opened(rig: &Rig) {
    let home = page(
        "Home",
        r#"<main><a href="/next" id="next">Next</a></main>
        <div role="dialog" aria-modal="true" aria-label="Notice" hidden
             style="position:fixed;inset:0;background:#fff"><button>Close</button></div>
        <script>
        document.getElementById('next').addEventListener('click', (event) => {
            event.preventDefault();
            document.querySelector('[role="dialog"]').hidden = false;
        });
        </script>"#,
    );
    let site = FixtureSite::spawn(vec![
        ("/home", Route::Html(home)),
        ("/next", Route::Html(page("Next", "<h1>Next</h1>"))),
    ])
    .await;
    let live = Live::open(rig, &site.url("/home")).await;
    let followed = live
        .call(
            "intent_follow",
            json!({
                "purpose":"Open the next page",
                "hints":{"role":"link","accessibleName":"Next"},
                "expectedDestination":{
                    "condition":{"kind":"url","matcher":{"kind":"contains","value":"/next"}},
                    "timeoutMs":3000
                }
            }),
        )
        .await;
    assert_eq!(
        followed["error"]["code"], "obstructionSuspected",
        "follow that opened a dialog: {followed}"
    );
    assert!(
        followed.to_string().contains("Notice"),
        "the evidence does not name the dialog: {followed}"
    );
    live.close().await;
}

/// A dismissal without hints whose purpose names no control while a dialog
/// is open fails `obstructionSuspected` and names the dialog.
pub async fn unhinted_dismiss_names_the_open_dialog(rig: &Rig) {
    let home = page(
        "Home",
        r#"<main><h1>Home</h1></main>
        <div role="dialog" aria-modal="true" aria-label="Notice"
             style="position:fixed;inset:0;background:#fff">
            <button aria-label="Close">x</button></div>"#,
    );
    let site = FixtureSite::spawn(vec![("/home", Route::Html(home))]).await;
    let live = Live::open(rig, &site.url("/home")).await;
    let dismissed = live
        .call(
            "intent_dismiss_obstruction",
            json!({"purpose":"close the popup","timeoutMs":1000}),
        )
        .await;
    assert_eq!(
        dismissed["error"]["code"], "obstructionSuspected",
        "unhinted dismiss beside an open dialog: {dismissed}"
    );
    assert!(
        dismissed.to_string().contains("Notice"),
        "the evidence does not name the dialog: {dismissed}"
    );
    live.close().await;
}

/// A named dismissal can remove a banner beside a dialog. After clicking a
/// dialog's own close control, losing the control alone is insufficient.
pub async fn named_dismissal_checks_its_own_dialog(rig: &Rig) {
    let home = page(
        "Home",
        r#"<section aria-label="Cookie notice">
            <button onclick="this.parentElement.remove()">No thanks</button>
        </section>
        <div role="dialog" aria-label="Settings">
            <p>Settings are open</p>
            <button onclick="this.remove(); document.getElementById('close-help').hidden = false">Close</button>
        </div>
        <div id="help" role="dialog" aria-label="Help"><p>Help is open</p></div>
        <button id="close-help" aria-controls="help" hidden
            onclick="document.getElementById('help').hidden = true">Close modal</button>"#,
    );
    let site = FixtureSite::spawn(vec![("/home", Route::Html(home))]).await;
    let live = Live::open(rig, &site.url("/home")).await;
    let banner = live
        .call(
            "intent_dismiss_obstruction",
            json!({"purpose":"dismiss the cookie prompt","timeoutMs":500}),
        )
        .await;
    assert_eq!(banner["status"], "completed", "{banner}");
    let dialogs = live.snapshot(json!({})).await;
    assert!(
        page_text_contains(&dialogs, "Settings are open"),
        "{dialogs}"
    );

    let dialog = live
        .call(
            "intent_dismiss_obstruction",
            json!({"purpose":"dismiss the settings prompt","timeoutMs":500}),
        )
        .await;
    assert_eq!(dialog["error"]["code"], "obstructionSuspected", "{dialog}");
    let dialogs = live.snapshot(json!({})).await;
    assert!(
        page_text_contains(&dialogs, "Settings are open"),
        "{dialogs}"
    );
    let help = live
        .call(
            "intent_dismiss_obstruction",
            json!({"purpose":"dismiss the help prompt","timeoutMs":500}),
        )
        .await;
    assert_eq!(help["status"], "completed", "{help}");
    let dialogs = live.snapshot(json!({})).await;
    assert!(
        page_text_contains(&dialogs, "Settings are open"),
        "{dialogs}"
    );
    assert!(!page_text_contains(&dialogs, "Help is open"), "{dialogs}");
    live.close().await;
}

/// An external close control must not fall back to checking only itself
/// when it explicitly controls more than one visible dialog.
pub async fn named_dismissal_rejects_multiple_associated_dialogs(rig: &Rig) {
    let body = r#"<div id="settings" role="dialog" aria-label="Settings">Settings are open</div>
        <div id="help" role="dialog" aria-label="Help">Help is open</div>
        <button aria-controls="settings help" onclick="this.remove()">Close</button>"#;
    let site = FixtureSite::spawn(vec![("/home", Route::Html(page("Home", body)))]).await;
    let live = Live::open(rig, &site.url("/home")).await;
    let result = live
        .call(
            "intent_dismiss_obstruction",
            json!({"purpose":"dismiss the settings prompt","timeoutMs":500}),
        )
        .await;
    assert_eq!(result["error"]["code"], "targetAmbiguous", "{result}");
    let snapshot = live.snapshot(json!({})).await;
    for text in ["Settings are open", "Help is open", "Close"] {
        assert!(page_text_contains(&snapshot, text), "{snapshot}");
    }
    live.close().await;
}

/// Closing a modal reveals a banner with its own Close button: dismiss
/// completes because the clicked control is gone, whatever else shares its name.
pub async fn dismiss_completes_when_a_same_named_control_appears(rig: &Rig) {
    let home = page(
        "Home",
        r#"<main><h1>Home</h1></main>
        <div role="region" aria-label="Banner" hidden>
            <button aria-label="Close" data-action="close-banner">x</button></div>
        <div role="dialog" aria-modal="true" aria-label="Notice"
             style="position:fixed;inset:0;background:#fff">
            <button aria-label="Close" data-action="close-dialog">x</button></div>
        <script>
        document.querySelector('[data-action="close-dialog"]').addEventListener('click', () => {
            document.querySelector('[role="dialog"]').remove();
            document.querySelector('[aria-label="Banner"]').hidden = false;
        });
        </script>"#,
    );
    let site = FixtureSite::spawn(vec![("/home", Route::Html(home))]).await;
    let live = Live::open(rig, &site.url("/home")).await;
    let dismissed = live
        .call(
            "intent_dismiss_obstruction",
            json!({"purpose":"close the notice","hints":{"role":"button","accessibleName":"Close"}}),
        )
        .await;
    assert_eq!(
        dismissed["status"], "completed",
        "dismiss beside a same-named control: {dismissed}"
    );
    let banner = live
        .snapshot(json!({"target":{"role":"region","accessibleName":"Banner"}}))
        .await;
    assert_eq!(
        banner["status"], "completed",
        "the banner did not appear after the close: {banner}"
    );
    live.close().await;
}

/// A text wait whose target the page replaces between resolving and reading
/// it keeps polling and matches the replacement. The page swaps the element
/// on the first scan that reads it after Arm, or half a second after Arm when
/// no scan reads it through the page's own methods.
pub async fn text_wait_follows_a_replaced_target(rig: &Rig) {
    let body = r#"<main><button id="arm">Arm</button>
        <p role="status" aria-label="Result" id="result">waiting</p></main>
        <script>
          const original = document.getElementById("result");
          const read = original.getAttribute.bind(original);
          let armed = false, replaced = false;
          const replace = () => {
            if (replaced) return;
            replaced = true;
            const next = document.createElement("p");
            next.setAttribute("role", "status");
            next.setAttribute("aria-label", "Result");
            next.textContent = "done";
            original.replaceWith(next);
          };
          document.getElementById("arm").addEventListener("click", () => {
            armed = true;
            setTimeout(replace, 500);
          });
          original.getAttribute = (name) => {
            if (armed) queueMicrotask(replace);
            return read(name);
          };
        </script>"#;
    let site = FixtureSite::spawn(vec![("/home", Route::Html(page("Home", body)))]).await;
    let live = Live::open(rig, &site.url("/home")).await;
    let armed = live
        .call(
            "click",
            json!({"target":{"role":"button","accessibleName":"Arm"}}),
        )
        .await;
    assert_eq!(armed["status"], "completed", "arm: {armed}");
    let waited = live
        .call(
            "wait_for",
            json!({
                "condition":{"kind":"text","target":{"role":"status","accessibleName":"Result"},
                             "matcher":{"kind":"contains","value":"done"}},
                "timeoutMs":5000
            }),
        )
        .await;
    assert_eq!(waited["status"], "completed", "wait: {waited}");
    live.close().await;
}

/// An expected `hidden` state holds once the control is removed, as well as
/// once it is hidden.
pub async fn hidden_state_holds_for_a_removed_control(rig: &Rig) {
    let body = r#"<main><button id="more">Show more</button>
        <button id="panel">Hide panel</button></main>
        <script>
          document.getElementById("more").addEventListener("click", (event) => event.target.remove());
          document.getElementById("panel").addEventListener("click", (event) => {
            event.target.style.display = "none";
          });
        </script>"#;
    let site = FixtureSite::spawn(vec![("/home", Route::Html(page("Home", body)))]).await;
    let live = Live::open(rig, &site.url("/home")).await;
    for name in ["Show more", "Hide panel"] {
        let followed = live
            .call(
                "intent_follow",
                json!({
                    "purpose":"activate the control",
                    "hints":{"role":"button","accessibleName":name},
                    "expectedState":{
                        "condition":{"kind":"element","target":{"role":"button","accessibleName":name},"state":"hidden"},
                        "timeoutMs":3000
                    }
                }),
            )
            .await;
        assert_eq!(
            followed["status"], "completed",
            "{name} did not reach the hidden state: {followed}"
        );
    }
    live.close().await;
}

/// Tabs, menu items, options and tree items get snapshot targets, and each
/// target clicks the element it names.
pub async fn snapshot_targets_cover_widget_items(rig: &Rig) {
    let body = r##"<main>
          <div role="tablist" aria-label="Views"><div role="tab" tabindex="0" data-id="tab">Replies</div></div>
          <div role="menu" aria-label="Order">
            <div role="menuitem" tabindex="-1" data-id="menuitem">Newest</div>
            <div role="menuitemcheckbox" aria-checked="false" tabindex="-1" data-id="menuitemcheckbox">Compact</div>
            <div role="menuitemradio" aria-checked="false" tabindex="-1" data-id="menuitemradio">Oldest</div></div>
          <div role="listbox" aria-label="Sizes"><div role="option" aria-selected="false" data-id="option">Large</div></div>
          <div role="tree" aria-label="Files"><div role="treeitem" data-id="treeitem">Docs</div></div>
          <p role="status" aria-label="idle" id="status"></p></main>
        <script>
          document.addEventListener("click", (event) => {
            const reached = event.target.closest("[data-id]");
            if (reached) document.getElementById("status").setAttribute("aria-label", "acted " + reached.dataset.id);
          }, true);
        </script>"##;
    let site = FixtureSite::spawn(vec![("/widgets", Route::Html(page("Widgets", body)))]).await;
    let live = Live::open(rig, &site.url("/widgets")).await;
    let snapshot = live.snapshot(json!({})).await;
    for (role, name, reached) in [
        ("tab", "Replies", "tab"),
        ("menuitem", "Newest", "menuitem"),
        ("menuitemcheckbox", "Compact", "menuitemcheckbox"),
        ("menuitemradio", "Oldest", "menuitemradio"),
        ("option", "Large", "option"),
        ("treeitem", "Docs", "treeitem"),
    ] {
        let target = find_node(&snapshot, role, Some(name))
            .and_then(|node| node.get("target"))
            .unwrap_or_else(|| panic!("no target for {role} {name:?}: {snapshot}"))
            .clone();
        let clicked = live.call("click", json!({"target":target})).await;
        assert_eq!(clicked["status"], "completed", "click {target}: {clicked}");
        let after = live.snapshot(json!({})).await;
        let status = format!("acted {reached}");
        assert!(
            find_node(&after, "status", Some(&status)).is_some(),
            "click {target} did not reach {reached}: {after}"
        );
    }
    live.close().await;
}

/// An intent whose control a dialog covers fails `targetObscured` and its
/// evidence names the dialog.
pub async fn covered_intent_names_the_covering_dialog(rig: &Rig) {
    let home = page(
        "Home",
        r#"<main><a href="/next">Next</a></main>
        <div role="dialog" aria-label="Notice"
             style="position:fixed;inset:0;background:#fff"><button>Close</button></div>"#,
    );
    let site = FixtureSite::spawn(vec![
        ("/home", Route::Html(home)),
        ("/next", Route::Html(page("Next", "<h1>Next</h1>"))),
    ])
    .await;
    let live = Live::open(rig, &site.url("/home")).await;
    let followed = live
        .call(
            "intent_follow",
            json!({
                "purpose":"Open the next page",
                "hints":{"role":"link","accessibleName":"Next"},
                "expectedDestination":{
                    "condition":{"kind":"url","matcher":{"kind":"contains","value":"/next"}},
                    "timeoutMs":3000
                }
            }),
        )
        .await;
    assert_eq!(
        followed["error"]["code"], "targetObscured",
        "follow under a dialog: {followed}"
    );
    assert!(
        followed.to_string().contains("Notice"),
        "the evidence does not name the covering dialog: {followed}"
    );
    live.close().await;
}

/// A locate miss never reports a control that exists but is hidden as a plain
/// mismatch.
pub async fn locate_miss_marks_a_hidden_control(rig: &Rig) {
    let body =
        r#"<main><button>Apply</button><button style="display:none">Load more</button></main>"#;
    let site = FixtureSite::spawn(vec![("/home", Route::Html(page("Home", body)))]).await;
    let live = Live::open(rig, &site.url("/home")).await;
    let located = live
        .call(
            "intent_locate",
            json!({"purpose":"Load more","hints":{"role":"button","accessibleName":"Load more"}}),
        )
        .await;
    assert_eq!(
        located["error"]["code"], "targetNotFound",
        "locate of a hidden control: {located}"
    );
    let mislabelled = located["evidence"].as_array().is_some_and(|items| {
        items.iter().any(|item| {
            item["record"]["candidates"]
                .as_array()
                .is_some_and(|candidates| {
                    candidates.iter().any(|candidate| {
                        candidate["name"] == "Load more"
                            && candidate["reasons"] == json!(["noMatch"])
                    })
                })
        })
    });
    assert!(
        !mislabelled,
        "the hidden control was reported as a mismatch: {located}"
    );
    live.close().await;
}

/// Recovery hints must resolve the same button when Chromium aligns its names
/// with the accessibility tree for a retry.
pub async fn locate_retry_hints_follow_accessibility_order(rig: &Rig) {
    let body = r#"<main>
        <button id="marked">Save<span aria-hidden="true">*</span></button>
        <button id="plain">Save</button>
        <button id="excluded" aria-hidden="true">Publish</button>
        <button id="first">Publish</button>
        <button id="second">Publish</button>
        </main>"#;
    let site = FixtureSite::spawn(vec![("/home", Route::Html(page("Home", body)))]).await;
    let live = Live::open(rig, &site.url("/home")).await;
    let missing = live
        .call(
            "intent_locate",
            json!({"purpose":"Find a button","hints":{"role":"link","accessibleName":"missing"}}),
        )
        .await;
    let rows = missing_intent_candidates(&missing);
    let mut published = Vec::new();
    for row in rows {
        let Some(name) = row["name"].as_str() else {
            continue;
        };
        let mut hints = json!({"role":row["role"],"accessibleName":name});
        if !row["ordinal"].is_null() {
            hints["ordinal"] = row["ordinal"].clone();
        }
        let retry = live
            .call(
                "intent_locate",
                json!({"purpose":"Find a button","hints":hints}),
            )
            .await;
        assert_eq!(retry["status"], "completed", "{row}: {retry}");
        let id = retry["evidence"]
            .as_array()
            .into_iter()
            .flatten()
            .find_map(|item| item["fingerprint"]["stableAttributes"]["id"].as_str())
            .unwrap_or_else(|| panic!("missing target ID for {row}: {retry}"));
        match name {
            "Save*" => assert_eq!(id, "marked", "{row}: {retry}"),
            "Save" => assert_eq!(id, "plain", "{row}: {retry}"),
            "Publish" => published.push(id.to_owned()),
            _ => panic!("unexpected candidate: {row}"),
        }
    }
    assert_eq!(rows.len(), 4, "{missing}");
    assert_eq!(published, ["first", "second"], "{missing}");
    live.close().await;
}

/// A native select and editable combobox can have the same role and name,
/// but a text fill can only target the editable one.
pub async fn fill_retry_hints_exclude_incompatible_controls(rig: &Rig) {
    let body = r#"<main>
        <input id="home-city" role="combobox" aria-label="City">
        <label for="office-city">Office</label>
        <select id="office-city" aria-label="City"><option>Boston</option></select>
        </main>"#;
    let site = FixtureSite::spawn(vec![("/home", Route::Html(page("Home", body)))]).await;
    let live = Live::open(rig, &site.url("/home")).await;
    let missing = live
        .call(
            "intent_fill",
            json!({"purpose":"Office city","hints":{"role":"combobox","accessibleName":"Office city"},
                   "value":{"kind":"setText","value":"Chicago"}}),
        )
        .await;
    let rows = missing_intent_candidates(&missing);
    assert_eq!(rows.len(), 1, "{missing}");
    assert_eq!(rows[0]["name"], "City", "{missing}");
    assert_eq!(rows[0]["reasons"], json!(["noMatch"]), "{missing}");
    let retried = live
        .call(
            "intent_fill",
            json!({"purpose":"Fill City",
                   "hints":{"role":rows[0]["role"],"accessibleName":rows[0]["name"],"ordinal":rows[0]["ordinal"]},
                   "value":{"kind":"setText","value":"Chicago"}}),
        )
        .await;
    assert_eq!(retried["status"], "completed", "{retried}");
    let snapshot = live.snapshot(json!({})).await;
    assert_eq!(
        find_node(&snapshot, "combobox", Some("City")).and_then(|node| node["value"].as_str()),
        Some("Chicago"),
        "{snapshot}"
    );
    live.close().await;
}

fn missing_intent_candidates(outcome: &Value) -> &[Value] {
    assert_eq!(outcome["error"]["code"], "targetNotFound", "{outcome}");
    outcome["evidence"]
        .as_array()
        .into_iter()
        .flatten()
        .find_map(|item| item["record"]["candidates"].as_array().map(Vec::as_slice))
        .unwrap_or_else(|| panic!("missing retry evidence: {outcome}"))
}

/// Scoped iframe descent excludes sibling frames and shares the node budget.
pub async fn scoped_iframe_descent_respects_the_node_budget(rig: &Rig) {
    let body = r#"<iframe title="Widget" src="/child"></iframe><section id="scope"><iframe title="Widget" src="/child"></iframe></section>"#;
    let site = FixtureSite::spawn(vec![
        (
            "/frames",
            Route::Html(page(
                "Frames",
                &format!(r#"{body}<iframe id="outer" title="Outer" src="/nested"></iframe>"#),
            )),
        ),
        ("/nested", Route::Html(page("Nested frames", body))),
        (
            "/child",
            Route::Html(page("Child", "<button>Frame action</button>")),
        ),
    ])
    .await;
    let live = Live::open(rig, &site.url("/frames")).await;
    for (scope, expected_count) in [
        (json!({"css":"#scope"}), 1),
        (json!({"css":"#scope","framePath":[{"css":"#outer"}]}), 1),
        (json!({"css":"#outer"}), 2),
    ] {
        let whole_scope = live.snapshot(json!({"target":scope})).await;
        let mut targets = Vec::new();
        targets_under(&whole_scope, &mut targets);
        assert_eq!(
            targets.len(),
            expected_count,
            "out-of-scope frame controls: {whole_scope}"
        );
        for max_nodes in [1, 2] {
            let snapshot = live
                .snapshot(json!({"target":scope,"maxNodes":max_nodes}))
                .await;
            let tree = snapshot["evidence"]
                .as_array()
                .unwrap()
                .iter()
                .find(|evidence| evidence["kind"] == "accessibilitySnapshot")
                .unwrap();
            fn count(nodes: &Value) -> usize {
                nodes.as_array().map_or(0, |nodes| {
                    nodes.iter().map(|node| 1 + count(&node["children"])).sum()
                })
            }
            assert!(
                count(&tree["nodes"]) <= max_nodes,
                "node budget exceeded: {snapshot}"
            );
            assert_eq!(tree["truncated"], true, "missing truncation: {snapshot}");
        }
    }
    live.close().await;
}

/// A snapshot reports form controls missing from the accessibility tree only
/// when its tree is whole: never when truncated or scoped to a region.
pub async fn omitted_controls_need_a_whole_tree(rig: &Rig) {
    let mut links = String::new();
    for index in 0..40 {
        links.push_str(&format!(r##"<a href="#l{index}">Link {index}</a>"##));
    }
    let shown = page(
        "Shown",
        &format!(
            r#"<main><nav aria-label="Links">{links}</nav>
            <label>Language <select><option>English</option></select></label></main>"#
        ),
    );
    let hidden = page(
        "Hidden",
        r#"<main><h1>Hidden</h1><div aria-hidden="true"><input aria-label="Code"></div></main>"#,
    );
    let site = FixtureSite::spawn(vec![
        ("/shown", Route::Html(shown)),
        ("/hidden", Route::Html(hidden)),
    ])
    .await;
    let claims = |snapshot: &Value| {
        snapshot
            .to_string()
            .contains("accessibilityControlsOmitted")
    };
    let live = Live::open(rig, &site.url("/shown")).await;
    let truncated = live.snapshot(json!({"maxNodes":10})).await;
    assert!(
        !claims(&truncated),
        "a truncated snapshot claimed omitted controls: {truncated}"
    );
    let scoped = live
        .snapshot(json!({"target":{"role":"navigation","accessibleName":"Links"}}))
        .await;
    assert!(
        !claims(&scoped),
        "a scoped snapshot claimed omitted controls: {scoped}"
    );
    live.close().await;
    let live = Live::open(rig, &site.url("/hidden")).await;
    let whole = live.snapshot(json!({})).await;
    assert!(
        claims(&whole),
        "a whole snapshot missed controls hidden from the tree: {whole}"
    );
    live.close().await;
}

/// `intent_extract` reads a link's href and a named attribute off the
/// controls it resolves.
pub async fn intent_extract_reads_href_and_attributes(rig: &Rig) {
    let body = r#"<main><a href="/profile/42" data-user-id="42">View profile</a></main>
        <table><tr><td>Entry</td></tr></table><ul aria-label="Choices"><li>Alpha</li></ul>
        <a href="/elsewhere">Other profile</a>"#;
    let site = FixtureSite::spawn(vec![("/home", Route::Html(page("Home", body)))]).await;
    let live = Live::open(rig, &site.url("/home")).await;
    let extracted = live
        .call(
            "intent_extract",
            json!({
                "purpose":"read the profile link",
                "fields":[
                    {"name":"link","purpose":"profile link",
                     "hints":{"role":"link","accessibleName":"View profile"},"value":{"kind":"href"}},
                    {"name":"user","purpose":"profile user id",
                     "hints":{"role":"link","accessibleName":"View profile"},
                     "value":{"kind":"attribute","attribute":"data-user-id"}},
                    {"name":"main","purpose":"read the main region", "hints":{"role":"main"},"value":{"kind":"text"}},
                    {"name":"table","purpose":"read the table", "hints":{"role":"table"},"value":{"kind":"text"}},
                    {"name":"list","purpose":"read the list", "hints":{"role":"list","accessibleName":"Choices"},"value":{"kind":"text"}},
                    {"name":"legacy","purpose":"View profile", "hints":{"role":"link"},"value":{"kind":"href"}}
                ]
            }),
        )
        .await;
    let value = |field: &str| {
        extracted["evidence"]
            .as_array()
            .and_then(|items| {
                items
                    .iter()
                    .find(|item| item["kind"] == "extraction" && item["field"] == field)
            })
            .map(|item| item["value"].clone())
    };
    assert_eq!(
        value("link"),
        Some(json!("/profile/42")),
        "href extraction: {extracted}"
    );
    assert_eq!(
        value("user"),
        Some(json!("42")),
        "attribute extraction: {extracted}"
    );
    assert_eq!(value("legacy"), Some(json!("/profile/42")), "{extracted}");
    for (field, expected) in [
        ("main", "View profile"),
        ("table", "Entry"),
        ("list", "Alpha"),
    ] {
        assert_eq!(value(field), Some(json!(expected)), "{field}: {extracted}");
    }
    live.close().await;
}

/// Typing into a field an open modal dialog hides fails `targetObscured`,
/// not `targetNotFound`. Firefox only.
pub async fn typing_behind_a_modal_reports_the_dialog(rig: &Rig) {
    let body = r#"<main aria-hidden="true"><input aria-label="Keywords"></main>
        <div role="dialog" aria-modal="true" aria-label="Notice"
             style="position:fixed;inset:0;background:#fff"><button>Close</button></div>"#;
    let site = FixtureSite::spawn(vec![("/home", Route::Html(page("Home", body)))]).await;
    let live = Live::open(rig, &site.url("/home")).await;
    let typed = live
        .call(
            "type_text",
            json!({"target":{"role":"textbox","accessibleName":"Keywords"},"value":"rust"}),
        )
        .await;
    assert_eq!(
        typed["error"]["code"], "targetObscured",
        "typing behind a modal: {typed}"
    );
    live.close().await;
}

/// A form whose submit handler comes from a script fetched after the load
/// event (which a slow script holds back): navigate returns once that script
/// has run, so an immediate Enter hits the handler, not a native submit.
pub async fn navigate_waits_for_late_scripts(rig: &Rig) {
    let search = page(
        "Search",
        r#"<main><form action="/native" method="get"><input aria-label="Search" name="q"></form>
        <p role="status" id="status">waiting</p></main>
        <script async src="/slow-analytics.js"></script>
        <script>
            window.addEventListener("load", () => {
              const app = document.createElement("script");
              app.src = "/app.js";
              document.head.appendChild(app);
            });
        </script>"#,
    );
    let app = r#"document.querySelector("form").addEventListener("submit", (event) => {
          event.preventDefault();
          document.getElementById("status").textContent =
            "handled " + new FormData(event.target).get("q");
        });"#;
    let site = FixtureSite::spawn(vec![
        ("/search", Route::Html(search)),
        (
            "/native",
            Route::Html(page("Native", "<p>native submit</p>")),
        ),
        ("/blank", Route::Html(page("Blank", "<p>Blank</p>"))),
        (
            "/slow-analytics.js",
            Route::Delayed {
                delay: std::time::Duration::from_millis(1_000),
                content_type: "text/javascript",
                body: String::new(),
            },
        ),
        (
            "/app.js",
            Route::Delayed {
                delay: std::time::Duration::from_millis(3_200),
                content_type: "text/javascript",
                body: app.to_owned(),
            },
        ),
    ])
    .await;
    let live = Live::open(rig, &site.url("/blank")).await;
    let navigated = live
        .call("navigate", json!({"url":site.url("/search")}))
        .await;
    assert_eq!(navigated["status"], "completed", "navigate: {navigated}");
    let typed = live
        .call(
            "type_text",
            json!({"target":{"role":"textbox","accessibleName":"Search"},
                   "value":"query\n","clearFirst":true}),
        )
        .await;
    assert_eq!(typed["status"], "completed", "type_text: {typed}");
    assert_eq!(
        site.hits("/native"),
        0,
        "Enter submitted the form natively before the app's handler was attached: {typed}"
    );
    let snapshot = live.snapshot(json!({})).await;
    let mut names = Vec::new();
    strings_under(&snapshot, "name", &mut names);
    assert!(
        names.contains(&"handled query"),
        "the app's submit handler did not run: {snapshot}"
    );
    live.close().await;
}

/// A page title that discloses a credential is withheld the same way on
/// `navigate` and `page_list`, on both engines.
pub async fn page_titles_withhold_disclosed_credentials(rig: &Rig) {
    let leaky = format!(
        "<!doctype html><html><head><meta charset=utf-8><title>Authorization: Bearer {BEARER_TOKEN}</title></head><body><p>Leaky title</p></body></html>"
    );
    let site = FixtureSite::spawn(vec![
        ("/blank", Route::Html(page("Blank", "<p>Blank</p>"))),
        ("/leak", Route::Html(leaky)),
    ])
    .await;
    let live = Live::open(rig, &site.url("/blank")).await;
    let navigated = live
        .call("navigate", json!({"url":site.url("/leak")}))
        .await;
    assert_eq!(navigated["status"], "completed", "navigate: {navigated}");
    let listed = live
        .rig
        .tool("page_list", json!({"sessionId":live.session_id}))
        .await;
    for (what, result) in [("navigate", &navigated), ("page_list", &listed)] {
        assert!(
            !result.to_string().contains(BEARER_TOKEN),
            "{what} exposed the title's bearer token: {result}"
        );
    }
    let mut titles = Vec::new();
    strings_under(&navigated["evidence"], "title", &mut titles);
    assert!(
        titles.contains(&"[redacted]"),
        "navigate did not report the withheld title: {navigated}"
    );
    assert_eq!(
        listed_page(&live).await.1,
        "[redacted]",
        "page_list: {listed}"
    );
    live.close().await;
}

const ENTRY_COUNT: usize = 30;
/// Serialized `workflow_observe` result for the entries page before text
/// deduplication; the deduplicated result must be at most half of it.
const CHROMIUM_ENTRIES_UNDEDUPED_BYTES: usize = 34_456;
const FIREFOX_ENTRIES_UNDEDUPED_BYTES: usize = 34_867;

fn entry_text(index: usize) -> String {
    format!(
        "Entry {index:02}: a neutral sample paragraph standing in for a long post body, \
         written only so that this link text runs well past two hundred characters \
         and every repeated copy of it in an observation costs real bytes."
    )
}

/// A list whose items each nest a list item around a long link and a
/// button. The observation carries each text once, loses none, and every
/// target taken from it acts on its own element.
pub async fn observation_carries_each_text_once(rig: &Rig) {
    let mut items = String::new();
    for index in 0..ENTRY_COUNT {
        items.push_str(&format!(
            r##"<li><ul><li><a href="#entry-{index}" data-id="link-{index}">{}</a><button type="button" data-id="button-{index}">Save</button></li></ul></li>"##,
            entry_text(index)
        ));
    }
    let body = format!(
        r#"<main><h1>Recent entries</h1><ul>{items}</ul><ol id="log"></ol></main>
        <script>
          document.addEventListener("click", (event) => {{
            const reached = event.target.closest("[data-id]");
            if (!reached) return;
            event.preventDefault();
            const entry = document.createElement("li");
            entry.textContent = "acted " + reached.dataset.id;
            document.getElementById("log").append(entry);
          }}, true);
        </script>"#
    );
    let site = FixtureSite::spawn(vec![("/entries", Route::Html(page("Entry list", &body)))]).await;
    let live = Live::open(rig, &site.url("/entries")).await;
    let observed = live.observe(json!({"maxNodes":2048})).await;
    assert_eq!(
        observed["status"], "completed",
        "workflow_observe: {observed}"
    );
    let bytes = serde_json::to_string(&observed)
        .expect("observation serializes")
        .len();
    eprintln!(
        "entries observation, {}: {bytes} bytes",
        if rig.is_firefox() {
            "firefox"
        } else {
            "chromium"
        }
    );

    let mut texts = Vec::new();
    strings_under(&observed, "name", &mut texts);
    strings_under(&observed, "accessibleName", &mut texts);
    let page_texts = (0..ENTRY_COUNT)
        .map(entry_text)
        .chain(["Recent entries".to_owned(), "Save".to_owned()]);
    for text in page_texts {
        assert!(
            texts.iter().any(|seen| seen.contains(text.as_str())),
            "{text:?} is missing from the observation: {observed}"
        );
    }

    let mut targets = Vec::new();
    targets_under(&observed, &mut targets);
    let mut acted = Vec::new();
    for (role, target) in targets {
        let name = target["accessibleName"].as_str().unwrap_or_default();
        let id = match role {
            "link" => (0..ENTRY_COUNT)
                .find(|index| entry_text(*index) == name)
                .map(|index| format!("link-{index}")),
            "button" if name == "Save" => target["ordinal"]
                .as_u64()
                .map(|ordinal| format!("button-{ordinal}")),
            _ => None,
        };
        let id = id.unwrap_or_else(|| panic!("unexpected observation target {target}"));
        acted.push((target.clone(), id));
    }
    assert_eq!(
        acted.len(),
        2 * ENTRY_COUNT,
        "observation targets: {observed}"
    );
    for (target, _) in &acted {
        let clicked = live.call("click", json!({"target":target})).await;
        assert_eq!(clicked["status"], "completed", "click {target}: {clicked}");
    }
    let after = live.snapshot(json!({"maxNodes":2048})).await;
    let mut log = Vec::new();
    strings_under(&after, "name", &mut log);
    log.retain(|text| text.starts_with("acted "));
    let expected: Vec<String> = acted.iter().map(|(_, id)| format!("acted {id}")).collect();
    assert_eq!(log, expected, "clicks reached other elements: {after}");

    let undeduped = if rig.is_firefox() {
        FIREFOX_ENTRIES_UNDEDUPED_BYTES
    } else {
        CHROMIUM_ENTRIES_UNDEDUPED_BYTES
    };
    assert!(
        bytes * 2 <= undeduped,
        "observation is {bytes} bytes, more than half of {undeduped}: {observed}"
    );
    live.close().await;
}

const SIGN_IN_IDENTIFIER: &str = "reader@example.test";
const SIGN_IN_PASSWORD: &str = "fixture-pass-41";

/// A sign-in form whose identifier field offers passkeys
/// (`autocomplete="username webauthn"`) beside a password field, a divider
/// and a sign-in frame that may request credentials. Fields are named by
/// their labels and targetable, empty values read empty, and only the typed
/// password is redacted.
pub async fn sign_in_fields_show_their_labels(rig: &Rig) {
    let body = r#"<main><h1>Welcome back</h1>
        <form action="/signin" onsubmit="event.preventDefault()">
          <iframe title="Sign in" src="/signin-frame" allow="identity-credentials-get"></iframe>
          <div><span>or</span></div>
          <label for="identifier">Email or username</label>
          <input id="identifier" name="identifier" type="text" autocomplete="username webauthn">
          <label for="password">Password</label>
          <input id="password" name="password" type="password" autocomplete="current-password">
          <button type="submit">Next</button>
        </form></main>"#;
    let site = FixtureSite::spawn(vec![
        ("/signin", Route::Html(page("Sign in", body))),
        (
            "/signin-frame",
            Route::Html(page("Frame", "<button>Continue with a passkey</button>")),
        ),
    ])
    .await;
    let live = Live::open(rig, &site.url("/signin")).await;
    let snapshot = live.snapshot(json!({})).await;
    let observed = live.observe(json!({})).await;
    for (what, result) in [
        ("a11y_snapshot", &snapshot),
        ("workflow_observe", &observed),
    ] {
        assert_eq!(result["status"], "completed", "{what}: {result}");
        for label in ["Email or username", "Password"] {
            let field = find_node(result, "textbox", Some(label))
                .unwrap_or_else(|| panic!("{what} has no field named {label:?}: {result}"));
            assert_eq!(
                field["target"]["accessibleName"], label,
                "{what} gave the {label:?} field no target: {result}"
            );
            assert!(
                field["value"].as_str().unwrap_or_default().is_empty(),
                "{what} reported the empty {label:?} field as non-empty: {result}"
            );
        }
        // Chromium reports the frame's role as `Iframe`, the companion as `iframe`.
        assert!(
            ["iframe", "Iframe"]
                .iter()
                .any(|role| find_node(result, role, Some("Sign in")).is_some()),
            "{what} has no frame named \"Sign in\": {result}"
        );
        assert!(
            !result.to_string().contains("[redacted]"),
            "{what} redacted text on a form with nothing secret in it: {result}"
        );
    }
    let mut texts = Vec::new();
    strings_under(&snapshot, "name", &mut texts);
    strings_under(&observed, "name", &mut texts);
    assert!(
        texts.contains(&"or"),
        "the divider text is missing: {snapshot} {observed}"
    );

    for (label, value) in [
        ("Email or username", SIGN_IN_IDENTIFIER),
        ("Password", SIGN_IN_PASSWORD),
    ] {
        let target = find_node(&snapshot, "textbox", Some(label)).expect("field found above")
            ["target"]
            .clone();
        let typed = live
            .call(
                "type_text",
                json!({"target":target,"value":value,"clearFirst":true}),
            )
            .await;
        assert_eq!(typed["status"], "completed", "type_text {label:?}: {typed}");
    }
    let after = live.snapshot(json!({})).await;
    let identifier = find_node(&after, "textbox", Some("Email or username"))
        .unwrap_or_else(|| panic!("identifier field missing after typing: {after}"));
    assert_eq!(
        identifier["value"], SIGN_IN_IDENTIFIER,
        "the identifier field does not hold the typed value: {after}"
    );
    let password = find_node(&after, "textbox", Some("Password"))
        .unwrap_or_else(|| panic!("password field missing after typing: {after}"));
    assert_eq!(
        password["value"], "[redacted]",
        "the typed password is not redacted: {after}"
    );
    let observed_after = live.observe(json!({})).await;
    for (what, result) in [
        ("a11y_snapshot", &after),
        ("workflow_observe", &observed_after),
    ] {
        assert!(
            !result.to_string().contains(SIGN_IN_PASSWORD),
            "{what} exposed the typed password: {result}"
        );
    }
    live.close().await;
}

/// A text field named only by its placeholder, inside an empty label: the
/// snapshot gives it a target named by the placeholder, and typing into that
/// target lands in the field.
pub async fn placeholder_named_fields_get_snapshot_targets(rig: &Rig) {
    let body =
        r#"<main><label><textarea placeholder="Join the conversation"></textarea></label></main>"#;
    let site = FixtureSite::spawn(vec![("/home", Route::Html(page("Home", body)))]).await;
    let live = Live::open(rig, &site.url("/home")).await;
    let snapshot = live.snapshot(json!({})).await;
    let mut targets = Vec::new();
    targets_under(&snapshot, &mut targets);
    let target = targets
        .iter()
        .find(|(role, target)| {
            *role == "textbox" && target["accessibleName"] == "Join the conversation"
        })
        .map(|(_, target)| (*target).clone())
        .unwrap_or_else(|| panic!("no target named by the placeholder: {snapshot}"));
    let typed = live
        .call("type_text", json!({"target":target,"value":"hello"}))
        .await;
    assert_eq!(typed["status"], "completed", "type_text: {typed}");
    live.close().await;
}

/// Sessions the runtime serves at once, its default capacity.
const CONCURRENT_SESSIONS: usize = 8;

/// Eight sessions run at once on one runtime: each opens its own page, types
/// into it, reads back only its own text, and lists only its own page.
pub async fn concurrent_sessions_each_keep_their_own_page(rig: &Rig) {
    let paths: Vec<String> = (0..CONCURRENT_SESSIONS)
        .map(|index| format!("/session/{index}"))
        .collect();
    let routes = paths
        .iter()
        .enumerate()
        .map(|(index, path)| {
            let body = r#"<main><input placeholder="Note"></main>"#;
            (
                path.as_str(),
                Route::Html(page(&format!("Session {index}"), body)),
            )
        })
        .collect();
    let site = FixtureSite::spawn(routes).await;
    let urls: Vec<String> = paths.iter().map(|path| site.url(path)).collect();
    let sessions =
        futures_util::future::join_all(urls.iter().map(|url| Live::open(rig, url))).await;
    let checks = sessions
        .iter()
        .zip(&paths)
        .enumerate()
        .map(|(index, (live, path))| async move {
            let note = format!("note {index}");
            let typed = live
                .call(
                    "type_text",
                    json!({"target":{"role":"textbox","accessibleName":"Note"},
                           "value":note,"clearFirst":true}),
                )
                .await;
            assert_eq!(
                typed["status"], "completed",
                "session {index} type_text: {typed}"
            );
            let snapshot = live.snapshot(json!({})).await;
            assert_eq!(
                textbox_value(&snapshot, "Note"),
                Some(note.as_str()),
                "session {index} reads another session's text: {snapshot}"
            );
            let listed = live
                .rig
                .tool("page_list", json!({"sessionId":live.session_id}))
                .await;
            let mut urls = Vec::new();
            strings_under(&listed, "url", &mut urls);
            assert!(
                !urls.is_empty() && urls.iter().all(|url| url.ends_with(path.as_str())),
                "session {index} lists pages it does not own: {listed}"
            );
        });
    futures_util::future::join_all(checks).await;
    for live in sessions {
        live.close().await;
    }
}

/// A control copied after a scan, the copy placed first: a click on the
/// second control reaches the original, not the copy.
pub async fn a_copied_control_resolves_apart_from_its_original(rig: &Rig) {
    let body = r#"<main><button data-who="original"
          onclick="document.getElementById('status').setAttribute('aria-label','acted '+this.dataset.who)">Save</button>
        <button onclick="const copy=document.querySelector('[data-who=original]').cloneNode(true);copy.dataset.who='copy';document.querySelector('main').prepend(copy)">Copy</button>
        <p role="status" aria-label="idle" id="status"></p></main>"#;
    let site = FixtureSite::spawn(vec![("/home", Route::Html(page("Home", body)))]).await;
    let live = Live::open(rig, &site.url("/home")).await;
    live.snapshot(json!({})).await;
    let copied = live
        .call(
            "click",
            json!({"target":{"role":"button","accessibleName":"Copy"}}),
        )
        .await;
    assert_eq!(copied["status"], "completed", "copy: {copied}");
    let clicked = live
        .call(
            "click",
            json!({"target":{"role":"button","accessibleName":"Save","ordinal":1}}),
        )
        .await;
    assert_eq!(clicked["status"], "completed", "click: {clicked}");
    let after = live.snapshot(json!({})).await;
    assert!(
        find_node(&after, "status", Some("acted original")).is_some(),
        "the click reached the copy: {after}"
    );
    live.close().await;
}

/// Snapshots scoped to eight same-named links, sent at once on one page:
/// each resolves its own link.
pub async fn concurrent_scoped_snapshots_resolve_their_own_targets(rig: &Rig) {
    let links: String = (0..8)
        .map(|index| {
            format!(r#"<section><h2>Part {index}</h2><a href="/{index}">Show all</a></section>"#)
        })
        .collect();
    let site = FixtureSite::spawn(vec![(
        "/home",
        Route::Html(page("Home", &format!("<main>{links}</main>"))),
    )])
    .await;
    let live = Live::open(rig, &site.url("/home")).await;
    for round in 0..5 {
        let snapshots = (0..8).map(|ordinal| {
            let live = &live;
            async move {
                let target = json!({"role":"link","accessibleName":"Show all","ordinal":ordinal});
                let scoped = live
                    .call("a11y_snapshot", json!({"target":target,"maxNodes":5}))
                    .await;
                assert_eq!(
                    scoped["status"], "completed",
                    "round {round}, ordinal {ordinal}: {scoped}"
                );
                assert_eq!(
                    scoped["evidence"][0]["nodes"][0]["target"]["ordinal"], ordinal,
                    "round {round}, ordinal {ordinal} scoped another link: {scoped}"
                );
            }
        });
        futures_util::future::join_all(snapshots).await;
    }
    live.close().await;
}

/// A page still waiting on a navigation that never commits is listed, closes
/// on request, and leaves the session's page list.
pub async fn a_page_stuck_navigating_closes(rig: &Rig) {
    let site = FixtureSite::spawn(vec![
        ("/home", Route::Html(page("Home", "<h1>Home</h1>"))),
        (
            "/slow",
            Route::Delayed {
                delay: std::time::Duration::from_secs(60),
                content_type: "text/html",
                body: page("Slow", "<h1>Slow</h1>"),
            },
        ),
    ])
    .await;
    let live = Live::open(rig, &site.url("/home")).await;
    let navigated = live
        .call(
            "navigate",
            json!({"url":site.url("/slow"),"timeoutMs":1000}),
        )
        .await;
    assert_ne!(navigated["status"], "completed", "navigate: {navigated}");
    let page_id = live.page_id.as_str().unwrap_or_default().to_owned();
    let started = std::time::Instant::now();
    let stuck = rig
        .tool("page_list", json!({"sessionId":live.session_id}))
        .await;
    assert_eq!(stuck["status"], "completed", "page_list: {stuck}");
    assert!(
        stuck.to_string().contains(&page_id),
        "the stuck page is not listed: {stuck}"
    );
    let closed = live.call("page_close", json!({})).await;
    assert_eq!(closed["status"], "completed", "page_close: {closed}");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(15),
        "listing and closing took {:?}",
        started.elapsed()
    );
    let listed = rig
        .tool("page_list", json!({"sessionId":live.session_id}))
        .await;
    assert!(
        !listed.to_string().contains(&page_id),
        "the closed page is still listed: {listed}"
    );
}

/// An editable region named by its title that restores outside DOM edits takes
/// type_text with clearFirst, and intent_fill clears it and a field inside a
/// shadow root, controls the form snapshot names differently.
pub async fn fill_clears_controls_the_form_snapshot_cannot_name(rig: &Rig) {
    let body = r#"<main><div id="editor" contenteditable="true" role="textbox" title="Draft">draft text</div>
        <div id="host"></div></main>
        <script>
          const editor = document.getElementById("editor");
          let model = "draft text";
          const render = () => { if (editor.textContent !== model) editor.textContent = model; };
          new MutationObserver(render).observe(editor, {childList: true, characterData: true, subtree: true});
          // The editor learns the selection a task after it changes.
          let selectedAll = false;
          document.addEventListener("selectionchange", () => setTimeout(() => {
            selectedAll = model !== "" && getSelection().toString() === model;
          }));
          editor.addEventListener("keydown", (event) => {
            if (event.key !== "Backspace") return;
            event.preventDefault();
            model = selectedAll ? "" : model.slice(0, -1);
            selectedAll = false;
            render();
          });
          editor.addEventListener("beforeinput", (event) => {
            if (event.inputType !== "insertText") return;
            event.preventDefault();
            model += event.data;
            render();
          });
          document.getElementById("host").attachShadow({mode: "open"}).innerHTML =
            '<input aria-label="Shadow note" value="shadow text">';
        </script>"#;
    let site = FixtureSite::spawn(vec![("/editor", Route::Html(page("Editor", body)))]).await;
    let live = Live::open(rig, &site.url("/editor")).await;
    let read_editor = async || {
        let inspected = live.call("inspect", json!({"selector":"#editor"})).await;
        let mut inspections = Vec::new();
        objects_of_kind(&inspected, "inspection", &mut inspections);
        inspections
            .first()
            .and_then(|inspection| inspection["text"].as_str())
            .unwrap_or("<unread>")
            .to_owned()
    };
    let typed = live
        .call(
            "type_text",
            json!({"target":{"role":"textbox","accessibleName":"Draft"},
                   "value":"fresh","clearFirst":true}),
        )
        .await;
    assert_eq!(typed["status"], "completed", "type_text: {typed}");
    assert_eq!(read_editor().await, "fresh", "clearFirst kept the old text");
    for name in ["Draft", "Shadow note"] {
        let cleared = live
            .call(
                "intent_fill",
                json!({"purpose":"clear the field",
                       "hints":{"role":"textbox","accessibleName":name},
                       "value":{"kind":"clear"}}),
            )
            .await;
        assert_eq!(cleared["status"], "completed", "clear {name}: {cleared}");
    }
    for (name, kept) in [("Draft", "fresh"), ("Shadow note", "shadow text")] {
        let field = live
            .snapshot(json!({"target":{"role":"textbox","accessibleName":name}}))
            .await;
        assert!(
            !field.to_string().contains(kept),
            "{name} kept its text: {field}"
        );
    }
    live.close().await;
}

/// Fields the page swaps for an editor as they take focus, shortly after and
/// at once: type_text waits for focus to settle, types the whole value into
/// the editor and verifies it there.
pub async fn typing_follows_focus_into_a_swapped_editor(rig: &Rig) {
    let body = r#"<main><div id="later"><textarea aria-label="Comment"></textarea></div>
        <div id="now"><textarea aria-label="Reply"></textarea></div></main>
        <script>
          const swap = (id, name, schedule) => {
            const box = document.getElementById(id);
            box.querySelector("textarea").addEventListener("focus", () => {
              schedule(() => {
                box.innerHTML = '<div contenteditable="true" role="textbox" aria-label="' + name + ' editor"></div>';
                box.firstElementChild.focus();
              });
            }, {once: true});
          };
          swap("later", "Comment", (run) => setTimeout(run, 20));
          swap("now", "Reply", (run) => queueMicrotask(run));
        </script>"#;
    let site = FixtureSite::spawn(vec![("/swap", Route::Html(page("Swap", body)))]).await;
    let live = Live::open(rig, &site.url("/swap")).await;
    let active = live.call("page_activate", json!({})).await;
    assert_eq!(active["status"], "completed", "{active}");
    for name in ["Comment", "Reply"] {
        let typed = live
            .call(
                "type_text",
                json!({"target":{"role":"textbox","accessibleName":name},
                       "value":"swapped text"}),
            )
            .await;
        assert_eq!(typed["status"], "completed", "type_text {name}: {typed}");
        let editor = live
            .snapshot(
                json!({"target":{"role":"textbox","accessibleName":format!("{name} editor")}}),
            )
            .await;
        if !editor.to_string().contains("swapped text") {
            let overview = live.snapshot(json!({})).await;
            panic!("the {name} editor did not get the whole text: {typed}; {editor}; {overview}");
        }
    }
    live.close().await;
}

pub async fn type_text_rejects_noneditable_controls_before_dispatch(rig: &Rig) {
    let body = r#"<button id="action" type="button"
        onclick="document.getElementById('status').textContent='Activated'">Continue</button>
        <p id="status">Not activated</p>
        <input id="readonly" readonly value="Initial">
        <fieldset disabled>
          <legend>Options <select id="legend-choice"><option>A</option><option>B</option></select></legend>
          <select id="disabled"><option>A</option><option>B</option></select>
        </fieldset>"#;
    let site = FixtureSite::spawn(vec![("/typing", Route::Html(page("Typing", body)))]).await;
    let live = Live::open(rig, &site.url("/typing")).await;
    let outcomes = [
        ("#action", "Text"),
        ("#readonly", "Replacement"),
        ("#disabled", "B"),
    ];
    for (selector, value) in outcomes {
        let result = live
            .call("type_text", json!({"selector":selector,"value":value}))
            .await;
        let snapshot = live.snapshot(json!({})).await;
        assert!(
            page_text_contains(&snapshot, "Not activated"),
            "{selector} activated the button: {result}, {snapshot}"
        );
        assert_eq!(
            result["error"]["code"], "invalidRequest",
            "{selector}: {result}"
        );
    }
    let allowed = live
        .call(
            "type_text",
            json!({"selector":"#legend-choice","value":"B"}),
        )
        .await;
    assert_eq!(
        allowed["status"], "completed",
        "a control inside the first legend remains enabled: {allowed}"
    );
    live.close().await;
}

/// A full-page overlay whose close control sits in a frame from another site:
/// dismissing it by purpose alone or by the control's name completes once the
/// overlay and its frame are gone.
pub async fn dismiss_closes_an_overlay_framed_from_another_site(rig: &Rig) {
    let ad = page(
        "Ad",
        r##"<div role="button" tabindex="0" style="position:absolute;top:20px;right:20px;color:#fff" onclick="parent.postMessage('dismiss','*')">Close</div>
        <div style="margin:80px auto;width:60%;background:#fff;padding:20px"><h2>Ad headline</h2><a href="#open">Open</a></div>"##,
    );
    let ad_site = FixtureSite::spawn(vec![("/ad", Route::Html(ad))]).await;
    let ad_url = ad_site.url("/ad").replace("127.0.0.1", "localhost");
    let listing = page(
        "Listing",
        &format!(
            r#"<main><h1>Listing</h1>
            <button onclick="document.getElementById('applied').textContent='sent'">Apply Now</button>
            <p role="status" aria-label="Application" id="applied">pending</p>
            <p role="status" aria-label="Ad" id="ad">loading</p></main>
            <ins id="overlay" style="display:none;position:fixed;inset:0;z-index:2147483647;background:rgba(0,0,0,.6)">
            <iframe title="Advertisement" src="{ad_url}" style="width:100%;height:100%;border:0"
              onload="document.getElementById('overlay').style.display='block';document.getElementById('ad').textContent='shown'"></iframe></ins>
            <script>addEventListener('message', (event) => {{ if (event.data === 'dismiss') document.getElementById('overlay').remove(); }});</script>"#
        ),
    );
    let site = FixtureSite::spawn(vec![("/listing", Route::Html(listing))]).await;
    for dismiss in [
        json!({"purpose":"Dismiss the overlay covering the Apply Now control"}),
        json!({"purpose":"close the ad","hints":{"role":"button","accessibleName":"Close"}}),
    ] {
        let live = Live::open(rig, &site.url("/listing")).await;
        let shown = live
            .call(
                "wait_for",
                json!({
                    "condition":{"kind":"text","target":{"role":"status","accessibleName":"Ad"},
                                 "matcher":{"kind":"contains","value":"shown"}},
                    "timeoutMs":10000
                }),
            )
            .await;
        assert_eq!(shown["status"], "completed", "overlay never shown: {shown}");
        let apply = json!({"target":{"role":"button","accessibleName":"Apply Now"}});
        let blocked = live.call("click", apply.clone()).await;
        assert_eq!(
            blocked["error"]["code"], "targetObscured",
            "the overlay does not cover the page: {blocked}"
        );
        let dismissed = live
            .call("intent_dismiss_obstruction", dismiss.clone())
            .await;
        assert_eq!(
            dismissed["status"], "completed",
            "dismiss {dismiss}: {dismissed}"
        );
        let applied = live.call("click", apply).await;
        assert_eq!(
            applied["status"], "completed",
            "after dismiss {dismiss}: {applied}"
        );
        let sent = live
            .call(
                "wait_for",
                json!({
                    "condition":{"kind":"text","target":{"role":"status","accessibleName":"Application"},
                                 "matcher":{"kind":"contains","value":"sent"}},
                    "timeoutMs":5000
                }),
            )
            .await;
        assert_eq!(
            sent["status"], "completed",
            "the click never landed: {sent}"
        );
        live.close().await;
    }
}

/// A page from one site holding an iframe titled `Widget` whose document,
/// `frame_body`, comes from another site; the frame reports to the page's
/// `Result` status by `postMessage`. Both sites stay up while held.
async fn cross_site_frame_page(frame_body: &str) -> (FixtureSite, FixtureSite) {
    cross_site_frame_page_with(
        frame_body,
        r#"title="Widget" style="width:400px;height:200px""#,
    )
    .await
}

/// A host page whose iframe, with `attributes`, loads `frame_body` from
/// another site; messages the frame posts land in the "Result" status.
async fn cross_site_frame_page_with(
    frame_body: &str,
    attributes: &str,
) -> (FixtureSite, FixtureSite) {
    let frame_site =
        FixtureSite::spawn(vec![("/frame", Route::Html(page("Frame", frame_body)))]).await;
    let frame_url = frame_site.url("/frame").replace("127.0.0.1", "localhost");
    let body = format!(
        r#"<main><h1>Host</h1>
        <iframe {attributes} src="{frame_url}"></iframe>
        <p role="status" aria-label="Result">idle</p></main>
        <script>addEventListener('message', (event) => {{ document.querySelector('[aria-label="Result"]').textContent = String(event.data); }});</script>"#
    );
    let site = FixtureSite::spawn(vec![("/host", Route::Html(page("Host", &body)))]).await;
    (site, frame_site)
}

async fn wait_for_result(live: &Live<'_>, text: &str) -> Value {
    live.call(
        "wait_for",
        json!({
            "condition":{"kind":"text","target":{"role":"status","accessibleName":"Result"},
                         "matcher":{"kind":"contains","value":text}},
            "timeoutMs":10000
        }),
    )
    .await
}

pub async fn firefox_frame_discovery_preserves_document_identity(rig: &Rig) {
    let leaf = FixtureSite::spawn(vec![(
        "/leaf",
        Route::Html(page(
            "Leaf",
            r#"<button onclick="top.postMessage('nested','*')">Nested action</button>"#,
        )),
    )])
    .await;
    let nested = format!(
        r#"<iframe title="Leaf" src="{}"></iframe>"#,
        leaf.url("/leaf")
    );
    let remote = FixtureSite::spawn(vec![
        ("/frame", Route::Html(page("Remote", r#"<button id="remote" onclick="top.postMessage('pressed','*')">Remote action</button><button>Other</button>"#))),
        ("/nested", Route::Html(page("Nested", &nested))),
    ]).await;
    let remote_url = remote.url("/frame").replace("127.0.0.1", "localhost");
    let nested_url = remote.url("/nested").replace("127.0.0.1", "localhost");
    let outer = format!(r#"<iframe title="Widget" src="{remote_url}"></iframe>"#);
    let body = format!(
        r#"<main>
        <iframe title="Outer" src="/outer"></iframe>
        <iframe id="widget" title="Widget" src="{remote_url}"></iframe>
        <iframe src="{remote_url}"></iframe>
        <iframe title="Nested" src="{nested_url}"></iframe>
        <p role="status" aria-label="Result">idle</p></main>
        <script>let loaded=0;for(const frame of document.querySelectorAll('iframe'))frame.addEventListener('load',()=>{{if(++loaded===4)document.querySelector('[aria-label="Result"]').textContent='ready';}});
        addEventListener('message',event=>{{document.querySelector('[aria-label="Result"]').textContent=String(event.data);}});</script>"#
    );
    let host = FixtureSite::spawn(vec![
        ("/host", Route::Html(page("Host", &body))),
        ("/outer", Route::Html(page("Outer", &outer))),
    ])
    .await;
    let live = Live::open(rig, &host.url("/host")).await;
    assert_eq!(wait_for_result(&live, "ready").await["status"], "completed");
    let snapshot = live.snapshot(json!({"maxNodes":128})).await;
    assert_eq!(snapshot["status"], "completed", "snapshot: {snapshot}");
    let mut targets = Vec::new();
    targets_under(&snapshot, &mut targets);
    let buttons: Vec<_> = targets
        .iter()
        .filter(|(role, target)| *role == "button" && target["accessibleName"] == "Remote action")
        .collect();
    assert_eq!(
        buttons.len(),
        3,
        "each document keeps its remote controls: {snapshot}"
    );
    let unnamed = buttons
        .iter()
        .find(|(_, target)| target["framePath"][0]["accessibleName"] == "")
        .expect("unnamed frame target")
        .1;
    assert_eq!(unnamed["framePath"][0]["ordinal"], 2);
    let nested = targets
        .iter()
        .find(|(role, target)| *role == "button" && target["accessibleName"] == "Nested action")
        .expect("nested remote frame target")
        .1;
    assert_eq!(nested["framePath"].as_array().unwrap().len(), 2);
    let scoped = live
        .snapshot(json!({"maxNodes":1,"target":{"css":"#remote","framePath":[{"css":"#widget"}]}}))
        .await;
    assert_eq!(scoped["status"], "completed", "CSS frame scope: {scoped}");
    assert!(scoped.to_string().contains("Remote action"));
    assert!(!scoped.to_string().contains("Other"));
    for (target, expected) in [(unnamed, "pressed"), (nested, "nested")] {
        let clicked = live.call("click", json!({"target":target})).await;
        assert_eq!(clicked["status"], "completed", "framed click: {clicked}");
        assert_eq!(
            wait_for_result(&live, expected).await["status"],
            "completed"
        );
    }
    live.close().await;
}

/// Controls inside a frame from another site appear in the full snapshot with
/// a target that acts through the frame.
pub async fn snapshot_lists_controls_inside_a_frame_from_another_site(rig: &Rig) {
    let (site, _frame) = cross_site_frame_page(
        r#"<button onclick="parent.postMessage('pressed','*')">Frame action</button>
        <script>parent.postMessage('ready','*')</script>"#,
    )
    .await;
    let live = Live::open(rig, &site.url("/host")).await;
    let ready = wait_for_result(&live, "ready").await;
    assert_eq!(
        ready["status"], "completed",
        "the frame never loaded: {ready}"
    );
    let snapshot = live.snapshot(json!({})).await;
    let mut targets = Vec::new();
    targets_under(&snapshot, &mut targets);
    let actions: Vec<_> = targets
        .iter()
        .filter(|(role, target)| *role == "button" && target["accessibleName"] == "Frame action")
        .collect();
    assert_eq!(
        actions.len(),
        1,
        "framed control in the snapshot: {snapshot}"
    );
    let target = actions[0].1;
    assert_eq!(
        target["framePath"][0]["role"], "iframe",
        "frame hop: {target}"
    );
    assert_eq!(
        target["framePath"][0]["accessibleName"], "Widget",
        "frame hop: {target}"
    );
    let clicked = live.call("click", json!({"target":target})).await;
    assert_eq!(
        clicked["status"], "completed",
        "click through the frame: {clicked}"
    );
    let pressed = wait_for_result(&live, "pressed").await;
    assert_eq!(
        pressed["status"], "completed",
        "the click never landed: {pressed}"
    );
    live.close().await;
}

/// A snapshot scoped to a frame from another site, or to a control inside it,
/// reads that frame's document.
pub async fn scoped_snapshot_reads_a_frame_from_another_site(rig: &Rig) {
    let (site, _frame) = cross_site_frame_page(
        r#"<button>Frame action</button><script>parent.postMessage('ready','*')</script>"#,
    )
    .await;
    let live = Live::open(rig, &site.url("/host")).await;
    let ready = wait_for_result(&live, "ready").await;
    assert_eq!(
        ready["status"], "completed",
        "the frame never loaded: {ready}"
    );
    let framed = live
        .snapshot(json!({"target":{"role":"iframe","accessibleName":"Widget"}}))
        .await;
    assert!(
        framed.to_string().contains("Frame action"),
        "scoped to the frame: {framed}"
    );
    let control = live
        .snapshot(
            json!({"target":{"role":"button","accessibleName":"Frame action",
                                   "framePath":[{"role":"iframe","accessibleName":"Widget"}]}}),
        )
        .await;
    assert_eq!(
        control["status"], "completed",
        "scoped to the framed control: {control}"
    );
    assert!(
        control.to_string().contains("Frame action"),
        "scoped to the framed control: {control}"
    );
    let bounded = live
        .snapshot(json!({"maxNodes":1,
                   "target":{"role":"button","accessibleName":"Frame action",
                             "framePath":[{"role":"iframe","accessibleName":"Widget"}]}}))
        .await;
    let nodes = &bounded["evidence"][0]["nodes"];
    assert_eq!(
        nodes.as_array().map(Vec::len),
        Some(1),
        "bounded scope: {bounded}"
    );
    assert!(
        nodes[0]["children"]
            .as_array()
            .is_none_or(|children| children.is_empty()),
        "bounded scope keeps one node: {bounded}"
    );
    live.close().await;
}

/// An intent fills a field inside a frame from another site without naming
/// the frame.
pub async fn intent_fill_types_inside_a_frame_from_another_site(rig: &Rig) {
    let (site, _frame) = cross_site_frame_page(
        r#"<label>Email <input oninput="parent.postMessage('typed:' + this.value,'*')"></label>
        <script>parent.postMessage('ready','*')</script>"#,
    )
    .await;
    let live = Live::open(rig, &site.url("/host")).await;
    let ready = wait_for_result(&live, "ready").await;
    assert_eq!(
        ready["status"], "completed",
        "the frame never loaded: {ready}"
    );
    let filled = live
        .call(
            "intent_fill",
            json!({"purpose":"enter the email",
                   "hints":{"role":"textbox","accessibleName":"Email"},
                   "value":{"kind":"setText","value":"ada@example.com"}}),
        )
        .await;
    assert_eq!(
        filled["status"], "completed",
        "fill inside the frame: {filled}"
    );
    let typed = wait_for_result(&live, "typed:ada@example.com").await;
    assert_eq!(
        typed["status"], "completed",
        "the frame never saw the value: {typed}"
    );
    live.close().await;
}

/// Waits that name a frame from another site see its controls appear and its
/// text change.
pub async fn wait_for_reaches_into_a_frame_from_another_site(rig: &Rig) {
    let (site, _frame) = cross_site_frame_page(
        r#"<p role="status" aria-label="Frame status">waiting</p>
        <script>parent.postMessage('ready','*');
        setTimeout(() => {
          document.body.insertAdjacentHTML('beforeend', '<button>Late</button>');
          document.querySelector('[aria-label="Frame status"]').textContent = 'done';
        }, 500);</script>"#,
    )
    .await;
    let live = Live::open(rig, &site.url("/host")).await;
    let ready = wait_for_result(&live, "ready").await;
    assert_eq!(
        ready["status"], "completed",
        "the frame never loaded: {ready}"
    );
    let frame = json!([{"role":"iframe","accessibleName":"Widget"}]);
    let appeared = live
        .call(
            "wait_for",
            json!({
                "condition":{"kind":"element",
                             "target":{"role":"button","accessibleName":"Late","framePath":frame},
                             "state":"attached"},
                "timeoutMs":10000
            }),
        )
        .await;
    assert_eq!(
        appeared["status"], "completed",
        "element wait inside the frame: {appeared}"
    );
    let changed = live
        .call(
            "wait_for",
            json!({
                "condition":{"kind":"text",
                             "target":{"role":"status","accessibleName":"Frame status","framePath":frame},
                             "matcher":{"kind":"contains","value":"done"}},
                "timeoutMs":10000
            }),
        )
        .await;
    assert_eq!(
        changed["status"], "completed",
        "text wait inside the frame: {changed}"
    );
    let landmark = live
        .call(
            "wait_for",
            json!({
                "condition":{"kind":"element",
                             "target":{"role":"status","accessibleName":"Frame status","framePath":frame},
                             "state":"visible"},
                "timeoutMs":5000
            }),
        )
        .await;
    assert_eq!(
        landmark["status"], "completed",
        "landmark wait inside the frame: {landmark}"
    );
    live.close().await;
}

/// Every object under `value` whose `accessibleName` is `name` and that
/// carries a `target`, in document order.
fn controls_named<'a>(value: &'a Value, name: &str, out: &mut Vec<&'a Value>) {
    match value {
        Value::Object(map) => {
            if map.get("accessibleName").and_then(Value::as_str) == Some(name)
                && map.get("target").is_some()
            {
                out.push(value);
            }
            map.values()
                .for_each(|child| controls_named(child, name, out));
        }
        Value::Array(items) => items
            .iter()
            .for_each(|child| controls_named(child, name, out)),
        _ => {}
    }
}

/// A form snapshot target for a field inside an iframe with no name acts on
/// that field.
pub async fn form_snapshot_targets_reach_an_unnamed_frame(rig: &Rig) {
    let frame = |posted: &str| {
        page(
            "Frame",
            &format!(
                r#"<label>Code <input oninput="parent.postMessage('{posted}:' + this.value,'*')"></label>
                <script>parent.postMessage('ready','*')</script>"#
            ),
        )
    };
    let host = page(
        "Host",
        r#"<main><h1>Host</h1><iframe src="/first" style="width:400px;height:120px"></iframe>
        <iframe src="/second" style="width:400px;height:120px"></iframe>
        <p role="status" aria-label="Result">idle</p></main>
        <script>addEventListener('message', (event) => { document.querySelector('[aria-label="Result"]').textContent = String(event.data); });</script>"#,
    );
    let site = FixtureSite::spawn(vec![
        ("/host", Route::Html(host)),
        ("/first", Route::Html(frame("first"))),
        ("/second", Route::Html(frame("second"))),
    ])
    .await;
    let live = Live::open(rig, &site.url("/host")).await;
    let ready = wait_for_result(&live, "ready").await;
    assert_eq!(
        ready["status"], "completed",
        "the frame never loaded: {ready}"
    );
    let snapshot = live.call("form_snapshot", json!({})).await;
    let mut controls = Vec::new();
    controls_named(&snapshot, "Code", &mut controls);
    let control = controls
        .get(1)
        .unwrap_or_else(|| panic!("no second framed control in the form snapshot: {snapshot}"));
    let typed = live
        .call(
            "control_action",
            json!({"target":control["target"],"action":{"kind":"setText","value":"42"}}),
        )
        .await;
    assert_eq!(
        typed["status"], "completed",
        "control_action through the second unnamed frame: {typed}"
    );
    let landed = wait_for_result(&live, "second:42").await;
    assert_eq!(
        landed["status"], "completed",
        "the field never got the value: {landed}"
    );
    live.close().await;
}

/// A form inside a frame from another site is listed by the page's form
/// snapshot under IDs of its own, and its control's target acts in that frame.
pub async fn form_snapshot_lists_a_form_inside_a_frame_from_another_site(rig: &Rig) {
    let frame = page(
        "Frame",
        r#"<form aria-label="Apply"><label>Email <input type="email" oninput="parent.postMessage('email:' + this.value,'*')"></label>
        <label>Resume <input type="file"></label></form>
        <script>parent.postMessage('ready','*')</script>"#,
    );
    let frame_site = FixtureSite::spawn(vec![("/frame", Route::Html(frame))]).await;
    let frame_url = frame_site.url("/frame").replace("127.0.0.1", "localhost");
    let body = format!(
        r#"<main><h1>Host</h1><label>Search <input type="search"></label>
        <iframe role="presentation" title="Widget" src="{frame_url}" style="width:400px;height:200px"></iframe>
        <p role="status" aria-label="Result">idle</p></main>
        <script>addEventListener('message', (event) => {{ document.querySelector('[aria-label="Result"]').textContent = String(event.data); }});</script>"#
    );
    let site = FixtureSite::spawn(vec![("/host", Route::Html(page("Host", &body)))]).await;
    let live = Live::open(rig, &site.url("/host")).await;
    let ready = wait_for_result(&live, "ready").await;
    assert_eq!(
        ready["status"], "completed",
        "the frame never loaded: {ready}"
    );
    let snapshot = live.call("form_snapshot", json!({})).await;
    let mut controls = Vec::new();
    for name in ["Search", "Email", "Resume"] {
        controls_named(&snapshot, name, &mut controls);
    }
    let ids: std::collections::HashSet<_> = controls
        .iter()
        .map(|control| control["id"].to_string())
        .collect();
    assert_eq!(
        (controls.len(), ids.len()),
        (3, 3),
        "one control apiece under distinct IDs: {snapshot}"
    );
    let typed = live
        .call(
            "control_action",
            json!({"target":controls[1]["target"],"action":{"kind":"setText","value":"a@b.co"}}),
        )
        .await;
    assert_eq!(
        typed["status"], "completed",
        "control_action through the framed form: {typed}"
    );
    let landed = wait_for_result(&live, "email:a@b.co").await;
    assert_eq!(
        landed["status"], "completed",
        "the framed field never got the value: {landed}"
    );
    live.close().await;
}

/// A new frame stamp must already be reserved in the main document when
/// written, so another snapshot cannot allocate that ID in the meantime.
pub async fn form_snapshot_reserves_control_ids_before_stamping_a_frame(rig: &Rig) {
    let frame = r#"<label>Email <input type="email"></label>
        <script>
          const set = Element.prototype.setAttribute;
          Element.prototype.setAttribute = function(name, value) {
            set.call(this, name, value);
            if (name !== 'data-bobby-control') return;
            const stampedAt = Date.now();
            parent.postMessage({stamp: Number(value), stampedAt}, '*');
            // Keep the frame evaluation in flight after stamping, so the
            // parent can distinguish reservation from an update on return.
            while (Date.now() - stampedAt < 40) {}
          };
          parent.postMessage('ready', '*');
        </script>"#;
    let frame_site = FixtureSite::spawn(vec![("/frame", Route::Html(page("Frame", frame)))]).await;
    let frame_url = frame_site.url("/frame").replace("127.0.0.1", "localhost");
    let body = format!(
        r#"<label>Search <input type="search"></label>
        <p role="status" aria-label="Result">idle</p>
        <script>
          const root = document.documentElement;
          const attribute = 'data-bobby-control-next';
          const updates = [];
          new MutationObserver(() => updates.push([Number(root.getAttribute(attribute)), Date.now()]))
            .observe(root, {{attributes: true, attributeFilter: [attribute]}});
          addEventListener('message', ({{data}}) => {{
            const result = document.querySelector('[aria-label="Result"]');
            result.textContent = data === 'ready' ? data :
              updates.some(([next, at]) => next > data.stamp && at <= data.stampedAt)
                ? 'reserved' : 'allocated before reservation';
          }});
        </script>
        <iframe title="Widget" src="{frame_url}"></iframe>"#
    );
    let site = FixtureSite::spawn(vec![("/host", Route::Html(page("Host", &body)))]).await;
    let live = Live::open(rig, &site.url("/host")).await;
    let ready = wait_for_result(&live, "ready").await;
    assert_eq!(ready["status"], "completed", "{ready}");
    let snapshot = live.call("form_snapshot", json!({})).await;
    let mut controls = Vec::new();
    controls_named(&snapshot, "Email", &mut controls);
    assert_eq!(controls.len(), 1, "{snapshot}");
    let state = live.snapshot(json!({})).await;
    assert!(page_text_contains(&state, "reserved"), "{state}");
    live.close().await;
}

/// Two identical frames from another site side by side: the second frame's
/// snapshot target acts on the second frame.
pub async fn identical_frames_from_another_site_keep_their_own_targets(rig: &Rig) {
    let frame = page(
        "Frame",
        r#"<button onclick="parent.postMessage('pressed','*')">Frame action</button>"#,
    );
    let frame_site = FixtureSite::spawn(vec![("/frame", Route::Html(frame))]).await;
    let frame_url = frame_site.url("/frame").replace("127.0.0.1", "localhost");
    let body = format!(
        r#"<main><h1>Host</h1>
        <iframe title="Widget" src="{frame_url}" style="width:300px;height:120px"></iframe>
        <iframe title="Widget" src="{frame_url}" style="width:300px;height:120px"></iframe>
        <p role="status" aria-label="Result">idle</p></main>
        <script>const frames = [...document.querySelectorAll('iframe')];
        let loaded = 0;
        for (const frame of frames) frame.addEventListener('load', () => {{ if (++loaded === 2) document.querySelector('[aria-label="Result"]').textContent = 'ready'; }});
        addEventListener('message', (event) => {{
          const index = frames.findIndex((frame) => frame.contentWindow === event.source);
          document.querySelector('[aria-label="Result"]').textContent = event.data + ':' + index;
        }});</script>"#
    );
    let site = FixtureSite::spawn(vec![("/host", Route::Html(page("Host", &body)))]).await;
    let live = Live::open(rig, &site.url("/host")).await;
    let ready = wait_for_result(&live, "ready").await;
    assert_eq!(
        ready["status"], "completed",
        "the frames never loaded: {ready}"
    );
    let snapshot = live.snapshot(json!({})).await;
    let mut targets = Vec::new();
    targets_under(&snapshot, &mut targets);
    let actions: Vec<_> = targets
        .iter()
        .filter(|(role, target)| *role == "button" && target["accessibleName"] == "Frame action")
        .collect();
    assert_eq!(actions.len(), 2, "both framed controls: {snapshot}");
    let clicked = live.call("click", json!({"target":actions[1].1})).await;
    assert_eq!(
        clicked["status"], "completed",
        "click in the second frame: {clicked}"
    );
    let pressed = wait_for_result(&live, "pressed:1").await;
    assert_eq!(
        pressed["status"], "completed",
        "the click landed in the wrong frame: {pressed}"
    );
    live.close().await;
}

/// A sandboxed frame, cross-origin to its parent though served by the same
/// site, lists its controls and takes clicks like any other frame.
pub async fn sandboxed_frames_list_and_act(rig: &Rig) {
    let frame = page(
        "Frame",
        r#"<button onclick="parent.postMessage('pressed','*')">Frame action</button>
        <script>parent.postMessage('ready','*')</script>"#,
    );
    let host = page(
        "Host",
        r#"<main><h1>Host</h1>
        <iframe title="Widget" sandbox="allow-scripts" src="/frame" style="width:300px;height:120px"></iframe>
        <p role="status" aria-label="Result">idle</p></main>
        <script>addEventListener('message', (event) => { document.querySelector('[aria-label="Result"]').textContent = String(event.data); });</script>"#,
    );
    let site = FixtureSite::spawn(vec![
        ("/host", Route::Html(host)),
        ("/frame", Route::Html(frame)),
    ])
    .await;
    let live = Live::open(rig, &site.url("/host")).await;
    let ready = wait_for_result(&live, "ready").await;
    assert_eq!(
        ready["status"], "completed",
        "the frame never loaded: {ready}"
    );
    let snapshot = live.snapshot(json!({})).await;
    let mut targets = Vec::new();
    targets_under(&snapshot, &mut targets);
    let actions: Vec<_> = targets
        .iter()
        .filter(|(role, target)| *role == "button" && target["accessibleName"] == "Frame action")
        .collect();
    assert_eq!(actions.len(), 1, "sandboxed framed control: {snapshot}");
    let clicked = live.call("click", json!({"target":actions[0].1})).await;
    assert_eq!(
        clicked["status"], "completed",
        "click in the sandboxed frame: {clicked}"
    );
    let pressed = wait_for_result(&live, "pressed").await;
    assert_eq!(
        pressed["status"], "completed",
        "the click never landed: {pressed}"
    );
    live.close().await;
}

/// A click whose target misses the page but sits inside a frame names the
/// frame path that reaches it, and that path acts.
pub async fn a_main_frame_miss_names_the_frame_holding_the_target(rig: &Rig) {
    let (site, _frame) = cross_site_frame_page(
        r#"<button onclick="parent.postMessage('pressed','*')">Frame action</button>
        <script>parent.postMessage('ready','*')</script>"#,
    )
    .await;
    let live = Live::open(rig, &site.url("/host")).await;
    let ready = wait_for_result(&live, "ready").await;
    assert_eq!(
        ready["status"], "completed",
        "the frame never loaded: {ready}"
    );
    let missed = live
        .call(
            "click",
            json!({"target":{"role":"button","accessibleName":"Frame action"}}),
        )
        .await;
    assert_eq!(missed["error"]["code"], "targetNotFound", "{missed}");
    let message = missed["error"]["message"].as_str().unwrap_or_default();
    let named = message
        .split_once("\"framePath\": ")
        .unwrap_or_else(|| panic!("the miss does not name the frame: {missed}"))
        .1;
    let frame_path: Value = serde_json::from_str(named)
        .unwrap_or_else(|error| panic!("named frame path {named}: {error}"));
    let clicked = live
        .call(
            "click",
            json!({"target":{"role":"button","accessibleName":"Frame action","framePath":frame_path}}),
        )
        .await;
    assert_eq!(
        clicked["status"], "completed",
        "click through the named frame path: {clicked}"
    );
    let pressed = wait_for_result(&live, "pressed").await;
    assert_eq!(
        pressed["status"], "completed",
        "the click never landed: {pressed}"
    );
    live.close().await;
}

/// A click on a control at the corner of a frame from another site with a
/// thick border and padding lands on that control.
pub async fn a_click_lands_inside_a_bordered_frame_from_another_site(rig: &Rig) {
    let (site, _frame) = cross_site_frame_page_with(
        r#"<button style="position:fixed;left:0;top:0;width:24px;height:24px;margin:0"
          onclick="parent.postMessage('pressed','*')">Corner</button>
        <script>parent.postMessage('ready','*')</script>"#,
        r#"title="Widget" style="width:200px;height:120px;border:20px solid #333;padding:10px""#,
    )
    .await;
    let live = Live::open(rig, &site.url("/host")).await;
    let ready = wait_for_result(&live, "ready").await;
    assert_eq!(
        ready["status"], "completed",
        "the frame never loaded: {ready}"
    );
    let clicked = live
        .call(
            "click",
            json!({"target":{"role":"button","accessibleName":"Corner",
                             "framePath":[{"role":"iframe","accessibleName":"Widget"}]}}),
        )
        .await;
    assert_eq!(clicked["status"], "completed", "{clicked}");
    let pressed = wait_for_result(&live, "pressed").await;
    assert_eq!(
        pressed["status"], "completed",
        "the click missed the control: {pressed}"
    );
    live.close().await;
}

/// A snapshot that hits `maxNodes` lists frames from another site in document
/// order: a frame above a long page is listed and acts, one past the cut is not.
pub async fn a_bounded_snapshot_lists_frames_in_document_order(rig: &Rig) {
    let frame = |name: &str, posted: &str| {
        page(
            "Frame",
            &format!(
                r#"<button onclick="parent.postMessage('{posted}-pressed','*')">{name}</button>
                <script>parent.postMessage('{posted}-ready','*')</script>"#
            ),
        )
    };
    let frames = FixtureSite::spawn(vec![
        ("/top", Route::Html(frame("Top action", "top"))),
        ("/bottom", Route::Html(frame("Bottom action", "bottom"))),
    ])
    .await;
    let frame_url = |path: &str| frames.url(path).replace("127.0.0.1", "localhost");
    let links: String = (0..300)
        .map(|index| format!(r#"<a href="/item/{index}">Item {index}</a>"#))
        .collect();
    let body = format!(
        r#"<main><h1>Host</h1>
        <iframe title="Top" src="{top}"></iframe>
        <p role="status" aria-label="Result">idle</p>
        <nav>{links}</nav>
        <iframe title="Bottom" src="{bottom}"></iframe></main>
        <script>addEventListener('message', (event) => {{ document.querySelector('[aria-label="Result"]').textContent += ' ' + event.data; }});</script>"#,
        top = frame_url("/top"),
        bottom = frame_url("/bottom"),
    );
    let site = FixtureSite::spawn(vec![("/host", Route::Html(page("Host", &body)))]).await;
    let live = Live::open(rig, &site.url("/host")).await;
    for ready in ["top-ready", "bottom-ready"] {
        let loaded = wait_for_result(&live, ready).await;
        assert_eq!(
            loaded["status"], "completed",
            "a frame never loaded: {loaded}"
        );
    }
    let snapshot = live.snapshot(json!({"maxNodes":60})).await;
    assert!(
        snapshot.to_string().contains(r#""truncated":true"#),
        "the snapshot does not report truncation: {snapshot}"
    );
    let mut targets = Vec::new();
    targets_under(&snapshot, &mut targets);
    let top = targets
        .iter()
        .find(|(role, target)| *role == "button" && target["accessibleName"] == "Top action")
        .map(|(_, target)| (*target).clone())
        .unwrap_or_else(|| panic!("the frame above the cut is missing: {snapshot}"));
    assert!(
        !targets
            .iter()
            .any(|(_, target)| target["accessibleName"] == "Bottom action"),
        "a frame past the cut was listed: {snapshot}"
    );
    let clicked = live.call("click", json!({"target": top})).await;
    assert_eq!(clicked["status"], "completed", "{clicked}");
    let pressed = wait_for_result(&live, "top-pressed").await;
    assert_eq!(
        pressed["status"], "completed",
        "the click never landed: {pressed}"
    );
    live.close().await;
}

/// A nested frame with the same name as a sibling owner does not receive
/// that sibling's controls or change its target ordinal.
pub async fn snapshot_frame_owners_ignore_nested_frames_with_the_same_name(rig: &Rig) {
    let inner = FixtureSite::spawn(vec![(
        "/inner",
        Route::Html(page("Inner", "<button>Inner action</button>")),
    )])
    .await;
    let first = page(
        "First",
        &format!(
            r#"<button>First action</button><iframe title="Widget" src="{}"></iframe>
        <script>top.postMessage('first-ready','*')</script>"#,
            inner.url("/inner"),
        ),
    );
    let frames = FixtureSite::spawn(vec![
        ("/first", Route::Html(first)),
        ("/second", Route::Html(page("Second", r#"<button onclick="top.postMessage('pressed','*')">Second action</button><script>top.postMessage('second-ready','*')</script>"#))),
    ]).await;
    let host = page(
        "Host",
        &format!(
            r#"<iframe title="Widget" src="{}"></iframe><iframe title="Widget" src="{}"></iframe>
        <p role="status" aria-label="Result">idle</p>
        <script>addEventListener('message',e=>document.querySelector('[aria-label="Result"]').textContent+=' '+e.data)</script>"#,
            frames.url("/first").replace("127.0.0.1", "localhost"),
            frames.url("/second").replace("127.0.0.1", "localhost"),
        ),
    );
    let site = FixtureSite::spawn(vec![("/host", Route::Html(host))]).await;
    let live = Live::open(rig, &site.url("/host")).await;
    for ready in ["first-ready", "second-ready"] {
        assert_eq!(wait_for_result(&live, ready).await["status"], "completed");
    }
    let snapshot = live.snapshot(json!({})).await;
    let first_owner = find_node(&snapshot, "Iframe", Some("Widget"))
        .or_else(|| find_node(&snapshot, "iframe", Some("Widget")))
        .expect("first frame owner");
    assert!(
        find_node(first_owner, "button", Some("First action")).is_some(),
        "{snapshot}"
    );
    assert!(
        find_node(first_owner, "button", Some("Second action")).is_none(),
        "a sibling's controls were inserted into a nested frame: {snapshot}"
    );
    let mut targets = Vec::new();
    targets_under(&snapshot, &mut targets);
    let second = targets
        .iter()
        .find(|(role, target)| *role == "button" && target["accessibleName"] == "Second action")
        .map(|(_, target)| (*target).clone())
        .unwrap_or_else(|| panic!("second frame is missing: {snapshot}"));
    assert_eq!(second["framePath"][0]["ordinal"], 1, "{second}");
    let clicked = live.call("click", json!({"target":second})).await;
    assert_eq!(clicked["status"], "completed", "{clicked}");
    assert_eq!(
        wait_for_result(&live, "pressed").await["status"],
        "completed"
    );
    live.close().await;
}

/// A click on a visible control inside a frame from another site that sits
/// below the fold scrolls the host and lands, instead of reporting it covered.
pub async fn a_click_lands_inside_a_frame_from_another_site_below_the_fold(rig: &Rig) {
    let (site, _frame) = cross_site_frame_page_with(
        r#"<button onclick="parent.postMessage('pressed','*')">Below</button>
        <script>parent.postMessage('ready','*')</script>"#,
        r#"title="Widget" style="display:block;width:200px;height:120px;margin-top:2400px""#,
    )
    .await;
    let live = Live::open(rig, &site.url("/host")).await;
    let ready = wait_for_result(&live, "ready").await;
    assert_eq!(
        ready["status"], "completed",
        "the frame never loaded: {ready}"
    );
    let clicked = live
        .call(
            "click",
            json!({"target":{"role":"button","accessibleName":"Below",
                             "framePath":[{"role":"iframe","accessibleName":"Widget"}]}}),
        )
        .await;
    assert_eq!(clicked["status"], "completed", "{clicked}");
    let pressed = wait_for_result(&live, "pressed").await;
    assert_eq!(
        pressed["status"], "completed",
        "the click missed the control: {pressed}"
    );
    live.close().await;
}

/// Controls inside an untitled frame from another site appear in the snapshot
/// behind an unnamed hop, and their targets click through the frame.
pub async fn snapshot_lists_controls_inside_an_untitled_frame_from_another_site(rig: &Rig) {
    let (site, _frame) = cross_site_frame_page_with(
        r#"<button onclick="parent.postMessage('pressed','*')">Frame action</button>
        <script>parent.postMessage('ready','*')</script>"#,
        r#"style="width:400px;height:200px""#,
    )
    .await;
    let live = Live::open(rig, &site.url("/host")).await;
    let ready = wait_for_result(&live, "ready").await;
    assert_eq!(
        ready["status"], "completed",
        "the frame never loaded: {ready}"
    );
    let snapshot = live.snapshot(json!({})).await;
    let mut targets = Vec::new();
    targets_under(&snapshot, &mut targets);
    let target = targets
        .iter()
        .find(|(role, target)| *role == "button" && target["accessibleName"] == "Frame action")
        .map(|(_, target)| (*target).clone())
        .unwrap_or_else(|| panic!("the framed control is missing: {snapshot}"));
    assert_eq!(
        target["framePath"][0]["accessibleName"], "",
        "unnamed frame hop: {target}"
    );
    let clicked = live.call("click", json!({"target": target})).await;
    assert_eq!(
        clicked["status"], "completed",
        "click through the frame: {clicked}"
    );
    let pressed = wait_for_result(&live, "pressed").await;
    assert_eq!(
        pressed["status"], "completed",
        "the click never landed: {pressed}"
    );
    live.close().await;
}

/// A snapshot scoped to a frame from another site lists the controls of the
/// frame nested in it, and their targets click through both frames.
pub async fn nested_frames_from_other_sites_list_and_act(rig: &Rig) {
    let inner = FixtureSite::spawn(vec![(
        "/inner",
        Route::Html(page(
            "Inner",
            r#"<button onclick="top.postMessage('pressed','*')">Deep action</button>
            <script>top.postMessage('ready','*')</script>"#,
        )),
    )])
    .await;
    let (site, _outer) = cross_site_frame_page(&format!(
        r#"<iframe title="Inner" src="{}" style="width:300px;height:120px"></iframe>"#,
        inner.url("/inner")
    ))
    .await;
    let live = Live::open(rig, &site.url("/host")).await;
    let ready = wait_for_result(&live, "ready").await;
    assert_eq!(
        ready["status"], "completed",
        "the nested frame never loaded: {ready}"
    );
    let snapshot = live
        .snapshot(json!({"target":{"role":"iframe","accessibleName":"Widget"}}))
        .await;
    let mut targets = Vec::new();
    targets_under(&snapshot, &mut targets);
    let listed = targets
        .iter()
        .find(|(role, target)| *role == "button" && target["accessibleName"] == "Deep action")
        .map(|(_, target)| (*target).clone())
        .unwrap_or_else(|| panic!("the nested control is missing: {snapshot}"));
    assert_eq!(
        listed["framePath"].as_array().map(Vec::len),
        Some(2),
        "the target hops both frames: {listed}"
    );
    let clicked = live.call("click", json!({"target": listed})).await;
    assert_eq!(
        clicked["status"], "completed",
        "click through both frames: {clicked}"
    );
    let pressed = wait_for_result(&live, "pressed").await;
    assert_eq!(
        pressed["status"], "completed",
        "the click never landed: {pressed}"
    );
    live.close().await;
}

/// A download link another element covers fails `targetObscured` whether the
/// target names it by role or by CSS, as a click on it does.
pub async fn a_download_from_a_covered_control_fails_obscured(rig: &Rig) {
    let site = FixtureSite::spawn(vec![
        (
            "/covered",
            Route::Html(page(
                "Covered",
                r#"<a id="file" href="/file.bin" download="covered.txt">Get file</a>
                <div style="position:fixed;inset:0;background:rgba(0,0,0,.4)"></div>"#,
            )),
        ),
        (
            "/file.bin",
            Route::Raw {
                content_type: "application/octet-stream",
                body: "covered".into(),
            },
        ),
    ])
    .await;
    let live = Live::open(rig, &site.url("/covered")).await;
    for target in [
        json!({"role":"link","accessibleName":"Get file"}),
        json!({"css":"#file"}),
    ] {
        let downloaded = live
            .call(
                "click_and_wait_for_download",
                json!({"target": target, "timeoutMs": 3000}),
            )
            .await;
        assert_eq!(
            downloaded["error"]["code"], "targetObscured",
            "{target}: {downloaded}"
        );
    }
    live.close().await;
}

/// A link inside a frame from another site downloads its file to the session
/// that clicked it.
pub async fn download_starts_inside_a_frame_from_another_site(rig: &Rig) {
    let frame_site = FixtureSite::spawn(vec![
        (
            "/frame",
            Route::Html(page(
                "Files",
                r#"<a href="/file.bin" download="frame-file.txt">Get file</a>"#,
            )),
        ),
        (
            "/file.bin",
            Route::Raw {
                content_type: "application/octet-stream",
                body: "frame-file".into(),
            },
        ),
    ])
    .await;
    let frame_url = frame_site.url("/frame").replace("127.0.0.1", "localhost");
    let site = FixtureSite::spawn(vec![(
        "/host",
        Route::Html(page(
            "Host",
            &format!(r#"<main><iframe title="Files" src="{frame_url}"></iframe></main>"#),
        )),
    )])
    .await;
    let live = Live::open(rig, &site.url("/host")).await;
    let downloaded = live
        .call(
            "click_and_wait_for_download",
            json!({
                "target":{"role":"link","accessibleName":"Get file",
                          "framePath":[{"role":"iframe","accessibleName":"Files"}]},
                "timeoutMs":10000
            }),
        )
        .await;
    assert_eq!(downloaded["status"], "completed", "{downloaded}");
    assert!(
        downloaded.to_string().contains("frame-file.txt"),
        "{downloaded}"
    );
    live.close().await;
}

/// A parent document's overlay blocks controls inside a frame from another site.
pub async fn framed_pointer_checks_parent_overlays(rig: &Rig) {
    let frame = FixtureSite::spawn(vec![("/frame", Route::Html(page("Frame", r#"<a href="/file" download>Get file</a><script>parent.postMessage('ready','*')</script>"#))) ]).await;
    let url = frame.url("/frame").replace("127.0.0.1", "localhost");
    let host = FixtureSite::spawn(vec![("/host", Route::Html(page("Host", &format!(r#"<iframe title="Files" src="{url}"></iframe><div style="position:fixed;inset:0;z-index:999;background:white">Cover</div><p role="status" aria-label="Result">idle</p><script>addEventListener('message',e=>document.querySelector('[aria-label="Result"]').textContent=e.data)</script>"#))))]).await;
    let live = Live::open(rig, &host.url("/host")).await;
    assert_eq!(wait_for_result(&live, "ready").await["status"], "completed");
    for operation in ["click", "click_and_wait_for_download"] {
        let mut input = json!({"target":{"role":"link","accessibleName":"Get file","framePath":[{"role":"iframe","accessibleName":"Files"}]}});
        if operation == "click_and_wait_for_download" {
            input["timeoutMs"] = json!(1000);
        }
        let result = live.call(operation, input).await;
        assert_eq!(
            result["error"]["code"], "targetObscured",
            "{operation}: {result}"
        );
    }
    live.close().await;
}

/// A frame transform maps the control's local point into the parent viewport.
pub async fn framed_pointer_respects_frame_transforms(rig: &Rig) {
    let (host, _frame) = cross_site_frame_page_with(
        r#"<button style="position:fixed;left:100px;top:70px;width:24px;height:24px;margin:0" onclick="parent.postMessage('pressed','*')">Corner</button><script>parent.postMessage('ready','*')</script>"#,
        r#"title="Widget" style="width:240px;height:180px;transform:scale(1.5);transform-origin:top left""#,
    ).await;
    let live = Live::open(rig, &host.url("/host")).await;
    assert_eq!(wait_for_result(&live, "ready").await["status"], "completed");
    let clicked = live.call("click", json!({"target":{"role":"button","accessibleName":"Corner","framePath":[{"role":"iframe","accessibleName":"Widget"}]}})).await;
    assert_eq!(clicked["status"], "completed", "{clicked}");
    assert_eq!(
        wait_for_result(&live, "pressed").await["status"],
        "completed",
        "click missed the transformed control"
    );
    live.close().await;
}

pub async fn compact_agent_evidence_preserves_journal_diagnostics(rig: &Rig) {
    let site = FixtureSite::spawn(vec![(
        "/projection",
        Route::Html(page(
            "Projection",
            r#"
        <label for="note">Note</label><input id="note">
        <button>Continue</button>
    "#,
        )),
    )])
    .await;
    let live = Live::open(rig, &site.url("/projection")).await;
    let compact = live
        .call(
            "intent_locate",
            json!({"purpose":"Continue","hints":{"role":"button","accessibleName":"Continue"}}),
        )
        .await;
    assert_eq!(compact["status"], "completed", "{compact}");
    let record = compact["evidence"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["kind"] == "intentExecution")
        .expect("intent verification");
    assert_eq!(record["record"]["verification"], "resolved");
    assert_eq!(record["record"]["candidates"], json!([]), "{compact}");
    assert_eq!(
        record["record"]["candidateDetailsOmitted"], true,
        "{compact}"
    );
    serde_json::from_value::<types::CommandOutcome>(compact.clone())
        .expect("compact outcome preserves typed MCP compatibility");

    let journal =
        std::fs::read_to_string(rig.storage_root().join("commands.jsonl")).expect("journal");
    let journaled = journal
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find_map(|record| {
            let outcome = &record["outcome"];
            (outcome["commandId"] == compact["commandId"] && outcome["status"] == "completed")
                .then(|| outcome.clone())
        })
        .expect("the same command persisted before projection");
    let full_record = journaled["evidence"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["kind"] == "intentExecution")
        .expect("journal intent record");
    assert!(!full_record["record"]["candidates"]
        .as_array()
        .unwrap()
        .is_empty());
    assert!(full_record["record"]["planSummary"].is_string());
    assert!(compact.to_string().len() < journaled.to_string().len());
    eprintln!(
        "live outcome bytes: {} -> {}",
        journaled.to_string().len(),
        compact.to_string().len()
    );

    // The envelope escape hatch remains a diagnostic path with typed evidence.
    let diagnostic = rig.tool("command_execute", json!({"envelope":types::CommandEnvelope {
        schema_version: types::CommandEnvelope::SCHEMA_VERSION,
        command_id: types::CommandId::new(), attempt_id: types::AttemptId::new(),
        workflow_id: serde_json::from_value(live.started["workflowId"].clone()).unwrap(),
        session_id: serde_json::from_value(live.session_id.clone()).unwrap(),
        page_id: Some(serde_json::from_value(live.page_id.clone()).unwrap()),
        deadline: types::WireTimestamp::now()+jiff::SignedDuration::from_secs(30),
        command: types::RuntimeCommand::Intent(types::IntentCommand::Locate(types::LocateIntent {
            purpose: "Continue".into(),
            hints: types::IntentHints { role: Some("button".into()), accessible_name: Some("Continue".into()), ..Default::default() },
        })),
    }})).await;
    assert_eq!(diagnostic["status"], "completed", "{diagnostic}");
    let diagnostic_record = diagnostic["evidence"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["kind"] == "intentExecution")
        .expect("diagnostic record");
    assert!(diagnostic_record["record"]["candidates"].is_array());
    serde_json::from_value::<types::CommandOutcome>(diagnostic)
        .expect("full typed outcome remains compatible");

    for detail in ["compact", "full"] {
        let observed = live.observe(json!({"evidenceDetail":detail})).await;
        let evidence = observed["observationOutcome"]["evidence"]
            .as_array()
            .unwrap();
        assert_eq!(
            evidence.iter().any(|item| item["kind"] == "executionPath"),
            detail == "full",
            "{observed}"
        );
    }
    live.close().await;
}

/// The viewport point of the password manager's prompt on
/// [`password_manager_page`]; a vision node answering it stands in for a model.
pub const PASSWORD_MANAGER_PROMPT_POINT: (f64, f64) = (128.0, 32.0);

/// A login form and, like a password-manager extension, a prompt drawn over
/// the page but absent from its accessibility tree that fills both fields on a
/// trusted click. Focusing a field or submitting the form is recorded: a
/// password-manager fill must do neither.
fn password_manager_page() -> String {
    page(
        "Sign in",
        r#"<form id="login">
            <label>Email <input id="user" type="email" autocomplete="username"></label>
            <label>Password <input id="pass" type="password" autocomplete="current-password webauthn"></label>
            <button>Sign in</button>
        </form>
        <div id="prompt" aria-hidden="true" style="position:fixed;top:8px;left:8px;width:240px;height:48px;background:#ff00aa;color:#fff;display:flex;align-items:center;justify-content:center">Saved login</div>
        <p role="status" aria-label="Result" id="result">idle</p>
        <p role="status" aria-label="Field" id="field">untouched</p>
        <script>
            const result = document.getElementById("result");
            document.getElementById("login").addEventListener("submit", (event) => {
                event.preventDefault();
                result.textContent = "submitted";
            });
            for (const input of [user, pass]) {
                input.addEventListener("focus", () => {
                    document.getElementById("field").textContent = "touched";
                });
            }
            document.getElementById("prompt").addEventListener("click", (event) => {
                if (!event.isTrusted) return;
                user.value = "agent@example.test";
                pass.value = "fixture-secret";
                result.textContent = "filled";
            });
        </script>"#,
    )
}

/// Needs a rig whose loopback vision node points at the
/// [`runtime_tests::VISION_MARK`] control. The control is outside the
/// accessibility tree, so only vision can find it, and records a trusted click.
pub async fn a_vision_click_lands_on_the_control_the_screenshot_shows(rig: &Rig) {
    let site = FixtureSite::spawn(vec![(
        "/step",
        Route::Html(page(
            "Step",
            r#"<div id="go" aria-hidden="true" style="position:fixed;top:120px;left:160px;width:200px;height:60px;background:#ff00aa"></div>
            <p role="status" aria-label="Result" id="result">idle</p>
            <script>
                document.getElementById("go").addEventListener("click", (event) => {
                    if (event.isTrusted) document.getElementById("result").textContent = "continued";
                });
            </script>"#,
        )),
    )])
    .await;
    let started = rig
        .tool(
            "workflow_start",
            json!({"profile":"site-regressions","url":site.url("/step"),
                   "executionPolicy":{"visionAssist":true}}),
        )
        .await;
    assert_eq!(started["status"], "completed", "workflow_start: {started}");
    let live = Live {
        rig,
        session_id: started["sessionId"].clone(),
        page_id: started["pageId"].clone(),
        started,
    };
    let followed = live
        .call(
            "intent_follow",
            json!({"purpose":"Continue",
                   "hints":{"role":"button","accessibleName":"Continue"},
                   "expectedState":{"condition":{"kind":"text",
                       "target":{"role":"status","accessibleName":"Result"},
                       "matcher":{"kind":"contains","value":"continued"}},"timeoutMs":5000}}),
        )
        .await;
    assert_eq!(followed["status"], "completed", "intent_follow: {followed}");
    let landed = wait_for_result(&live, "continued").await;
    assert_eq!(
        landed["status"], "completed",
        "the vision click missed the control: {landed}"
    );
    live.close().await;
}

async fn start_password_manager_session(rig: &Rig, url: &str, policy: Value) -> Value {
    let started = rig
        .tool(
            "workflow_start",
            json!({"profile":"site-regressions","url":url,"executionPolicy":policy}),
        )
        .await;
    assert_eq!(started["status"], "completed", "workflow_start: {started}");
    started
}

/// Needs a rig whose loopback vision node answers [`PASSWORD_MANAGER_PROMPT_POINT`].
pub async fn password_manager_fill_clicks_the_managers_prompt(rig: &Rig) {
    let site = FixtureSite::spawn(vec![("/login", Route::Html(password_manager_page()))]).await;
    let started = start_password_manager_session(
        rig,
        &site.url("/login"),
        json!({"passwordManager":true,"visionAssist":true}),
    )
    .await;
    let live = Live {
        rig,
        session_id: started["sessionId"].clone(),
        page_id: started["pageId"].clone(),
        started,
    };
    let filled = live
        .call(
            "intent_fill",
            json!({"purpose":"Sign in with the saved login",
                   "hints":{"role":"textbox","accessibleName":"Password"},
                   "value":{"kind":"passwordManagerFill"}}),
        )
        .await;
    assert_eq!(
        filled["status"], "completed",
        "passwordManagerFill: {filled}"
    );
    assert!(
        !filled.to_string().contains("fixture-secret"),
        "the filled password reached the caller: {filled}"
    );
    let landed = wait_for_result(&live, "filled").await;
    assert_eq!(
        landed["status"], "completed",
        "the prompt never filled: {landed}"
    );
    let untouched = live.call("a11y_snapshot", json!({})).await;
    assert!(
        untouched.to_string().contains("untouched"),
        "the credential field was focused: {untouched}"
    );
    let snapshot = live.call("form_snapshot", json!({})).await;
    let mut emails = Vec::new();
    controls_named(&snapshot, "Email", &mut emails);
    assert_eq!(
        emails.first().map(|control| control["state"].clone()),
        Some(json!({"kind":"text","value":"agent@example.test"})),
        "the username was not filled: {snapshot}"
    );
    let mut passwords = Vec::new();
    controls_named(&snapshot, "Password", &mut passwords);
    assert_eq!(
        passwords.first().map(|control| control["state"].clone()),
        Some(json!({"kind":"redacted","present":true})),
        "the password was not filled: {snapshot}"
    );
    live.close().await;
}

/// A login form the password manager filled as the page loaded, with no
/// prompt left to press.
fn password_manager_filled_page() -> String {
    page(
        "Sign in",
        r#"<form id="login">
            <label>Email <input id="user" type="email" autocomplete="username"></label>
            <label>Password <input id="pass" type="password" autocomplete="current-password"></label>
            <button>Sign in</button>
        </form>
        <script>
            user.value = "agent@example.test";
            pass.value = "fixture-secret";
        </script>"#,
    )
}

/// Without a prompt or vision, a field the manager already filled still
/// completes the fill.
pub async fn password_manager_fill_completes_on_a_field_the_manager_filled(rig: &Rig) {
    let site = FixtureSite::spawn(vec![(
        "/login",
        Route::Html(password_manager_filled_page()),
    )])
    .await;
    let started =
        start_password_manager_session(rig, &site.url("/login"), json!({"passwordManager":true}))
            .await;
    let live = Live {
        rig,
        session_id: started["sessionId"].clone(),
        page_id: started["pageId"].clone(),
        started,
    };
    let filled = live
        .call(
            "intent_fill",
            json!({"purpose":"Sign in with the saved login",
                   "hints":{"role":"textbox","accessibleName":"Email"},
                   "value":{"kind":"passwordManagerFill"}}),
        )
        .await;
    assert_eq!(
        filled["status"], "completed",
        "passwordManagerFill on a filled field: {filled}"
    );
    assert!(
        !filled.to_string().contains("fixture-secret"),
        "the filled password reached the caller: {filled}"
    );
    live.close().await;
}

/// A sign-up form whose two new-password fields the manager's suggestion
/// fills only in part: a trusted click on its prompt fills the confirmation.
fn password_manager_sign_up_page() -> String {
    page(
        "Create account",
        r#"<form id="signup">
            <label>Password <input id="pass" type="password" autocomplete="new-password"></label>
            <button>Create account</button>
        </form>
        <label>Confirm password <input id="repeat" form="signup" type="password" autocomplete="new-password"></label>
        <div id="prompt" aria-hidden="true" style="position:fixed;top:8px;left:8px;width:240px;height:48px;background:#ff00aa;color:#fff;display:flex;align-items:center;justify-content:center">Suggested password</div>
        <p role="status" aria-label="Match" id="match">unset</p>
        <script>
            const match = document.getElementById("match");
            const repeat = document.getElementById("repeat");
            for (const input of [pass, repeat]) {
                input.addEventListener("input", () => {
                    match.textContent = pass.value && pass.value === repeat.value ? "match" : "mismatch";
                });
            }
            document.getElementById("prompt").addEventListener("click", (event) => {
                if (!event.isTrusted) return;
                repeat.value = "fixture-new-secret";
            });
        </script>"#,
    )
}

/// Needs a rig whose loopback vision node answers [`PASSWORD_MANAGER_PROMPT_POINT`].
pub async fn password_manager_fill_sets_both_new_password_fields(rig: &Rig) {
    let site = FixtureSite::spawn(vec![(
        "/signup",
        Route::Html(password_manager_sign_up_page()),
    )])
    .await;
    let started = start_password_manager_session(
        rig,
        &site.url("/signup"),
        json!({"passwordManager":true,"visionAssist":true}),
    )
    .await;
    let live = Live {
        rig,
        session_id: started["sessionId"].clone(),
        page_id: started["pageId"].clone(),
        started,
    };
    let filled = live
        .call(
            "intent_fill",
            json!({"purpose":"Use the suggested password",
                   "hints":{"role":"textbox","accessibleName":"Password"},
                   "value":{"kind":"passwordManagerFill"}}),
        )
        .await;
    assert_eq!(
        filled["status"], "completed",
        "passwordManagerFill on a sign-up form: {filled}"
    );
    assert!(
        !filled.to_string().contains("fixture-new-secret"),
        "the suggested password reached the caller: {filled}"
    );
    let snapshot = live.call("form_snapshot", json!({})).await;
    for name in ["Password", "Confirm password"] {
        let mut fields = Vec::new();
        controls_named(&snapshot, name, &mut fields);
        assert_eq!(
            fields.first().map(|control| control["state"].clone()),
            Some(json!({"kind":"redacted","present":true})),
            "{name} was not filled: {snapshot}"
        );
    }
    let page = live.call("a11y_snapshot", json!({})).await.to_string();
    assert!(page.contains("\"match\""), "the fields differ: {page}");
    live.close().await;
}

pub async fn password_manager_fill_keeps_distinct_form_owners_separate(rig: &Rig) {
    const FIELDS: &str = r#"
        <label>Password <input type="password" autocomplete="new-password"></label>
        <label>Other password <input form="other" type="password" autocomplete="new-password" value="fixture-value"></label>"#;
    let site = FixtureSite::spawn(vec![
        ("/unowned", Route::Html(page("Unowned fields", FIELDS))),
        (
            "/different-owners",
            Route::Html(page(
                "Separate forms",
                &format!(r#"<form id="signup">{FIELDS}</form><form id="other"></form>"#),
            )),
        ),
    ])
    .await;
    for path in ["/unowned", "/different-owners"] {
        let started =
            start_password_manager_session(rig, &site.url(path), json!({"passwordManager":true}))
                .await;
        let live = Live {
            rig,
            session_id: started["sessionId"].clone(),
            page_id: started["pageId"].clone(),
            started,
        };
        let filled = live
            .call(
                "intent_fill",
                json!({"purpose":"Use the suggested password",
                       "hints":{"role":"textbox","accessibleName":"Password"},
                       "value":{"kind":"passwordManagerFill"}}),
            )
            .await;
        assert_eq!(
            filled["status"], "failed",
            "unexpected fill on {path}: {filled}"
        );
        let snapshot = live.call("form_snapshot", json!({})).await;
        let mut fields = Vec::new();
        controls_named(&snapshot, "Password", &mut fields);
        assert_eq!(
            fields.first().map(|control| control["state"].clone()),
            Some(json!({"kind":"redacted","present":false})),
            "the target field changed on {path}: {snapshot}"
        );
        live.close().await;
    }
}

/// The document of an inline menu served from another origin: it keeps focus
/// on its own item and asks its host page to close it on Escape.
fn inline_menu_frame() -> String {
    page(
        "Menu",
        r#"<button id="item">Saved login</button>
        <script>
            const item = document.getElementById("item");
            addEventListener("focus", () => item.focus());
            if (document.hasFocus()) item.focus();
            addEventListener("keydown", (event) => {
                if (event.key === "Escape") parent.postMessage("close-menu", "*");
            });
        </script>"#,
    )
}

/// A login form that, like a password manager's inline menu, opens a frame
/// from `menu_url` under the email field when the field takes focus. The frame
/// takes focus and covers the fields below; it closes on Escape for good.
fn inline_menu_page(menu_url: &str) -> String {
    page(
        "Sign in",
        &format!(
            r#"<style>label {{ display: block; margin: 4px 0; }}</style>
            <form id="login">
                <label>Email <input id="user" type="email" autocomplete="username"></label>
                <label>Password <input id="pass" type="password" autocomplete="current-password"></label>
                <button id="go" type="button">Continue</button>
            </form>
            <p role="status" aria-label="Result" id="result">idle</p>
            <script>
                let menu = null;
                let dismissed = false;
                user.addEventListener("focus", () => {{
                    if (menu || dismissed) return;
                    const box = user.getBoundingClientRect();
                    menu = document.createElement("iframe");
                    menu.src = {menu_url:?};
                    menu.style = `position:absolute;left:0;top:${{box.bottom + scrollY}}px;width:420px;height:160px;border:0;background:#fff;z-index:2147483647`;
                    document.body.append(menu);
                    menu.focus();
                }});
                addEventListener("message", (event) => {{
                    if (event.data !== "close-menu" || !menu) return;
                    menu.remove();
                    menu = null;
                    dismissed = true;
                }});
                document.getElementById("go").addEventListener("click", (event) => {{
                    if (event.isTrusted) document.getElementById("result").textContent = "continued";
                }});
            </script>"#
        ),
    )
}

async fn inline_menu_session(rig: &Rig) -> (FixtureSite, FixtureSite, Value) {
    let menu = FixtureSite::spawn(vec![("/menu", Route::Html(inline_menu_frame()))]).await;
    let site = FixtureSite::spawn(vec![(
        "/login",
        Route::Html(inline_menu_page(&menu.url("/menu"))),
    )])
    .await;
    let started = rig
        .tool(
            "workflow_start",
            json!({"profile":"site-regressions","url":site.url("/login")}),
        )
        .await;
    assert_eq!(started["status"], "completed", "workflow_start: {started}");
    (menu, site, started)
}

pub async fn set_text_closes_a_frame_menu_that_takes_the_fields_focus(rig: &Rig) {
    let (_menu, _site, started) = inline_menu_session(rig).await;
    let live = Live {
        rig,
        session_id: started["sessionId"].clone(),
        page_id: started["pageId"].clone(),
        started,
    };
    let typed = live
        .call(
            "control_action",
            json!({"target":{"role":"textbox","accessibleName":"Email"},
                   "action":{"kind":"setText","value":"agent@example.test"}}),
        )
        .await;
    assert_eq!(
        typed["status"], "completed",
        "setText under a menu: {typed}"
    );
    let snapshot = live.call("form_snapshot", json!({})).await;
    let mut emails = Vec::new();
    controls_named(&snapshot, "Email", &mut emails);
    assert_eq!(
        emails.first().map(|control| control["state"].clone()),
        Some(json!({"kind":"text","value":"agent@example.test"})),
        "the email was not typed: {snapshot}"
    );
    live.close().await;
}

pub async fn dismiss_obstruction_closes_a_frame_menu_without_vision(rig: &Rig) {
    let (_menu, _site, started) = inline_menu_session(rig).await;
    let live = Live {
        rig,
        session_id: started["sessionId"].clone(),
        page_id: started["pageId"].clone(),
        started,
    };
    let continue_button = json!({"role":"button","accessibleName":"Continue"});
    let opened = live
        .call(
            "click",
            json!({"target":{"role":"textbox","accessibleName":"Email"}}),
        )
        .await;
    assert_eq!(opened["status"], "completed", "click Email: {opened}");
    let covered = live
        .call("click", json!({"target":continue_button.clone()}))
        .await;
    assert_eq!(
        covered["error"]["code"], "targetObscured",
        "the menu does not cover the button: {covered}"
    );
    let dismissed = live
        .call(
            "intent_dismiss_obstruction",
            json!({"purpose":"Close the menu over the sign-in form"}),
        )
        .await;
    assert_eq!(
        dismissed["status"], "completed",
        "dismiss the frame menu: {dismissed}"
    );
    let clicked = live.call("click", json!({"target":continue_button})).await;
    assert_eq!(clicked["status"], "completed", "click Continue: {clicked}");
    let landed = wait_for_result(&live, "continued").await;
    assert_eq!(landed["status"], "completed", "the click missed: {landed}");
    live.close().await;
}

pub async fn password_manager_fill_never_touches_the_field(rig: &Rig) {
    let site = FixtureSite::spawn(vec![("/login", Route::Html(password_manager_page()))]).await;
    let started =
        start_password_manager_session(rig, &site.url("/login"), json!({"passwordManager":true}))
            .await;
    let live = Live {
        rig,
        session_id: started["sessionId"].clone(),
        page_id: started["pageId"].clone(),
        started,
    };
    let unfilled = live
        .call(
            "control_action",
            json!({"target":{"role":"textbox","accessibleName":"Password"},
                   "action":{"kind":"passwordManagerFill"}}),
        )
        .await;
    assert_eq!(
        unfilled["error"]["code"], "verificationFailed",
        "nothing filled the field: {unfilled}"
    );
    let page = live.call("a11y_snapshot", json!({})).await.to_string();
    assert!(
        page.contains("untouched"),
        "the credential field was focused: {page}"
    );
    assert!(page.contains("idle"), "the form was submitted: {page}");
    live.close().await;
}

/// The secret the fixture credential command prints.
const CREDENTIAL_SECRET: &str = "fixture-Pass-42";

/// A login form whose submit uses the password its own `input` listener saw,
/// as a framework-controlled form does: a value set without input events
/// signs nothing in. Focusing a field is recorded.
fn credential_page() -> String {
    page(
        "Sign in",
        &format!(
            r#"<form id="login">
            <label>Email <input id="user" type="email" autocomplete="username"></label>
            <label>Password <input id="pass" type="password" autocomplete="current-password"></label>
            <button>Sign in</button>
        </form>
        <p role="status" aria-label="Result" id="result">idle</p>
        <p role="status" aria-label="Field" id="field">untouched</p>
        <script>
            let typed = "";
            pass.addEventListener("input", () => {{ typed = pass.value; }});
            pass.addEventListener("focus", () => {{ field.textContent = "touched"; }});
            login.addEventListener("submit", (event) => {{
                event.preventDefault();
                result.textContent = typed === "{CREDENTIAL_SECRET}" ? "signed in" : "rejected " + typed.length;
            }});
        </script>"#
        ),
    )
}

/// A login site, the credentials a rig built after it is configured with,
/// and the log their commands append to when they run.
pub struct CredentialFixture {
    pub site: FixtureSite,
    pub credentials: Vec<config::CredentialConfig>,
    run_log: std::path::PathBuf,
    _dir: tempfile::TempDir,
}

pub async fn credential_fixture() -> CredentialFixture {
    let site = FixtureSite::spawn(vec![("/login", Route::Html(credential_page()))]).await;
    let dir = tempfile::tempdir().expect("credential command dir");
    let run_log = dir.path().join("ran");
    let command = |label: &str, secret: &str| {
        vec![
            "/bin/sh".to_owned(),
            "-c".to_owned(),
            format!("printf '{label}\\n' >> \"$0\"; printf '%s\\n' '{secret}'"),
            run_log.display().to_string(),
        ]
    };
    let origin = site.url("");
    let credentials = vec![
        config::CredentialConfig {
            name: "fixture".into(),
            origin: origin.clone(),
            command: command("fixture", CREDENTIAL_SECRET),
        },
        // The same server under another origin: never this page's.
        config::CredentialConfig {
            name: "elsewhere".into(),
            origin: origin.replace("127.0.0.1", "localhost"),
            command: command("elsewhere", "never-filled"),
        },
    ];
    CredentialFixture {
        site,
        credentials,
        run_log,
        _dir: dir,
    }
}

impl CredentialFixture {
    fn runs(&self) -> String {
        std::fs::read_to_string(&self.run_log).unwrap_or_default()
    }
}

async fn fill_credential(live: &Live<'_>, field: &str, name: &str) -> Value {
    live.call(
        "intent_fill",
        json!({"purpose":"Sign in",
               "hints":{"role":"textbox","accessibleName":field},
               "value":{"kind":"credential","name":name}}),
    )
    .await
}

/// Needs a rig configured with [`CredentialFixture::credentials`].
pub async fn a_configured_credential_fills_its_password_field(
    rig: &Rig,
    fixture: &CredentialFixture,
) {
    let url = fixture.site.url("/login");

    let refused = start_password_manager_session(rig, &url, json!({"passwordManager":false})).await;
    let without_opt_in = Live {
        rig,
        session_id: refused["sessionId"].clone(),
        page_id: refused["pageId"].clone(),
        started: refused,
    };
    let denied = fill_credential(&without_opt_in, "Password", "fixture").await;
    assert_eq!(
        denied["error"]["code"], "policyDenied",
        "without opt-in: {denied}"
    );
    without_opt_in.close().await;

    let started = start_password_manager_session(rig, &url, json!({"passwordManager":true})).await;
    let live = Live {
        rig,
        session_id: started["sessionId"].clone(),
        page_id: started["pageId"].clone(),
        started,
    };
    let elsewhere = fill_credential(&live, "Password", "elsewhere").await;
    assert_eq!(
        elsewhere["error"]["code"], "policyDenied",
        "another origin's credential: {elsewhere}"
    );
    let into_text = fill_credential(&live, "Email", "fixture").await;
    assert_eq!(
        into_text["error"]["code"], "intentActionMismatch",
        "a text field: {into_text}"
    );
    assert_eq!(fixture.runs(), "", "a command ran for a refused fill");

    let filled = fill_credential(&live, "Password", "fixture").await;
    assert_eq!(filled["status"], "completed", "credential fill: {filled}");
    assert_eq!(fixture.runs(), "fixture\n");
    let untouched = live.call("a11y_snapshot", json!({})).await;
    assert!(
        untouched.to_string().contains("untouched"),
        "the credential field was focused: {untouched}"
    );
    let submitted = live
        .call(
            "click",
            json!({"target":{"role":"button","accessibleName":"Sign in"}}),
        )
        .await;
    assert_eq!(submitted["status"], "completed", "submit: {submitted}");
    let landed = wait_for_result(&live, "signed in").await;
    assert_eq!(
        landed["status"], "completed",
        "the page's own listener did not get the password: {landed}"
    );

    let snapshot = live.call("form_snapshot", json!({})).await;
    let mut passwords = Vec::new();
    controls_named(&snapshot, "Password", &mut passwords);
    assert_eq!(
        passwords.first().map(|control| control["state"].clone()),
        Some(json!({"kind":"redacted","present":true})),
        "{snapshot}"
    );
    let journal =
        std::fs::read_to_string(rig.storage_root().join("commands.jsonl")).unwrap_or_default();
    for seen in [
        filled.to_string(),
        snapshot.to_string(),
        landed.to_string(),
        journal,
    ] {
        assert!(
            !seen.contains(CREDENTIAL_SECRET),
            "the secret left the browser: {seen}"
        );
    }
    live.close().await;
}

pub async fn password_manager_fill_requires_the_session_opt_in(rig: &Rig) {
    let site = FixtureSite::spawn(vec![("/login", Route::Html(password_manager_page()))]).await;
    let started =
        start_password_manager_session(rig, &site.url("/login"), json!({"passwordManager":false}))
            .await;
    let live = Live {
        rig,
        session_id: started["sessionId"].clone(),
        page_id: started["pageId"].clone(),
        started,
    };
    let refused = live
        .call(
            "control_action",
            json!({"target":{"role":"textbox","accessibleName":"Password"},
                   "action":{"kind":"passwordManagerFill"}}),
        )
        .await;
    assert_eq!(
        refused["error"]["code"], "policyDenied",
        "without opt-in: {refused}"
    );
    let idle = live.call("a11y_snapshot", json!({})).await;
    assert!(
        idle.to_string().contains("idle"),
        "the menu was driven without opt-in: {idle}"
    );
    live.close().await;
}

/// The code the fixture code steps accept.
const GOOD_CODE: &str = "482913";

/// A sign-in whose submit lands on a code step. `step` is the markup the code
/// step shows; `verify` is script that calls `accept()` or `reject()` for
/// the entered code.
fn code_step_page(step: &str, verify: &str) -> String {
    let body = format!(
        r#"<main id="app"><form id="signin"><label>Email <input type="email" id="email"></label>
        <button type="submit">Continue</button></form></main>
        <script>
          const app = document.getElementById("app");
          const accept = () => {{
            history.pushState({{}}, "", "/home");
            app.innerHTML = "<h1>Signed in</h1><p id='welcome'>Welcome back</p>";
          }};
          const reject = () => {{
            document.getElementById("note").textContent = "That code is incorrect";
          }};
          app.addEventListener("submit", (event) => {{
            event.preventDefault();
            if (event.target.id === "signin") {{
              app.innerHTML = {step:?};
            }} else {{
              check();
            }}
          }});
          let check = () => {{}};
          {verify}
        </script>"#
    );
    page("Sign in", &body)
}

fn url_contains_home() -> Value {
    json!({"condition":{"kind":"url","matcher":{"kind":"contains","value":"/home"}},"timeoutMs":3000})
}

async fn submit_sign_in(live: &Live<'_>) -> Value {
    live.call(
        "intent_submit_and_verify",
        json!({
            "purpose":"Continue sign-in",
            "hints":{"role":"button","accessibleName":"Continue"},
            "expectedState": url_contains_home()
        }),
    )
    .await
}

fn assert_code_required(result: &Value) {
    assert_eq!(result["status"], "failed", "{result}");
    assert_eq!(
        result["error"]["code"], "verificationCodeRequired",
        "{result}"
    );
    assert_eq!(result["error"]["retryable"], false, "{result}");
    assert_eq!(
        result["error"]["repair"]["doc"], "bobby://failure-taxonomy",
        "{result}"
    );
    assert!(
        result["error"]["repair"]["action"]
            .as_str()
            .is_some_and(|action| action.contains("intent_enter_code")),
        "{result}"
    );
}

fn code_entry(result: &Value) -> &Value {
    let mut found = Vec::new();
    objects_of_kind(result, "codeEntry", &mut found);
    found
        .first()
        .copied()
        .unwrap_or_else(|| panic!("no codeEntry evidence: {result}"))
}

/// A submit that lands on a single code field is `verificationCodeRequired`
/// with the field, its length and the page's own destination line; the code
/// then goes in through `intent_enter_code`, which never echoes it.
pub async fn a_submit_landing_on_a_code_field_asks_for_the_code(rig: &Rig) {
    let step = r#"<h1>Check your email</h1><p>We sent a code to a***@example.com</p>
        <form id="verify"><label for="code">Verification code</label>
        <input id="code" autocomplete="one-time-code" inputmode="numeric" maxlength="6">
        <button type="submit">Verify</button></form><p id="note"></p>"#;
    let verify = format!(
        r#"check = () => {{
          document.getElementById("code").value === "{GOOD_CODE}" ? accept() : reject();
        }};"#
    );
    let site = FixtureSite::spawn(vec![(
        "/signin",
        Route::Html(code_step_page(step, &verify)),
    )])
    .await;
    let live = Live::open(rig, &site.url("/signin")).await;
    let submitted = submit_sign_in(&live).await;
    assert_code_required(&submitted);
    let entry = code_entry(&submitted);
    assert_eq!(
        entry["fields"],
        json!([{"role":"textbox","accessibleName":"Verification code","attributes":{"data-bobby-control":"1"}}]),
        "{submitted}"
    );
    assert_eq!(entry["codeLength"], 6, "{submitted}");
    assert_eq!(
        entry["destinationHint"], "We sent a code to a***@example.com",
        "{submitted}"
    );
    assert_eq!(submitted["pageDerived"], true, "{submitted}");

    let entered = live
        .call(
            "intent_enter_code",
            json!({"code":"482 913","expectedState": url_contains_home()}),
        )
        .await;
    assert_eq!(entered["status"], "completed", "{entered}");
    let text = entered.to_string();
    assert!(
        !text.contains(GOOD_CODE) && !text.contains("482 913"),
        "code echoed: {text}"
    );
    let page = live.snapshot(json!({})).await;
    assert!(page.to_string().contains("Welcome back"), "{page}");
    live.close().await;
}

/// Six one-character boxes that move focus on input: the targets come back in
/// visual order and the code is typed one character per box, then submitted
/// with Enter because the step has no button.
pub async fn a_split_code_takes_one_character_per_box(rig: &Rig) {
    let mut boxes = String::new();
    for index in 1..=6 {
        boxes.push_str(&format!(
            r#"<input class="digit" aria-label="Digit {index}" inputmode="numeric" maxlength="1">"#
        ));
    }
    let step = format!(
        r#"<h1>Enter the code</h1><p>We sent a code to your phone ending in 42</p>
        <div id="boxes">{boxes}</div><p id="note"></p>"#
    );
    let verify = format!(
        r#"app.addEventListener("input", (event) => {{
          const digits = [...document.querySelectorAll(".digit")];
          const at = digits.indexOf(event.target);
          if (at >= 0 && event.target.value && digits[at + 1]) digits[at + 1].focus();
        }});
        app.addEventListener("keydown", (event) => {{
          if (event.key !== "Enter" || !event.target.classList.contains("digit")) return;
          const typed = [...document.querySelectorAll(".digit")].map((box) => box.value).join("");
          typed === "{GOOD_CODE}" ? accept() : reject();
        }});"#
    );
    let site = FixtureSite::spawn(vec![(
        "/signin",
        Route::Html(code_step_page(&step, &verify)),
    )])
    .await;
    let live = Live::open(rig, &site.url("/signin")).await;
    let submitted = submit_sign_in(&live).await;
    assert_code_required(&submitted);
    let entry = code_entry(&submitted);
    let names: Vec<_> = entry["fields"]
        .as_array()
        .expect("fields")
        .iter()
        .map(|field| {
            field["accessibleName"]
                .as_str()
                .unwrap_or_default()
                .to_owned()
        })
        .collect();
    assert_eq!(
        names,
        ["Digit 1", "Digit 2", "Digit 3", "Digit 4", "Digit 5", "Digit 6"],
        "{submitted}"
    );
    assert_eq!(entry["codeLength"], 6, "{submitted}");

    let entered = live
        .call("intent_enter_code", json!({"code":"482-913"}))
        .await;
    assert_eq!(entered["status"], "completed", "{entered}");
    assert!(
        !entered.to_string().contains(GOOD_CODE),
        "code echoed: {entered}"
    );
    let page = live.snapshot(json!({})).await;
    assert!(page.to_string().contains("Welcome back"), "{page}");
    live.close().await;
}

/// `selectOne` on ARIA comboboxes picks the option whose text is the value:
/// a text combobox whose filtered options mount on input (the first match is
/// a different option) and a button-like combobox that opens on click.
pub async fn select_one_picks_the_exact_option_of_an_aria_combobox(rig: &Rig) {
    let body = r#"<label id="lang-label">Language</label>
        <input id="lang" role="combobox" aria-labelledby="lang-label" aria-autocomplete="list" autocomplete="off">
        <div id="source-label">Referral source</div>
        <div id="source" role="combobox" tabindex="0" aria-labelledby="source-label">Choose one</div>
        <p id="picked"></p>
        <div id="portal"></div>
        <script>
          const input = document.getElementById("lang");
          const source = document.getElementById("source");
          const portal = document.getElementById("portal");
          const languages = ["Mother tongue", "Other", "Another language"];
          const show = () => {
            document.getElementById("picked").textContent =
              `Language: ${input.value}; Referral source: ${source.textContent}`;
          };
          const render = (items, event, pick) => {
            portal.innerHTML = "";
            const list = document.createElement("ul");
            list.setAttribute("role", "listbox");
            for (const item of items) {
              const option = document.createElement("li");
              option.setAttribute("role", "option");
              option.setAttribute("aria-selected", "false");
              option.textContent = item;
              option.addEventListener(event, (press) => {
                press.preventDefault();
                pick(item);
                portal.innerHTML = "";
                show();
              });
              list.append(option);
            }
            portal.append(list);
          };
          input.addEventListener("input", () => {
            const query = input.value.toLowerCase();
            const matches = languages.filter((item) => item.toLowerCase().includes(query));
            render(matches, "mousedown", (item) => { input.value = item; });
          });
          input.addEventListener("keydown", (event) => {
            const first = portal.querySelector('[role="option"]');
            if (event.key === "Enter" && first) { input.value = first.textContent; portal.innerHTML = ""; show(); }
          });
          input.addEventListener("blur", () => { if (!languages.includes(input.value)) input.value = ""; });
          source.addEventListener("click", () =>
            render(["Search engine", "Other", "Friend"], "click", (item) => { source.textContent = item; }));
        </script>"#;
    let site = FixtureSite::spawn(vec![("/combo", Route::Html(page("Combo", body)))]).await;
    let live = Live::open(rig, &site.url("/combo")).await;
    for name in ["Language", "Referral source"] {
        let picked = live
            .call(
                "intent_fill",
                json!({"purpose":format!("choose the {name}"),
                       "hints":{"role":"combobox","accessibleName":name},
                       "value":{"kind":"selectOne","value":"Other"}}),
            )
            .await;
        assert_eq!(picked["status"], "completed", "{name}: {picked}");
    }
    let page = live.snapshot(json!({})).await;
    assert!(
        page.to_string()
            .contains("Language: Other; Referral source: Other"),
        "{page}"
    );
    live.close().await;
}

fn controls_of_kind<'a>(value: &'a Value, kind: &str, out: &mut Vec<&'a Value>) {
    match value {
        Value::Object(map) => {
            if map.get("controlKind").and_then(Value::as_str) == Some(kind) {
                out.push(value);
            }
            map.values()
                .for_each(|child| controls_of_kind(child, kind, out));
        }
        Value::Array(items) => items
            .iter()
            .for_each(|child| controls_of_kind(child, kind, out)),
        _ => {}
    }
}

/// Unnamed selects are addressed by their form snapshot control id and
/// target, both of which stay on the same select after the form inserts
/// another one before it; a role and ordinal alone address one by position.
pub async fn control_ids_stay_on_unnamed_controls_when_the_form_grows(rig: &Rig) {
    let body = r#"<form><div id="rows">
        <p>How did you hear about us?</p>
        <select id="hear"><option value="">Choose</option><option>Search</option>
        <option>AI tool - Other</option><option>Other</option></select>
        <p>Are you authorized to work here?</p>
        <select id="auth"><option value="">Choose</option><option>Yes</option><option>No</option></select>
        <p>Do you need sponsorship?</p>
        <select id="visa"><option value="">Choose</option><option>Yes</option><option>No</option></select>
        </div><button type="button" id="add">Add location</button></form>
        <p id="picked"></p>
        <script>
          const show = () => { document.getElementById("picked").textContent = "Picked: " +
            [...document.querySelectorAll("select")].map((s) => s.id + "=" + s.value).join(", "); };
          document.addEventListener("change", show);
          document.getElementById("add").addEventListener("click", () => {
            const location = document.createElement("select");
            location.id = "location";
            location.innerHTML = '<option value="">Choose</option><option>Other</option><option>Yes</option>';
            document.getElementById("rows").prepend(location);
            show();
          });
        </script>"#;
    let site = FixtureSite::spawn(vec![
        ("/form", Route::Html(page("Form", body))),
        ("/fresh", Route::Html(page("Form", body))),
    ])
    .await;
    let live = Live::open(rig, &site.url("/form")).await;
    let snapshot = live.call("form_snapshot", json!({})).await;
    let mut selects = Vec::new();
    controls_of_kind(&snapshot, "selectOne", &mut selects);
    let [hear, auth, _] = selects.as_slice() else {
        panic!("three selects in the form snapshot: {snapshot}");
    };
    let (hear_id, auth_target) = (hear["id"].clone(), auth["target"].clone());
    assert!(
        auth_target.is_object(),
        "an unnamed select has a target: {auth}"
    );

    let added = live
        .call(
            "click",
            json!({"target":{"role":"button","accessibleName":"Add location"}}),
        )
        .await;
    assert_eq!(added["status"], "completed", "{added}");
    let by_id = live
        .call(
            "intent_fill",
            json!({"purpose":"How did you hear about us?","hints":{"accessibleName":hear_id},
                   "value":{"kind":"selectOne","value":"Other"}}),
        )
        .await;
    assert_eq!(by_id["status"], "completed", "by control id: {by_id}");
    let by_target = live
        .call(
            "control_action",
            json!({"target":auth_target,"action":{"kind":"selectOne","value":"Yes"}}),
        )
        .await;
    assert_eq!(
        by_target["status"], "completed",
        "by snapshot target: {by_target}"
    );
    let by_ordinal = live
        .call(
            "intent_fill",
            json!({"purpose":"Do you need sponsorship?","hints":{"role":"combobox","ordinal":3},
                   "value":{"kind":"selectOne","value":"No"}}),
        )
        .await;
    assert_eq!(
        by_ordinal["status"], "completed",
        "by role and ordinal: {by_ordinal}"
    );
    let page = live.snapshot(json!({})).await;
    assert!(
        page.to_string()
            .contains("Picked: location=, hear=Other, auth=Yes, visa=No"),
        "{page}"
    );

    // No snapshot has stamped this page's selects.
    let navigated = live
        .call("navigate", json!({"url":site.url("/fresh")}))
        .await;
    assert_eq!(navigated["status"], "completed", "{navigated}");
    let first = live
        .call(
            "intent_fill",
            json!({"purpose":"Are you authorized to work here?","hints":{"role":"combobox","ordinal":1},
                   "value":{"kind":"selectOne","value":"Yes"}}),
        )
        .await;
    assert_eq!(
        first["status"], "completed",
        "first call on a fresh page: {first}"
    );
    let page = live.snapshot(json!({})).await;
    assert!(
        page.to_string().contains("Picked: hear=, auth=Yes, visa="),
        "{page}"
    );
    live.close().await;
}

/// A submit with no expected state is verified by the page: a required field
/// left empty fails naming it with nothing sent, the corrected submit passes
/// on the URL change, an in-place step passes on its new fields, a code step
/// asks for the code, and a page that does not change fails.
pub async fn a_submit_without_expected_state_is_verified_by_the_page(rig: &Rig) {
    let apply = page(
        "Apply",
        r#"<form method="post" action="/applied"><label>Email <input id="email" type="email" required></label>
        <button type="submit">Send application</button></form>"#,
    );
    let steps = page(
        "Steps",
        r#"<main><h1>Step 1</h1><label id="field">Full name <input id="name"></label>
        <button type="button" id="next">Continue</button></main>
        <script>
          document.getElementById("next").addEventListener("click", () => {
            document.querySelector("h1").textContent = "Step 2";
            document.getElementById("field").innerHTML = 'Phone <input id="phone">';
          });
        </script>"#,
    );
    let code_step = r#"<h1>Check your email</h1><p>We sent a code to a***@example.com</p>
        <form id="verify"><label for="code">Verification code</label>
        <input id="code" autocomplete="one-time-code" inputmode="numeric" maxlength="6">
        <button type="submit">Verify</button></form><p id="note"></p>"#;
    let still = page(
        "Still",
        r#"<main><label>Note <input id="note"></label><button type="button">Save note</button></main>"#,
    );
    let site = FixtureSite::spawn(vec![
        ("/apply", Route::Html(apply)),
        (
            "/applied",
            Route::Html(page(
                "Applied",
                "<main><h1>Application received</h1></main>",
            )),
        ),
        ("/steps", Route::Html(steps)),
        ("/signin", Route::Html(code_step_page(code_step, ""))),
        ("/still", Route::Html(still)),
    ])
    .await;
    let submit = |name: &str| {
        json!({"purpose":format!("press {name}"),
               "hints":{"role":"button","accessibleName":name}})
    };
    let live = Live::open(rig, &site.url("/apply")).await;

    let rejected = live
        .call("intent_submit_and_verify", submit("Send application"))
        .await;
    assert_eq!(rejected["status"], "failed", "{rejected}");
    assert_eq!(
        rejected["error"]["code"], "verificationFailed",
        "{rejected}"
    );
    let message = rejected["error"]["message"].as_str().unwrap_or_default();
    assert!(message.contains("\"Email\""), "{rejected}");
    assert!(
        rejected.to_string().contains("validationRejected"),
        "{rejected}"
    );
    assert_eq!(site.hits("/applied"), 0);

    let filled = live
        .call(
            "intent_fill",
            json!({"purpose":"enter the email","hints":{"role":"textbox","accessibleName":"Email"},
                   "value":{"kind":"setText","value":"ada@example.com"}}),
        )
        .await;
    assert_eq!(filled["status"], "completed", "{filled}");
    let sent = live
        .call("intent_submit_and_verify", submit("Send application"))
        .await;
    assert_eq!(sent["status"], "completed", "{sent}");
    let waited = |result: &Value, holds: &dyn Fn(&Value) -> bool| {
        result["evidence"].as_array().is_some_and(|evidence| {
            evidence
                .iter()
                .any(|item| item["kind"] == "wait" && holds(item))
        })
    };
    assert!(
        waited(&sent, &|item| item["observed"]
            .as_str()
            .is_some_and(|url| url.ends_with("/applied"))),
        "{sent}"
    );
    assert_eq!(site.hits("/applied"), 1);

    let navigated = live
        .call("navigate", json!({"url":site.url("/steps")}))
        .await;
    assert_eq!(navigated["status"], "completed", "{navigated}");
    let stepped = live
        .call("intent_submit_and_verify", submit("Continue"))
        .await;
    assert_eq!(stepped["status"], "completed", "{stepped}");
    assert!(
        waited(&stepped, &|item| item["condition"]["target"]
            ["accessibleName"]
            == "Phone"),
        "{stepped}"
    );

    let navigated = live
        .call("navigate", json!({"url":site.url("/signin")}))
        .await;
    assert_eq!(navigated["status"], "completed", "{navigated}");
    let signed = live
        .call("intent_submit_and_verify", submit("Continue"))
        .await;
    assert_code_required(&signed);

    let navigated = live
        .call("navigate", json!({"url":site.url("/still")}))
        .await;
    assert_eq!(navigated["status"], "completed", "{navigated}");
    let unchanged = live
        .call("intent_submit_and_verify", submit("Save note"))
        .await;
    assert_eq!(unchanged["status"], "failed", "{unchanged}");
    assert_eq!(
        unchanged["error"]["code"], "verificationFailed",
        "{unchanged}"
    );
    assert!(
        unchanged["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("did not change")),
        "{unchanged}"
    );
    live.close().await;
}

/// A code field whose page signs in once the last digit lands: the field is
/// gone before it can be read back, and the page that follows decides.
pub async fn a_code_field_that_submits_itself_completes(rig: &Rig) {
    let step = r#"<h1>Check your email</h1><p>We sent a code to a***@example.com</p>
        <form id="verify"><label for="code">Verification code</label>
        <input id="code" autocomplete="one-time-code" inputmode="numeric" maxlength="6">
        <button type="submit">Verify</button></form><p id="note"></p>"#;
    let verify = format!(
        r#"check = () => {{
          document.getElementById("code").value === "{GOOD_CODE}" ? accept() : reject();
        }};
        app.addEventListener("input", (event) => {{
          if (event.target.id === "code" && event.target.value.length === 6) check();
        }});"#
    );
    let site = FixtureSite::spawn(vec![(
        "/signin",
        Route::Html(code_step_page(step, &verify)),
    )])
    .await;
    let live = Live::open(rig, &site.url("/signin")).await;
    let submitted = submit_sign_in(&live).await;
    assert_code_required(&submitted);

    let entered = live
        .call(
            "intent_enter_code",
            json!({"code":"482 913","expectedState": url_contains_home()}),
        )
        .await;
    assert_eq!(entered["status"], "completed", "{entered}");
    let page = live.snapshot(json!({})).await;
    assert!(page.to_string().contains("Welcome back"), "{page}");
    live.close().await;
}

/// A fill-only request verifies the value on the page even if entering a
/// different value into the same field removes the control.
pub async fn a_fill_only_code_requires_readback(rig: &Rig) {
    let body = r#"<h1>Enter the code</h1><p>We sent a code to your phone ending in 42</p>
        <label for="code">Verification code</label>
        <input id="code" autocomplete="one-time-code" inputmode="numeric" maxlength="6">
        <script>
          document.getElementById("code").addEventListener("input", (event) => {
            if (event.target.value === "482913") event.target.remove();
          });
        </script>"#;
    let site = FixtureSite::spawn(vec![("/code", Route::Html(page("Code", body)))]).await;
    let live = Live::open(rig, &site.url("/code")).await;
    let retained = live
        .call("intent_enter_code", json!({"code":"111222","submit":false}))
        .await;
    assert_eq!(retained["status"], "completed", "{retained}");

    let removed = live
        .call("intent_enter_code", json!({"code":"482913","submit":false}))
        .await;
    assert_eq!(removed["status"], "failed", "{removed}");
    assert_eq!(removed["error"]["code"], "verificationFailed", "{removed}");
    live.close().await;
}

/// Exiting a named code box on its first digit differs from a page that
/// submits after all digits have landed.
pub async fn leaving_a_split_code_step_early_fails_verification(rig: &Rig) {
    let form = r#"<h1>Enter the verification code</h1>
        <form id="code-step">
        <input aria-label="Verification code digit 1" inputmode="numeric" maxlength="1">
        <input aria-label="Verification code digit 2" inputmode="numeric" maxlength="1">
        <input aria-label="Verification code digit 3" inputmode="numeric" maxlength="1">
        <input aria-label="Verification code digit 4" inputmode="numeric" maxlength="1">
        </form><div id="result"></div>"#;
    let code_step = |exit_index: usize, result: &str| {
        page(
            "Code",
            &format!(
                r#"{form}<script>
                const step = document.getElementById('code-step');
                const digits = [...step.querySelectorAll('input')];
                step.addEventListener('input', (event) => {{
                    if (event.target === digits[{exit_index}] &&
                        digits.slice(0, {exit_index} + 1).every(digit => digit.value)) {{
                        step.remove();
                        document.getElementById('result').textContent = '{result}';
                    }}
                }});
                </script>"#
            ),
        )
    };
    let site = FixtureSite::spawn(vec![
        ("/expired", Route::Html(code_step(0, "Session expired"))),
        ("/accepted", Route::Html(code_step(3, "Code accepted"))),
    ])
    .await;
    let expired = Live::open(rig, &site.url("/expired")).await;
    let outcome = expired
        .call("intent_enter_code", json!({"code":"4829"}))
        .await;
    assert_eq!(outcome["error"]["code"], "verificationFailed", "{outcome}");
    let page = expired.snapshot(json!({})).await;
    assert!(page_text_contains(&page, "Session expired"), "{page}");
    expired.close().await;

    let accepted = Live::open(rig, &site.url("/accepted")).await;
    let outcome = accepted
        .call("intent_enter_code", json!({"code":"4829"}))
        .await;
    assert_eq!(outcome["status"], "completed", "{outcome}");
    let page = accepted.snapshot(json!({})).await;
    assert!(page_text_contains(&page, "Code accepted"), "{page}");
    accepted.close().await;
}

/// Losing unnamed code boxes proves neither that every digit was typed
/// nor that the page accepted the code.
pub async fn disappearing_unnamed_code_boxes_require_a_verified_outcome(rig: &Rig) {
    let body = r#"<h1>Enter the verification code</h1><form id="code-step">
        <input aria-label="Security code" inputmode="numeric" maxlength="1">
        <input inputmode="numeric" maxlength="1">
        <input inputmode="numeric" maxlength="1">
        <input inputmode="numeric" maxlength="1">
        </form><p id="result" role="status" aria-label="Result"></p>
        <script>
          const step = document.getElementById("code-step");
          const digits = [...step.querySelectorAll("input")];
          step.addEventListener("input", ({target}) => {
            if (!target.value) return;
            const expired = location.pathname === "/expired";
            const next = digits[digits.indexOf(target) + 1];
            if (!expired && next) {
              next.focus();
              return;
            }
            const typed = digits.map(digit => digit.value).join("");
            step.remove();
            document.getElementById("result").textContent =
              typed === "4829" ? "Code accepted" : "Session expired";
          });
        </script>"#;
    let site = FixtureSite::spawn(
        ["/expired", "/accepted"]
            .into_iter()
            .map(|path| (path, Route::Html(page("Code", body))))
            .collect(),
    )
    .await;
    let expired = Live::open(rig, &site.url("/expired")).await;
    let result = expired
        .call("intent_enter_code", json!({"code":"4829"}))
        .await;
    assert_eq!(result["error"]["code"], "verificationFailed", "{result}");
    let snapshot = expired.snapshot(json!({})).await;
    assert!(
        page_text_contains(&snapshot, "Session expired"),
        "{snapshot}"
    );
    expired.close().await;

    let accepted = Live::open(rig, &site.url("/accepted")).await;
    let result = accepted
        .call(
            "intent_enter_code",
            json!({"code":"4829","expectedState":{"condition":{"kind":"text",
                   "target":{"role":"status","accessibleName":"Result"},
                   "matcher":{"kind":"contains","value":"Code accepted"}},"timeoutMs":1000}}),
        )
        .await;
    let snapshot = accepted.snapshot(json!({})).await;
    assert!(
        page_text_contains(&snapshot, "Code accepted"),
        "{result} {snapshot}"
    );
    assert_eq!(result["status"], "completed", "{result}");
    accepted.close().await;
}

/// Eight boxes where only the first has a name: the code is typed from the
/// first box while the page moves focus on input, and every box is read back.
pub async fn a_split_code_with_one_named_box_takes_the_code(rig: &Rig) {
    const CODE: &str = "48291337";
    let mut boxes = String::from(
        r#"<input class="digit" aria-label="Security code" inputmode="numeric" maxlength="1">"#,
    );
    for _ in 2..=8 {
        boxes.push_str(r#"<input class="digit" inputmode="numeric" maxlength="1">"#);
    }
    let step = format!(
        r#"<h1>Enter the code</h1><p>We sent a code to your phone ending in 42</p>
        <div id="boxes">{boxes}</div><p id="note"></p>"#
    );
    let verify = format!(
        r#"app.addEventListener("input", (event) => {{
          const digits = [...document.querySelectorAll(".digit")];
          const at = digits.indexOf(event.target);
          if (at >= 0 && event.target.value && digits[at + 1]) digits[at + 1].focus();
        }});
        app.addEventListener("keydown", (event) => {{
          if (event.key !== "Enter" || !event.target.classList.contains("digit")) return;
          const typed = [...document.querySelectorAll(".digit")].map((box) => box.value).join("");
          typed === "{CODE}" ? accept() : reject();
        }});"#
    );
    let site = FixtureSite::spawn(vec![(
        "/signin",
        Route::Html(code_step_page(&step, &verify)),
    )])
    .await;
    let live = Live::open(rig, &site.url("/signin")).await;
    let submitted = submit_sign_in(&live).await;
    assert_code_required(&submitted);
    assert_eq!(code_entry(&submitted)["codeLength"], 8, "{submitted}");

    let entered = live
        .call("intent_enter_code", json!({"code":"4829-1337"}))
        .await;
    assert_eq!(entered["status"], "completed", "{entered}");
    assert!(
        !entered.to_string().contains(CODE),
        "code echoed: {entered}"
    );
    let page = live.snapshot(json!({})).await;
    assert!(page.to_string().contains("Welcome back"), "{page}");
    live.close().await;
}

/// A wrong code fails verification and the page keeps its code step; the
/// right code then gets through. The code never appears in either result.
pub async fn a_wrong_code_fails_without_echoing_it(rig: &Rig) {
    let step = r#"<h1>Check your email</h1><p>We sent a code to a***@example.com</p>
        <form id="verify"><label for="code">Verification code</label>
        <input id="code" autocomplete="one-time-code" maxlength="6">
        <button type="submit">Verify</button></form><p id="note"></p>"#;
    let verify = format!(
        r#"check = () => {{
          document.getElementById("code").value === "{GOOD_CODE}" ? accept() : reject();
        }};"#
    );
    let site = FixtureSite::spawn(vec![(
        "/signin",
        Route::Html(code_step_page(step, &verify)),
    )])
    .await;
    let live = Live::open(rig, &site.url("/signin")).await;
    assert_code_required(&submit_sign_in(&live).await);

    let wrong = live
        .call(
            "intent_enter_code",
            json!({"code":"111222","expectedState": url_contains_home()}),
        )
        .await;
    assert_eq!(wrong["status"], "failed", "{wrong}");
    assert_eq!(wrong["error"]["code"], "verificationFailed", "{wrong}");
    assert!(
        !wrong.to_string().contains("111222"),
        "code echoed: {wrong}"
    );
    assert_eq!(
        code_entry(&wrong)["fields"],
        json!([{"role":"textbox","accessibleName":"Verification code","attributes":{"data-bobby-control":"1"}}]),
        "the failed result does not name the field to retry: {wrong}"
    );

    let right = live
        .call(
            "intent_enter_code",
            json!({"code":GOOD_CODE,"expectedState": url_contains_home()}),
        )
        .await;
    assert_eq!(right["status"], "completed", "{right}");
    assert!(
        !right.to_string().contains(GOOD_CODE),
        "code echoed: {right}"
    );
    live.close().await;
}

fn page_text_contains(page: &Value, text: &str) -> bool {
    page.to_string().contains(text)
}

/// Checkboxes and radios built from ARIA roles take setChecked: a click turns
/// them on, and a control already on stays on.
pub async fn aria_checkboxes_and_radios_take_set_checked(rig: &Rig) {
    let body = r#"<div id="news-label">Send me news</div>
        <div id="news" role="checkbox" aria-checked="false" tabindex="0" aria-labelledby="news-label"
             style="width:16px;height:16px;border:1px solid"></div>
        <div role="radiogroup" aria-label="Work type">
          <div role="radio" aria-checked="false" tabindex="0">Remote</div>
          <div role="radio" aria-checked="false" tabindex="0">Onsite</div>
        </div>
        <p id="picked"></p>
        <script>
          const news = document.getElementById("news");
          const radios = [...document.querySelectorAll('[role="radio"]')];
          const show = () => {
            document.getElementById("picked").textContent = `News: ${news.getAttribute("aria-checked")}; Work: ` +
              radios.filter((r) => r.getAttribute("aria-checked") === "true").map((r) => r.textContent).join(",");
          };
          news.addEventListener("click", () => {
            news.setAttribute("aria-checked", news.getAttribute("aria-checked") === "true" ? "false" : "true");
            show();
          });
          for (const radio of radios) radio.addEventListener("click", () => {
            for (const other of radios) other.setAttribute("aria-checked", String(other === radio));
            show();
          });
        </script>"#;
    let site = FixtureSite::spawn(vec![("/checks", Route::Html(page("Checks", body)))]).await;
    let live = Live::open(rig, &site.url("/checks")).await;
    for attempt in ["first", "again"] {
        let checked = live
            .call(
                "intent_fill",
                json!({"purpose":"opt in to news","hints":{"role":"checkbox","accessibleName":"Send me news"},
                       "value":{"kind":"setChecked","checked":true}}),
            )
            .await;
        assert_eq!(checked["status"], "completed", "{attempt}: {checked}");
    }
    let picked = live
        .call(
            "intent_complete_form",
            json!({"purpose":"Pick the work type",
                   "fields":[{"name":"Work type","purpose":"remote work",
                              "value":{"kind":"setChecked","checked":true},
                              "hints":{"role":"radio","accessibleName":"Remote"}}]}),
        )
        .await;
    assert_eq!(picked["status"], "completed", "{picked}");
    let page = live.snapshot(json!({})).await;
    assert!(
        page_text_contains(&page, "News: true; Work: Remote"),
        "{page}"
    );
    live.close().await;
}

/// An editable region of any contenteditable kind is a form control, and the
/// text typed into it reads back.
pub async fn editable_regions_read_back_their_typed_text(rig: &Rig) {
    let body = r#"<div id="links-label">Links</div>
        <div id="links" role="textbox" contenteditable="plaintext-only" aria-labelledby="links-label"
             style="min-height:2em;border:1px solid"></div>"#;
    let site = FixtureSite::spawn(vec![("/edit", Route::Html(page("Edit", body)))]).await;
    let live = Live::open(rig, &site.url("/edit")).await;
    let snapshot = live.call("form_snapshot", json!({})).await;
    let mut editable = Vec::new();
    controls_of_kind(&snapshot, "contentEditable", &mut editable);
    assert_eq!(
        editable.len(),
        1,
        "the region is a form control: {snapshot}"
    );
    let typed = live
        .call(
            "intent_fill",
            json!({"purpose":"links","hints":{"role":"textbox","accessibleName":"Links"},
                   "value":{"kind":"setText","value":"https://example.org/me"}}),
        )
        .await;
    assert_eq!(typed["status"], "completed", "{typed}");
    live.close().await;
}

pub async fn complete_form_verifies_reformatted_editor_paragraphs(rig: &Rig) {
    let body = r#"<div id="body" role="textbox" contenteditable="plaintext-only"
        aria-label="Message" style="min-height:2em;border:1px solid"></div>
        <script>
          const editor = document.getElementById('body');
          editor.addEventListener('input', () => {
            if (editor.innerText.replace(/\s+/g, ' ').trim() === 'First paragraph Second paragraph') {
              editor.textContent = 'First paragraph\n\n\nSecond paragraph';
            }
          });
        </script>"#;
    let site = FixtureSite::spawn(vec![("/editor", Route::Html(page("Editor", body)))]).await;
    let live = Live::open(rig, &site.url("/editor")).await;
    let filled = live.call("intent_complete_form", json!({
        "purpose":"fill the message",
        "fields":[{"name":"message", "purpose":"enter the message", "hints":{"role":"textbox","accessibleName":"Message"},
                   "value":{"kind":"setText","value":"First paragraph\n\nSecond paragraph"}}]
    })).await;
    assert_eq!(filled["status"], "completed", "{filled}");
    let snapshot = live.call("form_snapshot", json!({})).await;
    assert_eq!(
        snapshot_control(&snapshot, "contentEditable", "Message")["state"],
        json!({"kind":"text","value":"First paragraph   Second paragraph"}),
        "{snapshot}"
    );
    let changed = live.call("intent_complete_form", json!({
        "purpose":"replace the message",
        "fields":[{"name":"message", "purpose":"replace the message", "hints":{"role":"textbox","accessibleName":"Message"},
                   "value":{"kind":"setText","value":"First paragraph\n\nSecond paragraphX"}}]
    })).await;
    assert_ne!(changed["status"], "completed", "{changed}");
    live.close().await;
}

pub async fn complete_form_does_not_snapshot_unrelated_values(rig: &Rig) {
    let body = r#"<form>
        <label>Given name <input id="given"></label>
        <label id="next" hidden>Family name <input id="family"></label>
        <label>Unrelated <input id="unrelated"></label>
        </form><p id="reads">Unrelated snapshot reads: 0</p>
        <script>
          const given = document.getElementById('given');
          const next = document.getElementById('next');
          given.addEventListener('blur', () => { if (given.value) next.hidden = false; });
          const unrelated = document.getElementById('unrelated');
          const reads = document.getElementById('reads');
          let count = 0;
          const nativeValue = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value');
          Object.defineProperty(unrelated, 'value', {
            get() {
              if (new Error().stack.includes('rawControl')) {
                reads.textContent = `Unrelated snapshot reads: ${++count}`;
              }
              return nativeValue.get.call(this);
            }
          });
        </script>"#;
    let site = FixtureSite::spawn(vec![("/form", Route::Html(page("Form", body)))]).await;
    let live = Live::open(rig, &site.url("/form")).await;
    let filled = live
        .call(
            "intent_complete_form",
            json!({"purpose":"Enter names","fields":[
                {"name":"given","hints":{"role":"textbox","accessibleName":"Given name"},
                 "value":{"kind":"setText","value":"Ada"}},
                {"name":"family","hints":{"role":"textbox","accessibleName":"Family name"},
                 "value":{"kind":"setText","value":"Lovelace"}}
            ]}),
        )
        .await;
    assert_eq!(filled["status"], "completed", "{filled}");
    let action = filled["evidence"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["kind"] == "controlAction")
        .expect("revealed control receipt");
    assert_eq!(
        action["action"]["revealedControls"][0]["accessibleName"],
        "Family name"
    );
    let post_state = filled["postState"].to_string();
    assert!(
        post_state.contains("\"value\":\"Lovelace\""),
        "{post_state}"
    );
    assert!(
        post_state.contains("\"Unrelated snapshot reads: 0\""),
        "{post_state}"
    );
    live.close().await;
}

/// type_text replaces a prefilled value unless told to append, and a value of
/// only a line break presses Enter on the text already there.
pub async fn type_text_replaces_a_prefilled_value(rig: &Rig) {
    let body = r#"<label>Location <input id="loc" value="Springfield, IL, USA"></label>
        <label>Search <input id="q" value="rust"></label>
        <p id="echo"></p>
        <script>
          const echo = document.getElementById("echo");
          const loc = document.getElementById("loc");
          const q = document.getElementById("q");
          loc.addEventListener("input", () => { echo.textContent = "Location: " + loc.value; });
          q.addEventListener("keydown", (event) => { if (event.key === "Enter") echo.textContent = "Searched: " + q.value; });
        </script>"#;
    let site = FixtureSite::spawn(vec![("/prefilled", Route::Html(page("Prefilled", body)))]).await;
    let live = Live::open(rig, &site.url("/prefilled")).await;
    let typed = live
        .call(
            "type_text",
            json!({"target":{"role":"textbox","accessibleName":"Location"},"value":"Springfield, Illinois"}),
        )
        .await;
    assert_eq!(typed["status"], "completed", "{typed}");
    let page = live.snapshot(json!({})).await;
    assert!(
        page_text_contains(&page, "Location: Springfield, Illinois\""),
        "{page}"
    );
    let entered = live
        .call(
            "type_text",
            json!({"target":{"role":"textbox","accessibleName":"Search"},"value":"\n"}),
        )
        .await;
    assert_eq!(entered["status"], "completed", "{entered}");
    let page = live.snapshot(json!({})).await;
    assert!(page_text_contains(&page, "Searched: rust"), "{page}");
    live.close().await;
}

/// A name given exactly picks its control over one whose name differs only by
/// a trailing required marker, in either direction.
pub async fn an_exact_name_outranks_one_with_a_required_marker(rig: &Rig) {
    let body = r#"<div role="combobox" tabindex="0" aria-label="Start date">Choose</div>
        <div role="combobox" tabindex="0" aria-label="Start date *">Choose</div>
        <p id="picked"></p>
        <script>
          for (const box of document.querySelectorAll('[role="combobox"]')) box.addEventListener("click", () => {
            document.getElementById("picked").textContent = "Clicked: " + box.getAttribute("aria-label");
          });
        </script>"#;
    let site = FixtureSite::spawn(vec![("/names", Route::Html(page("Names", body)))]).await;
    let live = Live::open(rig, &site.url("/names")).await;
    for name in ["Start date *", "Start date"] {
        let clicked = live
            .call(
                "click",
                json!({"target":{"role":"combobox","accessibleName":name}}),
            )
            .await;
        assert_eq!(clicked["status"], "completed", "{name}: {clicked}");
        let page = live.snapshot(json!({})).await;
        assert!(
            page_text_contains(&page, &format!("Clicked: {name}\"")),
            "{name}: {page}"
        );
    }
    live.close().await;
}

/// A form snapshot target for a control inside a custom element's shadow root
/// drives that control, though the element and its control share an id.
pub async fn snapshot_targets_reach_controls_inside_custom_elements(rig: &Rig) {
    let body = r#"<form><x-field id="repeat-email"></x-field></form>
        <p id="echo"></p>
        <script>
          customElements.define("x-field", class extends HTMLElement {
            connectedCallback() {
              if (this.shadowRoot) return;
              const root = this.attachShadow({ mode: "open" });
              root.innerHTML = '<label for="repeat-email">Repeat email</label>' +
                '<input id="repeat-email" type="email">';
              root.querySelector("input").addEventListener("input", (event) => {
                document.getElementById("echo").textContent = "Repeated: " + event.target.value;
              });
            }
          });
        </script>"#;
    let site = FixtureSite::spawn(vec![("/shadow", Route::Html(page("Shadow", body)))]).await;
    let live = Live::open(rig, &site.url("/shadow")).await;
    let snapshot = live.call("form_snapshot", json!({})).await;
    let mut emails = Vec::new();
    controls_of_kind(&snapshot, "email", &mut emails);
    let [email] = emails.as_slice() else {
        panic!("one email control in the form snapshot: {snapshot}");
    };
    let target = email["target"].clone();
    assert!(
        target["shadowPath"]
            .as_array()
            .is_some_and(|path| path.len() == 1),
        "the target names its shadow host: {email}"
    );
    let typed = live
        .call(
            "type_text",
            json!({"target":target,"value":"ada@example.org"}),
        )
        .await;
    assert_eq!(typed["status"], "completed", "type_text: {typed}");
    let set = live
        .call(
            "control_action",
            json!({"target":target,"action":{"kind":"setText","value":"grace@example.org"}}),
        )
        .await;
    assert_eq!(set["status"], "completed", "control_action: {set}");
    let page = live.snapshot(json!({})).await;
    assert!(
        page_text_contains(&page, "Repeated: grace@example.org"),
        "{page}"
    );
    live.close().await;
}

/// A humanized click on an option scrolled out of its list's view scrolls it
/// in and lands on that option.
pub async fn a_humanized_click_reaches_an_option_scrolled_out_of_its_list(rig: &Rig) {
    let options = (1..=10)
        .map(|index| format!(r#"<div role="option" style="height:30px">Option {index}</div>"#))
        .collect::<String>();
    let body = format!(
        r#"<div role="listbox" aria-label="Source" style="height:90px;overflow:auto;border:1px solid">{options}</div>
        <p id="picked"></p>
        <script>
          for (const option of document.querySelectorAll('[role="option"]')) option.addEventListener("click", () => {{
            document.getElementById("picked").textContent = "Picked: " + option.textContent;
          }});
        </script>"#
    );
    let site = FixtureSite::spawn(vec![("/list", Route::Html(page("List", &body)))]).await;
    let started = rig
        .tool(
            "workflow_start",
            json!({"profile":"site-regressions","url":site.url("/list"),
                   "executionPolicy":{"humanize":true}}),
        )
        .await;
    assert_eq!(started["status"], "completed", "workflow_start: {started}");
    let live = Live {
        rig,
        session_id: started["sessionId"].clone(),
        page_id: started["pageId"].clone(),
        started,
    };
    let clicked = live
        .call(
            "click",
            json!({"target":{"role":"option","accessibleName":"Option 8"}}),
        )
        .await;
    assert_eq!(clicked["status"], "completed", "{clicked}");
    let page = live.snapshot(json!({})).await;
    assert!(page_text_contains(&page, "Picked: Option 8\""), "{page}");
    live.close().await;
}

/// intent_complete_form fills the control a field's role, name and ordinal
/// pick among several with the same name.
pub async fn complete_form_honors_a_field_ordinal(rig: &Rig) {
    let rows = (1..=4)
        .map(|index| {
            format!(r#"<section><h3>Role {index}</h3><label>Title <input></label></section>"#)
        })
        .collect::<String>();
    let body = format!(
        r#"<form>{rows}</form><p id="echo"></p>
        <script>
          document.addEventListener("input", () => {{
            document.getElementById("echo").textContent = "Titles: " +
              [...document.querySelectorAll("input")].map((input) => input.value).join("|");
          }});
        </script>"#
    );
    let site = FixtureSite::spawn(vec![("/rows", Route::Html(page("Rows", &body)))]).await;
    let live = Live::open(rig, &site.url("/rows")).await;
    let filled = live
        .call(
            "intent_complete_form",
            json!({"purpose":"Fill the second role",
                   "fields":[{"name":"Title","purpose":"title of the second role",
                              "value":{"kind":"setText","value":"Engineer"},
                              "hints":{"role":"textbox","accessibleName":"Title","ordinal":1}}]}),
        )
        .await;
    assert_eq!(filled["status"], "completed", "{filled}");
    let page = live.snapshot(json!({})).await;
    assert!(page_text_contains(&page, "Titles: |Engineer||"), "{page}");
    live.close().await;
}

/// Menus opened by a button take selectOne (a radio item) and selectMany
/// (checkbox items), and close once the choice is made.
pub async fn button_menus_take_select_one_and_select_many(rig: &Rig) {
    let body = r#"<form>
        <div id="mode-label">Work mode</div>
        <button type="button" id="mode" aria-haspopup="menu" aria-expanded="false" aria-labelledby="mode-label">Select...</button>
        <div id="mode-menu" role="menu" hidden>
          <div role="menuitemradio" aria-checked="false" tabindex="-1">Remote</div>
          <div role="menuitemradio" aria-checked="false" tabindex="-1">Hybrid</div>
          <div role="menuitemradio" aria-checked="false" tabindex="-1">On site</div>
        </div>
        <div id="langs-label">Languages</div>
        <button type="button" id="langs" aria-haspopup="menu" aria-expanded="false" aria-labelledby="langs-label">Select...</button>
        <div id="langs-menu" role="menu" hidden>
          <div role="menuitemcheckbox" aria-checked="false" tabindex="-1">English</div>
          <div role="menuitemcheckbox" aria-checked="true" tabindex="-1">French</div>
          <div role="menuitemcheckbox" aria-checked="false" tabindex="-1">German</div>
        </div>
        </form><p id="picked"></p>
        <script>
          const menus = [["mode", "mode-menu"], ["langs", "langs-menu"]].map(([b, m]) =>
            [document.getElementById(b), document.getElementById(m)]);
          const checked = (menu) => [...menu.children]
            .filter((item) => item.getAttribute("aria-checked") === "true").map((item) => item.textContent);
          const show = () => {
            document.getElementById("picked").textContent =
              `Work mode: ${checked(menus[0][1]).join(", ")}; Languages: ${checked(menus[1][1]).join(", ")}; ` +
              `open: ${menus.filter(([, menu]) => !menu.hidden).length}`;
          };
          for (const [button, menu] of menus) {
            button.addEventListener("click", () => {
              menu.hidden = !menu.hidden;
              button.setAttribute("aria-expanded", String(!menu.hidden));
              show();
            });
            for (const item of menu.children) {
              item.addEventListener("click", () => {
                if (item.getAttribute("role") === "menuitemradio") {
                  for (const other of menu.children) other.setAttribute("aria-checked", "false");
                  item.setAttribute("aria-checked", "true");
                  button.textContent = item.textContent;
                  menu.hidden = true;
                  button.setAttribute("aria-expanded", "false");
                } else {
                  item.setAttribute("aria-checked", String(item.getAttribute("aria-checked") !== "true"));
                  button.textContent = checked(menu).join(", ") || "Select...";
                }
                show();
              });
            }
          }
          show();
        </script>"#;
    let site = FixtureSite::spawn(vec![("/menus", Route::Html(page("Menus", body)))]).await;
    let live = Live::open(rig, &site.url("/menus")).await;
    let filled = live
        .call(
            "intent_complete_form",
            json!({"purpose":"Fill the preferences",
                   "fields":[
                     {"name":"Work mode","purpose":"work mode",
                      "value":{"kind":"selectOne","value":"Hybrid"},
                      "hints":{"role":"button","accessibleName":"Work mode"}},
                     {"name":"Languages","purpose":"spoken languages",
                      "value":{"kind":"selectMany","values":["English","German"]},
                      "hints":{"role":"button","accessibleName":"Languages"}}]}),
        )
        .await;
    assert_eq!(filled["status"], "completed", "{filled}");
    let page = live.snapshot(json!({})).await;
    assert!(
        page_text_contains(
            &page,
            "Work mode: Hybrid; Languages: English, German; open: 0"
        ),
        "{page}"
    );
    live.close().await;
}

/// In a frame, a button listbox that commits its highlighted option takes the
/// exact option named, and a press the listbox ignores is not reported as a
/// choice, even beside a hidden list of every option.
pub async fn button_listboxes_commit_the_named_option_and_read_it_back(rig: &Rig) {
    let form = r#"<div class="field"><div id="degree-label">Degree</div>
        <button type="button" id="degree" aria-haspopup="listbox" aria-expanded="false" aria-labelledby="degree-label">Select...</button>
        <select hidden aria-hidden="true"><option>First</option><option>Second</option><option>Third</option><option>Fourth</option></select></div>
        <div class="field"><div id="level-label">Level</div>
        <button type="button" id="level" aria-haspopup="listbox" aria-expanded="false" aria-labelledby="level-label">Select...</button>
        <select hidden aria-hidden="true"><option>Low</option><option>Medium</option><option>High</option></select></div>
        <ul id="popup" role="listbox" hidden></ul>
        <script>
          const popup = document.getElementById("popup");
          const fields = {
            degree: ["First", "Second", "Third", "Fourth"],
            level: ["Low", "Medium", "High"],
          };
          const shown = () => {
            parent.document.getElementById("picked").textContent = Object.keys(fields)
              .map((id) => `${id}: ${document.getElementById(id).textContent}`).join("; ");
          };
          let open = null;
          let active = 0;
          const highlight = (index) => {
            active = index;
            [...popup.children].forEach((option, at) => option.setAttribute("aria-selected", String(at === index)));
          };
          const close = () => {
            popup.hidden = true;
            open?.setAttribute("aria-expanded", "false");
            open = null;
          };
          const commit = () => {
            open.textContent = fields[open.id][active];
            close();
            shown();
          };
          for (const id of Object.keys(fields)) {
            const button = document.getElementById(id);
            button.addEventListener("click", () => {
              if (open) { close(); return; }
              open = button;
              popup.innerHTML = "";
              fields[id].forEach((name, index) => {
                const option = document.createElement("li");
                option.setAttribute("role", "option");
                option.textContent = name;
                option.addEventListener("mousemove", () => highlight(index));
                popup.append(option);
              });
              highlight(0);
              popup.hidden = false;
              button.setAttribute("aria-expanded", "true");
            });
          }
          popup.addEventListener("click", () => { if (open?.id === "degree") commit(); });
          popup.addEventListener("keydown", (event) => { if (event.key === "Enter") commit(); });
          shown();
        </script>"#;
    let body = r#"<iframe title="Profile" src="/listbox-form" style="width:400px;height:300px"></iframe><p id="picked"></p>"#;
    let site = FixtureSite::spawn(vec![
        ("/listbox", Route::Html(page("Listbox", body))),
        ("/listbox-form", Route::Html(page("Listbox form", form))),
    ])
    .await;
    let live = Live::open(rig, &site.url("/listbox")).await;
    let picked = live
        .call(
            "intent_fill",
            json!({"purpose":"choose the degree",
                   "hints":{"role":"button","accessibleName":"Degree"},
                   "value":{"kind":"selectOne","value":"Third"}}),
        )
        .await;
    assert_eq!(picked["status"], "completed", "{picked}");
    let page = live.snapshot(json!({})).await;
    assert!(page_text_contains(&page, "degree: Third"), "{page}");
    live.close().await;

    for label in ["Low", "High"] {
        let live = Live::open(rig, &site.url("/listbox")).await;
        let ignored = live
            .call(
                "intent_fill",
                json!({"purpose":"choose the level",
                       "hints":{"role":"button","accessibleName":"Level"},
                       "value":{"kind":"selectOne","value":label}}),
            )
            .await;
        assert_eq!(ignored["error"]["code"], "verificationFailed", "{ignored}");
        let page = live.snapshot(json!({})).await;
        assert!(page_text_contains(&page, "level: Select..."), "{page}");
        live.close().await;
    }
}

pub async fn select_one_reads_the_native_button_label(rig: &Rig) {
    let body = r#"<div>
        <button type="button" id="level" value="field-id" aria-label="Level" aria-haspopup="listbox"
          aria-expanded="false" aria-controls="levels">Select...</button>
        <div id="levels" role="listbox" hidden><div role="option">High</div></div>
        </div><p id="picked"></p>
        <script>
          const button = document.getElementById("level");
          const levels = document.getElementById("levels");
          button.addEventListener("click", () => {
            levels.hidden = false;
            button.setAttribute("aria-expanded", "true");
          });
          levels.firstElementChild.addEventListener("click", () => {
            button.textContent = "High";
            levels.hidden = true;
            button.setAttribute("aria-expanded", "false");
            document.getElementById("picked").textContent = "Committed High";
          });
        </script>"#;
    let site = FixtureSite::spawn(vec![("/levels", Route::Html(page("Levels", body)))]).await;
    let live = Live::open(rig, &site.url("/levels")).await;
    let picked = live
        .call(
            "intent_fill",
            json!({"purpose":"choose the level",
                   "hints":{"role":"button","accessibleName":"Level"},
                   "value":{"kind":"selectOne","value":"High"}}),
        )
        .await;
    let page = live.snapshot(json!({})).await;
    assert!(page_text_contains(&page, "Committed High"), "{page}");
    assert_eq!(picked["status"], "completed", "{picked}");
    live.close().await;
}

/// A text box whose suggestions carry no role takes selectOne: the suggestion
/// reading the value is pressed, so the field keeps it after it loses focus.
pub async fn text_boxes_pick_a_suggestion_without_a_role(rig: &Rig) {
    let body = r#"<form><label for="city">Current location</label>
        <input id="city" type="text" autocomplete="off"><input type="hidden" id="place">
        <div id="results" aria-live="polite"></div></form><p id="picked"></p>
        <script>
          const input = document.getElementById("city");
          const place = document.getElementById("place");
          const results = document.getElementById("results");
          const places = ["Springfield, Region One", "Springfield Heights, Region Two", "Shelbyville, Region One"];
          const show = () => {
            document.getElementById("picked").textContent = `Location: ${input.value} (${place.value || "none"})`;
          };
          input.addEventListener("input", () => {
            place.value = "";
            results.innerHTML = "";
            const query = input.value.toLowerCase();
            places.forEach((name, index) => {
              if (!query || !name.toLowerCase().includes(query)) return;
              const row = document.createElement("div");
              row.textContent = name;
              row.style.padding = "4px";
              row.addEventListener("click", () => {
                input.value = name;
                place.value = `place-${index}`;
                results.innerHTML = "";
                show();
              });
              results.append(row);
            });
          });
          input.addEventListener("blur", () => setTimeout(() => {
            if (!place.value) { input.value = ""; results.innerHTML = ""; }
            show();
          }, 300));
        </script>"#;
    let site = FixtureSite::spawn(vec![("/place", Route::Html(page("Place", body)))]).await;
    let live = Live::open(rig, &site.url("/place")).await;
    let filled = live
        .call(
            "intent_complete_form",
            json!({"purpose":"Set the location",
                   "fields":[{"name":"Current location","purpose":"current location",
                              "value":{"kind":"selectOne","value":"Springfield Heights, Region Two"},
                              "hints":{"role":"textbox","accessibleName":"Current location"}}]}),
        )
        .await;
    assert_eq!(filled["status"], "completed", "{filled}");
    let blurred = live
        .call("click", json!({"target":{"css":"#picked"}}))
        .await;
    assert_eq!(blurred["status"], "completed", "{blurred}");
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    let page = live.snapshot(json!({})).await;
    assert!(
        page_text_contains(&page, "Location: Springfield Heights, Region Two (place-1)"),
        "{page}"
    );
    live.close().await;
}

/// When typing the value leaves no option of a combobox, the failure lists
/// every option it offers, and one of them can then be chosen.
pub async fn a_combobox_without_the_value_lists_its_options(rig: &Rig) {
    let body = r#"<label id="area-label" for="area">Area</label>
        <input id="area" role="combobox" aria-labelledby="area-label" aria-autocomplete="list" aria-controls="area-list" autocomplete="off">
        <div id="area-list" role="listbox"></div><p id="picked"></p>
        <script>
          const input = document.getElementById("area");
          const list = document.getElementById("area-list");
          const areas = ["North Region", "East Region", "Another region in the country", "Other"];
          const render = () => {
            const query = input.value.toLowerCase();
            const matches = areas.filter((area) => area.toLowerCase().includes(query));
            list.innerHTML = matches.length ? "" : '<div class="empty">No options</div>';
            for (const area of matches) {
              const option = document.createElement("div");
              option.setAttribute("role", "option");
              option.textContent = area;
              option.addEventListener("mousedown", (event) => {
                event.preventDefault();
                input.value = area;
                list.innerHTML = "";
                document.getElementById("picked").textContent = `Area: ${area}`;
              });
              list.append(option);
            }
          };
          input.addEventListener("input", render);
          input.addEventListener("focus", render);
        </script>"#;
    let site = FixtureSite::spawn(vec![("/area", Route::Html(page("Area", body)))]).await;
    let live = Live::open(rig, &site.url("/area")).await;
    let missed = live
        .call(
            "intent_fill",
            json!({"purpose":"choose the area",
                   "hints":{"role":"combobox","accessibleName":"Area"},
                   "value":{"kind":"selectOne","value":"Southern Region"}}),
        )
        .await;
    assert_ne!(missed["status"], "completed", "{missed}");
    let message = missed.to_string();
    for area in [
        "North Region",
        "East Region",
        "Another region in the country",
        "Other",
    ] {
        assert!(message.contains(area), "{area} is not listed: {missed}");
    }
    let picked = live
        .call(
            "intent_fill",
            json!({"purpose":"choose the area",
                   "hints":{"role":"combobox","accessibleName":"Area"},
                   "value":{"kind":"selectOne","value":"Another region in the country"}}),
        )
        .await;
    assert_eq!(picked["status"], "completed", "{picked}");
    let page = live.snapshot(json!({})).await;
    assert!(
        page_text_contains(&page, "Area: Another region in the country"),
        "{page}"
    );
    live.close().await;
}

/// Fill does not invoke a page's Enter handler, even for a multiline label.
pub async fn select_one_does_not_submit_a_search_field(rig: &Rig) {
    let body = r#"<form action="/submitted"><label for="topics">Topics</label>
        <input id="topics" name="topics" role="combobox" aria-controls="results" autocomplete="off">
        <div id="results" role="listbox"></div>
        <button type="submit">Save</button></form>
        <script>
          const input = document.getElementById("topics");
          input.addEventListener("keydown", (event) => {
            if (event.key === "Enter") input.form.requestSubmit();
          });
        </script>"#;
    let site = FixtureSite::spawn(vec![
        ("/topics", Route::Html(page("Topics", body))),
        (
            "/submitted",
            Route::Html(page("Submitted", "<p>Search form saved</p>")),
        ),
    ])
    .await;
    for value in ["History", "Art\nHistory"] {
        let live = Live::open(rig, &site.url("/topics")).await;
        let picked = live
            .call(
                "intent_fill",
                json!({"purpose":"choose a topic",
                       "hints":{"role":"combobox","accessibleName":"Topics"},
                       "value":{"kind":"selectOne","value":value}}),
            )
            .await;
        assert_ne!(picked["status"], "completed", "{picked}");
        let page = live.snapshot(json!({})).await;
        assert_eq!(site.hits("/submitted"), 0, "selectOne submitted {value:?}");
        assert!(page_text_contains(&page, "Topics"), "{page}");
        live.close().await;
    }
}

const TOPIC_SEARCH: &str = r#"<label for="topics">Topics</label>
    <input id="topics" role="combobox" aria-controls="topic-results" autocomplete="off">
    <button type="button" id="search">Search topics</button>
    <div id="topic-results" role="listbox" aria-multiselectable="true"></div>
    <div role="listbox"><div id="other" role="option" aria-selected="true">History</div></div>
    <p id="picked"></p>
    <script>
      const input = document.getElementById("topics");
      const results = document.getElementById("topic-results");
      const picked = document.getElementById("picked");
      const render = (name) => {
        const option = document.createElement("div");
        option.setAttribute("role", "option");
        option.setAttribute("aria-selected", "false");
        option.textContent = name;
        option.addEventListener("click", () => {
          if (name === "History") option.setAttribute("aria-selected", "true");
          picked.textContent = `Topic clicked: ${name}`;
        });
        results.replaceChildren(option);
      };
      input.addEventListener("input", () => {
        results.textContent = "";
        if (input.value === "Geography") render(input.value);
      });
      document.getElementById("other").addEventListener("click", () => {
        picked.textContent = "Unrelated History clicked";
      });
      document.getElementById("search").addEventListener("click", () => render(input.value));
    </script>"#;

pub async fn select_one_uses_its_own_open_search_results(rig: &Rig) {
    let site =
        FixtureSite::spawn(vec![("/topics", Route::Html(page("Topics", TOPIC_SEARCH)))]).await;
    let live = Live::open(rig, &site.url("/topics")).await;
    let select = json!({"target":{"role":"combobox","accessibleName":"Topics"},"action":{"kind":"selectOne","value":"History"}});
    let unopened = live.call("control_action", select.clone()).await;
    assert_eq!(unopened["error"]["code"], "targetNotFound", "{unopened}");
    let page = live.snapshot(json!({})).await;
    assert!(
        !page_text_contains(&page, "Unrelated History clicked"),
        "{page}"
    );

    let query = live
        .call(
            "type_text",
            json!({"target":{"css":"#topics"},"value":"History"}),
        )
        .await;
    assert_eq!(query["status"], "completed", "{query}");
    let search = live
        .call("click", json!({"target":{"css":"#search"}}))
        .await;
    assert_eq!(search["status"], "completed", "{search}");
    let picked = live.call("control_action", select).await;
    assert_eq!(picked["status"], "completed", "{picked}");
    let page = live.snapshot(json!({})).await;
    assert!(
        page_text_contains(&page, "Topic clicked: History"),
        "{page}"
    );
    live.close().await;
}

/// A live announcement that copies a roleless suggestion's text must not
/// win a document-wide match just because it appears first.
pub async fn select_one_refuses_ambiguous_roleless_live_rows(rig: &Rig) {
    let body = r#"<div id="announcement" aria-live="polite"></div>
        <label for="city">City</label><input id="city" role="combobox" autocomplete="off">
        <div id="results" aria-live="polite"></div><p id="picked"></p>
        <script>
          const city = document.getElementById("city");
          const picked = document.getElementById("picked");
          city.addEventListener("input", () => {
            for (const [id, message] of [["announcement", "Announcement clicked"],
                                         ["results", "Suggestion clicked"]]) {
              const row = document.createElement("div");
              row.textContent = city.value;
              row.addEventListener("click", () => { picked.textContent = message; });
              document.getElementById(id).replaceChildren(row);
            }
          });
        </script>"#;
    let site = FixtureSite::spawn(vec![("/cities", Route::Html(page("Cities", body)))]).await;
    let live = Live::open(rig, &site.url("/cities")).await;
    let result = live
        .call(
            "control_action",
            json!({"target":{"role":"combobox","accessibleName":"City"},"action":{"kind":"selectOne","value":"Paris"}}),
        )
        .await;
    let snapshot = live.snapshot(json!({})).await;
    assert!(
        !page_text_contains(&snapshot, "Announcement clicked"),
        "{snapshot}"
    );
    assert!(
        !page_text_contains(&snapshot, "Suggestion clicked"),
        "{snapshot}"
    );
    assert_eq!(result["error"]["code"], "targetAmbiguous", "{result}");
    live.close().await;
}

pub async fn select_one_preserves_open_roleless_results(rig: &Rig) {
    let body = r#"<label for="city">City</label>
        <input id="city" role="combobox" aria-controls="results" aria-expanded="false" autocomplete="off">
        <button type="button" id="search">Search cities</button>
        <div id="results"></div><p id="picked"></p>
        <script>
          const input = document.getElementById("city");
          const results = document.getElementById("results");
          const clear = () => {
            results.replaceChildren();
            input.setAttribute("aria-expanded", "false");
          };
          input.addEventListener("input", clear);
          document.getElementById("search").addEventListener("click", () => {
            if (input.value !== "Par") return;
            const row = document.createElement("div");
            row.textContent = "Paris";
            row.addEventListener("click", () => {
              input.value = row.textContent;
              document.getElementById("picked").textContent = "Committed Paris";
              clear();
            });
            results.replaceChildren(row);
            input.setAttribute("aria-expanded", "true");
          });
        </script>"#;
    let site = FixtureSite::spawn(vec![("/cities", Route::Html(page("Cities", body)))]).await;
    let live = Live::open(rig, &site.url("/cities")).await;
    let query = live
        .call("type_text", json!({"target":{"css":"#city"},"value":"Par"}))
        .await;
    assert_eq!(query["status"], "completed", "{query}");
    let search = live
        .call("click", json!({"target":{"css":"#search"}}))
        .await;
    assert_eq!(search["status"], "completed", "{search}");
    let picked = live
        .call(
            "control_action",
            json!({"target":{"role":"combobox","accessibleName":"City"},"action":{"kind":"selectOne","value":"Paris"}}),
        )
        .await;
    assert_eq!(picked["status"], "completed", "{picked}");
    let page = live.snapshot(json!({})).await;
    assert!(page_text_contains(&page, "Committed Paris"), "{page}");
    live.close().await;
}

pub async fn select_one_leaves_existing_shadow_controls_alone(rig: &Rig) {
    let body = r#"<city-picker></city-picker><p id="picked"></p>
        <script>
          customElements.define("city-picker", class extends HTMLElement {
            connectedCallback() {
              const root = this.attachShadow({mode: "open"});
              root.innerHTML = '<label for="city">City</label>' +
                '<input id="city" role="combobox" autocomplete="off">' +
                '<button type="button">Paris</button>';
              root.querySelector("button").addEventListener("click", () => {
                document.getElementById("picked").textContent = "Unrelated Paris clicked";
              });
            }
          });
        </script>"#;
    let site = FixtureSite::spawn(vec![("/cities", Route::Html(page("Cities", body)))]).await;
    let live = Live::open(rig, &site.url("/cities")).await;
    let picked = live
        .call(
            "control_action",
            json!({"target":{"role":"combobox","accessibleName":"City"},"action":{"kind":"selectOne","value":"Paris"}}),
        )
        .await;
    let page = live.snapshot(json!({})).await;
    assert!(
        !page_text_contains(&page, "Unrelated Paris clicked"),
        "{page}"
    );
    assert_eq!(picked["error"]["code"], "targetNotFound", "{picked}");
    live.close().await;
}

pub async fn select_one_does_not_verify_an_uncommitted_search_result(rig: &Rig) {
    let site =
        FixtureSite::spawn(vec![("/topics", Route::Html(page("Topics", TOPIC_SEARCH)))]).await;
    let live = Live::open(rig, &site.url("/topics")).await;
    let picked = live
        .call(
            "control_action",
            json!({"target":{"role":"combobox","accessibleName":"Topics"},"action":{"kind":"selectOne","value":"Geography"}}),
        )
        .await;
    let page = live.snapshot(json!({})).await;
    assert!(
        page_text_contains(&page, "Topic clicked: Geography"),
        "{page}"
    );
    assert_eq!(picked["error"]["code"], "verificationFailed", "{picked}");
    live.close().await;
}

const FILE_SLOTS: &str = r#"<form>
    <div class="slot"><label for="resume">Resume</label><input type="file" id="resume"><span class="shown"></span></div>
    <div class="slot"><label for="cover">Cover letter</label><input type="file" id="cover"><span class="shown"></span></div>
    </form><p id="echo"></p>
    <script>
      for (const input of document.querySelectorAll('input[type="file"]')) {
        input.addEventListener("change", () => {
          const name = input.files[0]?.name;
          if (!name) return;
          input.parentElement.querySelector(".shown").textContent = name;
          input.value = "";
          document.getElementById("echo").textContent += ` ${input.id}=${name}`;
        });
      }
    </script>"#;

/// A file control whose widget takes the file and empties the input reports
/// the file name the widget shows.
pub async fn a_file_control_reports_the_file_its_widget_shows(rig: &Rig, dir: &std::path::Path) {
    let resume = dir.join("first-resume.txt");
    std::fs::write(&resume, "resume-bytes").expect("write resume");
    let site = FixtureSite::spawn(vec![("/slots", Route::Html(page("Slots", FILE_SLOTS)))]).await;
    let live = Live::open(rig, &site.url("/slots")).await;
    let uploaded = live
        .call(
            "upload_files",
            json!({"selector":"#resume","paths":[resume.to_str().expect("utf8 path")]}),
        )
        .await;
    assert_eq!(uploaded["status"], "completed", "{uploaded}");
    let snapshot = live.call("form_snapshot", json!({})).await;
    let mut files = Vec::new();
    controls_of_kind(&snapshot, "file", &mut files);
    let resume_slot = files
        .iter()
        .find(|control| control["accessibleName"] == "Resume")
        .unwrap_or_else(|| panic!("no Resume file control: {snapshot}"));
    assert_eq!(
        resume_slot["state"]["names"],
        json!(["first-resume.txt"]),
        "{resume_slot}"
    );
    let cover_slot = files
        .iter()
        .find(|control| control["accessibleName"] == "Cover letter")
        .unwrap_or_else(|| panic!("no Cover letter file control: {snapshot}"));
    assert!(cover_slot["state"].get("names").is_none(), "{cover_slot}");
    live.close().await;
}

/// An upload addressed by a slot's label lands in that slot, and one whose
/// slot already shows another file is refused instead of replacing it.
pub async fn uploads_by_label_refuse_a_slot_that_shows_a_file(rig: &Rig, dir: &std::path::Path) {
    let first = dir.join("first-resume.txt");
    let second = dir.join("second-resume.txt");
    let cover = dir.join("cover.txt");
    for path in [&first, &second, &cover] {
        std::fs::write(path, "bytes").expect("write upload");
    }
    let path = |path: &std::path::Path| path.to_str().expect("utf8 path").to_owned();
    let site = FixtureSite::spawn(vec![("/slots", Route::Html(page("Slots", FILE_SLOTS)))]).await;
    let live = Live::open(rig, &site.url("/slots")).await;
    for (slot, file) in [("Resume", &first), ("Cover letter", &cover)] {
        let uploaded = live
            .call(
                "upload_files",
                json!({"target":{"role":"button","accessibleName":slot},"paths":[path(file)]}),
            )
            .await;
        assert_eq!(uploaded["status"], "completed", "{slot}: {uploaded}");
    }
    let refused = live
        .call(
            "upload_files",
            json!({"target":{"role":"button","accessibleName":"Resume"},"paths":[path(&second)]}),
        )
        .await;
    assert_ne!(refused["status"], "completed", "{refused}");
    assert!(
        refused.to_string().contains("first-resume.txt"),
        "the refusal names the file the slot shows: {refused}"
    );
    let page = live.snapshot(json!({})).await;
    assert!(
        page_text_contains(&page, "resume=first-resume.txt cover=cover.txt\""),
        "{page}"
    );
    live.close().await;
}

/// type_text with a css target that also matches the editable's wrappers
/// types into the editable node.
pub async fn type_text_css_prefers_the_editable_node(rig: &Rig) {
    let body = r#"<div aria-label="Links" style="padding:4px">
        <div aria-label="Links" style="padding:4px">
          <div aria-label="Links" contenteditable="true" style="min-height:20px;border:1px solid"></div>
        </div></div><p id="echo"></p>
        <script>
          document.addEventListener("input", (event) => {
            document.getElementById("echo").textContent = "Links: " + event.target.innerText;
          });
        </script>"#;
    let site = FixtureSite::spawn(vec![("/links", Route::Html(page("Links", body)))]).await;
    let live = Live::open(rig, &site.url("/links")).await;
    let typed = live
        .call(
            "type_text",
            json!({"target":{"css":"[aria-label=\"Links\"]"},"value":"portfolio link"}),
        )
        .await;
    assert_eq!(typed["status"], "completed", "{typed}");
    let page = live.snapshot(json!({})).await;
    assert!(page_text_contains(&page, "Links: portfolio link"), "{page}");
    live.close().await;
}

/// The single control of `kind` named `name` in a form snapshot.
fn snapshot_control<'a>(snapshot: &'a Value, kind: &str, name: &str) -> &'a Value {
    let mut controls = Vec::new();
    controls_of_kind(snapshot, kind, &mut controls);
    let named = controls
        .into_iter()
        .filter(|control| control["accessibleName"] == name)
        .collect::<Vec<_>>();
    let [control] = named.as_slice() else {
        panic!("one {kind} control named {name:?}: {snapshot}");
    };
    control
}

/// A telephone field is a text box in the form snapshot.
pub async fn a_phone_field_is_a_text_box(rig: &Rig) {
    let body = r#"<form><label for="phone">Phone</label><input type="tel" id="phone"></form>"#;
    let site = FixtureSite::spawn(vec![("/phone", Route::Html(page("Phone", body)))]).await;
    let live = Live::open(rig, &site.url("/phone")).await;
    let snapshot = live.call("form_snapshot", json!({})).await;
    let phone = snapshot_control(&snapshot, "text", "Phone");
    assert_eq!(phone["target"]["role"], "textbox", "{phone}");
    live.close().await;
}

/// A custom select whose text input stays empty: the choice shows in a
/// sibling element, in a short form of the option text.
fn custom_select(id: &str, label: &str, options: &[(&str, &str)], chosen: Option<&str>) -> String {
    let options_html = options
        .iter()
        .map(|(text, short)| format!(r#"<div role="option" data-short="{short}">{text}</div>"#))
        .collect::<String>();
    let shown = chosen.map_or_else(
        || format!(r#"<div class="select__placeholder" id="{id}-placeholder">Select...</div>"#),
        |short| format!(r#"<div class="select__single-value">{short}</div>"#),
    );
    format!(
        r#"<label id="{id}-label" for="{id}">{label}</label>
        <div class="select" data-select="{id}">
          <div class="select__control">
            <div class="select__value-container">{shown}
              <div class="select__input-container"><input id="{id}" role="combobox" aria-autocomplete="list"
                aria-expanded="false" aria-haspopup="true" aria-labelledby="{id}-label"
                aria-controls="{id}-menu" autocomplete="off" value=""></div>
            </div>
            <div class="select__indicators"><span aria-hidden="true">v</span></div>
          </div>
          <div id="{id}-menu" role="listbox" hidden>{options_html}</div>
        </div>"#
    )
}

const CUSTOM_SELECT_SCRIPT: &str = r#"<script>
  for (const select of document.querySelectorAll("[data-select]")) {
    const input = select.querySelector("input");
    const menu = select.querySelector("[role=listbox]");
    const open = () => { menu.hidden = false; input.setAttribute("aria-expanded", "true"); };
    input.addEventListener("focus", open);
    input.addEventListener("mousedown", open);
    input.addEventListener("input", () => {
      open();
      const typed = input.value.toLowerCase();
      for (const option of menu.children) option.hidden = !option.textContent.toLowerCase().includes(typed);
    });
    for (const option of menu.children) {
      option.addEventListener("click", () => {
        const values = select.querySelector(".select__value-container");
        values.querySelector(".select__placeholder, .select__single-value")?.remove();
        const single = document.createElement("div");
        single.className = "select__single-value";
        single.textContent = option.dataset.short;
        values.prepend(single);
        input.value = "";
        menu.hidden = true;
        input.setAttribute("aria-expanded", "false");
        document.getElementById("echo").textContent += ` ${input.id}=${option.textContent}`;
      });
    }
  }
</script>"#;

/// A custom select reads as the value it shows, and choosing an option is
/// verified against the short form the select shows.
pub async fn a_custom_select_reads_and_verifies_its_shown_value(rig: &Rig) {
    let codes = [
        ("Canada +1", "+1"),
        ("United States +1", "+1"),
        ("Sweden +46", "+46"),
    ];
    let body = format!(
        r#"<form>{}{}</form><p id="echo"></p>{CUSTOM_SELECT_SCRIPT}"#,
        custom_select("home", "Home country", &codes, Some("+46")),
        custom_select("dial", "Phone country", &codes, None),
    );
    let site = FixtureSite::spawn(vec![("/select", Route::Html(page("Select", &body)))]).await;
    let live = Live::open(rig, &site.url("/select")).await;
    let snapshot = live.call("form_snapshot", json!({})).await;
    let home = snapshot_control(&snapshot, "combobox", "Home country");
    assert_eq!(
        home["state"],
        json!({"kind":"text","value":"+46"}),
        "{home}"
    );
    let dial = snapshot_control(&snapshot, "combobox", "Phone country");
    assert_eq!(dial["state"], json!({"kind":"empty"}), "{dial}");

    let picked = live
        .call(
            "intent_fill",
            json!({"purpose":"choose the phone country",
                   "hints":{"role":"combobox","accessibleName":"Phone country"},
                   "value":{"kind":"selectOne","value":"United States +1"}}),
        )
        .await;
    assert_eq!(picked["status"], "completed", "{picked}");
    let page = live.snapshot(json!({})).await;
    assert!(page_text_contains(&page, "dial=United States +1"), "{page}");
    live.close().await;
}

/// Checkboxes that share a name and are each marked required need only one
/// checked: once one is, the form reports none of them missing.
pub async fn a_checked_box_satisfies_its_required_group(rig: &Rig) {
    let body = r#"<form><fieldset><legend>How did you hear about us?</legend>
        <label><input type="checkbox" name="source[]" value="site" required> Company website</label>
        <label><input type="checkbox" name="source[]" value="board" required> Job board</label>
        <label><input type="checkbox" name="source[]" value="friend" required> A friend</label>
        </fieldset></form>"#;
    let site = FixtureSite::spawn(vec![("/group", Route::Html(page("Group", body)))]).await;
    let live = Live::open(rig, &site.url("/group")).await;
    let before = live.call("form_snapshot", json!({})).await;
    assert_eq!(
        before["forms"][0]["validity"]["invalidControlIds"]
            .as_array()
            .map(Vec::len),
        Some(3),
        "{before}"
    );
    let checked = live
        .call(
            "control_action",
            json!({"target":{"role":"checkbox","accessibleName":"Company website"},
                   "action":{"kind":"setChecked","checked":true}}),
        )
        .await;
    assert_eq!(checked["status"], "completed", "{checked}");
    let after = live.call("form_snapshot", json!({})).await;
    assert_eq!(after["forms"][0]["validity"]["valid"], true, "{after}");
    let friend = snapshot_control(&after, "checkbox", "A friend");
    assert_eq!(friend["validity"]["valid"], true, "{friend}");
    live.close().await;
}

/// A file slot whose row shows a file the page already holds reports that
/// file, though its input holds none.
pub async fn a_file_slot_reports_the_file_its_row_shows(rig: &Rig) {
    let body = r#"<form><div class="field" role="group" aria-labelledby="resume-label">
        <div id="resume-label">Resume</div>
        <div class="upload"><div class="buttons"><div class="inner"><button type="button">Attach</button>
          <input type="file" id="resume" aria-labelledby="resume-label" style="position:absolute;left:-9999px"></div></div></div>
        <div class="chosen"><span>stored-resume.pdf</span><button type="button" aria-label="Remove file">x</button></div>
        </div></form>"#;
    let site = FixtureSite::spawn(vec![("/slot", Route::Html(page("Slot", body)))]).await;
    let live = Live::open(rig, &site.url("/slot")).await;
    let snapshot = live.call("form_snapshot", json!({})).await;
    let resume = snapshot_control(&snapshot, "file", "Resume");
    assert_eq!(
        resume["state"],
        json!({"kind":"files","count":1,"names":["stored-resume.pdf"]}),
        "{resume}"
    );
    live.close().await;
}

const ATTACH_SLOTS: &str = r#"<form>
    <div class="field" role="group" aria-labelledby="resume-label"><div id="resume-label">Resume/CV</div>
      <button type="button" class="attach">Attach</button>
      <input type="file" id="resume" style="position:absolute;width:1px;height:1px;opacity:0"><span class="shown"></span></div>
    <div class="field" role="group" aria-labelledby="cover-label"><div id="cover-label">Cover Letter</div>
      <button type="button" class="attach">Attach</button>
      <input type="file" id="cover" style="position:absolute;width:1px;height:1px;opacity:0"><span class="shown"></span></div>
    </form><p id="echo"></p>
    <script>
      for (const button of document.querySelectorAll(".attach")) {
        button.addEventListener("click", () => button.parentElement.querySelector("input").click());
      }
      for (const input of document.querySelectorAll('input[type="file"]')) {
        input.addEventListener("change", () => {
          document.getElementById("echo").textContent += ` ${input.id}=${input.files[0]?.name}`;
        });
      }
    </script>"#;

/// An upload addressed to a slot's Attach button lands in that slot's file
/// input, and the upload evidence carries the file's content digest.
pub async fn an_attach_button_uploads_into_its_slot(rig: &Rig, dir: &std::path::Path) {
    use sha2::Digest;
    let cover = dir.join("cover.txt");
    std::fs::write(&cover, "cover-letter-bytes").expect("write cover");
    let site =
        FixtureSite::spawn(vec![("/attach", Route::Html(page("Attach", ATTACH_SLOTS)))]).await;
    let live = Live::open(rig, &site.url("/attach")).await;
    let uploaded = live
        .call(
            "upload_files",
            json!({"target":{"role":"button","accessibleName":"Attach","ordinal":1},
                   "paths":[cover.to_str().expect("utf8 path")]}),
        )
        .await;
    assert_eq!(uploaded["status"], "completed", "{uploaded}");
    let upload = uploaded["evidence"]
        .as_array()
        .and_then(|items| items.iter().find(|item| item["kind"] == "upload"))
        .unwrap_or_else(|| panic!("no upload evidence: {uploaded}"));
    assert_eq!(
        upload["sha256"],
        json!([hex::encode(sha2::Sha256::digest(b"cover-letter-bytes"))]),
        "{upload}"
    );
    let page = live.snapshot(json!({})).await;
    assert!(page_text_contains(&page, "cover=cover.txt"), "{page}");
    live.close().await;
}

/// An upload addressed to a button that opens the file chooser from a file
/// input the page never inserts lands in that input.
pub async fn a_button_that_opens_the_file_chooser_takes_the_upload(
    rig: &Rig,
    dir: &std::path::Path,
) {
    let cover = dir.join("cover.txt");
    std::fs::write(&cover, "cover-letter-bytes").expect("write cover");
    let body = r#"<button type="button" id="pick">Upload</button><p id="echo"></p>
    <script>
      document.getElementById("pick").addEventListener("click", () => {
        const input = document.createElement("input");
        input.type = "file";
        input.addEventListener("change", () => {
          document.getElementById("echo").textContent = `picked=${input.files[0]?.name}`;
        });
        input.click();
      });
    </script>"#;
    let site = FixtureSite::spawn(vec![("/pick", Route::Html(page("Pick", body)))]).await;
    let live = Live::open(rig, &site.url("/pick")).await;
    let uploaded = live
        .call(
            "upload_files",
            json!({"target":{"role":"button","accessibleName":"Upload"},
                   "paths":[cover.to_str().expect("utf8 path")]}),
        )
        .await;
    assert_eq!(uploaded["status"], "completed", "{uploaded}");
    let page = live.snapshot(json!({})).await;
    assert!(page_text_contains(&page, "picked=cover.txt"), "{page}");
    live.close().await;
}

pub async fn a_covered_upload_trigger_leaves_the_covering_input_empty(
    rig: &Rig,
    dir: &std::path::Path,
) {
    let upload = dir.join("upload.txt");
    std::fs::write(&upload, "upload-bytes").expect("write upload");
    let body = r#"<div style="display:grid;width:200px">
        <button type="button" id="upload" style="grid-area:1/1">Upload</button>
        <button type="button" id="cover" style="grid-area:1/1">Other upload</button>
      </div>
      <p id="echo">cover=empty</p>
      <input type="file" id="intended" hidden><input type="file" id="other" hidden>
      <script>
        document.querySelector('#upload').onclick = () => document.querySelector('#intended').click();
        const other = document.querySelector('#other');
        document.querySelector('#cover').onclick = () => other.click();
        other.onchange = () => {
          document.querySelector('#echo').textContent = 'cover=' + other.files[0]?.name;
        };
      </script>"#;
    let site = FixtureSite::spawn(vec![("/upload", Route::Html(page("Upload", body)))]).await;
    let live = Live::open(rig, &site.url("/upload")).await;
    let result = live
        .call(
            "upload_files",
            json!({"target":{"role":"button","accessibleName":"Upload"},
                   "paths":[upload.to_str().expect("utf8 path")]}),
        )
        .await;
    assert_eq!(result["error"]["code"], "targetObscured", "{result}");
    let state = live.snapshot(json!({})).await;
    assert!(page_text_contains(&state, "cover=empty"), "{state}");
    live.close().await;
}

pub async fn a_chooser_upload_preserves_an_existing_file_selection(
    rig: &Rig,
    dir: &std::path::Path,
) {
    let first = dir.join("first.txt");
    let second = dir.join("second.txt");
    for path in [&first, &second] {
        std::fs::write(path, "upload-bytes").expect("write upload");
    }
    let body = r#"<button type="button" id="upload">Upload</button>
      <form><input type="file" id="doc" aria-label="Document">
        <input type="file" aria-label="Other document" hidden></form><p id="echo"></p>
      <script>
        const input = document.querySelector('#doc');
        document.querySelector('#upload').onclick = () => input.click();
        input.onchange = () => {
          document.querySelector('#echo').textContent = 'picked=' + input.files[0]?.name;
        };
      </script>"#;
    let site = FixtureSite::spawn(vec![("/upload", Route::Html(page("Upload", body)))]).await;
    let live = Live::open(rig, &site.url("/upload")).await;
    let args = |path: &std::path::Path| {
        json!({"target":{"role":"button","accessibleName":"Upload"},
               "paths":[path.to_str().expect("utf8 path")]})
    };
    let uploaded = live.call("upload_files", args(&first)).await;
    assert_eq!(uploaded["status"], "completed", "{uploaded}");
    let refused = live.call("upload_files", args(&second)).await;
    assert_eq!(
        refused["error"]["code"], "intentActionMismatch",
        "{refused}"
    );
    let state = live.snapshot(json!({})).await;
    assert!(page_text_contains(&state, "picked=first.txt"), "{state}");
    live.close().await;
}

/// The page's only file input, unlabeled, takes an upload addressed by its
/// accessibility snapshot target, which the browser names after its button.
pub async fn the_only_file_input_takes_its_snapshot_target(rig: &Rig, dir: &std::path::Path) {
    let resume = dir.join("resume.txt");
    std::fs::write(&resume, "resume-bytes").expect("write resume");
    let body = r#"<form><input type="file" id="doc"></form><p id="echo"></p>
    <script>
      const input = document.getElementById("doc");
      input.addEventListener("change", () => {
        document.getElementById("echo").textContent = `doc=${input.files[0]?.name}`;
      });
    </script>"#;
    let site = FixtureSite::spawn(vec![("/doc", Route::Html(page("Doc", body)))]).await;
    let live = Live::open(rig, &site.url("/doc")).await;
    let path = resume.to_str().expect("utf8 path");
    let snapshot = live.snapshot(json!({})).await;
    let mut targets = Vec::new();
    targets_under(&snapshot, &mut targets);
    let file_targets: Vec<_> = targets
        .iter()
        .filter(|(role, _)| *role == "button")
        .collect();
    let [(_, target)] = file_targets.as_slice() else {
        panic!("one button target for the file input: {snapshot}");
    };
    let by_target = live
        .call("upload_files", json!({"target":target,"paths":[path]}))
        .await;
    assert_eq!(by_target["status"], "completed", "{target}: {by_target}");
    let page = live.snapshot(json!({})).await;
    assert!(page_text_contains(&page, "doc=resume.txt"), "{page}");
    live.close().await;
}

pub async fn an_unlabeled_file_input_keeps_its_snapshot_ordinal_beside_a_matching_button(
    rig: &Rig,
    dir: &std::path::Path,
) {
    let resume = dir.join("resume.txt");
    std::fs::write(&resume, "resume-bytes").expect("write resume");
    let body = r#"<button type="button">Choose File</button>
      <form><input type="file" id="doc"></form><p id="echo"></p>
      <script>
        const input = document.querySelector('#doc');
        input.onchange = () => {
          document.querySelector('#echo').textContent = 'doc=' + input.files[0]?.name;
        };
      </script>"#;
    let site = FixtureSite::spawn(vec![("/doc", Route::Html(page("Doc", body)))]).await;
    let live = Live::open(rig, &site.url("/doc")).await;
    let snapshot = live.snapshot(json!({})).await;
    let mut targets = Vec::new();
    targets_under(&snapshot, &mut targets);
    let (_, target) = targets
        .iter()
        .find(|(role, target)| *role == "button" && target["ordinal"] == 1)
        .unwrap_or_else(|| panic!("file input has the second button target: {snapshot}"));
    let result = live
        .call(
            "upload_files",
            json!({"target":target,"paths":[resume.to_str().expect("utf8 path")]}),
        )
        .await;
    assert_eq!(result["status"], "completed", "{target}: {result}");
    let state = live.snapshot(json!({})).await;
    assert!(page_text_contains(&state, "doc=resume.txt"), "{state}");
    live.close().await;
}

/// The PNG an evidence item names, read from the session's artifact store.
fn screenshot_png(rig: &Rig, live: &Live<'_>, result: &Value) -> (Value, Vec<u8>) {
    let shot = result["evidence"]
        .as_array()
        .and_then(|items| items.iter().find(|item| item["kind"] == "screenshot"))
        .unwrap_or_else(|| panic!("no screenshot evidence: {result}"))
        .clone();
    let session = serde_json::from_value(live.session_id.clone()).expect("session id");
    let path = artifact_store::artifact_path(
        &rig.storage_root().join("artifacts"),
        &session,
        shot["artifactId"].as_str().expect("artifact id"),
    );
    let png = std::fs::read(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    (shot, png)
}

/// Whether any pixel of the PNG is close to pure red.
fn shows_red(png: &[u8]) -> bool {
    let (_, _, rgb) = artifact_store::image::decode_rgb(png).expect("decodes");
    rgb.chunks(3)
        .any(|pixel| pixel[0] > 180 && pixel[1] < 80 && pixel[2] < 80)
}

/// An element screenshot of a group below the fold shows the group, and one
/// of a hidden file input shows the slot around it.
pub async fn element_screenshots_show_the_element(rig: &Rig) {
    let body = r#"<div style="height:2400px">Top</div>
        <fieldset style="background:#d00000;width:420px;height:160px"><legend>How did you hear about us?</legend></fieldset>
        <div id="slot" style="background:#d00000;width:300px;height:80px;position:relative">Resume
          <input type="file" id="resume" style="position:absolute;width:1px;height:1px;opacity:0"></div>"#;
    let site = FixtureSite::spawn(vec![("/shots", Route::Html(page("Shots", body)))]).await;
    let live = Live::open(rig, &site.url("/shots")).await;
    let group = live
        .call(
            "screenshot",
            json!({"mode":{"kind":"element","target":{"role":"group","accessibleName":"How did you hear about us?"}}}),
        )
        .await;
    assert_eq!(group["status"], "completed", "{group}");
    let (shot, png) = screenshot_png(rig, &live, &group);
    assert!(shows_red(&png), "the group screenshot is blank: {shot}");

    let hidden = live
        .call(
            "screenshot",
            json!({"mode":{"kind":"element","target":{"css":"#resume"}}}),
        )
        .await;
    assert_eq!(hidden["status"], "completed", "{hidden}");
    let (shot, png) = screenshot_png(rig, &live, &hidden);
    assert!(shot["width"].as_u64() > Some(100), "{shot}");
    assert!(shows_red(&png), "the slot screenshot is blank: {shot}");
    live.close().await;
}

pub async fn iframe_screenshots_are_clipped_and_can_be_file_only(rig: &Rig) {
    let inner = page(
        "Frame",
        r#"<form id="entry" style="margin:45px 35px;background:#d00000;width:180px;height:100px">Application</form>
        <div id="oversized" style="margin-left:35px;background:#d00000;width:180px;height:500px"></div>"#,
    );
    let other = FixtureSite::spawn(vec![("/frame", Route::Html(inner.clone()))]).await;
    let other_url = other.url("/frame").replace("127.0.0.1", "localhost");
    let frame = |src: &str| {
        page(
            "Outer",
            &format!(
                r#"<iframe title="Form" src="{src}" style="margin:50px 120px;width:360px;height:240px;border:12px solid blue"></iframe>"#
            ),
        )
    };
    let site = FixtureSite::spawn(vec![
        ("/", Route::Html(frame("/frame"))),
        ("/other", Route::Html(frame(&other_url))),
        ("/frame", Route::Html(inner)),
    ])
    .await;
    for path in ["/", "/other"] {
        let live = Live::open(rig, &site.url(path)).await;
        let response = rig
        .request(
            "tools/call",
            json!({"name":"screenshot","arguments":{
                "sessionId": live.session_id, "pageId":live.page_id, "fileOnly":true,
                "mode":{"kind":"element","target":{"css":"#entry","framePath":[{"css":"iframe"}]}}
            }}),
        )
        .await;
        let result = &response["result"];
        assert_eq!(
            result["structuredContent"]["status"], "completed",
            "{response}"
        );
        let content = result["content"].as_array().expect("screenshot content");
        assert!(
            content.iter().any(|item| item["type"] == "resource_link"),
            "{response}"
        );
        assert!(
            content.iter().all(|item| item["type"] != "image"),
            "{response}"
        );
        let (shot, png) = screenshot_png(rig, &live, &result["structuredContent"]);
        assert!(shows_red(&png), "{shot}");
        let aspect = shot["width"].as_f64().unwrap() / shot["height"].as_f64().unwrap();
        assert!((aspect - 1.8).abs() < 0.05, "{shot}");
        let clipped = live.call("screenshot", json!({
            "mode":{"kind":"element","target":{"css":"#oversized","framePath":[{"css":"iframe"}]}}
        })).await;
        assert_eq!(clipped["status"], "completed", "{clipped}");
        let (shot, png) = screenshot_png(rig, &live, &clipped);
        let aspect = shot["width"].as_f64().unwrap() / shot["height"].as_f64().unwrap();
        assert!(aspect >= 0.74 && shows_red(&png), "{shot}");
        live.close().await;
    }
}

pub async fn submit_verifies_static_text_and_reports_unsettled_requests(rig: &Rig) {
    let banner = r#"<form id="entry"><button>Submit</button></form><script>
        entry.addEventListener('submit', event => {
            event.preventDefault();
            entry.outerHTML = '<div role="status"><span>Your form was successfully submitted</span></div>';
        });</script>"#;
    let spinner = r#"<form id="entry"><button>Submit</button></form><iframe id="child" srcdoc="Requests"></iframe><script>
        entry.addEventListener('submit', async event => {
            event.preventDefault();
            entry.querySelector('button').disabled = true;
            child.contentWindow.fetch('/pending?from=child');
            await fetch('/submit', {method:'POST'});
            await fetch('/pending');
        });</script>"#;
    let site = FixtureSite::spawn(vec![
        (
            "/banner",
            Route::Html(page(
                "Submit",
                &format!("{banner}{}", "<p>Supporting information</p>".repeat(80)),
            )),
        ),
        ("/spinner", Route::Html(page("Submit", spinner))),
        (
            "/pending",
            Route::Delayed {
                delay: std::time::Duration::from_secs(8),
                content_type: "text/plain",
                body: "received".into(),
            },
        ),
    ])
    .await;
    let submit = |timeout_ms| {
        json!({"purpose":"submit the form", "hints":{"role":"button","accessibleName":"Submit"},
            "expectedState":{"condition":{"kind":"text","target":{"role":"StaticText"},"matcher":{"kind":"contains","value":"successfully submitted"}},"timeoutMs":timeout_ms}
        })
    };
    let live = Live::open(rig, &site.url("/banner")).await;
    let confirmed = live.call("intent_submit_and_verify", submit(30_000)).await;
    assert_eq!(confirmed["status"], "completed", "{confirmed}");
    assert_eq!(
        confirmed["verificationStatus"], "conditionObserved",
        "{confirmed}"
    );
    let post_state = live.post_state(&confirmed);
    let tree = post_state["observationOutcome"]["evidence"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["kind"] == "accessibilitySnapshot")
        .unwrap();
    assert_eq!(tree["truncated"], true, "{tree}");
    live.close().await;
    let live = Live::open(rig, &site.url("/spinner")).await;
    let failed = live.call("intent_submit_and_verify", submit(2_500)).await;
    assert_eq!(failed["status"], "failed", "{failed}");
    let activity = failed["evidence"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["kind"] == "networkActivity")
        .unwrap();
    let requests = activity["requests"].as_array().unwrap();
    assert!(
        requests
            .iter()
            .any(|request| request["method"] == "POST" && request["status"] == 404),
        "{activity}"
    );
    assert!(
        requests
            .iter()
            .filter(|request| request["pending"] == true
                && request["url"]
                    .as_str()
                    .is_some_and(|url| url.ends_with("/pending")))
            .count()
            == 2,
        "{activity}"
    );
    let summary = rig
        .tool(
            "recovery_status",
            json!({"workflowId":failed["workflowId"],"summary":true}),
        )
        .await;
    assert_eq!(
        summary["summary"]["checkpointId"], failed["checkpointId"],
        "{summary}"
    );
    assert!(
        summary.get("checkpoint").is_none() && summary.get("receipts").is_none(),
        "{summary}"
    );
    live.close().await;
}

pub async fn form_widgets_keep_verified_values(rig: &Rig) {
    let body = r#"<form id="entry">
      <input aria-label="Name" value="Previous">
      <input role="combobox" aria-label="Location" aria-controls="cities" aria-expanded="true">
      <ul role="listbox" id="cities"><li role="option">Cambridge</li></ul>
      <input id="lookup" role="combobox" aria-label="Office" aria-controls="offices" aria-expanded="true">
      <ul role="listbox" id="offices"><li role="status">Loading…</li></ul>
      <select aria-label="Identity"><option value="decline">Decline To Self Identify</option><option value="other">Another answer</option></select>
      <button type="button" id="date" aria-haspopup="grid" aria-controls="calendar">Pick date</button>
      <div id="calendar" role="grid" hidden><button type="button" data-date="2027-01-15">15</button></div>
      <button type="button" id="appointment" aria-haspopup="dialog" aria-controls="appointment-days">Pick appointment</button>
      <button>Submit</button>
    </form><script>
      lookup.addEventListener('input', event => { if(event.target.value === 'Oxford') fetch('/lookup'); });
      const identity = entry.querySelector('select');
      for (let index = 0; index < 30; index++) identity.add(new Option('Choice number ' + index, 'choice-' + index));
      document.getElementById('date').addEventListener('click', () => calendar.hidden = false);
      calendar.querySelector('button').addEventListener('click', event => {
        document.getElementById('date').dataset.date = event.target.dataset.date;
        calendar.hidden = true;
      });
      document.getElementById('appointment').addEventListener('click', event => {
        const trigger = event.currentTarget;
        trigger.insertAdjacentHTML('afterend', '<div id="appointment-days" role="dialog"><div role="grid"><button type="button" data-date="2027-01-20">20</button></div></div>');
        const dialog = document.getElementById('appointment-days');
        dialog.querySelector('button').addEventListener('click', day => {
          trigger.dataset.date = day.target.dataset.date;
          dialog.remove();
        });
      });
      entry.addEventListener('submit', event => {event.preventDefault();entry.replaceWith('Submitted');});
    </script>"#;
    let site = FixtureSite::spawn(vec![
        ("/", Route::Html(page("Widgets", body))),
        (
            "/lookup",
            Route::Delayed {
                delay: std::time::Duration::from_secs(22),
                content_type: "text/plain",
                body: "Oxford".into(),
            },
        ),
    ])
    .await;
    let live = Live::open(rig, &site.url("/")).await;
    let invalid = live.call("control_action", json!({"target":{"role":"textbox","accessibleName":"Name"},"action":{"kind":"setText","value":"One\nTwo"}})).await;
    assert_eq!(invalid["error"]["code"], "invalidRequest", "{invalid}");
    let retained = live.call("wait_for", json!({"condition":{"kind":"value","target":{"role":"textbox","accessibleName":"Name"},"matcher":{"kind":"exact","value":"Previous"}},"timeoutMs":500})).await;
    assert_eq!(retained["status"], "completed", "{retained}");
    let typed = live
        .call(
            "type_text",
            json!({"target":{"role":"textbox","accessibleName":"Location"},"value":"Cambridge"}),
        )
        .await;
    assert_eq!(typed["status"], "completed", "{typed}");
    let selected = live.call("control_action", json!({"target":{"role":"combobox","accessibleName":"Identity"},"action":{"kind":"selectOne","value":"Decline to self-identify"}})).await;
    assert_eq!(selected["status"], "completed", "{selected}");
    assert!(
        selected.to_string().contains("selectOneMatchConfidence"),
        "{selected}"
    );
    let missing = live.call("control_action", json!({"target":{"role":"combobox","accessibleName":"Identity"},"action":{"kind":"selectOne","value":"Missing option"}})).await;
    let message = missing["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("Decline To Self Identify") && message.contains("Choice number 29"),
        "{missing}"
    );
    let date = live.call("control_action", json!({"target":{"role":"button","accessibleName":"Pick date"},"action":{"kind":"selectOne","value":"2027-01-15"}})).await;
    assert_eq!(date["status"], "completed", "{date}");
    let appointment = live.call("control_action", json!({"target":{"role":"button","accessibleName":"Pick appointment"},"action":{"kind":"selectOne","value":"2027-01-20"}})).await;
    assert!(
        appointment["status"] == "completed",
        "selecting a date from the calendar mounted on open failed"
    );
    let delay = live.call("wait_for", json!({"durationMs":35})).await;
    assert_eq!(delay["status"], "completed", "{delay}");
    assert!(
        delay["evidence"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["kind"] == "wait"
                && item["elapsedMs"].as_u64().is_some_and(|ms| ms >= 35)),
        "{delay}"
    );
    let lookup = live.call("control_action", json!({"target":{"role":"combobox","accessibleName":"Office"},"action":{"kind":"selectOne","value":"Oxford"}})).await;
    let message = lookup["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("/lookup") && message.contains("\"pending\":true"),
        "{lookup}"
    );
    live.close().await;
}

pub async fn long_intent_wait_returns_a_typed_timeout(rig: &Rig) {
    let site = FixtureSite::spawn(vec![(
        "/",
        Route::Html(page("Wait", "<main>Waiting</main>")),
    )])
    .await;
    let live = Live::open(rig, &site.url("/")).await;
    let started = std::time::Instant::now();
    let outcome = live.call("intent_wait_for_state", json!({
        "condition":{"kind":"text","target":{"role":"StaticText"},"matcher":{"kind":"exact","value":"Complete"}},"timeoutMs":60_000
    })).await;
    assert_eq!(outcome["status"], "failed", "{outcome}");
    assert_eq!(
        outcome["error"]["code"], "waitConditionTimedOut",
        "{outcome}"
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(60),
        "{outcome}"
    );
    live.close().await;
}

pub async fn enter_code_requires_the_requested_state_after_http_428(rig: &Rig) {
    use axum::{http::StatusCode, response::Html, routing::get, Router};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let challenge = format!(
        r#"<form id="digits"><h1>Enter the code we sent by email</h1>{}</form>"#,
        (1..=8)
            .map(|digit| {
                let label = if digit == 1 {
                    r#" aria-label="Security code" autocomplete="one-time-code""#
                } else {
                    ""
                };
                format!(r#"<input maxlength="1" inputmode="numeric"{label}>"#)
            })
            .collect::<String>()
    );
    let page = page(
        "Sign in",
        r#"<main id="panel"><form id="login"><button>Sign in</button></form></main>
        <script>
          login.addEventListener('submit', async event => {
            event.preventDefault();
            const response=await fetch('/signin',{method:'POST'});
            if(response.status===428) panel.innerHTML=await response.text();
          });
          panel.addEventListener('input', event => {
            const boxes=[...document.querySelectorAll('#digits input')];
            const index=boxes.indexOf(event.target);
            if(index<0 || !event.target.value) return;
            if(boxes[index+1]) boxes[index+1].focus();
            else if(boxes.map(box=>box.value).join('')==='48291337') location.assign('/confirmation');
          });
        </script>"#,
    );
    let app = Router::new()
        .route(
            "/signin",
            get(move || async move { Html(page) })
                .post(move || async move { (StatusCode::PRECONDITION_REQUIRED, Html(challenge)) }),
        )
        .route(
            "/confirmation",
            get(|| async { Html("<main><h1>Welcome back</h1></main>") }),
        );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let live = Live::open(rig, &format!("{url}/signin")).await;
    let signed = live.call("intent_submit_and_verify", json!({"purpose":"sign in","hints":{"role":"button","accessibleName":"Sign in"},
        "expectedState":{"condition":{"kind":"url","matcher":{"kind":"contains","value":"/confirmation"}},"timeoutMs":750}
    })).await;
    assert_code_required(&signed);
    assert_eq!(code_entry(&signed)["codeLength"], 8, "{signed}");
    let outcome = live.call("intent_enter_code", json!({"code":"48291337","expectedState":{
        "condition":{"kind":"text","target":{"role":"StaticText"},"matcher":{"kind":"contains","value":"You are signed in"}},"timeoutMs":1000
    }})).await;
    assert_eq!(outcome["status"], "failed", "{outcome}");
    assert_eq!(outcome["error"]["code"], "verificationFailed", "{outcome}");
    assert!(
        outcome["evidence"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["kind"] == "configuration"
                && item["name"] == "codeEntryDestination"
                && item["value"]
                    .as_str()
                    .is_some_and(|value| value.ends_with("/confirmation"))),
        "{outcome}"
    );
    assert!(!outcome.to_string().contains("48291337"), "{outcome}");
    live.close().await;
    server.abort();
}

/// A screenshot names the session, workflow, page and address it shows and
/// when it was taken.
pub async fn screenshots_name_their_session_and_page(rig: &Rig) {
    let site = FixtureSite::spawn(vec![(
        "/shown",
        Route::Html(page("Shown", "<main><h1>Shown</h1></main>")),
    )])
    .await;
    let live = Live::open(rig, &site.url("/shown")).await;
    let result = live.call("screenshot", json!({})).await;
    assert_eq!(result["status"], "completed", "{result}");
    let (shot, _) = screenshot_png(rig, &live, &result);
    assert_eq!(shot["sessionId"], live.session_id, "{shot}");
    assert_eq!(shot["pageId"], live.page_id, "{shot}");
    assert!(shot["workflowId"].is_string(), "{shot}");
    assert_eq!(shot["url"], site.url("/shown"), "{shot}");
    assert!(
        shot["capturedAt"]
            .as_str()
            .is_some_and(|at| types::WireTimestamp::parse_rfc3339(at).is_ok()),
        "{shot}"
    );
    live.close().await;
}

/// Custom elements nested two deep, beside another unnamed host: the form
/// snapshot's target for a control inside reaches it, and so does a target
/// without a shadow path.
pub async fn nested_shadow_controls_act_from_their_targets(rig: &Rig) {
    let body = r#"<x-badge></x-badge><x-app></x-app><p id="echo"></p>
        <script>
          customElements.define("x-badge", class extends HTMLElement {
            connectedCallback() {
              if (!this.shadowRoot) this.attachShadow({ mode: "open" }).innerHTML = "<span>New</span>";
            }
          });
          customElements.define("x-app", class extends HTMLElement {
            connectedCallback() {
              if (!this.shadowRoot) this.attachShadow({ mode: "open" }).innerHTML = "<x-form></x-form>";
            }
          });
          customElements.define("x-form", class extends HTMLElement {
            connectedCallback() {
              if (this.shadowRoot) return;
              const root = this.attachShadow({ mode: "open" });
              root.innerHTML = '<form><label for="email">Email</label><input id="email" type="email">' +
                '<label for="phone">Phone</label><input id="phone" type="tel"></form>';
              for (const input of root.querySelectorAll("input")) {
                input.addEventListener("input", () => {
                  document.getElementById("echo").textContent += ` ${input.id}=${input.value}`;
                });
              }
            }
          });
        </script>"#;
    let site = FixtureSite::spawn(vec![("/nested", Route::Html(page("Nested", body)))]).await;
    let live = Live::open(rig, &site.url("/nested")).await;
    let snapshot = live.call("form_snapshot", json!({})).await;
    let email = snapshot_control(&snapshot, "email", "Email");
    let typed = live
        .call(
            "type_text",
            json!({"target":email["target"],"value":"ada@example.org"}),
        )
        .await;
    assert_eq!(typed["status"], "completed", "snapshot target: {typed}");
    let unpathed = live
        .call(
            "type_text",
            json!({"target":{"role":"textbox","accessibleName":"Phone"},"value":"5550100"}),
        )
        .await;
    assert_eq!(
        unpathed["status"], "completed",
        "target without a path: {unpathed}"
    );
    let page = live.snapshot(json!({})).await;
    assert!(page_text_contains(&page, "email=ada@example.org"), "{page}");
    assert!(page_text_contains(&page, "phone=5550100"), "{page}");
    live.close().await;
}

/// A combobox inside a shadow root lists the options of its listbox in the
/// same root, and its text box takes typed text.
pub async fn a_shadow_combobox_takes_its_options_and_text(rig: &Rig) {
    let body = r#"<x-city></x-city><p id="echo"></p>
        <script>
          customElements.define("x-city", class extends HTMLElement {
            connectedCallback() {
              if (this.shadowRoot) return;
              const root = this.attachShadow({ mode: "open" });
              root.innerHTML = '<form><label for="city">City</label>' +
                '<input id="city" role="combobox" aria-controls="city-list" aria-expanded="false" autocomplete="off">' +
                '<div id="city-list" role="listbox" hidden><div role="option">Springfield</div>' +
                '<div role="option">Shelbyville</div></div>' +
                '<label for="town">Town</label><input id="town" role="combobox" autocomplete="off"></form>';
              const input = root.getElementById("city");
              const list = root.getElementById("city-list");
              input.addEventListener("input", () => { list.hidden = false; input.setAttribute("aria-expanded", "true"); });
              input.addEventListener("focus", () => { list.hidden = false; });
              for (const option of list.children) {
                option.addEventListener("click", () => {
                  input.value = option.textContent;
                  list.hidden = true;
                  document.getElementById("echo").textContent += ` city=${option.textContent}`;
                });
              }
              root.getElementById("town").addEventListener("input", (event) => {
                document.getElementById("echo").textContent += ` town=${event.target.value}`;
              });
            }
          });
        </script>"#;
    let site = FixtureSite::spawn(vec![("/city", Route::Html(page("City", body)))]).await;
    let live = Live::open(rig, &site.url("/city")).await;
    let picked = live
        .call(
            "intent_fill",
            json!({"purpose":"choose the city",
                   "hints":{"role":"combobox","accessibleName":"City"},
                   "value":{"kind":"selectOne","value":"Shelbyville"}}),
        )
        .await;
    assert_eq!(picked["status"], "completed", "selectOne: {picked}");
    let typed = live
        .call(
            "intent_fill",
            json!({"purpose":"type the town",
                   "hints":{"role":"combobox","accessibleName":"Town"},
                   "value":{"kind":"setText","value":"Ogdenville"}}),
        )
        .await;
    assert_eq!(typed["status"], "completed", "setText: {typed}");
    let page = live.snapshot(json!({})).await;
    assert!(page_text_contains(&page, "city=Shelbyville"), "{page}");
    assert!(page_text_contains(&page, "town=Ogdenville"), "{page}");
    live.close().await;
}

/// A page that prints the query string it was opened with.
fn echo_page() -> String {
    page(
        "Sent",
        r#"<main><h1>Sent</h1><p id="echo"></p></main>
        <script>document.getElementById("echo").textContent =
          "echo " + decodeURIComponent(location.search.slice(1)).replaceAll("+", " ");</script>"#,
    )
}

/// The tools a workflow result says it ran, in order.
fn workflow_tools(result: &Value) -> Vec<String> {
    result["steps"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|step| step["tool"].as_str().map(str::to_owned))
        .collect()
}

/// `fillForm` opens the form, fills every field and stops before submitting
/// unless asked to; with `submit` it presses the button and verifies the
/// page. A field it cannot fill stops it before the submit.
pub async fn a_fill_form_workflow_fills_and_submits(rig: &Rig) {
    let form = page(
        "Form",
        r#"<form action="/sent"><label>Name <input name="name"></label>
        <label>Email <input name="email" type="email"></label>
        <button type="submit">Send</button></form>"#,
    );
    let site = FixtureSite::spawn(vec![
        ("/form", Route::Html(form)),
        ("/sent", Route::Html(echo_page())),
    ])
    .await;
    let fields = json!([
        {"name":"Name","purpose":"name","value":{"kind":"setText","value":"Ada"},
         "hints":{"role":"textbox","accessibleName":"Name"}},
        {"name":"Email","purpose":"email","value":{"kind":"setText","value":"ada@example.com"},
         "hints":{"role":"textbox","accessibleName":"Email"}}
    ]);
    let live = Live::open(rig, &site.url("/sent")).await;

    let filled = live
        .call(
            "workflow_run",
            json!({"workflow":"fillForm",
                   "inputs":{"url":site.url("/form"),"fields":fields,"screenshot":true}}),
        )
        .await;
    assert_eq!(filled["status"], "completed", "{filled}");
    assert_eq!(
        workflow_tools(&filled),
        ["navigate", "intent_complete_form"],
        "{filled}"
    );
    assert!(
        filled["evidence"]
            .as_array()
            .is_some_and(|evidence| evidence.iter().any(|item| item["kind"] == "screenshot")),
        "{filled}"
    );
    assert_eq!(site.hits("/sent"), 1, "the form was submitted unasked");

    let sent = live
        .call(
            "workflow_run",
            json!({"workflow":"fillForm","inputs":{"fields":fields,
                   "submit":{"purpose":"send the form","hints":{"role":"button","accessibleName":"Send"},
                             "expectedState":{"condition":{"kind":"url",
                                 "matcher":{"kind":"contains","value":"/sent"}},"timeoutMs":5000}}}}),
        )
        .await;
    assert_eq!(sent["status"], "completed", "{sent}");
    assert_eq!(
        workflow_tools(&sent),
        ["intent_complete_form", "intent_submit_and_verify"],
        "{sent}"
    );
    let echoed = live.snapshot(json!({})).await;
    assert!(
        page_text_contains(&echoed, "echo name=Ada&email=ada@example.com"),
        "{echoed}"
    );

    let stopped = live
        .call(
            "workflow_run",
            json!({"workflow":"fillForm","inputs":{"url":site.url("/form"),
                   "fields":[{"name":"Phone","purpose":"phone","value":{"kind":"setText","value":"5"},
                              "hints":{"role":"textbox","accessibleName":"Phone"}}],
                   "submit":{"purpose":"send the form","hints":{"role":"button","accessibleName":"Send"}}}}),
        )
        .await;
    assert_eq!(stopped["status"], "failed", "{stopped}");
    assert_eq!(stopped["stoppedAt"], "intent_complete_form", "{stopped}");
    assert!(stopped["error"]["code"].is_string(), "{stopped}");
    assert_eq!(
        workflow_tools(&stopped),
        ["navigate", "intent_complete_form"],
        "{stopped}"
    );
    assert_eq!(site.hits("/sent"), 2, "a failed fill went on to submit");
    live.close().await;
}

/// `extractPage` opens a page and reads its named fields in the same call.
pub async fn an_extract_page_workflow_reads_the_fields(rig: &Rig) {
    let posting = page(
        "Posting",
        r#"<main><h1>Platform Engineer</h1>
        <a href="/apply/42" data-req="42">Apply now</a></main>"#,
    );
    let site = FixtureSite::spawn(vec![
        ("/start", Route::Html(page("Start", "<main>Start</main>"))),
        ("/posting", Route::Html(posting)),
    ])
    .await;
    let live = Live::open(rig, &site.url("/start")).await;
    let read = live
        .call(
            "workflow_run",
            json!({"workflow":"extractPage","inputs":{"url":site.url("/posting"),
            "fields":[
                {"name":"apply","purpose":"apply link",
                 "hints":{"role":"link","accessibleName":"Apply now"},"value":{"kind":"href"}},
                {"name":"req","purpose":"requisition",
                 "hints":{"role":"link","accessibleName":"Apply now"},
                 "value":{"kind":"attribute","attribute":"data-req"}}
            ]}}),
        )
        .await;
    assert_eq!(read["status"], "completed", "{read}");
    assert_eq!(
        workflow_tools(&read),
        ["navigate", "intent_extract"],
        "{read}"
    );
    let extracted = |field: &str| {
        read["steps"][1]["result"]["evidence"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|item| item["kind"] == "extraction" && item["field"] == field)
            .map(|item| item["value"].clone())
    };
    assert!(
        extracted("apply").is_some_and(|value| value
            .as_str()
            .is_some_and(|href| href.ends_with("/apply/42"))),
        "{read}"
    );
    assert_eq!(extracted("req"), Some(json!("42")), "{read}");
    live.close().await;
}

/// `collectLinks` gathers the links of one list across pages, following the
/// next control until it is gone, without links from outside the list.
pub async fn a_collect_links_workflow_reads_every_page(rig: &Rig) {
    let results = |items: &str, next: &str| {
        page(
            "Results",
            &format!(
                r#"<header><a href="/home">Home</a></header>
                <main><ul aria-label="Results">{items}</ul>{next}</main>"#
            ),
        )
    };
    let site = FixtureSite::spawn(vec![
        (
            "/results",
            Route::Html(results(
                r#"<li><a href="/jobs/1">Job one</a></li><li><a href="/jobs/2">Job two</a></li>"#,
                r#"<a href="/results-2">Next</a>"#,
            )),
        ),
        (
            "/results-2",
            Route::Html(results(
                r#"<li><a href="/jobs/2">Job two</a></li><li><a href="/jobs/3">Job three</a></li>"#,
                "",
            )),
        ),
    ])
    .await;
    let live = Live::open(rig, &site.url("/results")).await;
    let collected = live
        .call(
            "workflow_run",
            json!({"workflow":"collectLinks","inputs":{"maxPages":5,
                   "list":{"role":"list","accessibleName":"Results"},
                   "next":{"purpose":"next page","hints":{"role":"link","accessibleName":"Next"}}}}),
        )
        .await;
    assert_eq!(collected["status"], "completed", "{collected}");
    assert_eq!(collected["pages"], 2, "{collected}");
    assert_eq!(collected["pageDerived"], true);
    let links = collected["links"]
        .as_array()
        .map(|links| {
            links
                .iter()
                .map(|link| {
                    let url = link["url"].as_str().unwrap_or_default();
                    let path = url.find("/jobs/").map_or(url, |at| &url[at..]);
                    (
                        link["name"].as_str().unwrap_or_default().to_owned(),
                        path.to_owned(),
                    )
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    assert_eq!(
        links,
        [
            ("Job one".to_owned(), "/jobs/1".to_owned()),
            ("Job two".to_owned(), "/jobs/2".to_owned()),
            ("Job three".to_owned(), "/jobs/3".to_owned()),
        ],
        "{collected}"
    );
    live.close().await;
}

fn write_workflow(dir: &std::path::Path, name: &str, definition: Value) {
    let bytes = serde_json::to_vec_pretty(&definition).expect("serializable workflow");
    std::fs::write(dir.join(format!("{name}.json")), bytes).expect("write workflow file");
}

/// The step ids a file workflow result lists, in order.
fn step_ids(result: &Value) -> Vec<String> {
    result["steps"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|step| step["id"].as_str().map(str::to_owned))
        .collect()
}

fn contact_form_page() -> String {
    page(
        "Form",
        r#"<form action="/sent"><label>Name <input name="name"></label>
        <label>Email <input name="email" type="email"></label>
        <button type="submit">Send</button></form><a href="/help">Help</a>"#,
    )
}

/// A workflow that fills the contact form and sends it when `send` is true;
/// with `read_reply` it then follows the reply's link named `nextLink`.
fn contact_workflow(read_reply: bool) -> Value {
    let mut steps = vec![
        json!({"id":"open","tool":"navigate","args":{"url":{"$input":"formUrl"}}}),
        json!({"id":"help","tool":"intent_extract","args":{"purpose":"read the help link","fields":[
            {"name":"help","purpose":"help link","hints":{"role":"link","accessibleName":"Help"},
             "value":{"kind":"href"}}]}}),
        json!({"id":"fill","tool":"intent_complete_form","args":{"purpose":"fill the contact form","fields":[
            {"name":"Name","purpose":"name","hints":{"role":"textbox","accessibleName":"Name"},
             "value":{"kind":"setText","value":{"$input":"name"}}},
            {"name":"Email","purpose":"email","hints":{"role":"textbox","accessibleName":"Email"},
             "value":{"kind":"setText","value":{"$input":"email"}}}]}}),
        json!({"id":"send","tool":"intent_submit_and_verify","when":{"$input":"send"},
               "args":{"purpose":"send the form","hints":{"role":"button","accessibleName":"Send"}}}),
    ];
    let mut inputs = json!({
        "formUrl":{"type":"string"},
        "name":{"type":"string"},
        "email":{"type":"string"},
        "send":{"type":"boolean","default":false}
    });
    let mut outputs = json!({
        "help":{"$step":"help","field":"help"},
        "filled":{"$step":"fill","pointer":"/status"}
    });
    if read_reply {
        steps.push(json!({"id":"reply","tool":"intent_follow","args":{"purpose":"open the next page",
            "hints":{"role":"link","accessibleName":{"$input":"nextLink"}},
            "expectedState":{"condition":{"kind":"url","matcher":{"kind":"contains","value":"/done"}},
                             "timeoutMs":5000}}}));
        inputs["nextLink"] = json!({"type":"string"});
        outputs["next"] = json!({"$step":"reply","pointer":"/status"});
    }
    json!({"name":"contact","description":"Fill the contact form; send it when send is true.",
           "inputs":inputs,"steps":steps,"outputs":outputs})
}

/// A workflow file runs by name with the caller's inputs: `$input` values
/// fill the form, a `when` step is skipped while its input is false, and
/// `outputs` read the results of earlier steps.
pub async fn a_workflow_file_fills_a_form_from_its_inputs(rig: &Rig, dir: &std::path::Path) {
    let site = FixtureSite::spawn(vec![
        ("/start", Route::Html(page("Start", "<main>Start</main>"))),
        ("/form", Route::Html(contact_form_page())),
        ("/sent", Route::Html(echo_page())),
    ])
    .await;
    write_workflow(dir, "contact", contact_workflow(false));
    let live = Live::open(rig, &site.url("/start")).await;
    let inputs = json!({"formUrl":site.url("/form"),"name":"Ada","email":"ada@example.com"});

    let filled = live
        .call(
            "workflow_run",
            json!({"workflow":"contact","inputs":inputs}),
        )
        .await;
    assert_eq!(filled["status"], "completed", "{filled}");
    assert_eq!(
        step_ids(&filled),
        ["open", "help", "fill", "send"],
        "{filled}"
    );
    assert_eq!(
        filled["steps"][3]["result"]["status"], "skipped",
        "{filled}"
    );
    assert!(
        filled["outputs"]["help"]
            .as_str()
            .is_some_and(|url| url.ends_with("/help")),
        "{filled}"
    );
    assert_eq!(filled["outputs"]["filled"], "completed", "{filled}");
    assert_eq!(site.hits("/sent"), 0, "a skipped step submitted the form");

    let mut sending = inputs.clone();
    sending["send"] = json!(true);
    let sent = live
        .call(
            "workflow_run",
            json!({"workflow":"contact","inputs":sending}),
        )
        .await;
    assert_eq!(sent["status"], "completed", "{sent}");
    assert_eq!(sent["steps"][3]["result"]["status"], "completed", "{sent}");
    let echoed = live.snapshot(json!({})).await;
    assert!(
        page_text_contains(&echoed, "echo name=Ada&email=ada@example.com"),
        "{echoed}"
    );
    assert_eq!(site.hits("/sent"), 1);
    live.close().await;
}

/// A session saved with workflow_save replays on a fresh session: the file
/// holds role targets and a baseUrl input, and the password is a required input.
pub async fn a_saved_session_replays_on_a_fresh_session(rig: &Rig, dir: &std::path::Path) {
    let site = FixtureSite::spawn(vec![
        ("/start", Route::Html(page("Start", "<main>Start</main>"))),
        (
            "/join",
            Route::Html(page(
                "Join",
                r#"<form action="/sent" method="post"><label>Name <input name="name"></label>
            <label>Password <input name="password" type="password"></label>
            <label><input id="agree" name="agree" type="checkbox" value="yes"> I agree</label>
            <button>Join</button></form>"#,
            )),
        ),
        ("/sent", Route::Html(echo_page())),
    ])
    .await;
    let live = Live::open(rig, &site.url("/join")).await;
    let filled = live
        .call(
            "intent_complete_form",
            json!({"purpose":"join","fields":[
                {"name":"Name","value":{"kind":"setText","value":"Ada"}},
                {"name":"Password","value":{"kind":"setText","value":"local-pass-1"}}]}),
        )
        .await;
    assert_eq!(filled["status"], "completed", "{filled}");
    let snapshot = live.snapshot(json!({})).await;
    let checkbox = find_node(&snapshot, "checkbox", Some("I agree"))
        .unwrap_or_else(|| panic!("no checkbox: {snapshot}"))["snapshotRef"]
        .clone();
    let agreed = live
        .call("click", json!({"target":{"snapshotRef":checkbox}}))
        .await;
    assert_eq!(agreed["status"], "completed", "{agreed}");
    let sent = live
        .call(
            "intent_submit_and_verify",
            json!({"purpose":"join","hints":{"role":"button","accessibleName":"Join"}}),
        )
        .await;
    assert_eq!(sent["status"], "completed", "{sent}");
    let saved = live
        .call(
            "workflow_save",
            json!({"name":"join","inputs":{"name":"Ada"}}),
        )
        .await;
    assert_eq!(saved["status"], "completed", "{saved}");
    assert_eq!(saved["steps"], 4, "{saved}");
    assert_eq!(saved["skipped"], json!([]), "{saved}");
    let file = std::fs::read_to_string(dir.join("join.json")).expect("saved workflow");
    for absent in ["local-pass-1", "snapshotRef", "sessionId"] {
        assert!(!file.contains(absent), "{absent} in {file}");
    }
    assert!(file.contains("\"baseUrl\""), "{file}");
    live.close().await;

    let fresh = Live::open(rig, &site.url("/start")).await;
    let run = fresh
        .call(
            "workflow_run",
            json!({"workflow":"join","inputs":{"name":"Grace","password":"local-pass-2"}}),
        )
        .await;
    assert_eq!(run["status"], "completed", "{run}");
    assert_eq!(
        site.bodies("/sent"),
        [
            b"name=Ada&password=local-pass-1&agree=yes".to_vec(),
            b"name=Grace&password=local-pass-2&agree=yes".to_vec()
        ]
    );
    fresh.close().await;
}

/// The server accepts the submission, then holds the reply past the command
/// deadline. An allowed error must not permit a second write or the next step.
pub async fn a_workflow_stops_after_an_interrupted_submission(rig: &Rig, dir: &std::path::Path) {
    let site = FixtureSite::spawn(vec![
        (
            "/form",
            Route::Html(page(
                "Form",
                r#"<form><button>Send</button></form>
            <script>document.querySelector('form').onsubmit = event => {
                event.preventDefault();
                const request = new XMLHttpRequest();
                request.open('POST', '/sent', false);
                request.send('contact');
            };</script>"#,
            )),
        ),
        (
            "/sent",
            Route::Delayed {
                delay: std::time::Duration::from_secs(70),
                content_type: "text/plain",
                body: "Saved".to_owned(),
            },
        ),
        ("/after", Route::Html(page("After", "Done"))),
    ])
    .await;
    write_workflow(
        dir,
        "send",
        json!({"name":"send","inputs":{"button":{"type":"string"}},
        "steps":[{"id":"submit","tool":"intent_submit_and_verify",
          "args":{"purpose":"send the form","hints":{"role":"button","accessibleName":{"$input":"button"}}},
          "continueOn":["deadlineExceeded","browserCommandFailed"]}]}),
    );
    write_workflow(
        dir,
        "batch",
        json!({"name":"batch","inputs":{"buttons":{"type":"array"}},
        "steps":[{"id":"each","workflow":"send","forEach":{"$input":"buttons"},
            "args":{"button":{"$item":""}},
            "continueOn":["targetNotFound","deadlineExceeded","browserCommandFailed"]},
          {"id":"after","tool":"navigate","args":{"url":site.url("/after")}}]}),
    );
    let live = Live::open(rig, &site.url("/form")).await;
    let result = live
        .call(
            "workflow_run",
            json!({"workflow":"batch","inputs":{"buttons":["Missing","Send","Send"]}}),
        )
        .await;
    assert_eq!(site.hits("/sent"), 1, "{result}");
    assert_eq!(site.bodies("/sent"), [b"contact".to_vec()]);
    assert_eq!(site.hits("/after"), 0, "{result}");
    assert_eq!(result["status"], "needsReconciliation", "{result}");
    assert_eq!(result["stoppedAt"], "each");
    assert_eq!(result["stoppedItem"], 1);
    let items = result["steps"][0]["result"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["error"]["code"], "targetNotFound");
    assert_eq!(items[1]["status"], "needsReconciliation");
    assert!(
        matches!(
            items[1]["error"]["code"].as_str(),
            Some("browserCommandFailed" | "deadlineExceeded")
        ),
        "{result}"
    );
    let refused = rig
        .request(
            "tools/call",
            json!({"name":"workflow_run","arguments":{
                "sessionId":live.session_id,"pageId":live.page_id,"workflow":"batch",
                "runId":result["runId"],"from":"each","inputs":{"buttons":["Missing","Send","Send"]}
            }}),
        )
        .await;
    assert_eq!(
        refused["error"]["data"]["reason"], "workflowRun",
        "{refused}"
    );
    assert_eq!(site.hits("/sent"), 1);
    assert!(result["commandId"].is_string());
    assert_eq!(
        items[1]["steps"][0]["result"]["commandId"],
        result["commandId"]
    );
    assert!(result["error"]["repair"]["action"]
        .as_str()
        .unwrap()
        .starts_with("Do not retry"));
    live.close().await;
}

/// A rerun with `runId` and `from` starts at the named step: the steps
/// before it keep their recorded results for refs and outputs and do not run
/// again, so the form is neither reopened nor sent twice.
pub async fn a_rerun_from_a_step_keeps_earlier_results(rig: &Rig, dir: &std::path::Path) {
    let reply = page(
        "Sent",
        r#"<main><h1>Sent</h1><a href="/done/7">Done</a></main>"#,
    );
    let site = FixtureSite::spawn(vec![
        ("/start", Route::Html(page("Start", "<main>Start</main>"))),
        ("/form", Route::Html(contact_form_page())),
        ("/sent", Route::Html(reply)),
        ("/done/7", Route::Html(page("Done", "<main>Done</main>"))),
    ])
    .await;
    write_workflow(dir, "contact", contact_workflow(true));
    let live = Live::open(rig, &site.url("/start")).await;
    let mut inputs = json!({"formUrl":site.url("/form"),"name":"Ada","email":"ada@example.com",
                            "send":true,"nextLink":"Finish"});

    let failed = live
        .call(
            "workflow_run",
            json!({"workflow":"contact","inputs":inputs}),
        )
        .await;
    assert_eq!(failed["status"], "failed", "{failed}");
    assert_eq!(failed["stoppedAt"], "reply", "{failed}");
    assert_eq!(
        step_ids(&failed),
        ["open", "help", "fill", "send", "reply"],
        "{failed}"
    );
    assert_eq!(site.hits("/sent"), 1);

    inputs["nextLink"] = json!("Done");
    let mut changed = inputs.clone();
    changed["formUrl"] = json!(site.url("/start"));
    let rejected = rig
        .request(
            "tools/call",
            json!({"name":"workflow_run","arguments":{
                "sessionId":live.session_id,"pageId":live.page_id,"workflow":"contact",
                "runId":failed["runId"],"from":"reply","inputs":changed
            }}),
        )
        .await;
    assert_eq!(
        rejected["error"]["data"]["reason"], "workflowRun",
        "{rejected}"
    );
    assert_eq!(site.hits("/done/7"), 0, "rejected rerun followed the reply");
    assert_eq!(site.hits("/sent"), 1, "rejected rerun resent the form");
    let resumed = live
        .call(
            "workflow_run",
            json!({"workflow":"contact","inputs":inputs,"runId":failed["runId"],"from":"reply"}),
        )
        .await;
    assert_eq!(resumed["status"], "completed", "{resumed}");
    assert_eq!(resumed["runId"], failed["runId"], "{resumed}");
    assert_eq!(resumed["workflowId"], failed["workflowId"]);
    assert_eq!(resumed["pageDerived"], true);
    assert_eq!(
        step_ids(&resumed),
        ["open", "help", "fill", "send", "reply"],
        "{resumed}"
    );
    for step in 0..4 {
        assert_eq!(resumed["steps"][step]["reused"], true, "{resumed}");
    }
    assert!(resumed["steps"][4].get("reused").is_none(), "{resumed}");
    assert!(
        resumed["outputs"]["help"]
            .as_str()
            .is_some_and(|url| url.ends_with("/help")),
        "{resumed}"
    );
    assert_eq!(resumed["outputs"]["next"], "completed", "{resumed}");
    assert_eq!(site.hits("/done/7"), 1, "{resumed}");
    assert_eq!(site.hits("/form"), 1, "the rerun opened the form again");
    assert_eq!(site.hits("/sent"), 1, "the rerun sent the form again");
    live.close().await;
}

/// A `forEach` step runs a workflow once per item of an input array, in
/// order; `continueOn` keeps going past an item that fails with a listed
/// code, and that item's result keeps its failure.
pub async fn a_for_each_step_runs_a_workflow_per_item(rig: &Rig, dir: &std::path::Path) {
    let posting = |n: u8| {
        page(
            "Posting",
            &format!(r#"<main><h1>Posting {n}</h1><a href="/apply/{n}">Apply</a></main>"#),
        )
    };
    let site = FixtureSite::spawn(vec![
        ("/start", Route::Html(page("Start", "<main>Start</main>"))),
        ("/p/1", Route::Html(posting(1))),
        ("/p/2", Route::Html(posting(2))),
        (
            "/p/3",
            Route::Html(page("Posting", "<main><h1>Closed</h1></main>")),
        ),
        (
            "/apply/1",
            Route::Html(page("Apply", "<main>Apply 1</main>")),
        ),
        (
            "/apply/2",
            Route::Html(page("Apply", "<main>Apply 2</main>")),
        ),
    ])
    .await;
    write_workflow(
        dir,
        "read-posting",
        json!({"name":"read-posting","inputs":{"url":{"type":"string"}},
               "steps":[
                   {"id":"open","tool":"navigate","args":{"url":{"$input":"url"}}},
                   {"id":"read","tool":"intent_extract","args":{"purpose":"read the apply link","fields":[
                       {"name":"apply","purpose":"apply link","hints":{"role":"link","accessibleName":"Apply"},
                        "value":{"kind":"href"}}]}},
                   {"id":"apply","tool":"intent_follow","args":{"purpose":"open the application",
                       "hints":{"role":"link","accessibleName":"Apply"},
                       "expectedState":{"condition":{"kind":"url","matcher":{"kind":"contains","value":"/apply/"}},
                                        "timeoutMs":5000}}}],
               "outputs":{"apply":{"$step":"read","field":"apply"}}}),
    );
    write_workflow(
        dir,
        "read-postings",
        json!({"name":"read-postings","inputs":{"urls":{"type":"array"}},
               "steps":[{"id":"each","workflow":"read-posting","forEach":{"$input":"urls"},
                         "args":{"url":{"$item":""}},"continueOn":["targetNotFound"]}],
               "outputs":{"postings":{"$step":"each","pointer":""}}}),
    );
    let live = Live::open(rig, &site.url("/start")).await;
    let urls = json!([site.url("/p/1"), site.url("/p/2"), site.url("/p/3")]);

    let read = live
        .call(
            "workflow_run",
            json!({"workflow":"read-postings","inputs":{"urls":urls}}),
        )
        .await;
    assert_eq!(read["status"], "completed", "{read}");
    let each = read["steps"][0]["result"]
        .as_array()
        .unwrap_or_else(|| panic!("forEach result is an array: {read}"));
    assert_eq!(each.len(), 3, "{read}");
    assert_eq!(read["pageDerived"], true);
    assert_eq!(each[0]["pageDerived"], true);
    for (item, path) in [(0, "/apply/1"), (1, "/apply/2")] {
        assert_eq!(each[item]["status"], "completed", "{read}");
        assert!(
            each[item]["outputs"]["apply"]
                .as_str()
                .is_some_and(|url| url.ends_with(path)),
            "{read}"
        );
    }
    assert_eq!(each[2]["status"], "failed", "{read}");
    assert_eq!(each[2]["error"]["code"], "targetNotFound", "{read}");
    assert_eq!(
        read["outputs"]["postings"], read["steps"][0]["result"],
        "{read}"
    );
    for path in ["/p/1", "/p/2", "/p/3", "/apply/1", "/apply/2"] {
        assert_eq!(site.hits(path), 1, "{path}");
    }
    live.close().await;
}

fn file_control_ids(snapshot: &Value) -> Vec<Value> {
    let mut controls = Vec::new();
    controls_of_kind(snapshot, "file", &mut controls);
    controls
        .into_iter()
        .map(|control| control["id"].clone())
        .collect()
}

/// A file control id reaches its own input when hidden inputs share a name
/// with the visible buttons beside them.
pub async fn a_file_control_id_uploads_into_its_own_slot(rig: &Rig, dir: &std::path::Path) {
    let resume = dir.join("resume.txt");
    std::fs::write(&resume, "resume-bytes").expect("write resume");
    let body = r#"<form>
        <div class="field"><div>Resume</div><button type="button">Attach</button>
          <input type="file" id="resume" aria-label="Attach" style="display:none"></div>
        <div class="field"><div>Cover</div><button type="button">Attach</button>
          <input type="file" id="cover" aria-label="Attach" style="display:none"></div>
        </form><p id="echo"></p>
        <script>
          for (const input of document.querySelectorAll('input[type="file"]')) {
            input.addEventListener("change", () => {
              document.getElementById("echo").textContent += ` ${input.id}=${input.files[0]?.name}`;
            });
          }
        </script>"#;
    let site = FixtureSite::spawn(vec![("/slots", Route::Html(page("Slots", body)))]).await;
    let live = Live::open(rig, &site.url("/slots")).await;
    let snapshot = live.call("form_snapshot", json!({})).await;
    let ids = file_control_ids(&snapshot);
    assert_eq!(ids.len(), 2, "{snapshot}");
    let uploaded = live
        .call(
            "upload_files",
            json!({"controlId":ids[0],"paths":[resume.to_str().expect("utf8 path")]}),
        )
        .await;
    assert_eq!(uploaded["status"], "completed", "{uploaded}");
    let page = live.snapshot(json!({})).await;
    assert!(page_text_contains(&page, "resume=resume.txt"), "{page}");
    assert!(!page_text_contains(&page, "cover="), "{page}");
    live.close().await;
}

const TWO_SUGGESTION_BOXES: &str = r#"<form>
    <input id="first" role="combobox" aria-autocomplete="list" autocomplete="off" placeholder="Start typing...">
    <input id="second" role="combobox" aria-autocomplete="list" autocomplete="off" placeholder="Start typing...">
    </form><p id="picked"></p><div id="portal"></div>
    <script>
      const first = document.getElementById("first");
      const second = document.getElementById("second");
      const portal = document.getElementById("portal");
      first.addEventListener("input", () => first.removeAttribute("placeholder"));
      second.addEventListener("input", () => {
        portal.innerHTML = "";
        const list = document.createElement("ul");
        list.setAttribute("role", "listbox");
        const option = document.createElement("li");
        option.setAttribute("role", "option");
        option.textContent = "Company Website";
        option.addEventListener("mousedown", (press) => {
          press.preventDefault();
          second.value = option.textContent;
          portal.innerHTML = "";
          document.getElementById("picked").textContent = `Source: ${second.value}`;
        });
        list.append(option);
        portal.append(list);
      });
    </script>"#;

/// A target taken from a snapshot stays on its control after an earlier
/// control with the same name stops matching that name.
pub async fn a_snapshot_target_survives_a_sibling_losing_its_name(rig: &Rig) {
    let site = FixtureSite::spawn(vec![(
        "/boxes",
        Route::Html(page("Boxes", TWO_SUGGESTION_BOXES)),
    )])
    .await;
    let live = Live::open(rig, &site.url("/boxes")).await;
    let snapshot = live.call("form_snapshot", json!({})).await;
    let mut boxes = Vec::new();
    controls_of_kind(&snapshot, "combobox", &mut boxes);
    assert_eq!(boxes.len(), 2, "{snapshot}");
    let typed = live
        .call(
            "control_action",
            json!({"target":boxes[0]["target"],"action":{"kind":"setText","value":"Miami"}}),
        )
        .await;
    assert_eq!(typed["status"], "completed", "{typed}");
    let picked = live
        .call(
            "control_action",
            json!({"target":boxes[1]["target"],
                   "action":{"kind":"selectOne","value":"Company Website"}}),
        )
        .await;
    assert_eq!(picked["status"], "completed", "{picked}");
    let page = live.snapshot(json!({})).await;
    assert!(
        page_text_contains(&page, "Source: Company Website"),
        "{page}"
    );
    live.close().await;
}

/// A field addressed by its control id is filled after its label changes.
pub async fn a_control_id_survives_its_name_changing(rig: &Rig) {
    let body = r#"<form>
        <label for="a">First</label><input id="a">
        <label for="b" id="b-label">Second</label><input id="b">
        </form><p id="echo"></p>
        <script>
          document.getElementById("a").addEventListener("input", () => {
            document.getElementById("b-label").textContent = "Second, reworded";
          });
          document.addEventListener("input", () => {
            document.getElementById("echo").textContent = "Values: " +
              [...document.querySelectorAll("input")].map((input) => input.value).join("|");
          });
        </script>"#;
    let site = FixtureSite::spawn(vec![("/rename", Route::Html(page("Rename", body)))]).await;
    let live = Live::open(rig, &site.url("/rename")).await;
    let snapshot = live.call("form_snapshot", json!({})).await;
    let first = snapshot_control(&snapshot, "text", "First")["id"].clone();
    let second = snapshot_control(&snapshot, "text", "Second")["id"].clone();
    let filled = live
        .call(
            "intent_complete_form",
            json!({"purpose":"Fill both fields",
                   "fields":[{"name":first,"purpose":"first","value":{"kind":"setText","value":"one"}},
                             {"name":second,"purpose":"second","value":{"kind":"setText","value":"two"}}]}),
        )
        .await;
    assert_eq!(filled["status"], "completed", "{filled}");
    let page = live.snapshot(json!({})).await;
    assert!(page_text_contains(&page, "Values: one|two"), "{page}");
    live.close().await;
}

/// An activate that removes its own control is complete.
pub async fn activating_a_control_that_removes_itself_completes(rig: &Rig) {
    let body = r#"<form><button type="button" aria-label="Remove file"
        onclick="this.remove(); document.getElementById('echo').textContent='Removed it'">x</button>
        </form><p id="echo"></p>"#;
    let site = FixtureSite::spawn(vec![("/remove", Route::Html(page("Remove", body)))]).await;
    let live = Live::open(rig, &site.url("/remove")).await;
    let activated = live
        .call(
            "control_action",
            json!({"target":{"role":"button","accessibleName":"Remove file"},
                   "action":{"kind":"activate"}}),
        )
        .await;
    assert_eq!(activated["status"], "completed", "{activated}");
    let page = live.snapshot(json!({})).await;
    assert!(page_text_contains(&page, "Removed it"), "{page}");
    live.close().await;
}

/// An activate that navigates away is complete and is not retried.
pub async fn activating_a_control_that_navigates_completes(rig: &Rig) {
    let body = r#"<form><button type="button"
        onclick="location.href='/arrived'">Apply</button></form>"#;
    let site = FixtureSite::spawn(vec![
        ("/start", Route::Html(page("Start", body))),
        (
            "/arrived",
            Route::Html(page("Arrived", "<h1>Application form</h1>")),
        ),
    ])
    .await;
    let live = Live::open(rig, &site.url("/start")).await;
    let activated = live
        .call(
            "control_action",
            json!({"target":{"role":"button","accessibleName":"Apply"},
                   "action":{"kind":"activate"}}),
        )
        .await;
    assert_eq!(activated["status"], "completed", "{activated}");
    assert_eq!(site.hits("/arrived"), 1);
    live.close().await;
}

/// A choice whose control shows only part of the option, spaced differently,
/// reads back as chosen.
pub async fn a_shown_value_reads_back_with_its_own_spacing(rig: &Rig) {
    let body = r#"<form><label for="country">Country</label>
        <div><span id="shown"></span>
          <input id="country" role="combobox" aria-autocomplete="list" autocomplete="off"></div>
        </form><div id="portal"></div>
        <script>
          const input = document.getElementById("country");
          const portal = document.getElementById("portal");
          input.addEventListener("input", () => {
            portal.innerHTML = "";
            const list = document.createElement("ul");
            list.setAttribute("role", "listbox");
            const option = document.createElement("li");
            option.setAttribute("role", "option");
            option.textContent = "United States +1";
            option.addEventListener("mousedown", (press) => {
              press.preventDefault();
              input.value = "";
              document.getElementById("shown").textContent = "+ 1";
              portal.innerHTML = "";
            });
            list.append(option);
            portal.append(list);
          });
        </script>"#;
    let site = FixtureSite::spawn(vec![("/phone", Route::Html(page("Phone", body)))]).await;
    let live = Live::open(rig, &site.url("/phone")).await;
    let picked = live
        .call(
            "control_action",
            json!({"target":{"role":"combobox","accessibleName":"Country"},
                   "action":{"kind":"selectOne","value":"United States +1"}}),
        )
        .await;
    assert_eq!(picked["status"], "completed", "{picked}");
    live.close().await;
}

/// A selection waits through a loading row that outlasts the plain option wait.
pub async fn a_combobox_waits_through_its_loading_row(rig: &Rig) {
    let body = r#"<form><label for="city">City</label>
        <input id="city" role="combobox" aria-autocomplete="list" autocomplete="off">
        </form><p id="picked"></p><div id="portal"></div>
        <script>
          const input = document.getElementById("city");
          const portal = document.getElementById("portal");
          const list = (text, pick) => {
            portal.innerHTML = "";
            const box = document.createElement("ul");
            box.setAttribute("role", "listbox");
            const option = document.createElement("li");
            option.setAttribute("role", "option");
            option.textContent = text;
            if (pick) option.addEventListener("mousedown", (press) => { press.preventDefault(); pick(); });
            box.append(option);
            if (!pick) {
              const dismiss = document.createElement("li");
              dismiss.setAttribute("role", "option");
              dismiss.textContent = "Dismiss";
              box.append(dismiss);
            }
            portal.append(box);
          };
          let search = 0;
          input.addEventListener("input", () => {
            const current = ++search;
            list("Loading...");
            setTimeout(() => {
              if (current !== search) return;
              list("Miami, Florida", () => {
                input.value = "Miami, Florida";
                portal.innerHTML = "";
                document.getElementById("picked").textContent = `City: ${input.value}`;
              });
            }, 4500);
          });
        </script>"#;
    let site = FixtureSite::spawn(vec![
        ("/city", Route::Html(page("City", body))),
        ("/next", Route::Html(page("Next", "<h1>Next page</h1>"))),
    ])
    .await;
    let live = Live::open(rig, &site.url("/city")).await;
    let pick = live.call(
        "control_action",
        json!({"target":{"role":"combobox","accessibleName":"City"},
               "action":{"kind":"selectOne","value":"Miami, Florida"}}),
    );
    let interrupt = async {
        let loading = live
            .call(
                "wait_for",
                json!({"condition":{"kind":"element","state":"visible",
                                   "target":{"role":"option","accessibleName":"Loading..."}},
                       "timeoutMs":3000}),
            )
            .await;
        assert_eq!(loading["status"], "completed", "{loading}");

        let deadline = types::WireTimestamp::now() + jiff::SignedDuration::from_millis(500);
        let expired = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            rig.tool(
                "command_execute",
                json!({"envelope":{
                    "schemaVersion": types::CommandEnvelope::SCHEMA_VERSION,
                    "commandId": types::CommandId::new(),
                    "attemptId": types::AttemptId::new(),
                    "workflowId": live.started["workflowId"],
                    "sessionId": live.session_id,
                    "pageId": live.page_id,
                    "deadline": deadline,
                    "command":{"kind":"primitive","input":{"kind":"click","input":{"selector":"#city","boundary":false}}}
                }}),
            ),
        )
        .await
        .expect("queued action must return before the combobox finishes loading");
        assert_eq!(expired["error"]["code"], "deadlineExceeded", "{expired}");

        live.call("navigate", json!({"url": site.url("/next")}))
            .await
    };
    let (picked, navigated) = tokio::join!(pick, interrupt);
    assert_eq!(picked["status"], "completed", "{picked}");
    assert_eq!(navigated["status"], "completed", "{navigated}");
    assert_eq!(site.hits("/next"), 1);
    live.close().await;
}

/// A dialog wait may begin before another command opens the dialog.
pub async fn a_dialog_wait_allows_the_click_that_opens_it(rig: &Rig) {
    let body = r#"<button onclick="alert('Ready')">Open alert</button>"#;
    let site = FixtureSite::spawn(vec![("/dialog", Route::Html(page("Dialog", body)))]).await;
    let live = Live::open(rig, &site.url("/dialog")).await;
    let dialog = live.call("dialog", json!({"action":"accept","timeoutMs":2000}));
    let click = async {
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        live.call("click", json!({"selector":"button"})).await
    };
    let (accepted, clicked) = tokio::join!(dialog, click);
    assert_eq!(accepted["status"], "completed", "{accepted}");
    assert_eq!(clicked["status"], "completed", "{clicked}");
    live.close().await;
}

/// Selections sent at once to two comboboxes of one page each land their own option.
pub async fn concurrent_selections_on_one_page_land_their_own_options(rig: &Rig) {
    let body = r#"<form><label for="fruit">Fruit</label>
        <input id="fruit" role="combobox" aria-autocomplete="list" autocomplete="off">
        <label for="color">Color</label>
        <input id="color" role="combobox" aria-autocomplete="list" autocomplete="off">
        </form><p id="picked"></p><div id="portal"></div>
        <script>
          const picked = {};
          const wire = (id, choices) => {
            const input = document.getElementById(id);
            const box = document.createElement("ul");
            box.setAttribute("role", "listbox");
            document.getElementById("portal").append(box);
            const show = (rows, pick) => {
              box.innerHTML = "";
              for (const text of rows) {
                const option = document.createElement("li");
                option.setAttribute("role", "option");
                option.textContent = text;
                if (pick) option.addEventListener("mousedown", (press) => { press.preventDefault(); pick(text); });
                box.append(option);
              }
            };
            let search = 0;
            input.addEventListener("input", () => {
              const current = ++search;
              show(["Loading..."]);
              setTimeout(() => {
                if (current !== search) return;
                show(choices, (text) => {
                  input.value = text;
                  box.innerHTML = "";
                  picked[id] = text;
                  document.getElementById("picked").textContent = Object.keys(picked).sort()
                    .map((key) => `${key}: ${picked[key]}`).join(", ");
                });
              }, 1000);
            });
            input.addEventListener("blur", () => { search++; box.innerHTML = ""; });
          };
          wire("fruit", ["Apple", "Banana"]);
          wire("color", ["Red", "Blue"]);
        </script>"#;
    let site = FixtureSite::spawn(vec![("/pick", Route::Html(page("Pick", body)))]).await;
    let live = Live::open(rig, &site.url("/pick")).await;
    let select = |name: &'static str, value: &'static str| {
        let live = &live;
        async move {
            live.call(
                "control_action",
                json!({"target":{"role":"combobox","accessibleName":name},
                       "action":{"kind":"selectOne","value":value}}),
            )
            .await
        }
    };
    let (fruit, color) =
        futures_util::future::join(select("Fruit", "Apple"), select("Color", "Red")).await;
    assert_eq!(fruit["status"], "completed", "{fruit}");
    assert_eq!(color["status"], "completed", "{color}");
    let page = live.snapshot(json!({})).await;
    assert!(
        page_text_contains(&page, "color: Red, fruit: Apple"),
        "{page}"
    );
    live.close().await;
}

/// A choice the control cannot confirm reports the value the control shows.
pub async fn an_unconfirmed_choice_reports_the_shown_value(rig: &Rig) {
    let body = r#"<form><label for="code">Currency</label>
        <div><span id="shown">USD</span>
        <input id="code" role="combobox" aria-autocomplete="list" autocomplete="off"></div>
        </form><div id="portal"></div>
        <script>
          const input = document.getElementById("code");
          const portal = document.getElementById("portal");
          input.addEventListener("input", () => {
            portal.innerHTML = "";
            const box = document.createElement("ul");
            box.setAttribute("role", "listbox");
            for (const [name, code] of [["United States Dollar (USD)", "USD"], ["Canadian Dollar (CAD)", "CAD"]]) {
              const option = document.createElement("li");
              option.setAttribute("role", "option");
              option.textContent = name;
              option.addEventListener("mousedown", (press) => {
                press.preventDefault();
                document.getElementById("shown").textContent = code;
                input.value = "";
                portal.innerHTML = "";
              });
              box.append(option);
            }
            portal.append(box);
          });
        </script>"#;
    let site = FixtureSite::spawn(vec![("/code", Route::Html(page("Code", body)))]).await;
    let live = Live::open(rig, &site.url("/code")).await;
    let chosen = live
        .call(
            "control_action",
            json!({"target":{"role":"combobox","accessibleName":"Currency"},
                   "action":{"kind":"selectOne","value":"United States Dollar (USD)"}}),
        )
        .await;
    assert_eq!(chosen["status"], "failed", "{chosen}");
    assert_eq!(chosen["error"]["code"], "verificationFailed", "{chosen}");
    let message = chosen["error"]["message"].as_str().unwrap_or_default();
    assert!(message.contains(r#"shows "USD""#), "{chosen}");
    live.close().await;
}

/// An option that moves right after it is read is still the option pressed.
pub async fn a_combobox_presses_an_option_that_moves_as_it_is_read(rig: &Rig) {
    let body = r#"<form><label for="q">Status</label>
        <input id="q" role="combobox" aria-autocomplete="list" autocomplete="off">
        </form><p id="picked"></p><div id="portal" style="position:absolute;left:0;top:120px"></div>
        <script>
          const input = document.getElementById("q");
          const portal = document.getElementById("portal");
          let moved = false;
          Element.prototype.scrollIntoView = function () {
            if (moved) return;
            moved = true;
            queueMicrotask(() => { portal.style.top = "420px"; });
          };
          input.addEventListener("input", () => {
            portal.innerHTML = "";
            const list = document.createElement("ul");
            list.setAttribute("role", "listbox");
            const option = document.createElement("li");
            option.setAttribute("role", "option");
            option.style.height = "30px";
            option.textContent = "I am currently a “Person”";
            option.addEventListener("mousedown", (press) => {
              press.preventDefault();
              input.value = option.textContent;
              portal.innerHTML = "";
              document.getElementById("picked").textContent = `Picked: ${input.value}`;
            });
            list.append(option);
            portal.append(list);
          });
          document.addEventListener("mousedown", (press) => {
            if (!portal.contains(press.target) && press.target !== input) portal.innerHTML = "";
          });
        </script>"#;
    let site = FixtureSite::spawn(vec![("/moves", Route::Html(page("Moves", body)))]).await;
    let live = Live::open(rig, &site.url("/moves")).await;
    let picked = live
        .call(
            "control_action",
            json!({"target":{"role":"combobox","accessibleName":"Status"},
                   "action":{"kind":"selectOne","value":"I am currently a “Person”"}}),
        )
        .await;
    assert_eq!(picked["status"], "completed", "{picked}");
    let page = live.snapshot(json!({})).await;
    assert!(
        page_text_contains(&page, "Picked: I am currently"),
        "{page}"
    );
    live.close().await;
}

/// A button group's chosen button reads as checked in the snapshot.
pub async fn a_chosen_button_reads_as_checked(rig: &Rig) {
    let body = r#"<form><div>
        <button type="button" class="option">Yes</button>
        <button type="button" class="option">No</button>
        </div></form>
        <script>
          const options = [...document.querySelectorAll(".option")];
          for (const option of options) {
            option.addEventListener("click", () => {
              for (const other of options) other.classList.remove("_active_a1b2");
              option.classList.add("_active_a1b2");
            });
          }
        </script>"#;
    let site = FixtureSite::spawn(vec![("/yesno", Route::Html(page("YesNo", body)))]).await;
    let live = Live::open(rig, &site.url("/yesno")).await;
    let activated = live
        .call(
            "control_action",
            json!({"target":{"role":"button","accessibleName":"Yes"},
                   "action":{"kind":"activate"}}),
        )
        .await;
    assert_eq!(activated["status"], "completed", "{activated}");
    let snapshot = live.call("form_snapshot", json!({})).await;
    let mut buttons = Vec::new();
    controls_of_kind(&snapshot, "other", &mut buttons);
    let state = |name: &str| {
        buttons
            .iter()
            .find(|control| control["accessibleName"] == name)
            .unwrap_or_else(|| panic!("no {name} button: {snapshot}"))["state"]
            .clone()
    };
    assert_eq!(state("Yes"), json!({"kind":"checked","checked":true}));
    assert_eq!(state("No"), json!({"kind":"empty"}));
    live.close().await;
}

/// A listbox reads as one option per line, so its options never run together
/// into text that looks like a credential.
pub async fn inspect_reads_a_listbox_one_option_per_line(rig: &Rig) {
    let body = r#"<div id="menu"></div><script>
        document.getElementById("menu").innerHTML =
          '<ul role="listbox" aria-label="Codes">' +
          ["Islands+358", "Albania+355", "Algeria+213", "American+1"]
            .map((code) => `<li role="option" style="display:inline">${code}</li>`).join("") +
          "</ul>";
      </script>"#;
    let site = FixtureSite::spawn(vec![("/codes", Route::Html(page("Codes", body)))]).await;
    let live = Live::open(rig, &site.url("/codes")).await;
    let inspected = live
        .call("inspect", json!({"selector":"[role=\"listbox\"]"}))
        .await;
    let text = inspected["evidence"]
        .as_array()
        .and_then(|items| items.iter().find(|item| item["kind"] == "inspection"))
        .unwrap_or_else(|| panic!("no inspection: {inspected}"))["text"]
        .clone();
    assert_eq!(
        text,
        json!("Islands+358\nAlbania+355\nAlgeria+213\nAmerican+1")
    );
    live.close().await;
}

/// A widget's removed file no longer blocks the next upload, and a file
/// control clears.
pub async fn a_removed_file_is_replaced_and_a_file_control_clears(
    rig: &Rig,
    dir: &std::path::Path,
) {
    let first = dir.join("first.txt");
    let second = dir.join("second.txt");
    std::fs::write(&first, "first-bytes").expect("write first");
    std::fs::write(&second, "second-bytes").expect("write second");
    let body = r#"<form><div class="slot"><button type="button">Attach</button>
        <input type="file" id="resume" aria-label="Resume" style="display:none">
        <span id="row"></span>
        <button type="button" aria-label="Remove"
          onclick="document.getElementById('row').textContent=''">x</button>
        </div></form>
        <script>
          const input = document.getElementById("resume");
          input.addEventListener("change", () => {
            document.getElementById("row").textContent = input.files[0]?.name || "";
          });
        </script>"#;
    let site = FixtureSite::spawn(vec![("/slot", Route::Html(page("Slot", body)))]).await;
    let live = Live::open(rig, &site.url("/slot")).await;
    let snapshot = live.call("form_snapshot", json!({})).await;
    let control = snapshot_control(&snapshot, "file", "Resume").clone();
    let upload = |path: &std::path::Path| json!({"controlId":control["id"],"paths":[path.to_str().expect("utf8 path")]});
    let uploaded = live.call("upload_files", upload(&first)).await;
    assert_eq!(uploaded["status"], "completed", "{uploaded}");
    let removed = live
        .call(
            "control_action",
            json!({"target":{"role":"button","accessibleName":"Remove"},
                   "action":{"kind":"activate"}}),
        )
        .await;
    assert_eq!(removed["status"], "completed", "{removed}");
    let replaced = live.call("upload_files", upload(&second)).await;
    assert_eq!(replaced["status"], "completed", "{replaced}");
    let cleared = live
        .call(
            "control_action",
            json!({"target":control["target"],"action":{"kind":"clear"}}),
        )
        .await;
    assert_eq!(cleared["status"], "completed", "{cleared}");
    let after = live.call("form_snapshot", json!({})).await;
    assert_eq!(
        snapshot_control(&after, "file", "Resume")["state"]["count"],
        0,
        "{after}"
    );
    live.close().await;
}
