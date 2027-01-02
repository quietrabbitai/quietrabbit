// src-tauri/src/ipc.rs
//
// tauri-specta command surface and TypeScript binding export (items.id=27).
//
// Why this exists:
//   tauri-specta 2.0.0-rc.25 and specta-typescript were already declared
//   dependencies and 24 IPC structs already derived specta::Type, but nothing
//   ever exported them -- main.rs used plain tauri::generate_handler!, so the
//   frontend had no machine-checked contract for any command. This module is
//   that contract.
//
// Why it lives in the lib, not main.rs:
//   main.rs is a binary; tests there need `cargo test --bins`. Putting the
//   builder here keeps the drift test (below) inside `cargo test --lib`, which
//   is the suite everything else in this repo is verified with.
//
// Relationship to decisions.id=639 (cross-Persona confirmation flow):
//   The exported bindings are the framework-independent half of that flow.
//   get_pending_cross_persona_confirmations and
//   SubmitFocusRunRequest.confirmed_cross_persona_fact_ids become typed and
//   drift-checked here. The confirmation UI itself (items.id=27's remaining
//   scope) is not yet built -- frontend_stack is now decided (React + Vite,
//   decisions.id=640) and a frontend tree exists (items.id=3), but building
//   that UI is separate, later scope, not done by this module.

use tauri_specta::{collect_commands, Builder};

use crate::commands;

/// Path the generated bindings are written to, relative to src-tauri/.
///
/// Points into the frontend's own src/ tree (React + Vite, decisions.id=640),
/// matching the standard tauri-specta convention (e.g. "../src/bindings.ts"
/// in the crate's own docs) now that frontend/ exists. Previously
/// "bindings.ts" (written inside src-tauri/ itself) when no frontend tree
/// existed yet -- see items.id=3.
pub const BINDINGS_PATH: &str = "../frontend/src/bindings.ts";

/// Every command's error passes through the frontend's commandError, so that no
/// raw database or file-system text reaches a screen (items.id=1083).
const TYPED_ERROR: &str = r#"import { commandError } from "./lib/commandError.ts";
async function typedError<T, E>(result: Promise<T>): Promise<{ status: "ok"; data: T } | { status: "error"; error: E }> {
    try {
        return { status: "ok", data: await result };
    } catch (e) {
        if (e instanceof Error) throw e;
        return { status: "error", error: commandError(e) as any };
    }
}"#;

/// The full IPC command surface, typed for TypeScript export.
///
/// Every command listed here must carry BOTH #[tauri::command] and
/// #[specta::specta]. Adding a command to one list and not the other is the
/// failure mode the drift test below is here to catch.
///
/// items.id=525: this used to be two full bodies gated on
/// #[cfg(debug_assertions)] to keep two dev-only commands
/// (dev_seed_tier3_draft_message, items.id=329; dev_bypass_tier3_gate3_review,
/// items.id=356) textually absent from release builds -- collect_commands!
/// is a macro_rules! macro that can't take a per-entry #[cfg]. Both commands
/// were removed as dead (zero live callers), so the split no longer has
/// anything to gate; back to one function.
pub fn specta_builder() -> Builder<tauri::Wry> {
    command_builder()
        .typed_error_impl(TYPED_ERROR)
        .constant("SUPPORT_ADDRESS", crate::support::SUPPORT_ADDRESS)
}

