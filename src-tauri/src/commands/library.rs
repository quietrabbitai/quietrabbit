// src-tauri/src/commands/library.rs
//
// Group 7 — Library.
// Commands: list_outputs, get_output, delete_output, list_forward_links,
//   get_predecessor.
//
// list_outputs: wired to output_store::list_outputs() (items.id=91 part 1,
//   fixed 2026-07-26). Supports optional focus_id/topic_id/output_type
//   filters, joined through focus_runs.
// get_output: wired to output_store::get_output().
// Copying a document (items.id=498, decisions.id=1011) has no command here: the
//   screen reads the text with get_output and it goes through the same copy
//   review as chat (commands::consent::request_chat_copy_gate3_review).
// delete_output: wired to output_store::delete_output() (items.id=91 part 2,
//   complete 2026-07-26). The row is soft-deleted and its blob files are
//   removed -- see output_store::delete_output for the deletion sequence and
//   deep_purge's deliberately-unimplemented status.
//
// Focus profile visibility enforcement (items.id=230, fixed 2026-08-09):
//   list_outputs/get_output now enforce focus_settings.focus_profile
//   (open/organized/protected, D6-294) on top of output_store's existing
//   not-deleted/not-archived filtering (deleted_at IS NULL, and for
//   list_outputs also status != 'archived' -- outputs_007.sql, items.id=559;
//   this superseded the original status='active' filter this comment used
//   to describe) + per-scope DB isolation. An output whose owning Focus
//   is 'protected' is excluded from list_outputs and get_output returns
//   the same "not_found" error a genuinely missing id would -- existence
//   of a Protected output is not distinguishable from a nonexistent one.
//
//   NOTE: this is NOT conductor::visibility::evaluate_object_visibility()
//   (decisions.id=513) -- that's a separate, unrelated system (entity-level
//   redact_identification/hide_from_shared_surfaces flags, object type
//   registry that does not register an "output" type). An earlier version
//   of this comment conflated the two; focus_profile is an independent,
//   independently-enforced field (see the friction gate in
//   commands::persona::update_focus_settings) with no relationship to
//   evaluate_object_visibility(). See items.id=230 for the investigation.
//
//   'organized' has no confirmed Library-gating rule yet -- deliberately
//   left unenforced (falls through to visible/fetchable, same as 'open')
//   pending an actual design decision. Do not infer one here.
//
// user_id/persona_id via IPC: intentional for Release 1 (no auth layer yet).
//   key_hex is derived server-side from KeyRegistry (items.id=268) -- no
//   longer passed per-call from the frontend. See auth::registry::key_hex.

use std::collections::HashMap;

use serde::Serialize;
use specta::Type;
use tauri::State;

use crate::auth::registry::{key_hex, KeyRegistry};
use crate::persistence::focus_settings_store;
use crate::persistence::message_store;
use crate::persistence::output_store;

/// Whether the Focus owning `focus_id` is in 'protected' profile, per
/// focus_settings.focus_profile (D6-294). A missing focus_settings row
/// is treated as not-protected -- the confirmed rule only suppresses a
/// *confirmed* 'protected', it does not invent behavior for the unknown
/// case (items.id=230).
pub(crate) async fn is_protected(
    pool: &sqlx::SqlitePool,
    persona_id: &str,
    focus_id: &str,
) -> Result<bool, String> {
    Ok(
        focus_settings_store::get_focus_settings(pool, persona_id, focus_id)
            .await
            .map_err(|e| e.to_string())?
            .map(|s| s.focus_profile == "protected")
            .unwrap_or(false),
    )
}

// ---------------------------------------------------------------------------
// Response structs
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize, Type)]
pub struct OutputInfo {
    pub id: String,
    pub focus_run_id: String,
    pub output_type: String,
    /// NULL for an ingested document stored as opaque bytes -- see
    /// has_original_document. See output_store::OutputRecord's own doc
    /// comment.
    pub content: Option<String>,
    pub sensitivity: String,
    pub status: String,
    pub created_at: String,
    /// 'qr_generated' | 'external_ingested' (items.id=383).
    pub source: String,
    pub project_entity_id: Option<String>,
    pub focus_slug: Option<String>,
    pub original_filename: Option<String>,
    /// Derived from storage_path.is_some() -- whether get_ingested_document_bytes
    /// (commands/ingest.rs) can retrieve a real original file for this output.
    pub has_original_document: bool,
    /// prime | update | fork | reference | continue_draft (decisions.id=422).
    pub document_relationship: String,
    pub parent_output_id: Option<String>,
    pub superseded_by: Option<String>,
    /// The Focus the document belongs to, and the one a new version of it is
    /// imported into (items.id=1088). `focus_slug` is null on a document made
    /// here, whose Focus is its run's.
    pub home_focus_id: String,
    /// The start of the chat message this output answered, to name it by
    /// (items.id=1088). Read on each call from the Persona's messages; null for an
    /// import, a run with no chat, or a chat since deleted.
    pub request_snippet: Option<String>,
    /// Set when the document was last saved to a file (items.id=1051)
    /// (decisions.id=421/826), cleared on return. Library's "Exported:
    /// [date][time]" label (items.id=557) is sourced from this field.
    pub exported_at: Option<String>,
    /// items.id=1090: why an imported document has no searchable text
    /// (output_store::TEXT_STATE_*). Read for get_output only; null on the
    /// list commands.
    pub text_state: Option<String>,
}

