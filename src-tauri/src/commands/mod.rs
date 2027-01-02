// src-tauri/src/commands/mod.rs
//
// IPC command surface — 39 Tauri commands across 13 functional groups.
// Push events (run_status_update, consent_request, floor_consent_request,
// notification_available) are NOT registered here — they fire from FocusRun
// via AppHandle::emit() in conductor/lifecycle.rs.
//
// Registration: quietrabbit_lib::ipc::specta_builder() (collect_commands!),
//   invoked from main.rs. Every command carries BOTH #[tauri::command] and
//   #[specta::specta]; a command missing the latter cannot be collected.
// Type contract: all command argument and return structs derive specta::Type (D6-345),
//   and are exported to TypeScript by the ipc::tests::export_typescript_bindings test.
// IPC handlers translate internal errors into frontend-safe responses.

use serde::{Deserialize, Serialize};
use specta::Type;

/// Placeholder request/response shape for commands that are declared but not
/// yet built.
///
/// Why this exists (items.id=27): five stub commands
/// (onboarding::get_onboarding_focus_suggestions,
/// onboarding::submit_onboarding_focus_selection,
/// focus_builder::get_focus_builder_session,
/// focus_builder::submit_focus_builder_step, qr_hosted::get_qr_hosted_config)
/// previously used serde_json::Value as an argument or return type.
/// serde_json::Value is self-referential (Array(Vec<Value>),
/// Object(Map<String, Value>)), and specta's TypeScript exporter recurses
/// through it without terminating -- confirmed empirically: excluding exactly
/// those five commands makes the export succeed, and a 64 MB stack does not
/// help.
///
/// These commands all return Err("not_implemented") today and have no designed
/// payload shape, so serde_json::Value was a placeholder rather than a decided
/// contract. This type says that explicitly instead. Each of the five should
/// be given its real request/response struct when its feature is designed --
/// this is deliberately not a contract to build against.
///
/// UPDATE (items.id=185, 2026-08-02): qr_hosted::get_qr_hosted_config (then
/// tier2::get_tier2_config -- module renamed by items.id=528 Phase 2) now
/// has a real return type (commands::qr_hosted::QrHostedConfig) and no
/// longer uses this placeholder -- four of the original five remain unbuilt.
///
/// UPDATE (items.id=229, 2026-08-09): auth::get_recovery_key_display also
/// stopped using this placeholder (it returns a real type) --
/// it was never one of the original five (it started using this type later,
/// in commit dddc086/items.id=205, after this doc comment was written), so
/// its removal doesn't change the "four of five" count above.
#[derive(Debug, Serialize, Deserialize, Type)]
pub struct NotImplementedPlaceholder {}

pub mod active_board;
pub mod api_chat;
pub mod auth;
pub mod chat_destinations;
#[cfg(test)]
mod chat_focus_tests;
pub mod chat_search;
pub mod chat_stream;
pub mod chats;
pub mod cloud_chat_pane;
pub mod collection_consent;
pub mod consent;
pub mod crisis_refusal;
#[cfg(test)]
mod crisis_reply_tests;
pub mod device_library;
pub mod document_export;
pub mod document_raise;
pub mod document_session;
pub mod document_types;
pub mod draft_check;
pub mod execution;
pub mod fact_policy;
pub mod focus_builder;
pub mod friction_nonce;
pub mod group;
pub mod handoff;
pub mod ingest;
pub mod key_rotation;
pub mod launch;
pub mod library;
pub mod library_model_preview;
pub mod messages;
pub mod model_install;
pub mod model_updates;
pub mod my_facts;
pub mod notifications;
pub mod onboarding;
#[cfg(test)]
mod own_model_retry_tests;
pub mod persona;
pub mod persona_files;
pub mod persona_identity;
pub mod persona_sync;
pub mod persona_view_sync;
pub mod personal;
pub mod plan_provider_facts;
pub mod privacy_model;
pub mod provider_catalog;
pub mod provider_credentials;
pub mod provider_models;
pub mod provider_spend;
pub mod qr_hosted;
pub mod run_plan;
pub mod screen_errors;
pub mod session_guard;
pub mod shared_log;
pub mod shared_log_deck;
pub mod step_review;
pub mod system;
pub mod turn_marker;
pub mod web_search;
