// items.id=1051 (decisions.id=1011 points 3 to 5, 1012 point 6): the user saves
// their own document as a Word file.

use std::future::Future;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::Serialize;
use specta::Type;
use tauri::{AppHandle, State};
use zeroize::Zeroizing;

use crate::auth::registry::{key_hex, KeyRegistry};
use crate::auth::session::{require_persona_of, require_session, PERSONA_NOT_FOUND};
use crate::auth::writer_gate::{self, GateError};
use crate::commands::key_rotation::{confirm_account_password, KeyRotationError};
use crate::commands::library;
use crate::conductor::privacy::high_risk;
use crate::docx_export;
use crate::persistence::{disclosure_log_store, output_store};

#[derive(Debug, Serialize, Type, PartialEq, Eq)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum DocumentExportError {
    NotLoggedIn,
    NotFound,
    Imported,
    NoText,
    PasswordRequired { kinds: Vec<String> },
    InvalidCredentials,
    AccountLocked { retry_after_secs: u32 },
    RotationInProgress,
    Busy,
    AttemptNotSaved,
    SessionEnded,
    NameTaken { name: String },
    WriteFailed,
    Internal,
}

#[derive(Debug, Serialize, Type, PartialEq, Eq)]
pub struct DocumentExported {
    /// False when the user closed the save window.
    pub saved: bool,
    /// Whether the Library shows the document as exported.
    pub marked: bool,
}

/// The session's account and the text of the document `output_id`, read under a
/// writer lease that is dropped on return.
async fn load(
    key_registry: &KeyRegistry,
    pool: &sqlx::SqlitePool,
    persona_id: &str,
    output_id: &str,
) -> Result<(String, String), DocumentExportError> {
    let session = require_session(key_registry)
        .await
        .map_err(|_| DocumentExportError::NotLoggedIn)?;
    let user_id = session.user_id().to_owned();
    drop(session);
    require_persona_of(pool, &user_id, persona_id)
        .await
        .map_err(persona_error)?;
    let _lease = writer_gate::command(key_registry)
        .await
        .map_err(gate_error)?;
    let text = read_text(key_registry, pool, &user_id, persona_id, output_id).await?;
    Ok((user_id, text))
}

/// The text of a document the user may export. The caller holds a writer lease.
async fn read_text(
    key_registry: &KeyRegistry,
    pool: &sqlx::SqlitePool,
    user_id: &str,
    persona_id: &str,
    output_id: &str,
) -> Result<String, DocumentExportError> {
    let key = store_key(key_registry).await?;
    let record = output_store::get_output(user_id, persona_id, &key, output_id)
        .await
        .map_err(internal)?
        .ok_or(DocumentExportError::NotFound)?;
    if library::is_protected(pool, persona_id, library::visibility_focus_id(&record))
        .await
        .map_err(internal)?
    {
        return Err(DocumentExportError::NotFound);
    }
    if record.source != "qr_generated" {
        return Err(DocumentExportError::Imported);
    }
    record
        .content
        .filter(|text| !text.is_empty())
        .ok_or(DocumentExportError::NoText)
}

async fn store_key(key_registry: &KeyRegistry) -> Result<Zeroizing<String>, DocumentExportError> {
    key_registry
        .with_key(|k| key_hex(&k.data_key))
        .await
        .ok_or(DocumentExportError::NotLoggedIn)
}

fn internal(e: impl std::fmt::Display) -> DocumentExportError {
    log::warn!("document export: {e}");
    DocumentExportError::Internal
}

fn persona_error(e: String) -> DocumentExportError {
    if e == PERSONA_NOT_FOUND {
        DocumentExportError::NotFound
    } else {
        DocumentExportError::Internal
    }
}

fn gate_error(e: GateError) -> DocumentExportError {
    match e {
        GateError::NotLoggedIn => DocumentExportError::NotLoggedIn,
        GateError::Rotating | GateError::DrainInProgress => DocumentExportError::RotationInProgress,
        other => internal(other),
    }
}

