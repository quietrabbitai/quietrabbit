// src-tauri/src/commands/document_types.rs
//
// items.id=905: the document-type settings commands (Group: document types). The
// settings panel itself is not part of this item; these are what it calls.
//
// SERIES B part 2 (task 202):
//   create_custom_type_from_output  a custom type with the kind of document and the
//                                  settings a finished document was written with
//
// SERIES C (task 202, the local preview, conductor::document_preview):
//   preview_document_type          a short draft of a fixed sample with the given
//                                  settings, on this computer only; stores nothing
//
// SERIES A (saved adjustments, layer 2 of every run's settings):
//   get_document_type_settings     the shipped default, the saved adjustment and
//                                  what they resolve to
//   save_document_type_adjustment  checked against the scales; an empty patch clears
//   clear_document_type_adjustment
//
// SERIES B (custom document types, decisions.id=946 point 7):
//   list_custom_document_types     the Persona's custom types, by name
//   create_custom_document_type    from a SHIPPED type: a name, the settings, and the
//                                  context and sender fields to keep (a subset only)
//   rename_custom_document_type    custom ids only: a shipped id is not_found
//   delete_custom_document_type    custom ids only
// Runs do not read custom types yet (not built in this series).
//
// Every command takes the user and key from the unlocked session, the Persona id a
// canonical id of that user, and the work in a *_for_session body tested directly.
// A write takes the writer gate first.
//
// ERROR CODES (ERROR_CODES, each with a placeholder key documentType.error.<code> in
// the frontend's en.json; wording is Chat-BRAND's): persona_not_found, not_found
// (no such document type), invalid_settings (a step not on its scale), unreadable
// (the saved adjustment cannot be read; clearing it is the way out), name_taken,
// invalid_name, widens_base (a custom type can only leave fields out), too_many
// (the Persona keeps the most custom types it may), no_document_type (the finished
// document was not written as a kind of document), settings_changed (its chat's
// settings changed after it was written, so they are not the ones it used),
// no_local_model (no model on this computer can write the preview), preview_cancelled
// (a newer preview started),
// document_type_unavailable (any other failure; no detail). No code or log line holds
// a value from a request.

use serde::Serialize;
use specta::Type;
use tauri::State;

use crate::auth::registry::KeyRegistry;
use crate::commands::persona::session_user_and_key;
use crate::conductor::model_block::document_type::{
    registry, resolve_settings, DocumentType, SenderField, Settings, SettingsPatch,
};
use crate::persistence::custom_document_type_store::{
    create_custom_type, delete_custom_type, list_custom_types, rename_custom_type, CustomTypeError,
    NewCustomType,
};
use crate::persistence::document_type_settings_store::{
    clear_adjustment, get_adjustment, put_adjustment, DocumentTypeSettingsError,
};

/// items.id=905 with items.id=1105 (task 230): the Focus whose runs these commands
/// show, copy and preview. They take no Focus, and only this one asks for a document
/// type (pinned by test), so its pass decides the wording on this computer.
pub(crate) const DOCUMENT_TYPE_FOCUS: &str = "writing-assistant";

