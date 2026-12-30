//! Browser behavior cases on minimal local pages against live Chromium, one
//! runtime per case. See `support/cases.rs`.

mod support;

use support::cases;
use support::rig::Rig;

macro_rules! chromium_cases {
    ($($name:ident),+ $(,)?) => {$(
        #[tokio::test(flavor = "multi_thread")]
        #[ignore = "requires installed Chrome or Chromium"]
        async fn $name() {
            let rig = Rig::chromium().await;
            cases::$name(&rig).await;
        }
    )+};
}

// Cases the Firefox engine does not pass yet run on Chromium only.
cases::every_case!(
    chromium_cases,
    submit_verifies_static_text_and_reports_unsettled_requests,
    enter_code_requires_the_requested_state_after_http_428,
    form_widgets_keep_verified_values,
    iframe_screenshots_are_clipped_and_can_be_file_only,
    form_snapshot_lists_a_form_inside_a_frame_from_another_site,
    form_snapshot_reserves_control_ids_before_stamping_a_frame,
    scoped_frame_descent_respects_target_path_depth,
    scoped_iframe_descent_respects_the_node_budget,
    dismiss_obstruction_closes_a_frame_menu_without_vision,
    a_submit_without_expected_state_is_verified_by_the_page,
    control_ids_stay_on_unnamed_controls_when_the_form_grows,
    aria_checkboxes_and_radios_take_set_checked,
    complete_form_verifies_reformatted_editor_paragraphs,
    complete_form_does_not_snapshot_unrelated_values,
    snapshot_targets_reach_controls_inside_custom_elements,
    button_menus_take_select_one_and_select_many,
    button_listboxes_commit_the_named_option_and_read_it_back,
    select_one_uses_its_own_open_search_results,
    select_one_reads_the_native_button_label,
    select_one_preserves_open_roleless_results,
    type_text_css_prefers_the_editable_node,
    locate_retry_hints_follow_accessibility_order,
    fill_retry_hints_exclude_incompatible_controls,
    a_control_id_survives_its_name_changing,
    inspect_reads_a_listbox_one_option_per_line,
    element_screenshots_show_the_element,
    nested_shadow_controls_act_from_their_targets,
    a_shadow_combobox_takes_its_options_and_text,
    a_dialog_wait_allows_the_click_that_opens_it,
    a_collect_links_workflow_reads_every_page,
    intent_extract_reads_href_and_attributes,
    a_navigation_that_starts_a_service_worker_completes,
    long_intent_wait_returns_a_typed_timeout,
);

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires installed Chrome or Chromium"]
async fn a_file_control_reports_the_file_its_widget_shows() {
    let dir = tempfile::tempdir().expect("upload dir");
    let rig = Rig::chromium_with_upload_roots(vec![dir.path().to_path_buf()]).await;
    cases::a_file_control_reports_the_file_its_widget_shows(&rig, dir.path()).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires installed Chrome or Chromium"]
async fn a_file_control_id_uploads_into_its_own_slot() {
    let dir = tempfile::tempdir().expect("upload dir");
    let rig = Rig::chromium_with_upload_roots(vec![dir.path().to_path_buf()]).await;
    cases::a_file_control_id_uploads_into_its_own_slot(&rig, dir.path()).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires installed Chrome or Chromium"]
async fn a_removed_file_is_replaced_and_a_file_control_clears() {
    let dir = tempfile::tempdir().expect("upload dir");
    let rig = Rig::chromium_with_upload_roots(vec![dir.path().to_path_buf()]).await;
    cases::a_removed_file_is_replaced_and_a_file_control_clears(&rig, dir.path()).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires installed Chrome or Chromium"]
async fn an_attach_button_uploads_into_its_slot() {
    let dir = tempfile::tempdir().expect("upload dir");
    let rig = Rig::chromium_with_upload_roots(vec![dir.path().to_path_buf()]).await;
    cases::an_attach_button_uploads_into_its_slot(&rig, dir.path()).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires installed Chrome or Chromium"]
async fn a_button_that_opens_the_file_chooser_takes_the_upload() {
    let dir = tempfile::tempdir().expect("upload dir");
    let rig = Rig::chromium_with_upload_roots(vec![dir.path().to_path_buf()]).await;
    cases::a_button_that_opens_the_file_chooser_takes_the_upload(&rig, dir.path()).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires installed Chrome or Chromium"]
async fn a_covered_upload_trigger_leaves_the_covering_input_empty() {
    let dir = tempfile::tempdir().expect("upload dir");
    let rig = Rig::chromium_with_upload_roots(vec![dir.path().to_path_buf()]).await;
    cases::a_covered_upload_trigger_leaves_the_covering_input_empty(&rig, dir.path()).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires installed Chrome or Chromium"]
async fn a_chooser_upload_preserves_an_existing_file_selection() {
    let dir = tempfile::tempdir().expect("upload dir");
    let rig = Rig::chromium_with_upload_roots(vec![dir.path().to_path_buf()]).await;
    cases::a_chooser_upload_preserves_an_existing_file_selection(&rig, dir.path()).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires installed Chrome or Chromium"]
async fn the_only_file_input_takes_its_snapshot_target() {
    let dir = tempfile::tempdir().expect("upload dir");
    let rig = Rig::chromium_with_upload_roots(vec![dir.path().to_path_buf()]).await;
    cases::the_only_file_input_takes_its_snapshot_target(&rig, dir.path()).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires installed Chrome or Chromium"]
async fn an_unlabeled_file_input_keeps_its_snapshot_ordinal_beside_a_matching_button() {
    let dir = tempfile::tempdir().expect("upload dir");
    let rig = Rig::chromium_with_upload_roots(vec![dir.path().to_path_buf()]).await;
    cases::an_unlabeled_file_input_keeps_its_snapshot_ordinal_beside_a_matching_button(
        &rig,
        dir.path(),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires installed Chrome or Chromium"]
async fn uploads_by_label_refuse_a_slot_that_shows_a_file() {
    let dir = tempfile::tempdir().expect("upload dir");
    let rig = Rig::chromium_with_upload_roots(vec![dir.path().to_path_buf()]).await;
    cases::uploads_by_label_refuse_a_slot_that_shows_a_file(&rig, dir.path()).await;
}

macro_rules! workflow_file_cases {
    ($($name:ident),+ $(,)?) => {$(
        #[tokio::test(flavor = "multi_thread")]
        #[ignore = "requires installed Chrome or Chromium"]
        async fn $name() {
            let dir = tempfile::tempdir().expect("workflow dir");
            let rig = Rig::chromium_with_workflow_dirs(vec![dir.path().to_path_buf()]).await;
            cases::$name(&rig, dir.path()).await;
        }
    )+};
}

workflow_file_cases!(
    a_workflow_file_fills_a_form_from_its_inputs,
    a_workflow_stops_after_an_interrupted_submission,
    a_rerun_from_a_step_keeps_earlier_results,
    a_for_each_step_runs_a_workflow_per_item,
    a_saved_session_replays_on_a_fresh_session,
);

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires installed Chrome or Chromium"]
async fn a_humanized_click_reaches_an_option_scrolled_out_of_its_list() {
    let rig = Rig::chromium_humanized().await;
    cases::a_humanized_click_reaches_an_option_scrolled_out_of_its_list(&rig).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires installed Chrome or Chromium"]
async fn credential_fill_fills_only_on_its_origin() {
    let fixture = cases::credential_fixture().await;
    let rig = Rig::chromium_with_credentials(fixture.credentials.clone()).await;
    cases::a_configured_credential_fills_its_password_field(&rig, &fixture).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires installed Chrome or Chromium"]
async fn password_manager_fill_clicks_the_managers_prompt() {
    let (x, y) = cases::PASSWORD_MANAGER_PROMPT_POINT;
    let endpoint = runtime_tests::clicking_vision_node(x, y, 0.9, Default::default()).await;
    let rig = Rig::chromium_with_vision_node(&endpoint).await;
    cases::password_manager_fill_clicks_the_managers_prompt(&rig).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires installed Chrome or Chromium"]
async fn password_manager_fill_sets_both_new_password_fields() {
    let (x, y) = cases::PASSWORD_MANAGER_PROMPT_POINT;
    let endpoint = runtime_tests::clicking_vision_node(x, y, 0.9, Default::default()).await;
    let rig = Rig::chromium_with_vision_node(&endpoint).await;
    cases::password_manager_fill_sets_both_new_password_fields(&rig).await;
}

/// Screenshots of a display with two device pixels per CSS pixel are twice
/// the viewport's size; a vision click read off one lands on its control.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires installed Chrome or Chromium"]
async fn a_vision_click_lands_on_a_high_density_display() {
    let endpoint = runtime_tests::pointing_vision_node().await;
    let rig = Rig::chromium_with_vision_node_at(&endpoint, 2.0).await;
    cases::a_vision_click_lands_on_the_control_the_screenshot_shows(&rig).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires installed Chrome or Chromium"]
async fn password_manager_fill_clicks_the_prompt_on_a_high_density_display() {
    let endpoint = runtime_tests::pointing_vision_node().await;
    let rig = Rig::chromium_with_vision_node_at(&endpoint, 2.0).await;
    cases::password_manager_fill_clicks_the_managers_prompt(&rig).await;
}

/// Local models report modest confidence even on a correct point; the click is
/// still refused on page controls and verified by the fill.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires installed Chrome or Chromium"]
async fn password_manager_fill_accepts_a_modest_confidence_prompt_click() {
    let (x, y) = cases::PASSWORD_MANAGER_PROMPT_POINT;
    let endpoint = runtime_tests::clicking_vision_node(x, y, 0.7, Default::default()).await;
    let rig = Rig::chromium_with_vision_node(&endpoint).await;
    cases::password_manager_fill_clicks_the_managers_prompt(&rig).await;
}