/// Fills `request_snippet`. A messages file that cannot be read leaves the names
/// to the outputs' own text rather than failing the Library.
async fn with_requests(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    mut outputs: Vec<OutputInfo>,
) -> Vec<OutputInfo> {
    let run_ids: Vec<String> = outputs.iter().map(|o| o.focus_run_id.clone()).collect();
    if run_ids.is_empty() {
        return outputs;
    }
    if let Ok(found) = message_store::request_snippets(user_id, persona_id, key_hex, &run_ids).await
    {
        for output in &mut outputs {
            output.request_snippet = found.get(&output.focus_run_id).cloned();
        }
    }
    outputs
}

fn to_output_info(record: output_store::OutputRecord) -> OutputInfo {
    let home_focus_id = visibility_focus_id(&record).to_owned();
    OutputInfo {
        id: record.id,
        focus_run_id: record.focus_run_id,
        output_type: record.output_type,
        content: record.content,
        sensitivity: record.sensitivity,
        status: record.status,
        created_at: record.created_at,
        source: record.source,
        project_entity_id: record.project_entity_id,
        focus_slug: record.focus_slug,
        original_filename: record.original_filename,
        has_original_document: record.storage_path.is_some(),
        document_relationship: record.document_relationship,
        parent_output_id: record.parent_output_id,
        superseded_by: record.superseded_by,
        text_state: None,
        home_focus_id,
        request_snippet: None,
        exported_at: record.exported_at,
    }
}

/// Which Focus id to use for focus_settings.focus_profile visibility checks
/// (is_protected). For an ingested row (source='external_ingested') the
/// owning focus_run's own focus_id is the "system-ingest" pseudo-Focus
/// sentinel (create_ingest_focus_run), not the real Focus the document was
/// filed under -- record.focus_slug carries that instead. Falling through to
/// the sentinel when focus_slug is itself NULL (upload not filed under any
/// specific Focus) is intentional and safe: no focus_settings row exists for
/// "system-ingest", so is_protected resolves to "not protected" the same way
/// it already does for any other Focus with no focus_settings row
/// (items.id=230's own documented rule, see is_protected below).
///
/// pub(crate): also called from commands::ingest::get_ingested_document_bytes,
/// which needs the identical visibility check this file's own commands apply.
pub(crate) fn visibility_focus_id(record: &output_store::OutputRecord) -> &str {
    if record.source == "external_ingested" {
        record.focus_slug.as_deref().unwrap_or(&record.focus_id)
    } else {
        &record.focus_id
    }
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

/// Lists active outputs, optionally filtered by focus_id, topic_id, and/or
/// output_type. Wired to output_store::list_outputs() (items.id=91, part 1).
///
/// `source`: None defaults to 'qr_generated' -- this is decisions.id=486's
/// "excluded from default Library view" rule (items.id=383): an ingested
/// document only appears when the caller explicitly asks for
/// source=Some("external_ingested") (the future Imported view). This default
/// is applied here, not in output_store::list_outputs, which treats None as
/// "no filter" like its other parameters.
///
/// Enforces focus_settings.focus_profile visibility on top of output_store's
/// results -- outputs owned by a 'protected' Focus are excluded (items.id=230).
/// See module header.
#[tauri::command]
#[specta::specta]
#[allow(clippy::too_many_arguments)]
pub async fn list_outputs(
    persona_id: String,
    key_registry: State<'_, KeyRegistry>,
    focus_id: Option<String>,
    topic_id: Option<String>,
    output_type: Option<String>,
    source: Option<String>,
    pool: State<'_, sqlx::SqlitePool>,
) -> Result<Vec<OutputInfo>, String> {
    // items.id=638: the account comes from the session, never from the webview.
    let user_id = crate::auth::session::require_session(&key_registry)
        .await?
        .user_id()
        .to_owned();
    // items.id=638: a canonical Persona id that the session's account belongs to.
    crate::auth::session::require_persona_of(&pool, &user_id, &persona_id).await?;
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    let key_hex_str = key_registry
        .with_key(|k| key_hex(&k.data_key))
        .await
        .ok_or_else(|| "not logged in".to_owned())?;

    let source_filter = source.as_deref().or(Some("qr_generated"));

    let records = output_store::list_outputs(
        &user_id,
        &persona_id,
        &key_hex_str,
        focus_id.as_deref(),
        topic_id.as_deref(),
        output_type.as_deref(),
        source_filter,
    )
    .await
    .map_err(|e| e.to_string())?;

    // Cache focus_settings lookups per visibility-focus-id within this call
    // -- a single Library listing typically spans a handful of Focuses, not
    // one lookup per output.
    let mut protected_cache: HashMap<String, bool> = HashMap::new();
    let mut visible = Vec::with_capacity(records.len());
    for record in records {
        let vis_focus_id = visibility_focus_id(&record).to_owned();
        let protected = match protected_cache.get(&vis_focus_id) {
            Some(v) => *v,
            None => {
                let v = is_protected(&pool, &persona_id, &vis_focus_id).await?;
                protected_cache.insert(vis_focus_id.clone(), v);
                v
            }
        };
        if !protected {
            visible.push(to_output_info(record));
        }
    }

    Ok(with_requests(&user_id, &persona_id, &key_hex_str, visible).await)
}

/// Enforces focus_settings.focus_profile visibility -- an output owned by a
/// 'protected' Focus returns the same "not_found" error a genuinely missing
/// id would (items.id=230); a Protected output must not be distinguishable
/// from a nonexistent one by its error.
#[tauri::command]
#[specta::specta]
pub async fn get_output(
    output_id: String,
    persona_id: String,
    key_registry: State<'_, KeyRegistry>,
    pool: State<'_, sqlx::SqlitePool>,
) -> Result<OutputInfo, String> {
    // items.id=638: the account comes from the session, never from the webview.
    let user_id = crate::auth::session::require_session(&key_registry)
        .await?
        .user_id()
        .to_owned();
    // items.id=638: a canonical Persona id that the session's account belongs to.
    crate::auth::session::require_persona_of(&pool, &user_id, &persona_id).await?;
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    let key_hex_str = key_registry
        .with_key(|k| key_hex(&k.data_key))
        .await
        .ok_or_else(|| "not logged in".to_owned())?;

    let record = output_store::get_output(&user_id, &persona_id, &key_hex_str, &output_id)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "not_found".to_string())?;

    if is_protected(&pool, &persona_id, visibility_focus_id(&record)).await? {
        return Err("not_found".to_string());
    }

    // Asked of the stored text, so a PDF imported before there was a mark
    // says it too.
    let pdf_no_text = record.original_filename.as_deref().is_some_and(|name| {
        crate::commands::ingest::is_pdf_without_text(name, record.content.as_deref())
    });
    let mut info = to_output_info(record);
    // Only an explanation beside an empty document: a failed lookup leaves it out.
    if pdf_no_text {
        info.text_state = Some(output_store::TEXT_STATE_PDF_NO_TEXT.to_owned());
    } else if info.content.is_none() {
        info.text_state = output_store::text_state(&user_id, &persona_id, &key_hex_str, &output_id)
            .await
            .unwrap_or(None);
    }
    with_requests(&user_id, &persona_id, &key_hex_str, vec![info])
        .await
        .pop()
        .ok_or_else(|| "not_found".to_string())
}

