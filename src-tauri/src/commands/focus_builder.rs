// src-tauri/src/commands/focus_builder.rs
//
// Group 8 — Focus Builder [STUB].
// Commands: get_focus_builder_session, submit_focus_builder_step.
//
// Focus Builder is not yet ported. Both commands return not_implemented.
// Unblocked post-migration when the Focus Builder Conductor layer is built.

#[tauri::command]
#[specta::specta]
pub async fn get_focus_builder_session(
    key_registry: tauri::State<'_, crate::auth::registry::KeyRegistry>,
    _focus_id: Option<String>,
) -> Result<crate::commands::NotImplementedPlaceholder, String> {
    // items.id=638: the session guard, before anything else.
    crate::auth::session::require_session(&key_registry).await?;
    Err("not_implemented".to_string())
}

#[tauri::command]
#[specta::specta]
pub async fn submit_focus_builder_step(
    key_registry: tauri::State<'_, crate::auth::registry::KeyRegistry>,
    _session_id: String,
    _input: crate::commands::NotImplementedPlaceholder,
) -> Result<crate::commands::NotImplementedPlaceholder, String> {
    // items.id=638: the session guard, before anything else.
    crate::auth::session::require_session(&key_registry).await?;
    Err("not_implemented".to_string())
}