/// Every error string this module returns, but writing_model_needed: the preview
/// refuses in the run's own words with that shared code (task 230), so the screen
/// shows the same text (errors.writingModelNeeded).
pub const ERROR_CODES: [&str; 13] = [
    "persona_not_found",
    "not_found",
    "invalid_settings",
    "unreadable",
    "name_taken",
    "invalid_name",
    "widens_base",
    "too_many",
    "no_document_type",
    "settings_changed",
    "no_local_model",
    "preview_cancelled",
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

fn custom_error(e: CustomTypeError) -> String {
    match e {
        CustomTypeError::NotFound => "not_found".to_owned(),
        CustomTypeError::NameTaken => "name_taken".to_owned(),
        CustomTypeError::WidensBase(_) => "widens_base".to_owned(),
        CustomTypeError::TooMany => "too_many".to_owned(),
        CustomTypeError::Invalid(m) if m == "name" => "invalid_name".to_owned(),
        CustomTypeError::Invalid(_) => "invalid_settings".to_owned(),
        CustomTypeError::Unreadable(m) => {
            log::warn!("document_types: a custom document type cannot be read: {m}");
            "unreadable".to_owned()
        }
        other => unavailable("custom store", other),
    }
}

/// One custom document type as the panel shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
pub struct CustomDocumentTypeView {
    pub id: String,
    pub name: String,
    pub based_on: String,
    pub settings: Settings,
    pub context_fields: Vec<String>,
    pub sender: Vec<SenderField>,
}

impl CustomDocumentTypeView {
    fn of(t: DocumentType) -> Self {
        Self {
            id: t.id,
            name: t.name,
            based_on: t.based_on.unwrap_or_default(),
            settings: t.settings,
            context_fields: t.context_fields,
            sender: t.sender,
        }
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

#[tauri::command]
#[specta::specta]
pub async fn list_custom_document_types(
    persona_id: String,
    key_registry: State<'_, KeyRegistry>,
    pool: State<'_, sqlx::SqlitePool>,
) -> Result<Vec<CustomDocumentTypeView>, String> {
    // items.id=638: a canonical Persona id that the session's account belongs to.
    let persona_session = crate::auth::session::require_session(&key_registry).await?;
    crate::auth::session::require_persona_of(&pool, persona_session.user_id(), &persona_id).await?;
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    let (user_id, key_hex) = session_user_and_key(&key_registry).await?;
    list_custom_document_types_for_session(&pool, &user_id, &key_hex, &persona_id).await
}

#[tauri::command]
#[specta::specta]
#[allow(clippy::too_many_arguments)]
pub async fn create_custom_document_type(
    persona_id: String,
    base_id: String,
    name: String,
    settings: Settings,
    context_fields: Vec<String>,
    sender: Vec<SenderField>,
    key_registry: State<'_, KeyRegistry>,
    pool: State<'_, sqlx::SqlitePool>,
) -> Result<CustomDocumentTypeView, String> {
    // items.id=638: a canonical Persona id that the session's account belongs to.
    let persona_session = crate::auth::session::require_session(&key_registry).await?;
    crate::auth::session::require_persona_of(&pool, persona_session.user_id(), &persona_id).await?;
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    let (user_id, key_hex) = session_user_and_key(&key_registry).await?;
    let req = NewCustomType {
        base_id: &base_id,
        name: &name,
        settings,
        context_fields,
        sender,
    };
    create_custom_document_type_for_session(&pool, &user_id, &key_hex, &persona_id, &req).await
}

#[tauri::command]
#[specta::specta]
pub async fn rename_custom_document_type(
    persona_id: String,
    id: String,
    name: String,
    key_registry: State<'_, KeyRegistry>,
    pool: State<'_, sqlx::SqlitePool>,
) -> Result<CustomDocumentTypeView, String> {
    // items.id=638: a canonical Persona id that the session's account belongs to.
    let persona_session = crate::auth::session::require_session(&key_registry).await?;
    crate::auth::session::require_persona_of(&pool, persona_session.user_id(), &persona_id).await?;
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    let (user_id, key_hex) = session_user_and_key(&key_registry).await?;
    rename_custom_document_type_for_session(&pool, &user_id, &key_hex, &persona_id, &id, &name)
        .await
}

#[tauri::command]
#[specta::specta]
pub async fn delete_custom_document_type(
    persona_id: String,
    id: String,
    key_registry: State<'_, KeyRegistry>,
    pool: State<'_, sqlx::SqlitePool>,
) -> Result<(), String> {
    // items.id=638: a canonical Persona id that the session's account belongs to.
    let persona_session = crate::auth::session::require_session(&key_registry).await?;
    crate::auth::session::require_persona_of(&pool, persona_session.user_id(), &persona_id).await?;
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    let (user_id, key_hex) = session_user_and_key(&key_registry).await?;
    delete_custom_document_type_for_session(&pool, &user_id, &key_hex, &persona_id, &id).await
}

pub(crate) async fn list_custom_document_types_for_session(
    pool: &sqlx::SqlitePool,
    user_id: &str,
    key_hex: &str,
    persona_id: &str,
) -> Result<Vec<CustomDocumentTypeView>, String> {
    require_persona(pool, user_id, persona_id).await?;
    let reg = registry().map_err(|e| unavailable("registry", e))?;
    let types = list_custom_types(user_id, persona_id, key_hex, reg)
        .await
        .map_err(custom_error)?;
    Ok(types.into_iter().map(CustomDocumentTypeView::of).collect())
}

pub(crate) async fn create_custom_document_type_for_session(
    pool: &sqlx::SqlitePool,
    user_id: &str,
    key_hex: &str,
    persona_id: &str,
    req: &NewCustomType<'_>,
) -> Result<CustomDocumentTypeView, String> {
    require_persona(pool, user_id, persona_id).await?;
    let reg = registry().map_err(|e| unavailable("registry", e))?;
    create_custom_type(user_id, persona_id, key_hex, reg, req)
        .await
        .map(CustomDocumentTypeView::of)
        .map_err(custom_error)
}

pub(crate) async fn rename_custom_document_type_for_session(
    pool: &sqlx::SqlitePool,
    user_id: &str,
    key_hex: &str,
    persona_id: &str,
    id: &str,
    name: &str,
) -> Result<CustomDocumentTypeView, String> {
    require_persona(pool, user_id, persona_id).await?;
    let reg = registry().map_err(|e| unavailable("registry", e))?;
    rename_custom_type(user_id, persona_id, key_hex, reg, id, name)
        .await
        .map(CustomDocumentTypeView::of)
        .map_err(custom_error)
}

pub(crate) async fn delete_custom_document_type_for_session(
    pool: &sqlx::SqlitePool,
    user_id: &str,
    key_hex: &str,
    persona_id: &str,
    id: &str,
) -> Result<(), String> {
    require_persona(pool, user_id, persona_id).await?;
    delete_custom_type(user_id, persona_id, key_hex, id)
        .await
        .map_err(custom_error)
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
    // Task 230 F3: layer 1 as a run on this computer has it (the writing
    // profile's wording on a computer that runs its model).
    let types = crate::conductor::run_settings::types_for_focus(pool, DOCUMENT_TYPE_FOCUS)
        .await
        .map_err(|e| unavailable("wording", e))?;
    let t = types
        .document_type(document_type)
        .ok_or_else(|| "not_found".to_owned())?;
    let saved = get_adjustment(user_id, persona_id, key_hex, reg, document_type)
        .await
        .map_err(store_error)?;
    let resolved = resolve_settings(&t.settings, saved.as_ref(), None, &types.scales)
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

#[tauri::command]
#[specta::specta]
pub async fn create_custom_type_from_output(
    persona_id: String,
    output_id: String,
    name: String,
    key_registry: State<'_, KeyRegistry>,
    pool: State<'_, sqlx::SqlitePool>,
) -> Result<CustomDocumentTypeView, String> {
    // items.id=638: a canonical Persona id that the session's account belongs to.
    let persona_session = crate::auth::session::require_session(&key_registry).await?;
    crate::auth::session::require_persona_of(&pool, persona_session.user_id(), &persona_id).await?;
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    let (user_id, key_hex) = session_user_and_key(&key_registry).await?;
    create_custom_type_from_output_for_session(
        &pool,
        &user_id,
        &key_hex,
        &persona_id,
        &output_id,
        &name,
    )
    .await
}

/// items.id=905 series B part 2 (task 202): a custom type made from a finished
/// document, with the kind of document and the settings its chat's run used: the
/// output's run names its chat (focus_runs.context_key) and Focus, and that chat's
/// stored answers, the Persona's saved adjustment or custom type, and the run's own
/// change resolve as at run start. Nothing stores a run's resolution, so these are
/// the chat's settings NOW: when any of them was written after the document, the
/// request is refused (settings_changed) rather than copying other settings
/// (decision D202-3, built on recommendation; the other choice stores the
/// resolution on the output row, an outputs migration). A document from a chat
/// whose Focus has no document type question is no_document_type.
pub(crate) async fn create_custom_type_from_output_for_session(
    pool: &sqlx::SqlitePool,
    user_id: &str,
    key_hex: &str,
    persona_id: &str,
    output_id: &str,
    name: &str,
) -> Result<CustomDocumentTypeView, String> {
    use crate::conductor::launch_config::SLOT_DOCUMENT_TYPE;
    use crate::conductor::run_settings::{
        persona_layers, resolve_with_custom, selected_document_type, SavedSettingsContext,
    };
    use crate::persistence::{launch_answer_store, output_store, session_store};
    require_persona(pool, user_id, persona_id).await?;
    let reg = registry().map_err(|e| unavailable("registry", e))?;
    let output = output_store::get_output(user_id, persona_id, key_hex, output_id)
        .await
        .map_err(|e| unavailable("read the document", e))?
        .ok_or_else(|| "not_found".to_owned())?;
    let mut conn = output_store::open_outputs_db_retrying(user_id, persona_id, key_hex)
        .await
        .map_err(|e| unavailable("open outputs.db", e))?;
    let chat: Option<String> =
        sqlx::query_scalar("SELECT context_key FROM focus_runs WHERE id = ?")
            .bind(&output.focus_run_id)
            .fetch_optional(&mut conn)
            .await
            .map_err(|e| unavailable("read the run", e))?
            .flatten();
    let Some(chat) = chat.filter(|c| !c.is_empty()) else {
        return Err("no_document_type".to_owned());
    };
    let config = crate::conductor::launch_config::read_validated(pool, &output.focus_id, reg)
        .await
        .map_err(|e| unavailable("read the launch questions", e))?;
    if config
        .as_ref()
        .and_then(|c| c.question_for_slot(SLOT_DOCUMENT_TYPE))
        .is_none()
    {
        return Err("no_document_type".to_owned());
    }
    let stored = launch_answer_store::read_answers(&mut conn, &chat, &output.focus_id)
        .await
        .map_err(|e| unavailable("read the stored answers", e))?;
    // The chat's answers, as written after the document?
    for launch_name in [SLOT_DOCUMENT_TYPE, crate::conductor::bound_spec::RUN_CHANGE] {
        let row =
            session_store::get_session_variable(&mut conn, &chat, &output.focus_id, launch_name)
                .await
                .map_err(|e| unavailable("read the stored answers", e))?;
        if row.is_some_and(|v| v.updated_at > output.created_at) {
            return Err("settings_changed".to_owned());
        }
    }
    drop(conn);
    let ctx = SavedSettingsContext {
        user_id,
        persona_id,
        key_hex,
    };
    let (saved, custom) = persona_layers(&ctx, config.as_ref(), &stored)
        .await
        .map_err(|e| unavailable("saved settings", e))?;
    if saved.is_some() {
        let selected = selected_document_type(config.as_ref(), &stored).unwrap_or_default();
        let at = crate::persistence::document_type_settings_store::adjustment_updated_at(
            user_id, persona_id, key_hex, &selected,
        )
        .await
        .map_err(store_error)?;
        if at.is_some_and(|t| t > output.created_at) {
            return Err("settings_changed".to_owned());
        }
    }
    // Task 230 F2: layer 1 as the Focus's runs on this computer have it.
    let types = crate::conductor::run_settings::types_for_focus(pool, &output.focus_id)
        .await
        .map_err(|e| unavailable("wording", e))?;
    let resolved = resolve_with_custom(
        config.as_ref(),
        &stored,
        saved.as_ref(),
        types,
        custom.as_ref(),
    )
    .map_err(|e| unavailable("resolve the settings", e))?
    .resolution;
    let (Some(base_id), Some(settings)) = (resolved.document_type, resolved.settings) else {
        return Err("no_document_type".to_owned());
    };
    let base = reg
        .document_type(&base_id)
        .ok_or_else(|| "no_document_type".to_owned())?;
    let (context_fields, sender) = match resolved.custom {
        Some(c) => (c.context_fields, c.sender),
        None => (base.context_fields.clone(), base.sender.clone()),
    };
    let req = NewCustomType {
        base_id: &base_id,
        name,
        settings,
        context_fields,
        sender,
    };
    create_custom_type(user_id, persona_id, key_hex, reg, &req)
        .await
        .map(CustomDocumentTypeView::of)
        .map_err(custom_error)
}

#[tauri::command]
#[specta::specta]
pub async fn preview_document_type(
    persona_id: String,
    document_type: String,
    settings: Settings,
    key_registry: State<'_, KeyRegistry>,
    pool: State<'_, sqlx::SqlitePool>,
) -> Result<String, String> {
    // items.id=638: a canonical Persona id that the session's account belongs to.
    let persona_session = crate::auth::session::require_session(&key_registry).await?;
    crate::auth::session::require_persona_of(&pool, persona_session.user_id(), &persona_id).await?;
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    let (user_id, key_hex) = session_user_and_key(&key_registry).await?;
    let model = crate::conductor::document_preview::OllamaPreview {
        pool: pool.inner().clone(),
    };
    preview_document_type_for_session(
        &pool,
        &user_id,
        &key_hex,
        &persona_id,
        &document_type,
        &settings,
        &model,
    )
    .await
}

/// items.id=905 series C (task 202): the preview of `document_type` (shipped, or the
/// Persona's custom type) with `settings`. The custom type is read only for its
/// base and the fields it keeps; nothing else of the Persona is read, and nothing
/// is stored (conductor::document_preview). On a computer that runs the writing
/// model it is written in the profile's wording on that model, and without the
/// model it is refused with writing_model_needed, as a run is (task 230 F1).
pub(crate) async fn preview_document_type_for_session(
    pool: &sqlx::SqlitePool,
    user_id: &str,
    key_hex: &str,
    persona_id: &str,
    document_type: &str,
    settings: &Settings,
    model: &dyn crate::conductor::document_preview::PreviewModel,
) -> Result<String, String> {
    use crate::conductor::document_preview::{
        pick_local_model, render, write_preview, PreviewError, PreviewType,
    };
    use crate::conductor::writing_profile::{for_pass, registry_for, PassModel, NEEDED_CODE};
    require_persona(pool, user_id, persona_id).await?;
    // Task 230 F1 (decisions.id=1017): the preview is written as a run would write
    // it, on the writing model in its wording, and not at all without the model.
    let profile = match for_pass(pool, DOCUMENT_TYPE_FOCUS).await {
        PassModel::Today => None,
        PassModel::Profile(p) => Some(p),
        PassModel::Missing => return Err(NEEDED_CODE.to_owned()),
    };
    let reg = registry().map_err(|e| unavailable("registry", e))?;
    let types = registry_for(profile).map_err(|e| unavailable("wording", e))?;
    types
        .scales
        .check_settings(settings)
        .map_err(|_| "invalid_settings".to_owned())?;
    let custom = match reg.document_type(document_type) {
        Some(_) => None,
        None => Some(
            crate::persistence::custom_document_type_store::get_custom_type(
                user_id,
                persona_id,
                key_hex,
                reg,
                document_type,
            )
            .await
            .map_err(custom_error)?,
        ),
    };
    let t = custom
        .as_ref()
        .unwrap_or_else(|| reg.document_type(document_type).expect("shipped"));
    let base = types
        .document_type(t.based_on.as_deref().unwrap_or(&t.id))
        .ok_or_else(|| "not_found".to_owned())?;
    let step = render(&PreviewType::of(t, base), settings, profile.map(|_| types))
        .map_err(|e| unavailable("render", e))?;
    let model_id = match profile {
        Some(p) => p.model_tag.clone(),
        None => pick_local_model(pool, user_id, key_hex, &step, &base.id)
            .await
            .map_err(|_| "no_local_model".to_owned())?,
    };
    write_preview(model, &model_id, &step)
        .await
        .map_err(|e| match e {
            PreviewError::NoLocalModel => "no_local_model".to_owned(),
            PreviewError::Cancelled => "preview_cancelled".to_owned(),
            PreviewError::Failed(m) => unavailable("preview", m),
        })
}

#[cfg(test)]
#[path = "document_types_tests.rs"]
mod tests;
