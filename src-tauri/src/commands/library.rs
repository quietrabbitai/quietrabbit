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
use tauri_plugin_clipboard_manager::ClipboardExt;

use crate::auth::registry::{key_hex, KeyRegistry};
use crate::conductor::privacy::output_scan::{scan_output, ScanIntensity};
use crate::conductor::privacy::types::sensitivity_severity;
use crate::persistence::disclosure_log_store::SqliteDisclosureLogger;
use crate::persistence::focus_settings_store;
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
    /// Set on the finalized->potentially-stale Export transition
    /// (decisions.id=421/826), cleared on return. Library's "Exported:
    /// [date][time]" label (items.id=557) is sourced from this field.
    pub exported_at: Option<String>,
}

fn to_output_info(record: output_store::OutputRecord) -> OutputInfo {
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

    Ok(visible)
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

    Ok(to_output_info(record))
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

    Ok(visible)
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
                Ok(Some(to_output_info(record)))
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

/// Fires the Library Export action (decisions.id=421/826, items.id=557):
/// finalized -> potentially-stale, stamps exported_at. Same shape as
/// delete_output above -- no is_protected check, matching that command's
/// existing precedent for a mutating Library command (unlike the read-path
/// get_output/list_outputs above, which do check it).
#[tauri::command]
#[specta::specta]
pub async fn export_output(
    output_id: String,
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

    output_store::export_output(&user_id, &persona_id, &key_hex_str, &output_id)
        .await
        .map_err(|e| e.to_string())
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

/// Whether the creation-time scan cached on `record` can be trusted as the
/// answer for this content: the scan completed (pg_scan_completed_at set) and
/// did not fail (items.id=809). `pg_scan_blocked` is ignored on purpose: a
/// failed Full scan is always blocked, and re-scanning is the conservative
/// direction either way.
fn cached_scan_is_usable(record: &output_store::OutputRecord) -> bool {
    record.pg_scan_completed_at.is_some() && !record.pg_scan_timed_out && !record.pg_scan_pf_error
}

/// The real clipboard gate (items.id=243), replacing the retired gate4.rs
/// stub (content_approved was always true). Runs output_scan::scan_output()
/// at Full intensity -- when Privacy Filter is available this blocks on any
/// detected PII span, not just a coarse severity tier (a deliberate
/// tightening vs the old stub, confirmed with Jason: clipboard has no
/// checkpoint after it, so the stricter per-entity block is the right
/// tradeoff here).
///
/// Kept free of AppHandle/clipboard I/O on purpose -- this is the
/// privacy-critical logic and is directly unit-testable via cargo test.
/// Returns the content to copy on success, or the user-facing blocked
/// message on failure.
async fn prepare_clipboard_copy(
    pool: &sqlx::SqlitePool,
    output_id: &str,
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
) -> Result<String, String> {
    let record = output_store::get_output(user_id, persona_id, key_hex, output_id)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "not_found".to_string())?;

    if is_protected(pool, persona_id, visibility_focus_id(&record)).await? {
        return Err("not_found".to_string());
    }

    // An ingested document with no text content (opaque binary upload --
    // see OutputRecord::content's own doc comment) has nothing to put on
    // the clipboard. Explicit error rather than silently coercing to "".
    let content = record.content.as_deref().ok_or_else(|| {
        "This document has no text content to copy -- open it to view the original file."
            .to_string()
    })?;

    // items.id=416 (decisions.id=767): outputs are immutable after creation,
    // so a scan computed once at creation can never go stale -- reuse the
    // cached creation-time result (lifecycle.rs::output()) instead of
    // re-scanning identical content on every copy. The cache is unusable
    // (cached_scan_is_usable) for a row that predates this creation-time scan,
    // or that never went through it at all (e.g. an ingested document), and
    // (items.id=809) for a row whose scan FAILED (timeout, Privacy Filter
    // error, or no usable filter in a release build): a failed scan stored a
    // block that says nothing about the content. For those, fall back to the
    // live-scan-at-copy-time behavior and backfill the result, so the next
    // copy is a cache hit -- or, if the re-scan failed again, another re-scan.
    // A block caused by real findings stays cached.
    let blocked = if cached_scan_is_usable(&record) {
        record.pg_scan_blocked
    } else {
        let execution_tier = output_store::get_focus_run_routing_tier(
            user_id,
            persona_id,
            key_hex,
            &record.focus_run_id,
        )
        .await
        .map_err(|e| e.to_string())?
        .unwrap_or(1) as u8;

        let logger = SqliteDisclosureLogger::new(user_id, persona_id, key_hex);
        let severity = sensitivity_severity(&record.sensitivity);

        let result = scan_output(
            &logger,
            &format!("clipboard-copy-{output_id}"),
            &record.focus_run_id,
            content,
            execution_tier,
            severity,
            ScanIntensity::Full,
        )
        .await
        .map_err(|e| e.to_string())?;

        output_store::backfill_scan_result(user_id, persona_id, key_hex, output_id, &result)
            .await
            .map_err(|e| e.to_string())?;

        result.blocked
    };

    if blocked {
        // Actionable, clipboard-specific -- not scan_output's generic
        // "can't be exported as-is" message, which doesn't say what the
        // user can still do. No [Get help] bracket: checked whether any
        // frontend code renders these as real links -- nothing does today,
        // so a dangling affordance would be worse than none here.
        return Err(
            "This output contains information that can't be copied to your clipboard \
             automatically. You can still view and use it here in Quiet Rabbit -- copy \
             only the parts you need by hand."
                .to_string(),
        );
    }

    Ok(content.to_string())
}

/// Thin IPC wrapper -- the actual system-clipboard write via
/// tauri-plugin-clipboard-manager. See prepare_clipboard_copy for the real
/// (tested) logic.
#[tauri::command]
#[specta::specta]
pub async fn copy_output_to_clipboard(
    app: tauri::AppHandle,
    output_id: String,
    persona_id: String,
    key_registry: State<'_, KeyRegistry>,
    pool: State<'_, sqlx::SqlitePool>,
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

    let content =
        prepare_clipboard_copy(&pool, &output_id, &user_id, &persona_id, &key_hex_str).await?;

    app.clipboard()
        .write_text(content)
        .map_err(|e| e.to_string())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conductor::privacy::output_scan::OutputScanResult;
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
    ///
    /// Also migrates personal.db (items.id=243): prepare_clipboard_copy's
    /// SqliteDisclosureLogger writes to disclosure_log, which lives in
    /// personal.db -- unlike the pre-existing list/get/delete tests, the
    /// clipboard tests actually exercise that write, so it must exist here.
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
        crate::persistence::migrations::migrate_personal_db(USER_ID, PERSONA_ID, &key_hex_str())
            .await
            .expect("personal.db migration must succeed in test setup");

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
    // prepare_clipboard_copy (items.id=243)
    //
    // This dev environment has Privacy Filter FFI disabled
    // (PRIVACY_FILTER_LIB_DIR unset -- confirmed by the `cargo build`
    // warning), so scan_output() deterministically takes the legacy
    // severity-based fallback path here: blocks Full intensity at
    // severity >= 3 (medical/financial). Same discipline output_scan.rs's
    // own tests already document -- PF_INSTANCE is a process-wide latch,
    // so exercising the legacy path directly/deterministically via
    // severity choice is the established pattern, not a new one.
    // -----------------------------------------------------------------------

    /// Like seed_output_for_focus, but lets the caller pick sensitivity
    /// instead of hardcoding "general" -- needed to exercise the blocked path.
    async fn seed_output_with_sensitivity(
        pool: &sqlx::SqlitePool,
        focus_id: &str,
        focus_profile: &str,
        content: &str,
        sensitivity: &str,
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
            sensitivity,
            None,
            None,
        )
        .await
        .expect("save_output must succeed in test setup")
    }

    #[tokio::test]
    async fn clipboard_copy_succeeds_for_low_severity_output() {
        let _env = setup().await;
        let output_id = seed_output_with_sensitivity(
            &_env.pool,
            "focus-open",
            "open",
            "shareable content",
            "general",
        )
        .await;

        let result =
            prepare_clipboard_copy(&_env.pool, &output_id, USER_ID, PERSONA_ID, &key_hex_str())
                .await;

        assert_eq!(result, Ok("shareable content".to_string()));
    }

    #[tokio::test]
    async fn clipboard_copy_blocks_financial_severity_output() {
        let _env = setup().await;
        let output_id = seed_output_with_sensitivity(
            &_env.pool,
            "focus-open",
            "open",
            "account number 123456789",
            "financial",
        )
        .await;

        let result =
            prepare_clipboard_copy(&_env.pool, &output_id, USER_ID, PERSONA_ID, &key_hex_str())
                .await;

        let err = result.expect_err("financial-severity output must be blocked");
        assert!(
            err.contains("clipboard") && err.contains("view and use it here"),
            "blocked message must be actionable, not generic: {err}"
        );
    }

    /// items.id=416 (decisions.id=767): when a creation-time scan result was
    /// already persisted (pg_scan_completed_at set), prepare_clipboard_copy
    /// must use the cached `blocked` value directly rather than re-running
    /// scan_output. Seeds a "general" (low-severity) output with a cached
    /// scan result that says `blocked: true` -- if the cache were being
    /// ignored, the legacy fallback path would recompute blocked=false for
    /// "general" severity and this test would fail, proving the cache is
    /// actually being read.
    #[tokio::test]
    async fn clipboard_copy_uses_cached_scan_result_instead_of_rescanning() {
        let _env = setup().await;
        focus_settings_store::create_focus_settings(
            &_env.pool,
            PERSONA_ID,
            "focus-open",
            "bidirectional",
            "shared",
            2,
            ExternalAccess::AnonymousRequired,
            "open",
            None,
        )
        .await
        .expect("create_focus_settings must succeed in test setup");
        let focus_run_id = "run-cached-scan";
        output_store::test_seed_focus_run(
            USER_ID,
            PERSONA_ID,
            &key_hex_str(),
            focus_run_id,
            "focus-open",
        )
        .await
        .expect("test_seed_focus_run must succeed in test setup");

        let cached_scan = OutputScanResult {
            blocked: true,
            timed_out: false,
            pf_error: false,
            findings: vec![],
            plain_language: Some("cached block".to_string()),
        };
        let output_id = output_store::save_output(
            USER_ID,
            PERSONA_ID,
            &key_hex_str(),
            focus_run_id,
            "note",
            "harmless-looking general content",
            "general",
            None,
            Some(&cached_scan),
        )
        .await
        .expect("save_output must succeed in test setup");

        let result =
            prepare_clipboard_copy(&_env.pool, &output_id, USER_ID, PERSONA_ID, &key_hex_str())
                .await;

        assert!(
            result.is_err(),
            "cached blocked=true must be honored even though live severity-based \
             scanning of \"general\" content would not have blocked it"
        );
    }

    // -- Failed creation-time scans are a cache miss (items.id=809) ----------
    //
    // Same technique as clipboard_copy_uses_cached_scan_result_instead_of_rescanning:
    // "general" content, so a LIVE legacy-fallback scan returns blocked=false
    // while a cache hit returns the seeded blocked=true. Ok(..) therefore
    // proves a live re-scan ran, Err(..) proves the cache was honored.

    /// Seeds a "general" output whose creation-time scan result is `scan`.
    async fn seed_output_with_cached_scan(
        pool: &sqlx::SqlitePool,
        scan: &OutputScanResult,
    ) -> String {
        focus_settings_store::create_focus_settings(
            pool,
            PERSONA_ID,
            "focus-open",
            "bidirectional",
            "shared",
            2,
            ExternalAccess::AnonymousRequired,
            "open",
            None,
        )
        .await
        .expect("create_focus_settings must succeed in test setup");
        output_store::test_seed_focus_run(
            USER_ID,
            PERSONA_ID,
            &key_hex_str(),
            "run-cached-scan",
            "focus-open",
        )
        .await
        .expect("test_seed_focus_run must succeed in test setup");
        output_store::save_output(
            USER_ID,
            PERSONA_ID,
            &key_hex_str(),
            "run-cached-scan",
            "note",
            "harmless-looking general content",
            "general",
            None,
            Some(scan),
        )
        .await
        .expect("save_output must succeed in test setup")
    }

    async fn get_record(output_id: &str) -> output_store::OutputRecord {
        output_store::get_output(USER_ID, PERSONA_ID, &key_hex_str(), output_id)
            .await
            .expect("get_output must succeed")
            .expect("seeded output must exist")
    }

    fn failed_scan(timed_out: bool, pf_error: bool) -> OutputScanResult {
        OutputScanResult {
            blocked: true,
            timed_out,
            pf_error,
            findings: vec![],
            plain_language: Some("scan failed".to_string()),
        }
    }

    #[tokio::test]
    async fn clipboard_copy_rescans_a_cached_timed_out_scan() {
        let _env = setup().await;
        let output_id = seed_output_with_cached_scan(&_env.pool, &failed_scan(true, false)).await;
        assert!(get_record(&output_id).await.pg_scan_timed_out);

        let result =
            prepare_clipboard_copy(&_env.pool, &output_id, USER_ID, PERSONA_ID, &key_hex_str())
                .await;

        assert_eq!(
            result,
            Ok("harmless-looking general content".to_string()),
            "a cached timed-out scan must be re-scanned live, not kept as a block"
        );
        let record = get_record(&output_id).await;
        assert!(!record.pg_scan_blocked && !record.pg_scan_timed_out && !record.pg_scan_pf_error);
    }

    #[tokio::test]
    async fn clipboard_copy_rescans_a_cached_pf_error_scan() {
        let _env = setup().await;
        let output_id = seed_output_with_cached_scan(&_env.pool, &failed_scan(false, true)).await;
        assert!(get_record(&output_id).await.pg_scan_pf_error);

        let result =
            prepare_clipboard_copy(&_env.pool, &output_id, USER_ID, PERSONA_ID, &key_hex_str())
                .await;

        assert_eq!(
            result,
            Ok("harmless-looking general content".to_string()),
            "a cached Privacy Filter error scan must be re-scanned live, not kept as a block"
        );
        let record = get_record(&output_id).await;
        assert!(!record.pg_scan_blocked && !record.pg_scan_timed_out && !record.pg_scan_pf_error);
    }

    #[tokio::test]
    async fn clipboard_copy_keeps_a_cached_real_findings_block() {
        let _env = setup().await;
        let findings_block = OutputScanResult {
            blocked: true,
            timed_out: false,
            pf_error: false,
            findings: vec![crate::conductor::privacy::output_scan::OutputScanFinding {
                start_byte: 0,
                end_byte: 4,
                label: "private_person".to_string(),
                score: 0.99,
            }],
            plain_language: Some("real findings".to_string()),
        };
        let output_id = seed_output_with_cached_scan(&_env.pool, &findings_block).await;
        let before = get_record(&output_id).await;

        let result =
            prepare_clipboard_copy(&_env.pool, &output_id, USER_ID, PERSONA_ID, &key_hex_str())
                .await;

        assert!(
            result.is_err(),
            "a block caused by real findings must stay cached (no re-scan loop)"
        );
        let after = get_record(&output_id).await;
        assert_eq!(
            after.pg_scan_completed_at, before.pg_scan_completed_at,
            "the cached row must not have been re-scanned and backfilled"
        );
        assert!(after.pg_scan_blocked && !after.pg_scan_timed_out && !after.pg_scan_pf_error);
    }

    /// The shape pf_unavailable_result returns in a release build with no
    /// filter (pinned by output_scan.rs's
    /// pf_unavailable_result_full_blocks_and_light_does_not) round-trips
    /// through save_output, and a failed re-scan stored via
    /// backfill_scan_result is failed again -- so the next copy re-scans
    /// once more rather than looping on a cache hit or sticking.
    #[tokio::test]
    async fn failed_scan_is_stored_as_failed_and_stays_a_cache_miss() {
        let _env = setup().await;
        let unavailable_shape = failed_scan(false, true);
        let output_id = seed_output_with_cached_scan(&_env.pool, &unavailable_shape).await;
        let record = get_record(&output_id).await;
        assert!(record.pg_scan_blocked && record.pg_scan_pf_error && !record.pg_scan_timed_out);
        assert!(!cached_scan_is_usable(&record));

        output_store::backfill_scan_result(
            USER_ID,
            PERSONA_ID,
            &key_hex_str(),
            &output_id,
            &failed_scan(true, false),
        )
        .await
        .expect("backfill_scan_result must succeed");
        let record = get_record(&output_id).await;
        assert!(record.pg_scan_timed_out && !record.pg_scan_pf_error);
        assert!(
            !cached_scan_is_usable(&record),
            "a failed re-scan is still a miss"
        );

        let completed = OutputScanResult {
            blocked: false,
            timed_out: false,
            pf_error: false,
            findings: vec![],
            plain_language: None,
        };
        output_store::backfill_scan_result(
            USER_ID,
            PERSONA_ID,
            &key_hex_str(),
            &output_id,
            &completed,
        )
        .await
        .expect("backfill_scan_result must succeed");
        let record = get_record(&output_id).await;
        assert!(!record.pg_scan_timed_out && !record.pg_scan_pf_error);
        assert!(
            cached_scan_is_usable(&record),
            "a completed re-scan becomes the cache"
        );
    }

    #[tokio::test]
    async fn cached_scan_is_usable_truth_table() {
        let _env = setup().await;
        let output_id = seed_output_with_cached_scan(&_env.pool, &failed_scan(false, false)).await;
        let mut record = get_record(&output_id).await;
        assert!(record.pg_scan_completed_at.is_some());

        // Completed, whatever it found: usable.
        for blocked in [false, true] {
            record.pg_scan_blocked = blocked;
            assert!(cached_scan_is_usable(&record));
        }
        // Failed in either way, blocked or not: not usable.
        for (timed_out, pf_error) in [(true, false), (false, true), (true, true)] {
            for blocked in [false, true] {
                record.pg_scan_blocked = blocked;
                record.pg_scan_timed_out = timed_out;
                record.pg_scan_pf_error = pf_error;
                assert!(!cached_scan_is_usable(&record));
            }
        }
        // Never scanned: not usable.
        record.pg_scan_timed_out = false;
        record.pg_scan_pf_error = false;
        record.pg_scan_completed_at = None;
        assert!(!cached_scan_is_usable(&record));
    }

    /// items.id=618 + 809 end to end, release builds without the Privacy
    /// Filter only (debug and test builds use the legacy fallback and cannot
    /// reach the unavailable block). The output is created through the real
    /// scan_output, so it is cached as blocked + pf_error; each copy then
    /// re-scans live (one fresh output_scan_pf_unavailable event per copy)
    /// and is blocked again, with no loop and no cache hit.
    /// Run with: QR_ALLOW_RELEASE_WITHOUT_PRIVACY_FILTER=1 cargo test --release --lib -- release_
    #[cfg(all(not(debug_assertions), not(privacy_filter_available)))]
    #[tokio::test]
    async fn release_without_pf_cached_unavailable_block_rescans_on_next_copy() {
        let _env = setup().await;
        let logger = SqliteDisclosureLogger::new(USER_ID, PERSONA_ID, &key_hex_str());
        let created = scan_output(
            &logger,
            "output-creation",
            "run-cached-scan",
            "harmless-looking general content",
            1,
            0,
            ScanIntensity::Full,
        )
        .await
        .expect("scan_output must succeed");
        assert!(created.blocked && created.pf_error);
        let output_id = seed_output_with_cached_scan(&_env.pool, &created).await;

        async fn unavailable_events() -> i64 {
            let mut conn = crate::persistence::personal_store::open_personal_db(
                USER_ID,
                PERSONA_ID,
                &key_hex_str(),
            )
            .await
            .expect("open_personal_db must succeed");
            sqlx::query_scalar(
                "SELECT COUNT(*) FROM disclosure_log WHERE extra_metadata LIKE '%output_scan_pf_unavailable%'",
            )
            .fetch_one(&mut conn)
            .await
            .expect("count must succeed")
        }
        assert_eq!(unavailable_events().await, 1);

        for copy in 1..=2 {
            let result =
                prepare_clipboard_copy(&_env.pool, &output_id, USER_ID, PERSONA_ID, &key_hex_str())
                    .await;
            assert!(
                result.is_err(),
                "copy {copy}: still no filter, still blocked"
            );
            assert_eq!(
                unavailable_events().await,
                1 + copy,
                "copy {copy} must run exactly one live re-scan"
            );
            assert!(get_record(&output_id).await.pg_scan_pf_error);
        }
    }

    #[tokio::test]
    async fn clipboard_copy_blocks_protected_focus_output_as_not_found() {
        let _env = setup().await;
        let output_id = seed_output_with_sensitivity(
            &_env.pool,
            "focus-protected",
            "protected",
            "protected content",
            "general",
        )
        .await;

        let result =
            prepare_clipboard_copy(&_env.pool, &output_id, USER_ID, PERSONA_ID, &key_hex_str())
                .await;

        assert_eq!(
            result.unwrap_err(),
            "not_found",
            "a Protected output must not be clipboard-copyable, and must be \
             indistinguishable from a nonexistent one"
        );
    }

    #[tokio::test]
    async fn clipboard_copy_still_returns_not_found_for_a_genuinely_missing_id() {
        let _env = setup().await;

        let result = prepare_clipboard_copy(
            &_env.pool,
            "does-not-exist",
            USER_ID,
            PERSONA_ID,
            &key_hex_str(),
        )
        .await;

        assert_eq!(result.unwrap_err(), "not_found");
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
}