/// Forward set of `output_id` -- every row that names it as predecessor
/// (items.id=572; fork children via `parent_output_id`, update successor via
/// `output_id`'s own `superseded_by` -- see output_store::list_forward_links
/// for why both collapse into one query). Enforces the same
/// focus_settings.focus_profile visibility as list_outputs/get_output
/// (items.id=230) -- a Protected-Focus row is dropped from the set rather
/// than surfaced.
#[tauri::command]
#[specta::specta]
pub async fn list_forward_links(
    output_id: String,
    persona_id: String,
    key_registry: State<'_, KeyRegistry>,
    pool: State<'_, sqlx::SqlitePool>,
) -> Result<Vec<OutputInfo>, String> {
    // items.id=638: the account comes from the session, never from the webview.
    let user_id = crate::auth::session::require_session(&key_registry)
        .await?
        .user_id()
        .to_owned();
    // items.id=638: a canonical Persona id that the session's account belongs to.
    crate::auth::session::require_persona_of(&pool, &user_id, &persona_id).await?;
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    let key_hex_str = key_registry
        .with_key(|k| key_hex(&k.data_key))
        .await
        .ok_or_else(|| "not logged in".to_owned())?;

    let records = output_store::list_forward_links(&user_id, &persona_id, &key_hex_str, &output_id)
        .await
        .map_err(|e| e.to_string())?;

    let mut visible = Vec::with_capacity(records.len());
    for record in records {
        if !is_protected(&pool, &persona_id, visibility_focus_id(&record)).await? {
            visible.push(to_output_info(record));
        }
    }

    Ok(with_requests(&user_id, &persona_id, &key_hex_str, visible).await)
}

/// Backward link for an `update`-type row -- the row it superseded, if any
/// (items.id=572; see output_store::find_predecessor for why this needs its
/// own reverse query rather than a direct field read like fork's
/// `parent_output_id`). `None` covers both "no predecessor" (e.g. a `prime`
/// row) and a predecessor hidden behind focus_settings.focus_profile
/// visibility (items.id=230) -- the two are not distinguishable, matching
/// get_output's existing not-found convention.
#[tauri::command]
#[specta::specta]
pub async fn get_predecessor(
    output_id: String,
    persona_id: String,
    key_registry: State<'_, KeyRegistry>,
    pool: State<'_, sqlx::SqlitePool>,
) -> Result<Option<OutputInfo>, String> {
    // items.id=638: the account comes from the session, never from the webview.
    let user_id = crate::auth::session::require_session(&key_registry)
        .await?
        .user_id()
        .to_owned();
    // items.id=638: a canonical Persona id that the session's account belongs to.
    crate::auth::session::require_persona_of(&pool, &user_id, &persona_id).await?;
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    let key_hex_str = key_registry
        .with_key(|k| key_hex(&k.data_key))
        .await
        .ok_or_else(|| "not logged in".to_owned())?;

    let record = output_store::find_predecessor(&user_id, &persona_id, &key_hex_str, &output_id)
        .await
        .map_err(|e| e.to_string())?;

    match record {
        None => Ok(None),
        Some(record) => {
            if is_protected(&pool, &persona_id, visibility_focus_id(&record)).await? {
                Ok(None)
            } else {
                let info = vec![to_output_info(record)];
                Ok(with_requests(&user_id, &persona_id, &key_hex_str, info)
                    .await
                    .pop())
            }
        }
    }
}

