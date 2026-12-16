//! Browser behavior cases on minimal local pages against the installed
//! Firefox companion. One Firefox runs every case in sequence; each failing
//! case is named in the final panic. See `support/cases.rs`.

mod support;

use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;

use futures_util::FutureExt;
use support::cases;
use support::rig::Rig;

type Case = for<'a> fn(&'a Rig) -> Pin<Box<dyn Future<Output = ()> + 'a>>;

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires installed Firefox and paired test profile"]
async fn associated_labels_and_plain_downloads() {
    let rig = Rig::firefox().await;
    cases::form_labels_exclude_their_own_control_contents(&rig).await;
    cases::plain_click_reports_a_completed_download(&rig).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires installed Firefox and paired test profile"]
async fn typing_targets_and_focus_replacements() {
    let rig = Rig::firefox().await;
    cases::type_text_rejects_noneditable_controls_before_dispatch(&rig).await;
    cases::typing_follows_focus_into_a_swapped_editor(&rig).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires installed Firefox and paired test profile"]
async fn named_dismissal_and_split_code_regressions() {
    let rig = Rig::firefox().await;
    cases::named_dismissal_checks_its_own_dialog(&rig).await;
    cases::leaving_a_split_code_step_early_fails_verification(&rig).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires installed Firefox and paired test profile"]
async fn dismissing_multiple_dialogs_and_unnamed_code_boxes() {
    let rig = Rig::firefox().await;
    cases::named_dismissal_rejects_multiple_associated_dialogs(&rig).await;
    cases::disappearing_unnamed_code_boxes_require_a_verified_outcome(&rig).await;
}

/// The cases are a table of boxed futures walked by one loop. Awaiting each
/// case inline made this test's debug-build poll frame grow with every case
/// and overflowed the 2 MB test-thread stack before the first case finished.
macro_rules! case_table {
    ($($case:ident),+ $(,)?) => {
        [$((stringify!($case), (|rig| Box::pin(cases::$case(rig))) as Case)),+]
    };
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires installed headed Firefox and paired test profile"]
async fn site_regressions_hold_on_firefox() {
    let rig = Rig::firefox().await;
    let mut failures: Vec<&str> = Vec::new();
    // The candidate cap and the control walk these extra cases exercise exist only in the Firefox companion.
    let table = cases::every_case!(
        case_table,
        oversized_page_reports_truncation_not_target_not_found,
        typing_behind_a_modal_reports_the_dialog,
        firefox_frame_discovery_preserves_document_identity
    );
    for (name, case) in table {
        if AssertUnwindSafe(case(&rig)).catch_unwind().await.is_err() {
            failures.push(name);
            rig.close_open_sessions().await;
        }
    }
    assert!(failures.is_empty(), "failing cases: {failures:?}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires installed Chromium, Firefox and paired test profile"]
async fn sessions_run_on_the_engine_they_choose() {
    let rig = Rig::firefox().await;
    cases::sessions_run_on_the_engine_they_choose(&rig).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires installed headed Firefox and paired test profile"]
async fn frame_discovery_regressions() {
    let rig = Rig::firefox().await;
    cases::firefox_frame_discovery_preserves_document_identity(&rig).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires installed headed Firefox and paired test profile"]
async fn snapshot_scoped_behind_a_modal_reports_the_dialog() {
    let rig = Rig::firefox().await;
    cases::snapshot_scoped_behind_a_modal_reports_the_dialog(&rig).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires installed headed Firefox and paired test profile"]
async fn accessibility_candidate_targets_resolve() {
    let rig = Rig::firefox().await;
    cases::snapshot_targets_act_on_the_described_element(&rig).await;
    cases::snapshot_target_types_into_a_slot_labelled_field(&rig).await;
    cases::snapshot_targets_resolve_beside_a_modal_dialog(&rig).await;
    cases::scoped_snapshot_frame_targets_reach_the_second_frame(&rig).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires installed Firefox and paired test profile"]
async fn framed_pointer_regressions() {
    let rig = Rig::firefox().await;
    cases::framed_pointer_checks_parent_overlays(&rig).await;
    cases::framed_pointer_respects_frame_transforms(&rig).await;
    cases::nested_frames_from_other_sites_list_and_act(&rig).await;
    cases::a_click_lands_inside_a_bordered_frame_from_another_site(&rig).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires installed Firefox and paired test profile"]
async fn password_manager_fill() {
    let rig = Rig::firefox().await;
    cases::password_manager_fill_never_touches_the_field(&rig).await;
    cases::password_manager_fill_requires_the_session_opt_in(&rig).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires installed Firefox and paired test profile"]
async fn credential_fill_fills_only_on_its_origin() {
    let fixture = cases::credential_fixture().await;
    let rig = Rig::firefox_with_credentials(fixture.credentials.clone()).await;
    cases::a_configured_credential_fills_its_password_field(&rig, &fixture).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires installed Firefox and paired test profile"]
async fn bounded_frame_snapshot_regressions() {
    let rig = Rig::firefox().await;
    cases::a_bounded_snapshot_lists_frames_in_document_order(&rig).await;
    cases::snapshot_frame_owners_ignore_nested_frames_with_the_same_name(&rig).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires installed Firefox and paired test profile"]
async fn one_time_code_steps() {
    let rig = Rig::firefox().await;
    cases::a_submit_landing_on_a_code_field_asks_for_the_code(&rig).await;
    cases::a_split_code_takes_one_character_per_box(&rig).await;
    cases::a_wrong_code_fails_without_echoing_it(&rig).await;
}

type DirCase = for<'a> fn(&'a Rig, &'a std::path::Path) -> Pin<Box<dyn Future<Output = ()> + 'a>>;

macro_rules! dir_case_table {
    ($($case:ident),+ $(,)?) => {
        [$((stringify!($case), (|rig, dir| Box::pin(cases::$case(rig, dir))) as DirCase)),+]
    };
}

/// One Firefox takes the upload cases it supports, each in its own directory
/// under the upload root.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires installed Firefox and paired test profile"]
async fn uploads_hold_on_firefox() {
    let root = tempfile::tempdir().expect("upload root");
    let rig = Rig::firefox_with_upload_roots(vec![root.path().to_path_buf()]).await;
    let mut failures: Vec<&str> = Vec::new();
    let table = dir_case_table!(
        a_file_control_id_uploads_into_its_own_slot,
        a_removed_file_is_replaced_and_a_file_control_clears,
    );
    for (name, case) in table {
        let dir = root.path().join(name);
        std::fs::create_dir(&dir).expect("case upload dir");
        if AssertUnwindSafe(case(&rig, &dir))
            .catch_unwind()
            .await
            .is_err()
        {
            failures.push(name);
            rig.close_open_sessions().await;
        }
    }
    assert!(failures.is_empty(), "failing cases: {failures:?}");
}

/// Workflow files are listed from the rig's directories, so each case gets
/// its own rig.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires installed Firefox and paired test profile"]
async fn workflow_files_hold_on_firefox() {
    let mut failures: Vec<&str> = Vec::new();
    let table = dir_case_table!(
        a_workflow_file_fills_a_form_from_its_inputs,
        a_workflow_stops_after_an_interrupted_submission,
        a_rerun_from_a_step_keeps_earlier_results,
        a_for_each_step_runs_a_workflow_per_item,
    );
    for (name, case) in table {
        let dir = tempfile::tempdir().expect("workflow dir");
        let rig = Rig::firefox_with_workflow_dirs(vec![dir.path().to_path_buf()]).await;
        if AssertUnwindSafe(case(&rig, dir.path()))
            .catch_unwind()
            .await
            .is_err()
        {
            failures.push(name);
            rig.close_open_sessions().await;
        }
    }
    assert!(failures.is_empty(), "failing cases: {failures:?}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires installed Firefox and paired test profile"]
async fn a_humanized_click_reaches_an_option_scrolled_out_of_its_list() {
    let rig = Rig::firefox_humanized().await;
    cases::a_humanized_click_reaches_an_option_scrolled_out_of_its_list(&rig).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires installed Firefox and paired test profile"]
async fn password_manager_fill_clicks_the_managers_prompt() {
    let (x, y) = cases::PASSWORD_MANAGER_PROMPT_POINT;
    let endpoint = runtime_tests::clicking_vision_node(x, y, 0.9, Default::default()).await;
    let rig = Rig::firefox_with_vision_node(&endpoint).await;
    let mut failures: Vec<&str> = Vec::new();
    let table = case_table!(
        password_manager_fill_clicks_the_managers_prompt,
        password_manager_fill_sets_both_new_password_fields,
    );
    for (name, case) in table {
        if AssertUnwindSafe(case(&rig)).catch_unwind().await.is_err() {
            failures.push(name);
            rig.close_open_sessions().await;
        }
    }
    assert!(failures.is_empty(), "failing cases: {failures:?}");
}

/// Local models report modest confidence even on a correct point; the click is
/// still refused on page controls and verified by the fill.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires installed Firefox and paired test profile"]
async fn password_manager_fill_accepts_a_modest_confidence_prompt_click() {
    let (x, y) = cases::PASSWORD_MANAGER_PROMPT_POINT;
    let endpoint = runtime_tests::clicking_vision_node(x, y, 0.7, Default::default()).await;
    let rig = Rig::firefox_with_vision_node(&endpoint).await;
    cases::password_manager_fill_clicks_the_managers_prompt(&rig).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires installed Firefox and paired test profile"]
async fn a_vision_click_lands_on_the_control_the_screenshot_shows() {
    let endpoint = runtime_tests::pointing_vision_node().await;
    let rig = Rig::firefox_with_vision_node(&endpoint).await;
    cases::a_vision_click_lands_on_the_control_the_screenshot_shows(&rig).await;
}
