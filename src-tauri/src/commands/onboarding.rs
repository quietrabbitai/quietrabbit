// src-tauri/src/commands/onboarding.rs
//
// Group 3 — Onboarding.
// Commands: get_onboarding_focus_suggestions, submit_onboarding_persona_selection,
//           submit_onboarding_focus_selection.
//
// All three commands are STUBS for Release 1.
// Onboarding orchestration (persona seeding, focus suggestion logic, profile
// assignment) is not yet implemented in the Conductor layer.
// Each returns "not_implemented" until the onboarding layer is built.

#[tauri::command]
#[specta::specta]
pub async fn get_onboarding_focus_suggestions(
    key_registry: tauri::State<'_, crate::auth::registry::KeyRegistry>,
    _personas: Vec<String>,
) -> Result<crate::commands::NotImplementedPlaceholder, String> {
    // items.id=638: the session guard, before anything else.
    crate::auth::session::require_session(&key_registry).await?;
    Err("not_implemented".to_string())
}

#[tauri::command]
#[specta::specta]
pub async fn submit_onboarding_persona_selection(
    key_registry: tauri::State<'_, crate::auth::registry::KeyRegistry>,
    _personas: Vec<String>,
) -> Result<Vec<String>, String> {
    // items.id=638: the session guard, before anything else.
    crate::auth::session::require_session(&key_registry).await?;
    Err("not_implemented".to_string())
}

#[tauri::command]
#[specta::specta]
pub async fn submit_onboarding_focus_selection(
    key_registry: tauri::State<'_, crate::auth::registry::KeyRegistry>,
    _focus_selections: Vec<crate::commands::NotImplementedPlaceholder>,
) -> Result<Vec<String>, String> {
    // items.id=638: the session guard, before anything else.
    crate::auth::session::require_session(&key_registry).await?;
    Err("not_implemented".to_string())
}
