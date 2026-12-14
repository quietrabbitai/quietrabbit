// src-tauri/src/commands/notifications.rs
//
// Group 10 — Notifications [STUB].
// Commands: dismiss_notification.
//
// Optimizer not yet ported. Returns not_implemented.
// notification_available push event fires from the Optimizer layer (post-migration).

#[tauri::command]
#[specta::specta]
pub async fn dismiss_notification(
    key_registry: tauri::State<'_, crate::auth::registry::KeyRegistry>,
    _notification_id: String,
) -> Result<(), String> {
    // items.id=638: the session guard, before anything else.
    crate::auth::session::require_session(&key_registry).await?;
    Err("not_implemented".to_string())
}