/// Deletes an output (items.id=91, part 2, complete 2026-07-26). Soft-delete
/// only for the row -- content is zeroed and deleted_at set; the row is never
/// hard-deleted (architecture Section 3.4). The document's encrypted blobs are
/// removed from disk (decisions.id=859, output_store::delete_output).
///
/// deep_purge: accepted for command-contract stability but NOT implemented.
/// Passing Some(true) returns Err("deep_purge_not_implemented"). See
/// output_store::delete_output's doc comment for why this is deliberately
/// out of scope for R1.
#[tauri::command]
#[specta::specta]
pub async fn delete_output(
    output_id: String,
    persona_id: String,
    key_registry: State<'_, KeyRegistry>,
    pool: tauri::State<'_, sqlx::SqlitePool>,
    deep_purge: Option<bool>,
) -> Result<(), String> {
    // items.id=638: the account comes from the session, never from the webview.
    let user_id = crate::auth::session::require_session(&key_registry)
        .await?
        .user_id()
        .to_owned();
    // items.id=638: a canonical Persona id that the session's account belongs to.
    crate::auth::session::require_persona_of(&pool, &user_id, &persona_id).await?;
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    let key_hex_str = key_registry
        .with_key(|k| key_hex(&k.data_key))
        .await
        .ok_or_else(|| "not logged in".to_owned())?;

    output_store::delete_output(&user_id, &persona_id, &key_hex_str, &output_id, deep_purge)
        .await
        .map_err(|e| e.to_string())
}

/// items.id=560: archive an output (decisions.id=421: any -> archived, left out
/// of the default Library view, reversible only by restore_output). The status it
/// had is recorded so restore can put it back. Returns whether it changed (false:
/// already archived, or deleted). Same guard shape as delete_output.
#[tauri::command]
#[specta::specta]
pub async fn archive_output(
    output_id: String,
    persona_id: String,
    key_registry: State<'_, KeyRegistry>,
    pool: tauri::State<'_, sqlx::SqlitePool>,
) -> Result<bool, String> {
    // items.id=638: the account comes from the session, never from the webview.
    let user_id = crate::auth::session::require_session(&key_registry)
        .await?
        .user_id()
        .to_owned();
    // items.id=638: a canonical Persona id that the session's account belongs to.
    crate::auth::session::require_persona_of(&pool, &user_id, &persona_id).await?;
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    let key_hex_str = key_registry
        .with_key(|k| key_hex(&k.data_key))
        .await
        .ok_or_else(|| "not logged in".to_owned())?;
    output_store::archive_output(&user_id, &persona_id, &key_hex_str, &output_id)
        .await
        .map(|c| matches!(c, output_store::ArchiveChange::Changed { .. }))
        .map_err(|e| e.to_string())
}

/// items.id=560: restore an archived output to the status it had when it was
/// archived (items.id=557's Undo and the future Archive tab). Returns the status
/// it now has, or None when it was not archived (nothing changed).
#[tauri::command]
#[specta::specta]
pub async fn restore_output(
    output_id: String,
    persona_id: String,
    key_registry: State<'_, KeyRegistry>,
    pool: tauri::State<'_, sqlx::SqlitePool>,
) -> Result<Option<String>, String> {
    // items.id=638: the account comes from the session, never from the webview.
    let user_id = crate::auth::session::require_session(&key_registry)
        .await?
        .user_id()
        .to_owned();
    // items.id=638: a canonical Persona id that the session's account belongs to.
    crate::auth::session::require_persona_of(&pool, &user_id, &persona_id).await?;
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    let key_hex_str = key_registry
        .with_key(|k| key_hex(&k.data_key))
        .await
        .ok_or_else(|| "not logged in".to_owned())?;
    match output_store::restore_output(&user_id, &persona_id, &key_hex_str, &output_id)
        .await
        .map_err(|e| e.to_string())?
    {
        output_store::ArchiveChange::Changed { status } => Ok(Some(status)),
        output_store::ArchiveChange::Unchanged => Ok(None),
    }
}

