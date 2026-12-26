// src-tauri/src/commands/document_types.rs
//
// items.id=905: the document-type settings commands (Group: document types). The
// settings panel itself is not part of this item; these are what it calls.
//
// SERIES A (saved adjustments, layer 2 of every run's settings):
//   get_document_type_settings     the shipped default, the saved adjustment and
//                                  what they resolve to
//   save_document_type_adjustment  checked against the scales; an empty patch clears
//   clear_document_type_adjustment
//
// Every command takes the user and key from the unlocked session, the Persona id a
// canonical id of that user, and the work in a *_for_session body tested directly.
// A write takes the writer gate first.
//
// ERROR CODES (ERROR_CODES, each with a placeholder key documentType.error.<code> in
// the frontend's en.json; wording is Chat-BRAND's): persona_not_found, not_found
// (no such document type), invalid_settings (a step not on its scale), unreadable
// (the saved adjustment cannot be read; clearing it is the way out),
// document_type_unavailable (any other failure; no detail). No code or log line holds
// a value from a request.

use serde::Serialize;
use specta::Type;
use tauri::State;

use crate::auth::registry::KeyRegistry;
use crate::commands::persona::session_user_and_key;
use crate::conductor::model_block::document_type::{
    registry, resolve_settings, Settings, SettingsPatch,
};
use crate::persistence::document_type_settings_store::{
    clear_adjustment, get_adjustment, put_adjustment, DocumentTypeSettingsError,
};

/// Every error string this module returns.
pub const ERROR_CODES: [&str; 5] = [
    "persona_not_found",
    "not_found",
    "invalid_settings",
    "unreadable",
    "document_type_unavailable",
];

/// One document type's settings for one Persona.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
pub struct DocumentTypeSettingsView {
    pub document_type: String,
    /// The shipped default (layer 1).
    pub default: Settings,
    /// The Persona's saved adjustment (layer 2), if any.
    pub saved: Option<SettingsPatch>,
    /// The default with the saved adjustment applied: what a run starts from
    /// before its own change.
    pub resolved: Settings,
}

fn unavailable<E: std::fmt::Display>(what: &str, e: E) -> String {
    log::warn!("document_types: {what}: {e}");
    "document_type_unavailable".to_owned()
}

fn store_error(e: DocumentTypeSettingsError) -> String {
    match e {
        DocumentTypeSettingsError::UnknownType => "not_found".to_owned(),
        DocumentTypeSettingsError::Invalid(_) => "invalid_settings".to_owned(),
        DocumentTypeSettingsError::Unreadable(m) => {
            log::warn!("document_types: a saved adjustment cannot be read: {m}");
            "unreadable".to_owned()
        }
        other => unavailable("store", other),
    }
}

async fn require_persona(
    pool: &sqlx::SqlitePool,
    user_id: &str,
    persona_id: &str,
) -> Result<(), String> {
    use crate::auth::session::{check_persona, PersonaCheck, PERSONA_NOT_FOUND};
    check_persona(pool, user_id, persona_id)
        .await
        .map_err(|err| match err {
            PersonaCheck::NotFound => PERSONA_NOT_FOUND.to_owned(),
            PersonaCheck::Lookup(e) => unavailable("persona lookup", e),
        })
}

#[tauri::command]
#[specta::specta]
pub async fn get_document_type_settings(
    persona_id: String,
    document_type: String,
    key_registry: State<'_, KeyRegistry>,
    pool: State<'_, sqlx::SqlitePool>,
) -> Result<DocumentTypeSettingsView, String> {
    // items.id=638: a canonical Persona id that the session's account belongs to.
    let persona_session = crate::auth::session::require_session(&key_registry).await?;
    crate::auth::session::require_persona_of(&pool, persona_session.user_id(), &persona_id).await?;
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    let (user_id, key_hex) = session_user_and_key(&key_registry).await?;
    get_document_type_settings_for_session(&pool, &user_id, &key_hex, &persona_id, &document_type)
        .await
}