fn command_builder() -> Builder<tauri::Wry> {
    Builder::<tauri::Wry>::new().commands(collect_commands![
        commands::screen_errors::note_hidden_error,
        // Group 1 -- Focus execution
        commands::execution::submit_focus_run,
        commands::execution::get_run_output,
        commands::execution::get_run_status,
        commands::execution::cancel_run,
        commands::execution::resume_run,
        commands::execution::reenter_step,
        // Group 2 -- Consent and privacy gates
        commands::consent::submit_consent_decision,
        commands::consent::submit_floor_consent_decision,
        commands::consent::submit_element_consent_decision,
        commands::consent::submit_friction_gate_decision,
        commands::consent::submit_extract_confirm,
        commands::consent::get_pending_cross_persona_confirmations,
        commands::consent::request_chat_copy_gate3_review,
        commands::consent::submit_chat_copy_consent_decision,
        commands::consent::record_clipboard_copy,
        // Group 3 -- Onboarding
        commands::onboarding::get_onboarding_focus_suggestions,
        commands::onboarding::submit_onboarding_persona_selection,
        commands::onboarding::submit_onboarding_focus_selection,
        // Group 4 -- Persona and Focus management
        commands::persona::list_personas,
        commands::persona::create_persona,
        commands::persona::list_focuses,
        commands::persona::get_focus_settings,
        commands::persona::update_focus_settings,
        // Group 5 -- Active Board
        commands::active_board::get_active_board,
        commands::active_board::get_topic_list,
        commands::active_board::update_topic_state,
        // Group 6 -- Personal context
        commands::personal::get_personal_fields,
        commands::personal::update_personal_field,
        commands::personal::get_voice_profile,
        // Group 7 -- Library
        commands::library::list_outputs,
        commands::library::get_output,
        commands::library::delete_output,
        commands::document_export::check_document_export,
        commands::document_export::export_document,
        commands::library::archive_output,
        commands::library::restore_output,
        commands::library::update_active_document,
        // items.id=572 -- DocumentRow lineage forward/backward lookup
        commands::library::list_forward_links,
        commands::library::get_predecessor,
        // Group 8 -- Focus Builder (stubs)
        commands::focus_builder::get_focus_builder_session,
        commands::focus_builder::submit_focus_builder_step,
        // Group 9 -- Tier 1.5 (qr_hosted) configuration (items.id=185, 2026-08-02;
        // module renamed from tier2.rs by items.id=528 Phase 2)
        commands::qr_hosted::get_qr_hosted_config,
        commands::qr_hosted::set_qr_hosted_provider,
        commands::qr_hosted::set_qr_hosted_provider_preference,
        commands::qr_hosted::get_qr_hosted_provider_preferences,
        // Group 10 -- Notifications (stub)
        commands::notifications::dismiss_notification,
        // Group 11 -- Auth (items.id=205, 2026-08-01; get_recovery_key_display
        // wired items.id=229, 2026-08-09; get_session wired items.id=267,
        // 2026-08-15; record_activity wired items.id=311, 2026-08-22 --
        // none of the five are stubs now)
        commands::auth::get_bootstrap_state,
        commands::auth::create_account,
        commands::auth::login,
        commands::auth::logout,
        commands::auth::get_recovery_key_display,
        commands::auth::get_recovery_phrase_status,
        commands::auth::confirm_first_recovery_phrase,
        commands::auth::get_session,
        commands::auth::record_activity,
        // items.id=630 -- the three credential changes (data-key rotations)
        commands::key_rotation::change_password,
        commands::key_rotation::begin_new_recovery_phrase,
        commands::key_rotation::cancel_new_recovery_phrase,
        commands::key_rotation::confirm_new_recovery_phrase,
        commands::key_rotation::restore_with_recovery_phrase,
        commands::key_rotation::cancel_interrupted_rotation_with_password,
        commands::key_rotation::cancel_interrupted_rotation_with_phrase,
        commands::key_rotation::cancel_writer_wait,
        commands::key_rotation::get_rotation_status,
        commands::key_rotation::get_damaged_data_notice,
        commands::key_rotation::dismiss_damaged_data_notice,
        commands::persona_files::list_damaged_persona_files,
        commands::persona_files::set_aside_damaged_persona_file,
        // Group 12 -- System
        commands::system::get_health,
        commands::system::get_capability_profile,
        commands::system::get_hardware_profile,
        commands::system::get_provider_recommendation,
        commands::system::get_local_models_runs_well,
        commands::system::release_primary_selection,
        commands::privacy_model::retry_privacy_model_setup,
        // Group 13 -- Cloud Chat pane lifecycle & provider catalog
        // (items.id=202 piece 5 / items.id=223, 2026-08-04)
        commands::cloud_chat_pane::list_active_providers,
        commands::cloud_chat_pane::open_cloud_chat_panes,
        commands::cloud_chat_pane::close_cloud_chat_pane,
        commands::cloud_chat_pane::set_pane_layout,
        // items.id=359 pieces 4/5 -- rail+content-pane single-active-pane model
        commands::cloud_chat_pane::set_active_pane,
        // items.id=257 Path B -- DOM-based pane click routing
        commands::cloud_chat_pane::forward_pane_mouse_click,
        commands::cloud_chat_pane::forward_pane_mouse_move,
        commands::cloud_chat_pane::forward_pane_mouse_wheel,
        commands::cloud_chat_pane::forward_pane_key,
        commands::cloud_chat_pane::adjust_pane_zoom,
        // items.id=234 -- host-owned popup subsystem, OAuth popup click routing
        commands::cloud_chat_pane::forward_popup_mouse_click,
        commands::cloud_chat_pane::forward_popup_mouse_move,
        commands::cloud_chat_pane::forward_popup_mouse_wheel,
        commands::cloud_chat_pane::forward_popup_key,
        commands::cloud_chat_pane::forward_pane_text,
        commands::cloud_chat_pane::forward_popup_text,
        // items.id=853 -- user-driven popup close (button, Ctrl+W)
        commands::cloud_chat_pane::close_cloud_chat_popup,
        commands::cloud_chat_pane::list_pane_popups,
        commands::cloud_chat_pane::list_unloaded_panes,
        commands::cloud_chat_pane::pane_field_kind,
        commands::cloud_chat_pane::pane_password_route,
        // Group 14 -- Messages/transcript (ChatPane.tsx backing)
        commands::messages::send_message,
        commands::messages::list_messages,
        // items.id=908: the answers to a draft check
        commands::draft_check::answer_draft_check,
        commands::draft_check::answer_typed_draft_check,
        commands::draft_check::rewrite_draft_from_facts,
        // Group 15 -- Group folder sync (items.id=287, group.db 266e)
        commands::group::set_group_sync_folder,
        commands::group::get_group_sync_folder,
        // Group 16 -- Group membership (items.id=288, group.db 266f)
        commands::group::remove_group_member,
        commands::group::rekey_group,
        // Group 24 -- Member list and fingerprint check (items.id=659 step 8)
        commands::group::list_group_members,
        commands::group::set_group_member_verified,
        // Group 17 -- Group creation (items.id=291)
        commands::group::create_group,
        // Group 18 -- Group facts opt-in (items.id=296, group.db 266h)
        commands::group::set_group_fact_source_opt_in,
        commands::group::get_group_fact_sources,
        // Group 23 -- History screen's Group row (items.id=404)
        commands::group::list_persona_group_ids,
        // Group 19 -- Persona share folder sync (items.id=303, decisions.id=722)
        commands::persona_identity::get_my_sharing_code,
        commands::persona_identity::get_contact_code_state,
        commands::persona_identity::enter_contact_code,
        commands::persona_sync::set_persona_share_sync_folder,
        commands::persona_sync::get_persona_share_sync_folder,
        // Group 20 -- VIEW-ONLY persona share folder sync (items.id=304,
        // decisions.id=723)
        commands::persona_view_sync::set_persona_view_share_sync_folder,
        commands::persona_view_sync::get_persona_view_share_sync_folder,
        // Group 21 -- Document ingestion storage model (items.id=383,
        // decisions.id=486). NOT the future ingest_document (decisions.id=
        // 491) -- see commands::ingest's own module header for why.
        commands::ingest::store_ingested_document::<tauri::Wry>,
        commands::ingest::get_ingested_document_bytes,
        // Group 22 -- Persona-scoped chat history (items.id=384 slice 6,
        // decisions.id=739/740; create_chat removed items.id=546, chat
        // creation is now lazy inside commands::messages::send_message)
        commands::chats::list_chats,
        commands::chats::archive_chat,
        commands::chat_search::search_chat_words,
        commands::chat_search::search_chat_meaning,
        commands::chat_search::chat_search_model_status,
        commands::chat_search::hide_chat_search_offer,
        commands::chat_search::open_chat_search_terms,
        commands::model_install::image_reader_model_status,
        commands::model_install::download_image_reader_model,
        commands::model_install::download_chat_search_model,
        commands::model_install::remove_chat_search_model,
        // Group 24 -- Local model install/management (items.id=436)
        commands::library_model_preview::preview_library_model,
        commands::library_model_preview::open_library_model_page,
        commands::model_install::list_optional_models,
        commands::model_install::list_local_models,
        commands::model_install::install_local_model,
        commands::model_install::cancel_local_model_install,
        commands::model_install::enable_local_model,
        commands::model_install::disable_local_model,
        commands::model_install::delete_local_model,
        // Group 25 -- Hosted-provider consent, limits and spend (items.id=710,
        // decisions.id=875, spec Part 8d-8e)
        commands::provider_spend::get_provider_disclosure,
        commands::provider_spend::record_provider_consent,
        commands::model_updates::list_model_updates,
        commands::model_updates::respond_model_update,
        commands::provider_spend::set_limit,
        commands::provider_spend::list_limits,
        commands::provider_spend::get_usage_summary,
        commands::provider_spend::estimate_cost,
        // Group 26 -- Hosted-provider models, live model list and price
        // overrides (items.id=711, decisions.id=875, spec Part 8f)
        commands::provider_models::list_provider_models,
        commands::provider_models::refresh_available_models,
        commands::provider_models::set_model_selection,
        commands::provider_models::set_price_override,
        // Group 27 -- Signed provider catalog update (items.id=713,
        // decisions.id=875 point 6, spec Part 8f)
        commands::provider_catalog::get_catalog_status,
        commands::provider_catalog::check_catalog_update,
        commands::provider_catalog::apply_catalog_update,
        commands::provider_catalog::rollback_catalog,
        // Group 28 -- Hosted-provider credential acquisition, guided paste
        // (items.id=714, decisions.id=875 point 7, spec Part 8g)
        commands::provider_credentials::begin_provider_connect,
        commands::provider_credentials::open_provider_page,
        commands::provider_credentials::check_clipboard_for_key,
        commands::provider_credentials::save_provider_key,
        commands::provider_credentials::remove_provider_key,
        commands::provider_credentials::list_saved_provider_keys,
        commands::provider_credentials::end_provider_connect,
        commands::provider_credentials::start_oauth_connect,
        commands::provider_credentials::submit_oauth_code,
        commands::provider_credentials::get_oauth_connect_status,
        commands::provider_credentials::cancel_oauth_connect,
        // Group 29 -- Streamed chat reply cancellation (items.id=715,
        // decisions.id=874, 883)
        commands::chat_stream::cancel_chat_stream,
        commands::chat_stream::get_reply_stream,
        // Group 30 -- API Chat: a conversation bound to one provider and model
        // (items.id=716, decisions.id=874, 875)
        commands::api_chat::create_api_chat,
        commands::api_chat::send_api_chat_message,
        // items.id=742: the Other chats destinations, one list for the rail and
        // the Send to menu
        commands::chat_destinations::list_chat_destinations,
        // Group 31 -- Collection consent for a focus_level Focus (items.id=920,
        // decisions.id=944)
        commands::collection_consent::get_collection_consent_state,
        commands::collection_consent::submit_collection_consent_decision,
        commands::collection_consent::withdraw_collection_consent,
        commands::collection_consent::list_consent_audit_events,
        // Group 32 -- Device library of a focus_level Focus (items.id=891,
        // decisions.id=509, 520, 940, 944)
        commands::device_library::list_devices,
        commands::device_library::get_device_sheet,
        commands::device_library::preview_device_purge,
        commands::device_library::purge_device,
        commands::device_library::purge_all_devices,
        commands::device_library::rename_device,
        commands::device_library::set_device_fact,
        commands::device_library::clear_device_fact,
        // items.id=952: the device's privacy level (decisions.id=964).
        commands::device_library::set_device_visibility,
        // Group 33 -- Manual hand-off state, read only (items.id=387,
        // decisions.id=942 point 7; the panel is items.id=912)
        commands::handoff::get_handoff_state,
        // Group 34 -- Outbound review of an external step's prompt: the review a
        // run is parked on, every open one of a persona (read on mount), and the
        // refusal (items.id=884, decisions.id=943)
        commands::step_review::get_pending_step_review,
        commands::step_review::list_pending_step_reviews,
        commands::step_review::decline_step_review,
        // Group 35 in this list (Group 38 of HANDOFF_IPC_SURFACE.md, whose numbers
        // differ from these comments from Group 28 on) -- Launch questions and mode
        // profiles of a Focus: the shipped config, a chat's answers, and the typed
        // submit (items.id=897, decisions.id=942 point 8, decisions.id=948)
        commands::launch::get_focus_launch_config,
        commands::launch::get_launch_state,
        commands::launch::submit_launch_answers,
        // items.id=902 rider 2: the panels the Focus tools slot hosts for a Focus
        commands::launch::get_focus_tool_panels,
        commands::launch::get_document_settings,
        // Group 36 in this list (Group 39 of HANDOFF_IPC_SURFACE.md) -- The run plan
        // before a run starts: the plan a run would act under, its approval (a chat's
        // two homes, or a run with no chat by token), the revocation and the park
        // reason of a parked run (items.id=901, decisions.id=942 Q2 and Q3)
        commands::run_plan::get_run_plan,
        commands::run_plan::approve_run_plan,
        commands::run_plan::get_run_plan_approval,
        commands::run_plan::revoke_run_plan_approval,
        commands::run_plan::get_run_park,
        // items.id=904: the display name, privacy level and is_local of the providers a
        // plan names, for the strategy chooser's cards (read only)
        commands::plan_provider_facts::get_plan_provider_facts,
        // Group 37 in this list -- The user's disclosure policy for the catalogued
        // personal facts that may reach an external step: the four fields with their
        // choices and effective policy, and one choice per field and tier
        // (items.id=930, decisions.id=953)
        commands::fact_policy::get_fact_policies,
        commands::fact_policy::set_fact_policy,
        // Group 38 in this list -- The document privacy flag of a Writing Assistant
        // chat's document: the user's own label, stored for the chat and Focus and
        // stamped on a saved output (items.id=903, decisions.id=942 Q14 to Q16)
        commands::document_session::set_document_privacy_flag,
        // items.id=906: the Library documents the chat's document takes as sources
        commands::document_session::set_document_sources,
        commands::document_session::get_document_sources,
        // Group 39 in this list -- The one-document ceiling raise: a challenge with a
        // fixed disclosure, a minimum wait and a single-use token, then the audited
        // confirm (items.id=903, decisions.id=942 Q14 Path B, decisions.id=944)
        commands::document_raise::request_document_ceiling_raise,
        commands::document_raise::confirm_document_ceiling_raise,
        // Group 40 in this list -- What QR shared: the per-Persona read-only view over
        // disclosure_log and consent_audit_records (items.id=957, decisions.id=967)
        commands::shared_log::get_shared_log_summary,
        commands::shared_log::get_shared_log_group_items,
        commands::shared_log::clear_consent_history,
        // Group 41 in this list -- My Facts: the per-Persona Summary read commands
        // (items.id=959, decisions.id=968 and 969)
        commands::my_facts::get_facts_tree,
        commands::my_facts::get_fact_history,
        commands::my_facts::search_facts,
        commands::my_facts::list_removed,
        commands::my_facts::stop_using_fact,
        commands::my_facts::stop_using_section,
        commands::my_facts::use_again_fact,
        commands::my_facts::use_again_section,
        commands::my_facts::release_held_fact,
        // Group 43 -- Web Search: the card under a QR chat reply, the user's answer
        // to it, and nothing that takes an address (items.id=939, decisions.id=1007)
        commands::web_search::get_web_search_card,
        commands::web_search::answer_web_search,
        commands::web_search::edit_web_search,
        commands::web_search::dismiss_web_search,
        // Group 44 -- Document-type settings: the Persona's saved adjustments per
        // document type, layer 2 of a run's settings (items.id=905 series A)
        commands::document_types::get_document_type_settings,
        commands::document_types::save_document_type_adjustment,
        commands::document_types::clear_document_type_adjustment,
        commands::document_types::list_custom_document_types,
        commands::document_types::create_custom_document_type,
        commands::document_types::rename_custom_document_type,
        commands::document_types::delete_custom_document_type,
        commands::document_types::create_custom_type_from_output,
        commands::document_types::preview_document_type,
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Regenerate bindings.ts from the live command surface.
    ///
    /// This is an export, not an assertion: running the suite rewrites the
    /// file. Drift shows up as an uncommitted change to bindings.ts, which
    /// the session-boundary commit surfaces -- rather than as a silently
    /// stale contract the frontend would compile against.
    #[test]
    fn export_typescript_bindings() {
        specta_builder()
            .export(specta_typescript::Typescript::default(), BINDINGS_PATH)
            .expect("failed to export TypeScript bindings");
        // With our own typedError the exporter adds a type assertion that the
        // frontend's unused-name check refuses (items.id=1083).
        let bindings = std::fs::read_to_string(BINDINGS_PATH).unwrap();
        let kept: String = bindings
            .split_inclusive('\n')
            .filter(|line| !line.starts_with("const _assertTypedErrorFollowsContract"))
            .collect();
        std::fs::write(BINDINGS_PATH, kept).unwrap();
    }
}