fn password_error(e: KeyRotationError) -> DocumentExportError {
    match e {
        KeyRotationError::NotLoggedIn => DocumentExportError::NotLoggedIn,
        KeyRotationError::InvalidCredentials => DocumentExportError::InvalidCredentials,
        KeyRotationError::AccountLocked { retry_after_secs } => {
            DocumentExportError::AccountLocked { retry_after_secs }
        }
        KeyRotationError::RotationInProgress => DocumentExportError::RotationInProgress,
        KeyRotationError::Busy => DocumentExportError::Busy,
        KeyRotationError::AttemptNotSaved => DocumentExportError::AttemptNotSaved,
        KeyRotationError::EpochChanged => DocumentExportError::SessionEnded,
        other => internal(format!("{other:?}")),
    }
}

/// The kinds of high-risk detail in `text` (items.id=972, both classes). A check
/// that does not finish stops the export: nothing has left.
async fn kinds_in(text: &str) -> Result<Vec<String>, DocumentExportError> {
    let text = text.to_owned();
    let findings = tauri::async_runtime::spawn_blocking(move || high_risk::check_document(&text))
        .await
        .map_err(internal)?;
    Ok(findings
        .kinds()
        .map(|(kind, _)| kind.id().to_owned())
        .collect())
}

async fn check_export(
    key_registry: &KeyRegistry,
    pool: &sqlx::SqlitePool,
    persona_id: &str,
    output_id: &str,
) -> Result<Vec<String>, DocumentExportError> {
    let (_, text) = load(key_registry, pool, persona_id, output_id).await?;
    kinds_in(&text).await
}

/// The whole export. `pick` is the save window: it gets the suggested name and
/// answers the chosen path, or None when the user closed it. No writer lease is
/// held while it is open.
async fn run_export<F>(
    key_registry: &KeyRegistry,
    pool: &sqlx::SqlitePool,
    persona_id: &str,
    output_id: &str,
    password: Option<Zeroizing<String>>,
    pick: impl FnOnce(String) -> F,
) -> Result<DocumentExported, DocumentExportError>
where
    F: Future<Output = Option<PathBuf>>,
{
    let (user_id, text) = load(key_registry, pool, persona_id, output_id).await?;
    let kinds = kinds_in(&text).await?;
    if !kinds.is_empty() {
        let Some(password) = password else {
            return Err(DocumentExportError::PasswordRequired { kinds });
        };
        confirm_account_password(key_registry, pool, &password)
            .await
            .map_err(password_error)?;
    }
    // The bytes are made from the text that was checked.
    let bytes = tauri::async_runtime::spawn_blocking(move || docx_export::to_docx(&text))
        .await
        .map_err(internal)?
        .map_err(internal)?;

    let suggested = format!("Document {}.docx", chrono::Local::now().format("%Y-%m-%d"));
    let Some(chosen) = pick(suggested).await else {
        return Ok(DocumentExported {
            saved: false,
            marked: false,
        });
    };
    let (path, name) = with_extension(chosen)?;

    // The window may have been open a long time.
    let same_account = require_session(key_registry)
        .await
        .is_ok_and(|s| s.user_id() == user_id);
    if !same_account {
        return Err(DocumentExportError::SessionEnded);
    }
    require_persona_of(pool, &user_id, persona_id)
        .await
        .map_err(persona_error)?;
    let _lease = writer_gate::command(key_registry)
        .await
        .map_err(gate_error)?;
    read_text(key_registry, pool, &user_id, persona_id, output_id).await?;
    let key = store_key(key_registry).await?;

    // The record comes first: what cannot be recorded does not leave.
    let export_run = disclosure_log_store::write_file_export(&user_id, persona_id, &key, &name)
        .await
        .map_err(internal)?;
    if let Err(e) = write_file(&path, &bytes) {
        log::warn!("document export: write failed: {:?}", e.kind());
        // items.id=908 (184-F2): what was never saved is not listed as saved.
        // If this row cannot be written the export stays listed: the safe side.
        if let Err(e) =
            disclosure_log_store::write_file_export_failed(&user_id, persona_id, &key, &export_run)
                .await
        {
            log::warn!("document export: the failed write is not recorded: {e}");
        }
        return Err(DocumentExportError::WriteFailed);
    }
    let marked = output_store::mark_exported(&user_id, persona_id, &key, output_id)
        .await
        .map_err(|e| log::warn!("document export: not marked: {e}"))
        .is_ok();
    Ok(DocumentExported {
        saved: true,
        marked,
    })
}