#[tauri::command]
#[specta::specta]
pub async fn save_document_type_adjustment(
    persona_id: String,
    document_type: String,
    patch: SettingsPatch,
    key_registry: State<'_, KeyRegistry>,
    pool: State<'_, sqlx::SqlitePool>,
) -> Result<DocumentTypeSettingsView, String> {
    // items.id=638: a canonical Persona id that the session's account belongs to.
    let persona_session = crate::auth::session::require_session(&key_registry).await?;
    crate::auth::session::require_persona_of(&pool, persona_session.user_id(), &persona_id).await?;
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    let (user_id, key_hex) = session_user_and_key(&key_registry).await?;
    save_document_type_adjustment_for_session(
        &pool,
        &user_id,
        &key_hex,
        &persona_id,
        &document_type,
        &patch,
    )
    .await
}

#[tauri::command]
#[specta::specta]
pub async fn clear_document_type_adjustment(
    persona_id: String,
    document_type: String,
    key_registry: State<'_, KeyRegistry>,
    pool: State<'_, sqlx::SqlitePool>,
) -> Result<DocumentTypeSettingsView, String> {
    // items.id=638: a canonical Persona id that the session's account belongs to.
    let persona_session = crate::auth::session::require_session(&key_registry).await?;
    crate::auth::session::require_persona_of(&pool, persona_session.user_id(), &persona_id).await?;
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    let (user_id, key_hex) = session_user_and_key(&key_registry).await?;
    clear_document_type_adjustment_for_session(
        &pool,
        &user_id,
        &key_hex,
        &persona_id,
        &document_type,
    )
    .await
}

pub(crate) async fn get_document_type_settings_for_session(
    pool: &sqlx::SqlitePool,
    user_id: &str,
    key_hex: &str,
    persona_id: &str,
    document_type: &str,
) -> Result<DocumentTypeSettingsView, String> {
    require_persona(pool, user_id, persona_id).await?;
    let reg = registry().map_err(|e| unavailable("registry", e))?;
    let t = reg
        .document_type(document_type)
        .ok_or_else(|| "not_found".to_owned())?;
    let saved = get_adjustment(user_id, persona_id, key_hex, reg, document_type)
        .await
        .map_err(store_error)?;
    let resolved = resolve_settings(&t.settings, saved.as_ref(), None, &reg.scales)
        .map_err(|e| unavailable("resolve", e))?;
    Ok(DocumentTypeSettingsView {
        document_type: t.id.clone(),
        default: t.settings.clone(),
        saved,
        resolved,
    })
}

pub(crate) async fn save_document_type_adjustment_for_session(
    pool: &sqlx::SqlitePool,
    user_id: &str,
    key_hex: &str,
    persona_id: &str,
    document_type: &str,
    patch: &SettingsPatch,
) -> Result<DocumentTypeSettingsView, String> {
    require_persona(pool, user_id, persona_id).await?;
    let reg = registry().map_err(|e| unavailable("registry", e))?;
    put_adjustment(user_id, persona_id, key_hex, reg, document_type, patch)
        .await
        .map_err(store_error)?;
    get_document_type_settings_for_session(pool, user_id, key_hex, persona_id, document_type).await
}

pub(crate) async fn clear_document_type_adjustment_for_session(
    pool: &sqlx::SqlitePool,
    user_id: &str,
    key_hex: &str,
    persona_id: &str,
    document_type: &str,
) -> Result<DocumentTypeSettingsView, String> {
    require_persona(pool, user_id, persona_id).await?;
    let reg = registry().map_err(|e| unavailable("registry", e))?;
    if reg.document_type(document_type).is_none() {
        return Err("not_found".to_owned());
    }
    clear_adjustment(user_id, persona_id, key_hex, document_type)
        .await
        .map_err(store_error)?;
    get_document_type_settings_for_session(pool, user_id, key_hex, persona_id, document_type).await
}

#[cfg(test)]
#[path = "document_types_tests.rs"]
mod tests;