/// Wires the Library "Update active document" action (decisions.id=826,
/// items.id=557): `output_id` becomes canonical (document_relationship set
/// to 'update'), `previous_output_id` is marked superseded_by `output_id`.
/// Works regardless of either record's `source` -- an ingested document can
/// supersede a qr_generated one and vice versa (the decoupling
/// decisions.id=826 asked for).
#[tauri::command]
#[specta::specta]
pub async fn update_active_document(
    output_id: String,
    previous_output_id: String,
    persona_id: String,
    key_registry: State<'_, KeyRegistry>,
    pool: tauri::State<'_, sqlx::SqlitePool>,
) -> Result<(), String> {
    // items.id=638: the account comes from the session, never from the webview.
    let user_id = crate::auth::session::require_session(&key_registry)
        .await?
        .user_id()
        .to_owned();
    // items.id=638: a canonical Persona id that the session's account belongs to.
    crate::auth::session::require_persona_of(&pool, &user_id, &persona_id).await?;
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    let key_hex_str = key_registry
        .with_key(|k| key_hex(&k.data_key))
        .await
        .ok_or_else(|| "not logged in".to_owned())?;

    output_store::update_active_document(
        &user_id,
        &persona_id,
        &key_hex_str,
        &output_id,
        &previous_output_id,
    )
    .await
    .map_err(|e| e.to_string())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conductor::tokens::ExternalAccess;
    use crate::persistence::{output_store, persona_store};
    use crate::test_support::{mock_app_with_registry, populate_registry, ENV_MUTEX};
    use tauri::Manager;

    const USER_ID: &str = "user-lib-test";
    const PERSONA_ID: &str = "6f1c2b9e-4d3a-4c1e-9b7f-0a5e8d2c1b40";
    const MASTER_KEY: [u8; crate::auth::kdf::MASTER_KEY_LEN] =
        [0xCDu8; crate::auth::kdf::MASTER_KEY_LEN];

    fn key_hex_str() -> String {
        crate::auth::registry::key_hex_plain(&MASTER_KEY)
    }

    struct TestEnv {
        _tempdir: tempfile::TempDir,
        _lock: tokio::sync::MutexGuard<'static, ()>,
        saved_root: Option<String>,
        pool: sqlx::SqlitePool,
    }

    impl Drop for TestEnv {
        fn drop(&mut self) {
            match &self.saved_root {
                Some(v) => std::env::set_var("QR_DATA_ROOT", v),
                None => std::env::remove_var("QR_DATA_ROOT"),
            }
        }
    }

    /// Real shared.db + real encrypted outputs.db via the actual migration
    /// path, plus a persona row -- mirrors auth.rs/qr_hosted.rs's setup()
    /// pattern. Exercises the real store queries end to end, not mocks.
    async fn setup() -> TestEnv {
        let lock = ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();

        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        crate::persistence::migrations::migrate_shared_db()
            .await
            .expect("shared.db migration must succeed in test setup");
        crate::persistence::migrations::migrate_outputs_db(USER_ID, PERSONA_ID, &key_hex_str())
            .await
            .expect("outputs.db migration must succeed in test setup");

        let pool =
            sqlx::SqlitePool::connect_with(crate::providers::utils::connect_options_unencrypted(
                &crate::providers::utils::db_path_shared(),
            ))
            .await
            .expect("shared.db pool must connect");

        // user_personas.user_id REFERENCES users(id) -- create_persona's
        // FK requires a real users row first.
        crate::auth::user_store::create_user(
            &pool,
            USER_ID,
            "Lib Test User",
            "user",
            false,
            &[0u8; crate::auth::kdf::SALT_LEN],
            crate::auth::kdf::DEFAULT_ARGON2_MEMORY_KIB,
            crate::auth::kdf::DEFAULT_ARGON2_ITERATIONS,
            crate::auth::kdf::DEFAULT_ARGON2_PARALLELISM,
            &[0u8; 32],
        )
        .await
        .expect("create_user must succeed in test setup");
        persona_store::create_persona_anchor_for_test(&pool, PERSONA_ID, USER_ID)
            .await
            .expect("create_persona must succeed in test setup");

        TestEnv {
            _tempdir: tempdir,
            _lock: lock,
            saved_root,
            pool,
        }
    }

    /// Seeds a focus_settings row for `focus_id` with the given focus_profile
    /// (open/organized/protected), plus a matching focus_run and one active
    /// output. Returns the output id.
    async fn seed_output_for_focus(
        pool: &sqlx::SqlitePool,
        focus_id: &str,
        focus_profile: &str,
        content: &str,
    ) -> String {
        focus_settings_store::create_focus_settings(
            pool,
            PERSONA_ID,
            focus_id,
            "bidirectional",
            "shared",
            2,
            ExternalAccess::AnonymousRequired,
            focus_profile,
            None,
        )
        .await
        .expect("create_focus_settings must succeed in test setup");

        let focus_run_id = format!("run-{focus_id}");
        output_store::test_seed_focus_run(
            USER_ID,
            PERSONA_ID,
            &key_hex_str(),
            &focus_run_id,
            focus_id,
        )
        .await
        .expect("test_seed_focus_run must succeed in test setup");

        output_store::save_output(
            USER_ID,
            PERSONA_ID,
            &key_hex_str(),
            &focus_run_id,
            "note",
            content,
            "general",
            None,
            None,
        )
        .await
        .expect("save_output must succeed in test setup")
    }

    #[tokio::test]
    async fn list_outputs_includes_open_focus_output() {
        let _env = setup().await;
        seed_output_for_focus(&_env.pool, "focus-open", "open", "visible content").await;

        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        populate_registry(&registry, USER_ID, MASTER_KEY).await;
        let pool = app.state::<sqlx::SqlitePool>();

        let results = list_outputs(
            PERSONA_ID.to_owned(),
            registry,
            None,
            None,
            None,
            None,
            pool,
        )
        .await
        .expect("list_outputs must succeed");

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].content.as_deref(), Some("visible content"));
    }

    #[tokio::test]
    async fn list_outputs_excludes_protected_focus_output() {
        let _env = setup().await;
        seed_output_for_focus(&_env.pool, "focus-open", "open", "open content").await;
        seed_output_for_focus(
            &_env.pool,
            "focus-protected",
            "protected",
            "protected content",
        )
        .await;

        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        populate_registry(&registry, USER_ID, MASTER_KEY).await;
        let pool = app.state::<sqlx::SqlitePool>();

        let results = list_outputs(
            PERSONA_ID.to_owned(),
            registry,
            None,
            None,
            None,
            None,
            pool,
        )
        .await
        .expect("list_outputs must succeed");

        assert_eq!(results.len(), 1, "protected output must be filtered out");
        assert_eq!(results[0].content.as_deref(), Some("open content"));
    }

    #[tokio::test]
    async fn get_output_returns_open_focus_output() {
        let _env = setup().await;
        let output_id =
            seed_output_for_focus(&_env.pool, "focus-open", "open", "visible content").await;

        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        populate_registry(&registry, USER_ID, MASTER_KEY).await;
        let pool = app.state::<sqlx::SqlitePool>();

        let result = get_output(output_id, PERSONA_ID.to_owned(), registry, pool)
            .await
            .expect("get_output must succeed for an open-profile output");

        assert_eq!(result.content.as_deref(), Some("visible content"));
    }

    #[tokio::test]
    async fn get_output_blocks_protected_focus_output_as_not_found() {
        let _env = setup().await;
        let output_id = seed_output_for_focus(
            &_env.pool,
            "focus-protected",
            "protected",
            "protected content",
        )
        .await;

        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        populate_registry(&registry, USER_ID, MASTER_KEY).await;
        let pool = app.state::<sqlx::SqlitePool>();

        let result = get_output(output_id, PERSONA_ID.to_owned(), registry, pool).await;

        assert_eq!(
            result.unwrap_err(),
            "not_found",
            "a Protected output must be indistinguishable from a nonexistent one"
        );
    }

    #[tokio::test]
    async fn get_output_still_returns_not_found_for_a_genuinely_missing_id() {
        let _env = setup().await;

        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        populate_registry(&registry, USER_ID, MASTER_KEY).await;
        let pool = app.state::<sqlx::SqlitePool>();

        let result = get_output(
            "does-not-exist".to_owned(),
            PERSONA_ID.to_owned(),
            registry,
            pool,
        )
        .await;

        assert_eq!(result.unwrap_err(), "not_found");
    }

    #[tokio::test]
    async fn list_outputs_still_honors_focus_id_filter_alongside_visibility() {
        let _env = setup().await;
        seed_output_for_focus(&_env.pool, "focus-a", "open", "a content").await;
        seed_output_for_focus(&_env.pool, "focus-b", "open", "b content").await;

        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        populate_registry(&registry, USER_ID, MASTER_KEY).await;
        let pool = app.state::<sqlx::SqlitePool>();

        let results = list_outputs(
            PERSONA_ID.to_owned(),
            registry,
            Some("focus-a".to_owned()),
            None,
            None,
            None,
            pool,
        )
        .await
        .expect("list_outputs must succeed");

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].content.as_deref(), Some("a content"));
    }

    // -----------------------------------------------------------------------
    // Ingestion (items.id=383, decisions.id=486)
    // -----------------------------------------------------------------------

    /// Seeds an ingested output (source='external_ingested') filed under
    /// `focus_slug` via a lightweight ingest-only focus_run -- mirrors
    /// output_store::create_ingest_focus_run's real shape rather than a
    /// qr_generated focus_run, since that's exactly the case
    /// visibility_focus_id exists to handle correctly. Also seeds a
    /// focus_settings row for `focus_slug` (not for the pseudo-Focus) with
    /// the given focus_profile, so is_protected has something real to find.
    /// Returns the output id.
    async fn seed_ingested_output_for_focus_slug(
        pool: &sqlx::SqlitePool,
        focus_slug: &str,
        focus_profile: &str,
    ) -> String {
        focus_settings_store::create_focus_settings(
            pool,
            PERSONA_ID,
            focus_slug,
            "bidirectional",
            "shared",
            2,
            ExternalAccess::AnonymousRequired,
            focus_profile,
            None,
        )
        .await
        .expect("create_focus_settings must succeed in test setup");

        let focus_run_id =
            output_store::create_ingest_focus_run(USER_ID, PERSONA_ID, &key_hex_str())
                .await
                .expect("create_ingest_focus_run must succeed in test setup");

        output_store::save_ingested_output(
            USER_ID,
            PERSONA_ID,
            &key_hex_str(),
            &format!("ingested-{focus_slug}"),
            &focus_run_id,
            "ingested_document",
            "general",
            focus_slug,
            None,
            "/fake/storage/v1.enc",
            "doc.txt",
            Some("ingested content"),
        )
        .await
        .expect("save_ingested_output must succeed in test setup")
    }

    /// items.id=1090: View gets why an import has no text, and outputs_023
    /// marks an image imported before there was any mark.
    #[tokio::test]
    async fn view_says_why_an_import_has_no_text_and_old_images_are_marked() {
        use crate::persistence::migrations::parse_statements;
        let _env = setup().await;
        let mut conn = output_store::open_outputs_db(USER_ID, PERSONA_ID, &key_hex_str())
            .await
            .unwrap();
        let mut ids = Vec::new();
        for (slug, name, content) in [
            ("one", "scan.PNG", None),
            ("two", "read.jpg", Some("already read")),
            ("three", "note.txt", None),
        ] {
            let id = seed_ingested_output_for_focus_slug(&_env.pool, slug, "open").await;
            sqlx::query("UPDATE outputs SET original_filename = ?, content = ? WHERE id = ?")
                .bind(name)
                .bind(content)
                .bind(&id)
                .execute(&mut conn)
                .await
                .unwrap();
            ids.push(id);
        }
        for stmt in parse_statements(include_str!("../../schema/outputs_023.sql")) {
            sqlx::query(&stmt).execute(&mut conn).await.unwrap();
        }

        let app = mock_app_with_registry(_env.pool.clone());
        populate_registry(&app.state::<KeyRegistry>(), USER_ID, MASTER_KEY).await;
        let mut states = Vec::new();
        for id in &ids {
            let info = get_output(
                id.clone(),
                PERSONA_ID.to_owned(),
                app.state::<KeyRegistry>(),
                app.state::<sqlx::SqlitePool>(),
            )
            .await
            .unwrap();
            states.push(info.text_state);
        }
        let waiting = Some(output_store::TEXT_STATE_IMAGE_PENDING.to_owned());
        assert_eq!(states, [waiting, None, None]);
        let pending = output_store::pending_images(USER_ID, PERSONA_ID, &key_hex_str())
            .await
            .unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].id, ids[0]);
    }

    /// items.id=1090: a PDF imported before the mark existed says it too, from
    /// the text already stored.
    #[tokio::test]
    async fn an_earlier_pdf_with_no_text_says_so_in_view() {
        let _env = setup().await;
        let mut conn = output_store::open_outputs_db(USER_ID, PERSONA_ID, &key_hex_str())
            .await
            .unwrap();
        let app = mock_app_with_registry(_env.pool.clone());
        populate_registry(&app.state::<KeyRegistry>(), USER_ID, MASTER_KEY).await;
        let mut states = Vec::new();
        for (slug, name, content) in [
            ("one", "scan.PDF", Some("")),
            ("two", "numbered.pdf", Some("\n\n123")),
            ("three", "letter.pdf", Some("Dear you")),
            ("four", "broken.pdf", None),
            ("five", "blank.txt", Some("")),
        ] {
            let id = seed_ingested_output_for_focus_slug(&_env.pool, slug, "open").await;
            sqlx::query("UPDATE outputs SET original_filename = ?, content = ? WHERE id = ?")
                .bind(name)
                .bind(content)
                .bind(&id)
                .execute(&mut conn)
                .await
                .unwrap();
            let info = get_output(
                id,
                PERSONA_ID.to_owned(),
                app.state::<KeyRegistry>(),
                app.state::<sqlx::SqlitePool>(),
            )
            .await
            .unwrap();
            states.push(info.text_state);
        }
        let none = Some(output_store::TEXT_STATE_PDF_NO_TEXT.to_owned());
        assert_eq!(states, [none.clone(), none, None, None, None]);
    }

    /// items.id=1079: a document filed under the old Quick Ask id takes its
    /// protection from that id's settings row, and a missing row reads as not
    /// protected. The upgrade moves both.
    #[tokio::test]
    async fn a_protected_document_of_the_old_focus_stays_hidden_after_the_upgrade() {
        use crate::persistence::migrations::parse_statements;
        let _env = setup().await;
        sqlx::query("DELETE FROM focus_settings WHERE focus_id != 'research-and-buy'")
            .execute(&_env.pool)
            .await
            .unwrap();
        let output_id =
            seed_ingested_output_for_focus_slug(&_env.pool, "quick-ask", "protected").await;

        for stmt in parse_statements(include_str!("../../schema/shared_057.sql")) {
            sqlx::query(&stmt).execute(&_env.pool).await.unwrap();
        }
        let mut conn = output_store::open_outputs_db(USER_ID, PERSONA_ID, &key_hex_str())
            .await
            .unwrap();
        for stmt in parse_statements(include_str!("../../schema/outputs_022.sql")) {
            sqlx::query(&stmt).execute(&mut conn).await.unwrap();
        }

        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        populate_registry(&registry, USER_ID, MASTER_KEY).await;
        let pool = app.state::<sqlx::SqlitePool>();
        let result = get_output(output_id, PERSONA_ID.to_owned(), registry, pool).await;
        assert_eq!(result.unwrap_err(), "not_found");
    }

    #[tokio::test]
    async fn get_output_blocks_ingested_document_filed_under_a_protected_focus() {
        let _env = setup().await;
        let output_id =
            seed_ingested_output_for_focus_slug(&_env.pool, "focus-protected-slug", "protected")
                .await;

        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        populate_registry(&registry, USER_ID, MASTER_KEY).await;
        let pool = app.state::<sqlx::SqlitePool>();

        let result = get_output(output_id, PERSONA_ID.to_owned(), registry, pool).await;

        assert_eq!(
            result.unwrap_err(),
            "not_found",
            "an ingested document filed under a Protected Focus (via focus_slug) must be \
             blocked exactly like a qr_generated output would be -- the ingest-only run's \
             own pseudo-Focus id must not bypass this check"
        );
    }

    #[tokio::test]
    async fn get_output_allows_ingested_document_filed_under_an_open_focus() {
        let _env = setup().await;
        let output_id =
            seed_ingested_output_for_focus_slug(&_env.pool, "focus-open-slug", "open").await;

        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        populate_registry(&registry, USER_ID, MASTER_KEY).await;
        let pool = app.state::<sqlx::SqlitePool>();

        let result = get_output(output_id, PERSONA_ID.to_owned(), registry, pool)
            .await
            .expect("an ingested document under an open Focus must be reachable");

        assert_eq!(result.source, "external_ingested");
        assert_eq!(result.focus_slug.as_deref(), Some("focus-open-slug"));
    }

    #[tokio::test]
    async fn list_outputs_defaults_to_excluding_ingested_documents() {
        let _env = setup().await;
        seed_output_for_focus(&_env.pool, "focus-open", "open", "a qr-generated note").await;
        seed_ingested_output_for_focus_slug(&_env.pool, "focus-open-slug", "open").await;

        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        populate_registry(&registry, USER_ID, MASTER_KEY).await;
        let pool = app.state::<sqlx::SqlitePool>();

        let default_view = list_outputs(
            PERSONA_ID.to_owned(),
            registry,
            None,
            None,
            None,
            None,
            pool,
        )
        .await
        .expect("list_outputs must succeed");

        assert_eq!(
            default_view.len(),
            1,
            "source omitted must default to the Library view (qr_generated only) -- \
             decisions.id=486's 'excluded from default Library view' rule"
        );
        assert_eq!(default_view[0].source, "qr_generated");

        let app2 = mock_app_with_registry(_env.pool.clone());
        let registry2 = app2.state::<KeyRegistry>();
        populate_registry(&registry2, USER_ID, MASTER_KEY).await;
        let pool2 = app2.state::<sqlx::SqlitePool>();

        let imported_view = list_outputs(
            PERSONA_ID.to_owned(),
            registry2,
            None,
            None,
            None,
            Some("external_ingested".to_owned()),
            pool2,
        )
        .await
        .expect("list_outputs must succeed");

        assert_eq!(imported_view.len(), 1);
        assert_eq!(imported_view[0].source, "external_ingested");
    }

    /// items.id=1088: "Import new version" on a document made here, then on the
    /// imported one, through the command, with the values the Library passes.
    #[tokio::test]
    async fn a_new_version_of_a_document_made_here_is_imported_into_its_focus() {
        let env = setup().await;
        seed_output_for_focus(&env.pool, "focus-open", "open", "my draft").await;
        let app = mock_app_with_registry(env.pool.clone());
        app.manage(crate::providers::ollama_client::OllamaClient::default());
        populate_registry(&app.state::<KeyRegistry>(), USER_ID, MASTER_KEY).await;
        let list = |source: &str| {
            list_outputs(
                PERSONA_ID.to_owned(),
                app.state(),
                None,
                None,
                None,
                Some(source.to_owned()),
                app.state(),
            )
        };

        let mut previous = list("qr_generated").await.unwrap().remove(0);
        for (round, text) in ["second draft", "third draft"].into_iter().enumerate() {
            let file = env._tempdir.path().join(format!("v{round}.txt"));
            std::fs::write(&file, text).unwrap();
            let focus = previous.home_focus_id.clone();
            let stored = crate::commands::ingest::store_ingested_document(
                app.handle().clone(),
                PERSONA_ID.to_owned(),
                app.state(),
                app.state(),
                focus,
                previous.project_entity_id.clone(),
                previous.sensitivity.clone(),
                None,
                Some(file.to_string_lossy().into_owned()),
                Some(false),
            )
            .await
            .expect("the import is taken");
            let id = stored.output_id.expect("stored");
            update_active_document(
                id.clone(),
                previous.id.clone(),
                PERSONA_ID.to_owned(),
                app.state(),
                app.state(),
            )
            .await
            .expect("linked to the earlier version");
            previous = list("external_ingested")
                .await
                .unwrap()
                .into_iter()
                .find(|o| o.id == id)
                .expect("listed in the Imported view");
            assert_eq!(previous.home_focus_id, "focus-open");
            assert_eq!(previous.content.as_deref(), Some(text));
        }
    }
}