/// The path with `.docx` and its file name. The save window confirmed replacing
/// only the name it was given, so an added extension never replaces a file.
fn with_extension(chosen: PathBuf) -> Result<(PathBuf, String), DocumentExportError> {
    let has_it = chosen
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("docx"));
    let mut name = chosen
        .file_name()
        .ok_or(DocumentExportError::WriteFailed)?
        .to_string_lossy()
        .into_owned();
    if has_it {
        return Ok((chosen, name));
    }
    let mut full = chosen.clone().into_os_string();
    full.push(".docx");
    let full = PathBuf::from(full);
    name.push_str(".docx");
    if full.symlink_metadata().is_ok() {
        return Err(DocumentExportError::NameTaken { name });
    }
    Ok((full, name))
}

/// Writes beside the target and renames over it, so a failed write leaves the
/// old file as it was.
fn write_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let folder = path.parent().unwrap_or(Path::new("."));
    let part = folder.join(format!(".{}.part", uuid::Uuid::new_v4()));
    let written = std::fs::File::create_new(&part)
        .and_then(|mut file| file.write_all(bytes).and_then(|()| file.sync_all()))
        .and_then(|()| std::fs::rename(&part, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    written
}

/// The kinds of high-risk detail in the document, never a value. Empty when
/// there are none.
#[tauri::command]
#[specta::specta]
pub async fn check_document_export(
    output_id: String,
    persona_id: String,
    key_registry: State<'_, KeyRegistry>,
    pool: State<'_, sqlx::SqlitePool>,
) -> Result<Vec<String>, DocumentExportError> {
    let session = require_session(&key_registry)
        .await
        .map_err(|_| DocumentExportError::NotLoggedIn)?;
    require_persona_of(&pool, session.user_id(), &persona_id)
        .await
        .map_err(persona_error)?;
    drop(session);
    check_export(&key_registry, &pool, &persona_id, &output_id).await
}

#[tauri::command]
#[specta::specta]
pub async fn export_document(
    output_id: String,
    persona_id: String,
    password: Option<String>,
    app: AppHandle,
    key_registry: State<'_, KeyRegistry>,
    pool: State<'_, sqlx::SqlitePool>,
) -> Result<DocumentExported, DocumentExportError> {
    let password = password.map(Zeroizing::new);
    let session = require_session(&key_registry)
        .await
        .map_err(|_| DocumentExportError::NotLoggedIn)?;
    require_persona_of(&pool, session.user_id(), &persona_id)
        .await
        .map_err(persona_error)?;
    drop(session);
    run_export(
        &key_registry,
        &pool,
        &persona_id,
        &output_id,
        password,
        |suggested| save_window(app, suggested),
    )
    .await
}

/// The system's save window. Rust opens it, so no path crosses to the webview.
async fn save_window(app: AppHandle, suggested: String) -> Option<PathBuf> {
    use tauri_plugin_dialog::DialogExt;
    tauri::async_runtime::spawn_blocking(move || {
        app.dialog()
            .file()
            .add_filter("Word document", &["docx"])
            .set_file_name(suggested)
            .blocking_save_file()
            .and_then(|chosen| chosen.into_path().ok())
    })
    .await
    .ok()
    .flatten()
}

#[cfg(test)]
#[path = "document_export_tests.rs"]
mod tests;
