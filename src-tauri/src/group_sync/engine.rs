// src-tauri/src/group_sync/engine.rs
//
// group.db folder-sync push/pull core (items.id=287, group.db 266e --
// Working/GROUP_DB_DESIGN_20260802.md Section 2.4). Pull cadence and
// failure handling confirmed with Jason during planning:
//   - pull cadence: app-start (per-group, the moment a group's key becomes
//     resident -- see auth::group_invitations::accept_invitation) plus a
//     periodic timer while the app is open (main.rs's setup() spawn).
//   - failure handling: push/pull I/O failures are logged and recorded via
//     settings_store::record_sync_result, retried next cycle -- they never
//     turn a local group.db write into an Err. Local edits are never
//     blocked on the sync folder's reachability.
//   - settings (items.id=661): the folder path and last outcome live in the
//     unlocked user's encrypted integration_keys.db, not shared.db. Every entry
//     point takes a GroupSyncCtx (user id + DATA key) for that. The `key_hex`
//     argument next to it is a different key, the group's symmetric key, and
//     opens group.db and the .qrsync files only.
//
// SAVE HOOK: group_store.rs's create_document/update_document have no
// #[tauri::command] wrapper yet (nothing calls them outside tests except
// document_fork_store.rs's read-only get_document use) -- there is no
// existing "on save" event to attach a push to. create_and_push_document /
// update_and_push_document below ARE that hook: thin wrappers that call the
// corresponding group_store CRUD fn unmodified (reuse, not duplication of
// its permission-check logic) and push only after that write succeeds.
// Any future IPC command should call these instead of calling group_store
// directly for owned/canon writes, and gets sync for free.
//
// PUSH SCOPE: owner-only, per items.id=287's own dispatch text ("push-on-
// save for OWNED documents"). Section 2.3 also lets a write-tier grantee
// "Update canon" directly -- that edit succeeds locally (group_store
// already permits it) but is NOT pushed by this item; it stays local-only
// until the actual owner's own install next saves the document. Real gap,
// flagged rather than solved here -- matches the item's literal scope and
// Section 2.5's R1+ deferral of true multi-writer-per-document.
//
// PER-DOCUMENT SYNC FILE FORMAT: Section 2.4 requires the shared folder to
// never see plaintext -- same guarantee personal.db's SQLCipher encryption
// already provides. Each pushed document becomes its own small SQLCipher-
// encrypted SQLite file (one `synced_document` table, one row), written via
// the exact same providers::utils::connect_options_encrypted(path, key_hex)
// helper group.db/personal.db already use -- no new crypto primitive. Per-
// document (not whole-group.db-file) granularity is required: each
// member's local group.db holds copies of ALL documents in the group,
// including ones they don't own, so pushing the whole local file would
// overwrite the shared folder with stale/foreign documents and break the
// single-writer-per-document invariant Section 2.4 depends on.
//
// Path: <folder_path>/quietrabbit/groups/<group_id>/documents/<document_id>.qrsync
// "quietrabbit" namespace segment: the configured folder may be a general-
// purpose shared drive used for other things too -- avoid collisions.
//
// "NEWER" COMPARISON: documents has no version column (decisions.id=715) --
// updated_at (ISO-8601, RFC3339 via providers::utils::now()) is the only
// thing that changes on a canon edit, and sorts correctly lexicographically.

use thiserror::Error;

use crate::auth::group_signing::{self, SigningError};
use crate::group_sync::settings_store::{self, GroupSyncCtx, GroupSyncSettingsError};
use crate::group_sync::signed_files::{self, FileSignature, WireDocument, WireGrant, WireManifest};
use crate::persistence::group_member_store::{self, MemberStatus, MemberStoreError};
use crate::persistence::group_store::{self, DocumentRecord, GroupStoreError, PermissionGrant};

// ---------------------------------------------------------------------------
// Error type
// ---------------------------------------------------------------------------

#[derive(Debug, Error)]
pub enum GroupSyncError {
    #[error(transparent)]
    Sqlcipher(#[from] crate::persistence::sqlcipher_guard::SqlcipherUnavailable),
    #[error("group_store error: {0}")]
    Store(#[from] GroupStoreError),
    #[error("group_sync_settings error: {0}")]
    Settings(#[from] GroupSyncSettingsError),
    #[error("Database error: {0}")]
    Database(#[from] sqlx::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// items.id=657: a pulled sync file failed a check and was not applied.
    #[error("sync file refused: {0}")]
    Refused(&'static str),
    /// items.id=660: the file's signer is not a member this install has a key
    /// for. The file is HELD: untouched, never applied, retried on the next
    /// sweep, and no other file is affected.
    #[error("sync file held: its signer is not a member this install knows")]
    UnknownSigner,
    /// items.id=660: this group has no member identity here (a group made
    /// before signed rosters), so nothing is signed and nothing syncs.
    #[error("this group has no signed roster on this install, so it is not synced")]
    NoIdentity,
    /// The member key this install would sign with is not the pinned one.
    #[error("the signing key for this group does not match the pinned key")]
    SignerKeyChanged,
    #[error("group members error: {0}")]
    Members(#[from] MemberStoreError),
    #[error("signing error: {0}")]
    Signing(#[from] SigningError),
}

// ---------------------------------------------------------------------------
// Path helper
// ---------------------------------------------------------------------------

fn sync_documents_dir(folder_path: &str, group_id: &str) -> std::path::PathBuf {
    std::path::Path::new(folder_path)
        .join("quietrabbit")
        .join("groups")
        .join(group_id)
        .join("documents")
}

fn sync_file_path(folder_path: &str, group_id: &str, document_id: &str) -> std::path::PathBuf {
    sync_documents_dir(folder_path, group_id).join(format!("{document_id}.qrsync"))
}

// items.id=292 (decisions.id=720): document_permissions grants sync as
// their own artifact, one directory over from documents/ -- same
// `.qrsync` extension (it already generically means "a per-artifact
// SQLCipher-encrypted sync file"; the subdirectory is what differentiates
// artifact type, same convention sync_documents_dir already establishes),
// NOT folded into the document's own .qrsync file. Folding in was
// considered and rejected: grant_permission/revoke_permission don't go
// through create_and_push_document/update_and_push_document, so the
// content artifact's own push trigger doesn't naturally cover a
// permissions-only change (a grant with no content edit would never get
// pushed), and a combined artifact would need its own independent
// staleness signal since document_permissions has no updated_at the way
// documents does.

fn sync_permissions_dir(folder_path: &str, group_id: &str) -> std::path::PathBuf {
    std::path::Path::new(folder_path)
        .join("quietrabbit")
        .join("groups")
        .join(group_id)
        .join("permissions")
}

fn permission_sync_file_path(
    folder_path: &str,
    group_id: &str,
    document_id: &str,
) -> std::path::PathBuf {
    sync_permissions_dir(folder_path, group_id).join(format!("{document_id}.qrsync"))
}

// ---------------------------------------------------------------------------
// Per-document sync file I/O
// ---------------------------------------------------------------------------

/// L-17: the largest sync file a pull will open. A larger one is skipped
/// unread.
pub(crate) const MAX_SYNC_FILE_BYTES: u64 = 64 * 1024 * 1024;

/// items.id=657: how far ahead of this computer's clock a pulled document's
/// updated_at may be. Anything later is refused: once stored, a far-future
/// time would stop every real update from ever being applied.
const MAX_CLOCK_SKEW: chrono::Duration = chrono::Duration::minutes(5);

/// `<target>.tmp`, beside the target. The pull sweeps skip it (its
/// extension is not `qrsync`).
fn staging_path(path: &std::path::Path) -> std::path::PathBuf {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    std::path::PathBuf::from(tmp)
}

/// items.id=657 (NET-1, NET-6, S-3): opens a FRESH sync database at
/// `<path>.tmp` in rollback-journal mode. A stale `.tmp`, or a link left in
/// its place, is removed first (removing a link never touches its target).
pub(super) async fn open_staging_file(
    path: &std::path::Path,
    key_hex: &str,
) -> Result<(std::path::PathBuf, sqlx::SqliteConnection), GroupSyncError> {
    use sqlx::ConnectOptions;
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let tmp = staging_path(path);
    match tokio::fs::remove_file(&tmp).await {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
        _ => {}
    }
    let conn = crate::providers::utils::connect_options_encrypted(&tmp, key_hex)?
        // DELETE, not WAL: a WAL-mode file makes every reader create -wal
        // and -shm beside it in the shared folder (NET-6).
        .pragma("journal_mode", "DELETE")
        .connect()
        .await?;
    Ok((tmp, conn))
}

/// Closes the staging database, syncs it, and renames it over `path` in one
/// step, then syncs the folder. The rename replaces a link at `path` rather
/// than writing through it (S-3). On a failed `fill`, the staging file is
/// removed and `path` keeps its previous contents.
pub(super) async fn finish_staging_file(
    tmp: &std::path::Path,
    path: &std::path::Path,
    conn: sqlx::SqliteConnection,
    filled: Result<(), GroupSyncError>,
) -> Result<(), GroupSyncError> {
    use sqlx::Connection;
    let closed = conn.close().await;
    if let Err(e) = filled {
        let _ = tokio::fs::remove_file(tmp).await;
        return Err(e);
    }
    if let Err(e) = closed {
        let _ = tokio::fs::remove_file(tmp).await;
        return Err(e.into());
    }
    tokio::fs::File::open(tmp).await?.sync_all().await?;
    tokio::fs::rename(tmp, path).await?;
    #[cfg(unix)]
    if let Some(parent) = path.parent() {
        tokio::fs::File::open(parent).await?.sync_all().await?;
    }
    Ok(())
}

/// Test only: a document file as given, for tests outside this module.
#[cfg(test)]
pub(super) async fn write_sync_file_for_test(
    path: &std::path::Path,
    key_hex: &str,
    doc: &WireDocument,
    sig: &FileSignature,
) -> Result<(), GroupSyncError> {
    write_sync_file(path, key_hex, doc, sig).await
}

/// items.id=657 (L-17, S-3): opens a pulled sync file for reading. Only a
/// regular file (not a link) of at most MAX_SYNC_FILE_BYTES is opened,
/// read-only and with trusted_schema off, so nothing in the shared folder is
/// written and the file's schema can't run functions with side effects.
pub(super) async fn open_pulled_file(
    path: &std::path::Path,
    key_hex: &str,
) -> Result<sqlx::SqliteConnection, GroupSyncError> {
    use sqlx::ConnectOptions;
    let meta = tokio::fs::symlink_metadata(path).await?;
    if !meta.file_type().is_file() {
        return Err(GroupSyncError::Refused("not a regular file"));
    }
    if meta.len() > MAX_SYNC_FILE_BYTES {
        return Err(GroupSyncError::Refused("larger than a sync file may be"));
    }
    Ok(
        crate::providers::utils::connect_options_encrypted(path, key_hex)?
            .create_if_missing(false)
            .read_only(true)
            // Immutable: no locks and no -shm, so a file an older version
            // left in WAL mode is read in place without creating anything
            // beside it. Safe because every writer now renames a finished
            // file into place instead of changing it.
            .immutable(true)
            .pragma("journal_mode", "DELETE")
            .pragma("trusted_schema", "OFF")
            .connect()
            .await?,
    )
}

/// RFC 3339 to an instant, for comparing times written with any offset.
pub(super) fn parse_instant(s: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    chrono::DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|t| t.with_timezone(&chrono::Utc))
}

async fn write_sync_file(
    path: &std::path::Path,
    key_hex: &str,
    doc: &WireDocument,
    sig: &FileSignature,
) -> Result<(), GroupSyncError> {
    // items.id=657: a fresh file every time, renamed into place.
    let (tmp, mut conn) = open_staging_file(path, key_hex).await?;
    let filled = fill_sync_file(&mut conn, doc, sig).await;
    finish_staging_file(&tmp, path, conn, filled).await
}

async fn fill_sync_file(
    conn: &mut sqlx::SqliteConnection,
    doc: &WireDocument,
    sig: &FileSignature,
) -> Result<(), GroupSyncError> {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS synced_document (
            id                  TEXT PRIMARY KEY,
            version             INTEGER NOT NULL,
            title               TEXT NOT NULL,
            content             TEXT NOT NULL,
            owner_member_id     TEXT NOT NULL,
            created_at          TEXT NOT NULL,
            updated_at          TEXT NOT NULL,
            extra_metadata      TEXT NOT NULL,
            signer_member_id    TEXT NOT NULL,
            signer_epoch        INTEGER NOT NULL,
            signature           BLOB NOT NULL
        )",
    )
    .execute(&mut *conn)
    .await?;

    sqlx::query(
        "INSERT INTO synced_document
            (id, version, title, content, owner_member_id, created_at, updated_at,
             extra_metadata, signer_member_id, signer_epoch, signature)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&doc.id)
    .bind(i64::try_from(doc.version).unwrap_or(i64::MAX))
    .bind(&doc.title)
    .bind(&doc.content)
    .bind(&doc.owner_member_id)
    .bind(&doc.created_at)
    .bind(&doc.updated_at)
    .bind(&doc.extra_metadata)
    .bind(&sig.signer_member_id)
    .bind(i64::try_from(sig.signer_epoch).unwrap_or(i64::MAX))
    .bind(&sig.signature)
    .execute(&mut *conn)
    .await?;

    Ok(())
}

async fn read_sync_file(
    path: &std::path::Path,
    key_hex: &str,
) -> Result<(WireDocument, FileSignature), GroupSyncError> {
    use sqlx::Row;

    let mut conn = open_pulled_file(path, key_hex).await?;

    let row = sqlx::query(
        "SELECT id, version, title, content, owner_member_id, created_at, updated_at,
                extra_metadata, signer_member_id, signer_epoch, signature
         FROM synced_document LIMIT 1",
    )
    .fetch_one(&mut conn)
    .await?;

    let version: i64 = row.try_get("version")?;
    let epoch: i64 = row.try_get("signer_epoch")?;
    Ok((
        WireDocument {
            id: row.try_get("id")?,
            version: u64::try_from(version).map_err(|_| GroupSyncError::Refused("bad version"))?,
            title: row.try_get("title")?,
            content: row.try_get("content")?,
            owner_member_id: row.try_get("owner_member_id")?,
            created_at: row.try_get("created_at")?,
            updated_at: row.try_get("updated_at")?,
            extra_metadata: row.try_get("extra_metadata")?,
        },
        FileSignature {
            signer_member_id: row.try_get("signer_member_id")?,
            signer_epoch: u64::try_from(epoch)
                .map_err(|_| GroupSyncError::Refused("bad signer epoch"))?,
            signature: row.try_get("signature")?,
        },
    ))
}

/// Write the complete current grant manifest for one document. Whole-table
/// clear-and-refill, NOT a per-row upsert like write_sync_file's single-row
/// document upsert -- a shrinking grant list (a revoke) must also remove
/// the dropped grantee's row from the file itself, otherwise a revoke would
/// never be representable in the pushed artifact at all.
async fn write_permissions_sync_file(
    path: &std::path::Path,
    key_hex: &str,
    manifest: &WireManifest,
    sig: &FileSignature,
) -> Result<(), GroupSyncError> {
    // items.id=657: a fresh file renamed into place, its rows written in
    // one transaction, so a failure leaves the previous manifest whole.
    let (tmp, mut conn) = open_staging_file(path, key_hex).await?;
    let filled = fill_permissions_sync_file(&mut conn, manifest, sig).await;
    finish_staging_file(&tmp, path, conn, filled).await
}

async fn fill_permissions_sync_file(
    conn: &mut sqlx::SqliteConnection,
    manifest: &WireManifest,
    sig: &FileSignature,
) -> Result<(), GroupSyncError> {
    use sqlx::Connection;
    let mut tx = conn.begin().await?;

    sqlx::query(
        "CREATE TABLE IF NOT EXISTS synced_permissions (
            document_id     TEXT NOT NULL,
            member_id       TEXT NOT NULL,
            tier            TEXT NOT NULL,
            granted_at      TEXT NOT NULL,
            PRIMARY KEY (document_id, member_id)
        )",
    )
    .execute(&mut *tx)
    .await?;

    // One row of its own carries the manifest's version and signature, so an
    // all-revoked manifest (no grant rows) still says whose and which it is.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS synced_permissions_meta (
            document_id         TEXT PRIMARY KEY,
            version             INTEGER NOT NULL,
            owner_member_id     TEXT NOT NULL,
            signer_member_id    TEXT NOT NULL,
            signer_epoch        INTEGER NOT NULL,
            signature           BLOB NOT NULL
        )",
    )
    .execute(&mut *tx)
    .await?;

    sqlx::query("DELETE FROM synced_permissions")
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM synced_permissions_meta")
        .execute(&mut *tx)
        .await?;

    for g in &manifest.grants {
        sqlx::query(
            "INSERT INTO synced_permissions (document_id, member_id, tier, granted_at)
             VALUES (?, ?, ?, ?)",
        )
        .bind(&manifest.document_id)
        .bind(&g.member_id)
        .bind(&g.tier)
        .bind(&g.granted_at)
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query(
        "INSERT INTO synced_permissions_meta
            (document_id, version, owner_member_id, signer_member_id, signer_epoch, signature)
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(&manifest.document_id)
    .bind(i64::try_from(manifest.version).unwrap_or(i64::MAX))
    .bind(&manifest.owner_member_id)
    .bind(&sig.signer_member_id)
    .bind(i64::try_from(sig.signer_epoch).unwrap_or(i64::MAX))
    .bind(&sig.signature)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;
    Ok(())
}

async fn read_permissions_sync_file(
    path: &std::path::Path,
    key_hex: &str,
) -> Result<(WireManifest, FileSignature), GroupSyncError> {
    use sqlx::Row;

    let mut conn = open_pulled_file(path, key_hex).await?;

    let meta = sqlx::query(
        "SELECT document_id, version, owner_member_id, signer_member_id, signer_epoch, signature
         FROM synced_permissions_meta LIMIT 1",
    )
    .fetch_one(&mut conn)
    .await?;
    let rows = sqlx::query("SELECT member_id, tier, granted_at FROM synced_permissions")
        .fetch_all(&mut conn)
        .await?;

    let mut grants = Vec::with_capacity(rows.len());
    for r in &rows {
        grants.push(WireGrant {
            member_id: r.try_get("member_id")?,
            tier: r.try_get("tier")?,
            granted_at: r.try_get("granted_at")?,
        });
    }
    let version: i64 = meta.try_get("version")?;
    let epoch: i64 = meta.try_get("signer_epoch")?;
    Ok((
        WireManifest {
            document_id: meta.try_get("document_id")?,
            version: u64::try_from(version).map_err(|_| GroupSyncError::Refused("bad version"))?,
            owner_member_id: meta.try_get("owner_member_id")?,
            grants,
        },
        FileSignature {
            signer_member_id: meta.try_get("signer_member_id")?,
            signer_epoch: u64::try_from(epoch)
                .map_err(|_| GroupSyncError::Refused("bad signer epoch"))?,
            signature: meta.try_get("signature")?,
        },
    ))
}

/// This install's signing identity for one group (items.id=660): the member
/// id and epoch pinned for this Persona, and the key derived from the data
/// key. It refuses when the group has no member identity (a group made before
/// signed rosters) or the derived key is not the pinned one.
pub(super) struct Signer {
    pub(super) member_id: String,
    pub(super) epoch: u64,
    pub(super) key: ed25519_dalek::SigningKey,
}

fn hex_to_key(hex: &str) -> Option<[u8; 32]> {
    if hex.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(hex.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    Some(out)
}

/// items.id=1073: true when the admin closed this group (as this install's own
/// group.db has it). A group with no roster, made before items.id=659, is open.
pub(crate) async fn group_is_closed(
    persona_id: &str,
    group_id: &str,
    key_hex: &str,
) -> Result<bool, GroupSyncError> {
    let mut conn = group_store::open_group_db(persona_id, group_id, key_hex).await?;
    Ok(group_member_store::is_closed(&mut conn).await?)
}

pub(super) async fn load_signer(
    ctx: &GroupSyncCtx<'_>,
    persona_id: &str,
    group_id: &str,
    key_hex: &str,
) -> Result<Signer, GroupSyncError> {
    let mut conn = group_store::open_group_db(persona_id, group_id, key_hex).await?;
    let Some((member_id, own_persona)) = group_member_store::self_member(&mut conn).await? else {
        return Err(GroupSyncError::NoIdentity);
    };
    if own_persona != persona_id {
        return Err(GroupSyncError::NoIdentity);
    }
    // items.id=1073: every signed file goes through here, so a closed group
    // signs nothing, whatever its rows say.
    group_member_store::ensure_open(&mut conn).await?;
    let own = group_member_store::list_members(&mut conn)
        .await?
        .into_iter()
        .filter(|m| {
            m.member_id == member_id
                && m.status == MemberStatus::Active
                && m.signing_public_key.is_some()
        })
        .max_by_key(|m| m.key_epoch)
        .ok_or(GroupSyncError::NoIdentity)?;
    let dek = zeroize::Zeroizing::new(
        hex_to_key(ctx.data_key_hex)
            .ok_or(GroupSyncError::Refused("the data key is unreadable"))?,
    );
    let key = group_signing::signing_key(&dek, group_id, persona_id, ctx.user_id, own.key_epoch)?;
    if own.signing_public_key != Some(key.verifying_key().to_bytes()) {
        return Err(GroupSyncError::SignerKeyChanged);
    }
    Ok(Signer {
        member_id,
        epoch: own.key_epoch,
        key,
    })
}

// ---------------------------------------------------------------------------
// Push (save hook)
// ---------------------------------------------------------------------------

/// Create a document via group_store::create_document (unmodified -- same
/// permission behavior, same signature shape), then push it if `persona_id`
/// is the document's owner. Push failure is logged and recorded, never
/// turns this into an Err -- the local create already succeeded.
pub async fn create_and_push_document(
    ctx: &GroupSyncCtx<'_>,
    persona_id: &str,
    group_id: &str,
    key_hex: &str,
    owner_persona_id: &str,
    title: &str,
    content: &str,
) -> Result<String, GroupSyncError> {
    let document_id = group_store::create_document(
        persona_id,
        group_id,
        key_hex,
        owner_persona_id,
        title,
        content,
    )
    .await?;

    push_if_owner(ctx, persona_id, group_id, key_hex, &document_id).await;

    Ok(document_id)
}

/// Update a document via group_store::update_document (unmodified), then
/// push it if `persona_id` is the document's owner. Same failure-handling
/// contract as create_and_push_document.
pub async fn update_and_push_document(
    ctx: &GroupSyncCtx<'_>,
    persona_id: &str,
    group_id: &str,
    key_hex: &str,
    document_id: &str,
    content: &str,
) -> Result<(), GroupSyncError> {
    group_store::update_document(persona_id, group_id, key_hex, document_id, content).await?;

    push_if_owner(ctx, persona_id, group_id, key_hex, document_id).await;

    Ok(())
}

/// Re-push every document `persona_id` owns in `group_id`, using the
/// already-rotated new key (items.id=288, key rotation on member
/// departure). Called by auth::group_membership::apply_pending_rotations
/// immediately after a local rekey completes -- overwrites each owned
/// document's stale .qrsync file (still sitting in the shared folder,
/// encrypted under the old, now-evicted key) at its existing path, since
/// sync_file_path is keyed by document_id alone, not by key version.
///
/// Documents owned by OTHER personas, including a departed member's, are
/// not touched here -- push is owner-only (see this module's own header,
/// PUSH SCOPE); nobody but the original owner's own install can ever
/// re-push them. A departed member's previously-owned documents therefore
/// become permanently stale/orphaned in the shared folder after rotation --
/// a known, accepted limitation (items.id=288's own scoping), not solved by
/// this function.
pub async fn republish_owned_documents(
    ctx: &GroupSyncCtx<'_>,
    persona_id: &str,
    group_id: &str,
    key_hex: &str,
) -> Result<(), GroupSyncError> {
    let owned_ids: Vec<String> = group_store::list_documents(persona_id, group_id, key_hex)
        .await?
        .into_iter()
        .filter(|d| d.owner_persona_id == persona_id)
        .map(|d| d.id)
        .collect();

    for document_id in &owned_ids {
        push_if_owner(ctx, persona_id, group_id, key_hex, document_id).await;
        // A stale permissions .qrsync file (still encrypted under the old,
        // now-evicted key) needs the same re-publish the content file just
        // got above -- same reasoning, items.id=292 extending items.id=288.
        push_permissions(ctx, persona_id, group_id, key_hex, document_id).await;
    }

    Ok(())
}

/// items.id=1070: peers refuse a file signed with a key its member has
/// replaced, so every folder file THIS member signed at an earlier epoch is
/// written again, signed with its current key, from the local row. Called by
/// every members sweep after this member's successor statement is published,
/// and driven by what is in the folder, so a failed or interrupted write is
/// tried again on the next sweep.
///
/// The version is never raised: a peer that already applied the file sees an
/// equal version and skips it.
///   - A document this Persona owns is written when the local version is not
///     lower than the file's.
///   - A document it has handed over is written only when the local version
///     and owner are the file's own. A peer that still holds it under this
///     Persona accepts that (the owner-change `handed_over` rule in
///     `apply_one_synced_file`). A peer that never saw the document refuses it,
///     as it refuses the hand-over file itself ("a new document must be signed
///     by its owner").
///   - A manifest is written only while this Persona owns the document.
pub(super) async fn resign_replaced_epoch_files(
    ctx: &GroupSyncCtx<'_>,
    persona_id: &str,
    group_id: &str,
    key_hex: &str,
) -> Result<(), GroupSyncError> {
    let mut conn = group_store::open_group_db(persona_id, group_id, key_hex).await?;
    let Some((own_member, _)) = group_member_store::self_member(&mut conn).await? else {
        return Ok(());
    };
    // Nothing to do for a member that has never replaced a key.
    let mut replaced = false;
    for row in group_member_store::list_members(&mut conn).await? {
        if row.member_id == own_member
            && row.signing_public_key.is_some()
            && group_member_store::is_superseded(&mut conn, &own_member, row.key_epoch).await?
        {
            replaced = true;
        }
    }
    drop(conn);
    if !replaced {
        return Ok(());
    }
    let Some(settings) = settings_store::get_group_sync_settings(ctx, persona_id, group_id).await?
    else {
        return Ok(());
    };
    let signer = load_signer(ctx, persona_id, group_id, key_hex).await?;
    let stale = |sig: &FileSignature| {
        sig.signer_member_id == signer.member_id && sig.signer_epoch < signer.epoch
    };

    let documents = sync_documents_dir(&settings.folder_path, group_id);
    for path in qrsync_files(&documents).await? {
        // A file that does not open or parse is the pull sweep's to report.
        let Ok((file, sig)) = read_sync_file(&path, key_hex).await else {
            continue;
        };
        if !stale(&sig) || path != sync_file_path(&settings.folder_path, group_id, &file.id) {
            continue;
        }
        let Some(doc) =
            group_store::get_document_unchecked(persona_id, group_id, key_hex, &file.id).await?
        else {
            continue;
        };
        let Some((version, _)) =
            group_store::get_document_versions(persona_id, group_id, key_hex, &file.id).await?
        else {
            continue;
        };
        if doc.owner_persona_id == persona_id {
            if version >= file.version {
                push_if_owner(ctx, persona_id, group_id, key_hex, &file.id).await;
            }
            continue;
        }
        let mut conn = group_store::open_group_db(persona_id, group_id, key_hex).await?;
        let owner = group_member_store::wire_id(&mut conn, &doc.owner_persona_id).await?;
        drop(conn);
        if version == file.version && owner.as_deref() == Some(file.owner_member_id.as_str()) {
            push_changed_owner(ctx, persona_id, group_id, key_hex, &file.id).await;
        }
    }

    let permissions = sync_permissions_dir(&settings.folder_path, group_id);
    for path in qrsync_files(&permissions).await? {
        let Ok((manifest, sig)) = read_permissions_sync_file(&path, key_hex).await else {
            continue;
        };
        let id = &manifest.document_id;
        if !stale(&sig) || path != permission_sync_file_path(&settings.folder_path, group_id, id) {
            continue;
        }
        let Some(doc) =
            group_store::get_document_unchecked(persona_id, group_id, key_hex, id).await?
        else {
            continue;
        };
        let version = group_store::get_document_versions(persona_id, group_id, key_hex, id)
            .await?
            .map_or(0, |(_, permissions_version)| permissions_version);
        if doc.owner_persona_id == persona_id && version >= manifest.version {
            push_permissions(ctx, persona_id, group_id, key_hex, id).await;
        }
    }
    Ok(())
}

/// The `.qrsync` files in `dir`. A folder nobody has written yet has none.
async fn qrsync_files(dir: &std::path::Path) -> Result<Vec<std::path::PathBuf>, GroupSyncError> {
    let mut entries = match tokio::fs::read_dir(dir).await {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut out = Vec::new();
    while let Some(entry) = entries.next_entry().await? {
        let path = entry.path();
        if path.extension().and_then(std::ffi::OsStr::to_str) == Some("qrsync") {
            out.push(path);
        }
    }
    Ok(out)
}

async fn push_if_owner(
    ctx: &GroupSyncCtx<'_>,
    persona_id: &str,
    group_id: &str,
    key_hex: &str,
    document_id: &str,
) {
    let doc = match group_store::get_document(persona_id, group_id, key_hex, document_id).await {
        Ok(d) => d,
        Err(e) => {
            log::warn!(
                "group_sync: could not re-fetch document {document_id} after write \
                 (persona={persona_id} group={group_id}), skipping push: {e}"
            );
            return;
        }
    };

    // Owner-only push (see this module's own header, PUSH SCOPE).
    if doc.owner_persona_id != persona_id {
        return;
    }

    let result = push_document_inner(ctx, persona_id, group_id, key_hex, &doc).await;
    let record_result = result
        .as_ref()
        .map(|_| ())
        .map_err(std::string::ToString::to_string);
    if let Err(e) = &record_result {
        log::warn!(
            "group_sync: push failed for persona={persona_id} group={group_id} \
             document={document_id}: {e}"
        );
    }
    if let Err(e) = settings_store::record_sync_result(
        ctx,
        persona_id,
        group_id,
        record_result.as_ref().map(|_| ()).map_err(|s| s.as_str()),
    )
    .await
    {
        log::warn!("group_sync: could not record push result: {e}");
    }
}

async fn push_document_inner(
    ctx: &GroupSyncCtx<'_>,
    persona_id: &str,
    group_id: &str,
    key_hex: &str,
    doc: &DocumentRecord,
) -> Result<(), GroupSyncError> {
    let Some(settings) = settings_store::get_group_sync_settings(ctx, persona_id, group_id).await?
    else {
        // Sync not configured for this group on this install yet -- silent
        // no-op, not an error (design doc: "configurable folder-location
        // setting", not a mandatory one).
        return Ok(());
    };

    // items.id=660: the file is signed by this Persona's member key, names its
    // owner by member id (never a Persona id), and carries the document's
    // version.
    let signer = load_signer(ctx, persona_id, group_id, key_hex).await?;
    let mut conn = group_store::open_group_db(persona_id, group_id, key_hex).await?;
    let owner_member_id = group_member_store::wire_id(&mut conn, &doc.owner_persona_id)
        .await?
        .ok_or(GroupSyncError::Refused("the owner has no member id"))?;
    drop(conn);
    let (version, _) = group_store::get_document_versions(persona_id, group_id, key_hex, &doc.id)
        .await?
        .ok_or(GroupSyncError::Refused("the document is not here"))?;
    if version == 0 {
        return Err(GroupSyncError::Refused("the document has no version"));
    }
    let wire = WireDocument {
        id: doc.id.clone(),
        version,
        title: doc.title.clone(),
        content: doc.content.clone(),
        owner_member_id,
        created_at: doc.created_at.clone(),
        updated_at: doc.updated_at.clone(),
        extra_metadata: doc.extra_metadata.clone(),
    };
    let sig = FileSignature {
        signer_member_id: signer.member_id.clone(),
        signer_epoch: signer.epoch,
        signature: signed_files::sign(&signer.key, &signed_files::document_bytes(group_id, &wire)),
    };

    let path = sync_file_path(&settings.folder_path, group_id, &doc.id);
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }

    write_sync_file(&path, key_hex, &wire, &sig).await
}

/// Hand a document this Persona owns to another member (items.id=660 U4).
/// `new_owner_member_id` must be an Active member of the group as this install
/// has the roster. The document becomes the next version, owned by the new
/// member, and the file is pushed signed by THIS Persona, the owner handing it
/// over: that signature is what lets every other install accept the change.
/// Refused up front when this group has no signing identity.
pub async fn transfer_and_push_owner(
    ctx: &GroupSyncCtx<'_>,
    persona_id: &str,
    group_id: &str,
    key_hex: &str,
    document_id: &str,
    new_owner_member_id: &str,
) -> Result<(), GroupSyncError> {
    let signer = load_signer(ctx, persona_id, group_id, key_hex).await?;
    {
        let mut conn = group_store::open_group_db(persona_id, group_id, key_hex).await?;
        if new_owner_member_id == signer.member_id
            || !group_member_store::is_active(&mut conn, new_owner_member_id).await?
        {
            return Err(GroupSyncError::Refused(
                "the new owner must be another active member",
            ));
        }
    }
    group_store::transfer_document_owner(
        persona_id,
        group_id,
        key_hex,
        document_id,
        new_owner_member_id,
    )
    .await?;
    push_changed_owner(ctx, persona_id, group_id, key_hex, document_id).await;
    Ok(())
}

/// The group's admin takes a document whose owner has been removed
/// (items.id=660 U4). Only while the previous owner's row is Removed here, and
/// only the pinned admin. The file is pushed signed by the admin, and other
/// installs accept it on the same two conditions.
pub async fn claim_document_as_admin(
    ctx: &GroupSyncCtx<'_>,
    persona_id: &str,
    group_id: &str,
    key_hex: &str,
    document_id: &str,
) -> Result<(), GroupSyncError> {
    let _signer = load_signer(ctx, persona_id, group_id, key_hex).await?;
    {
        let mut conn = group_store::open_group_db(persona_id, group_id, key_hex).await?;
        if !group_member_store::is_admin_self(&mut conn).await? {
            return Err(GroupSyncError::Refused("only the group's admin may claim"));
        }
        let doc = group_store::get_document_unchecked(persona_id, group_id, key_hex, document_id)
            .await?
            .ok_or(GroupSyncError::Refused("the document is not here"))?;
        let owner = group_member_store::wire_id(&mut conn, &doc.owner_persona_id)
            .await?
            .ok_or(GroupSyncError::Refused("the owner has no member id"))?;
        if !group_member_store::is_removed(&mut conn, &owner).await? {
            return Err(GroupSyncError::Refused(
                "the document's owner has not been removed",
            ));
        }
    }
    group_store::claim_document_owner(persona_id, group_id, key_hex, document_id).await?;
    push_changed_owner(ctx, persona_id, group_id, key_hex, document_id).await;
    Ok(())
}

/// Push a document whose owner just changed. Not push_if_owner: after a
/// transfer this Persona is no longer the owner, and the file must still go
/// out, signed by the one who changed it.
async fn push_changed_owner(
    ctx: &GroupSyncCtx<'_>,
    persona_id: &str,
    group_id: &str,
    key_hex: &str,
    document_id: &str,
) {
    let doc = match group_store::get_document_unchecked(persona_id, group_id, key_hex, document_id)
        .await
    {
        Ok(Some(d)) => d,
        other => {
            log::warn!("group_sync: could not re-fetch document {document_id} after an owner change: {other:?}");
            return;
        }
    };
    let result = push_document_inner(ctx, persona_id, group_id, key_hex, &doc).await;
    let record = result
        .as_ref()
        .map(|_| ())
        .map_err(std::string::ToString::to_string);
    if let Err(e) = &record {
        log::warn!(
            "group_sync: owner-change push failed for group={group_id} document={document_id}: {e}"
        );
    }
    if let Err(e) = settings_store::record_sync_result(
        ctx,
        persona_id,
        group_id,
        record.as_ref().map(|_| ()).map_err(|s| s.as_str()),
    )
    .await
    {
        log::warn!("group_sync: could not record owner-change push result: {e}");
    }
}

/// Grant (or promote/demote) `grantee_persona_id`'s tier via
/// group_store::grant_permission (unmodified -- reuse of its owner-only
/// check), then push the document's full resulting grant manifest. Unlike
/// push_if_owner, no separate owner re-check is needed before pushing:
/// grant_permission already requires `persona_id` to be the document's
/// owner to succeed at all, so reaching the push step already confirms it.
pub async fn grant_and_push_permission(
    ctx: &GroupSyncCtx<'_>,
    persona_id: &str,
    group_id: &str,
    key_hex: &str,
    document_id: &str,
    grantee_persona_id: &str,
    tier: &str,
) -> Result<(), GroupSyncError> {
    group_store::grant_permission(
        persona_id,
        group_id,
        key_hex,
        document_id,
        grantee_persona_id,
        tier,
    )
    .await?;

    push_permissions(ctx, persona_id, group_id, key_hex, document_id).await;

    Ok(())
}

/// Revoke `grantee_persona_id`'s permission via group_store::revoke_
/// permission (unmodified), then push the document's full resulting grant
/// manifest -- the revoke itself propagates to other installs as this
/// persona's absence from that manifest (see apply_synced_permissions'
/// own doc comment: full-replace, not a separate revoke artifact).
pub async fn revoke_and_push_permission(
    ctx: &GroupSyncCtx<'_>,
    persona_id: &str,
    group_id: &str,
    key_hex: &str,
    document_id: &str,
    grantee_persona_id: &str,
) -> Result<(), GroupSyncError> {
    group_store::revoke_permission(
        persona_id,
        group_id,
        key_hex,
        document_id,
        grantee_persona_id,
    )
    .await?;

    push_permissions(ctx, persona_id, group_id, key_hex, document_id).await;

    Ok(())
}

/// Push `document_id`'s full current grant manifest. Same silent-no-op-if-
/// unconfigured / log-and-record-via-settings_store::record_sync_result-on-
/// failure contract as push_if_owner/push_document_inner -- a sync failure
/// must not turn an otherwise-successful local grant/revoke into an Err.
async fn push_permissions(
    ctx: &GroupSyncCtx<'_>,
    persona_id: &str,
    group_id: &str,
    key_hex: &str,
    document_id: &str,
) {
    let grants = match group_store::list_permissions_for_document(
        persona_id,
        group_id,
        key_hex,
        document_id,
    )
    .await
    {
        Ok(g) => g,
        Err(e) => {
            log::warn!(
                "group_sync: could not re-fetch permissions for document \
                     {document_id} after write (persona={persona_id} group={group_id}), \
                     skipping permissions push: {e}"
            );
            return;
        }
    };

    let result =
        push_permissions_inner(ctx, persona_id, group_id, key_hex, document_id, &grants).await;
    let record_result = result
        .as_ref()
        .map(|_| ())
        .map_err(std::string::ToString::to_string);
    if let Err(e) = &record_result {
        log::warn!(
            "group_sync: permissions push failed for persona={persona_id} group={group_id} \
             document={document_id}: {e}"
        );
    }
    if let Err(e) = settings_store::record_sync_result(
        ctx,
        persona_id,
        group_id,
        record_result.as_ref().map(|_| ()).map_err(|s| s.as_str()),
    )
    .await
    {
        log::warn!("group_sync: could not record permissions push result: {e}");
    }
}

async fn push_permissions_inner(
    ctx: &GroupSyncCtx<'_>,
    persona_id: &str,
    group_id: &str,
    key_hex: &str,
    document_id: &str,
    grants: &[PermissionGrant],
) -> Result<(), GroupSyncError> {
    let Some(settings) = settings_store::get_group_sync_settings(ctx, persona_id, group_id).await?
    else {
        // Sync not configured for this group on this install yet -- silent
        // no-op, matches push_document_inner's own contract.
        return Ok(());
    };

    let versions =
        group_store::get_document_versions(persona_id, group_id, key_hex, document_id).await?;
    let Some((_, manifest_version)) = versions else {
        return Err(GroupSyncError::Refused("the document is not here"));
    };
    if manifest_version == 0 {
        // No grant or revoke was ever made, so there is no manifest to publish.
        return Ok(());
    }

    let signer = load_signer(ctx, persona_id, group_id, key_hex).await?;
    let mut conn = group_store::open_group_db(persona_id, group_id, key_hex).await?;
    let doc = group_store::get_document_unchecked(persona_id, group_id, key_hex, document_id)
        .await?
        .ok_or(GroupSyncError::Refused("the document is not here"))?;
    let owner_member_id = group_member_store::wire_id(&mut conn, &doc.owner_persona_id)
        .await?
        .ok_or(GroupSyncError::Refused("the owner has no member id"))?;
    if owner_member_id != signer.member_id {
        return Err(GroupSyncError::Refused(
            "only the document's owner signs its permissions",
        ));
    }
    let mut wire_grants = Vec::with_capacity(grants.len());
    for g in grants {
        let member_id = group_member_store::wire_id(&mut conn, &g.persona_id)
            .await?
            .ok_or(GroupSyncError::Refused("a grantee has no member id"))?;
        wire_grants.push(WireGrant {
            member_id,
            tier: g.tier.clone(),
            granted_at: g.granted_at.clone(),
        });
    }
    drop(conn);
    let manifest = WireManifest {
        document_id: document_id.to_owned(),
        version: manifest_version,
        owner_member_id,
        grants: wire_grants,
    };
    let sig = FileSignature {
        signer_member_id: signer.member_id.clone(),
        signer_epoch: signer.epoch,
        signature: signed_files::sign(
            &signer.key,
            &signed_files::manifest_bytes(group_id, &manifest),
        ),
    };

    let path = permission_sync_file_path(&settings.folder_path, group_id, document_id);
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }

    write_permissions_sync_file(&path, key_hex, &manifest, &sig).await
}

// ---------------------------------------------------------------------------
// Pull
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PullSummary {
    pub applied: usize,
    pub skipped: usize,
}

/// Sweep the configured shared folder for documents newer than what's
/// already stored locally, applying any found. Never returns Err on a
/// folder-reachability problem -- logs and records via
/// settings_store::record_sync_result instead, matching the failure-
/// handling decision (retry next cycle, never block the caller). Returns
/// Ok(PullSummary::default()) if sync isn't configured for this group on
/// this install, or the sync folder/documents dir doesn't exist yet
/// (nobody has pushed anything).
pub async fn pull_if_newer(
    ctx: &GroupSyncCtx<'_>,
    persona_id: &str,
    group_id: &str,
    key_hex: &str,
) -> Result<PullSummary, GroupSyncError> {
    let Some(settings) = settings_store::get_group_sync_settings(ctx, persona_id, group_id).await?
    else {
        return Ok(PullSummary::default());
    };

    // Members first (items.id=659 step 5): a roster applied here pins the keys
    // of members who joined since the last sweep, so their files below are not
    // held as unknown signers. A group with no member identity has nothing to
    // sync: its documents are refused below as before.
    match super::roster_sync::sync_members(ctx, persona_id, group_id, key_hex).await {
        Ok(_) | Err(GroupSyncError::NoIdentity) => {}
        Err(e) => {
            warn_once(
                format!("members/{persona_id}/{group_id}/{e}"),
                &format!(
                    "group_sync: members sweep failed for persona={persona_id} \
                     group={group_id}: {e}"
                ),
            );
        }
    }

    // items.id=1073: a closed group pulls nothing, files signed before the close
    // included.
    if group_is_closed(persona_id, group_id, key_hex).await? {
        return Ok(PullSummary::default());
    }

    let docs_dir = sync_documents_dir(&settings.folder_path, group_id);
    let mut summary = PullSummary::default();

    let mut entries = match tokio::fs::read_dir(&docs_dir).await {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // Sync folder (or its documents subdir) doesn't exist yet --
            // nobody has pushed anything to this group. Not a failure.
            if let Err(e2) =
                settings_store::record_sync_result(ctx, persona_id, group_id, Ok(())).await
            {
                log::warn!("group_sync: could not record pull result: {e2}");
            }
            return Ok(summary);
        }
        Err(e) => {
            let msg = e.to_string();
            log::warn!(
                "group_sync: pull failed to read sync folder for \
                 persona={persona_id} group={group_id}: {e}"
            );
            if let Err(e2) =
                settings_store::record_sync_result(ctx, persona_id, group_id, Err(msg.as_str()))
                    .await
            {
                log::warn!("group_sync: could not record pull failure: {e2}");
            }
            return Ok(summary);
        }
    };

    loop {
        let entry = match entries.next_entry().await {
            Ok(Some(e)) => e,
            Ok(None) => break,
            Err(e) => {
                log::warn!(
                    "group_sync: error walking sync folder entries for \
                     persona={persona_id} group={group_id}, stopping this sweep: {e}"
                );
                break;
            }
        };

        let path = entry.path();
        if path.extension().and_then(std::ffi::OsStr::to_str) != Some("qrsync") {
            continue;
        }

        match apply_one_synced_file(persona_id, group_id, key_hex, &path).await {
            Ok(true) => summary.applied += 1,
            Ok(false) => summary.skipped += 1,
            Err(e) => {
                // A bad/corrupt individual file is logged and skipped, not
                // fatal to the sweep -- one damaged sync file must not
                // block pulling every other document. Only the file name
                // ({document_id}.qrsync) is logged, never the full path: the
                // folder is a user-chosen location (items.id=661).
                let file_name = path.file_name().unwrap_or_default();
                warn_once(
                    format!("{persona_id}/{group_id}/doc/{file_name:?}/{e}"),
                    &format!(
                        "group_sync: skipping sync file {file_name:?} for \
                         persona={persona_id} group={group_id}: {e}"
                    ),
                );
                summary.skipped += 1;
            }
        }
    }

    if let Err(e) = settings_store::record_sync_result(ctx, persona_id, group_id, Ok(())).await {
        log::warn!("group_sync: could not record pull result: {e}");
    }

    Ok(summary)
}

/// Log a refused or held file once per file name per process, not on every
/// sweep (items.id=660 follow-up): the sweep runs on a timer and a planted file
/// stays in the folder.
pub(crate) fn warn_once(key: String, message: &str) -> bool {
    static SEEN: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();
    let seen = SEEN.get_or_init(Default::default);
    let first = seen.lock().map(|mut set| set.insert(key)).unwrap_or(true);
    if first {
        log::warn!("{message}");
    }
    first
}

/// The signer a file names, as this install pins it. An unknown signer is HELD
/// (GroupSyncError::UnknownSigner). A removed signer counts only for a file
/// signed before this install learned of the removal (`signed_at`, when the
/// file has a time to compare) and never for a manifest (`signed_at` None).
async fn pinned_signer_for(
    conn: &mut sqlx::SqliteConnection,
    sig: &FileSignature,
    signed_at: Option<chrono::DateTime<chrono::Utc>>,
) -> Result<group_member_store::PinnedSigner, GroupSyncError> {
    let Some(signer) =
        group_member_store::pinned_signer(conn, &sig.signer_member_id, sig.signer_epoch).await?
    else {
        return Err(GroupSyncError::UnknownSigner);
    };
    // items.id=1070 H1: refused, not held. A replaced key never becomes good.
    if signer.superseded {
        return Err(GroupSyncError::Refused(
            "it is signed with a key its member has replaced",
        ));
    }
    if signer.status == MemberStatus::Removed {
        let before_removal = match (&signer.removed_at, signed_at) {
            (Some(removed_at), Some(at)) => parse_instant(removed_at).is_some_and(|r| at < r),
            _ => false,
        };
        if !before_removal {
            return Err(GroupSyncError::Refused("its signer was removed"));
        }
    }
    if signer.status == MemberStatus::Invited {
        return Err(GroupSyncError::UnknownSigner);
    }
    Ok(signer)
}

/// Returns Ok(true) if the remote document was applied, Ok(false) if it was
/// read successfully but skipped (own document, or not a higher version).
///
/// items.id=660 (decisions.id=920, audit R42-3): a file is applied only when
/// (1) it is a strictly higher version than the one pinned here, (2) its
/// signer is a member this install has a key for (else HELD), (3) the
/// signature verifies over the document id, version, owner and content, and
/// (4) the signer may write it: the current owner, or for an owner change the
/// current owner handing it over, or the admin taking the document of a
/// removed owner.
async fn apply_one_synced_file(
    persona_id: &str,
    group_id: &str,
    key_hex: &str,
    path: &std::path::Path,
) -> Result<bool, GroupSyncError> {
    let (remote, sig) = read_sync_file(path, key_hex).await?;

    // items.id=657: the document inside must be the one the file is named
    // for, so one file can't overwrite another document.
    if path.file_stem().and_then(std::ffi::OsStr::to_str) != Some(remote.id.as_str()) {
        return Err(GroupSyncError::Refused(
            "the document inside does not match the file name",
        ));
    }
    // items.id=657: times are compared as instants. An unreadable time, or
    // one too far ahead of this computer's clock, is refused.
    let Some(remote_at) = parse_instant(&remote.updated_at) else {
        return Err(GroupSyncError::Refused(
            "its last-changed time can't be read",
        ));
    };
    if remote_at > chrono::Utc::now() + MAX_CLOCK_SKEW {
        return Err(GroupSyncError::Refused(
            "its last-changed time is in the future",
        ));
    }
    if remote.version == 0 {
        return Err(GroupSyncError::Refused("it has no version"));
    }

    let mut conn = group_store::open_group_db(persona_id, group_id, key_hex).await?;
    let own = group_member_store::self_member(&mut conn).await?;
    if own.is_none() {
        return Err(GroupSyncError::NoIdentity);
    }
    let own_member = own.map(|(m, _)| m);

    // get_document_unchecked, not get_document: a document received via a
    // previous pull has no document_permissions row for this persona (see
    // that function's own doc comment) -- the checked read path would make
    // this persona unable to ever compare against, and therefore ever
    // re-pull an update to, a document they don't own.
    let local =
        group_store::get_document_unchecked(persona_id, group_id, key_hex, &remote.id).await?;
    let local_owner = match &local {
        Some(doc) => Some(
            group_member_store::wire_id(&mut conn, &doc.owner_persona_id)
                .await?
                .ok_or(GroupSyncError::Refused("the local owner has no member id"))?,
        ),
        None => None,
    };

    // Never pull our own document back over ourselves -- we're the
    // authoritative source for anything we own.
    if own_member.as_deref() == Some(remote.owner_member_id.as_str())
        && (local_owner.is_none() || local_owner == own_member)
    {
        return Ok(false);
    }

    // The version pin: only a strictly higher version is ever applied, so a
    // replayed or rolled-back file changes nothing.
    let pinned_version =
        group_store::get_document_versions(persona_id, group_id, key_hex, &remote.id)
            .await?
            .map_or(0, |(v, _)| v);
    if remote.version <= pinned_version {
        // Equal is the normal echo of a file this install already holds. A
        // strictly lower version is a rollback or a replay: nothing is applied
        // and it is said once per file (items.id=659 step 5).
        if remote.version < pinned_version {
            warn_once(
                format!("lower-version/{}", path.display()),
                &format!(
                    "group_sync: {} holds version {} of document {} but this install has {}: \
                     not applied (a rollback or a replay)",
                    path.display(),
                    remote.version,
                    remote.id,
                    pinned_version
                ),
            );
        }
        return Ok(false);
    }

    let signer = pinned_signer_for(&mut conn, &sig, Some(remote_at)).await?;
    let bytes = signed_files::document_bytes(group_id, &remote);
    if !signed_files::verify(&signer.key, &bytes, &sig.signature) {
        return Err(GroupSyncError::Refused("its signature does not verify"));
    }

    match &local_owner {
        // A document this install has not seen is its owner's own.
        None => {
            if sig.signer_member_id != remote.owner_member_id {
                return Err(GroupSyncError::Refused(
                    "a new document must be signed by its owner",
                ));
            }
            // The id carries its creator, so no other member can claim an id
            // the creator has not yet pushed (items.id=659 step 5).
            if !signed_files::id_is_bound_to(&remote.id, &remote.owner_member_id) {
                return Err(GroupSyncError::Refused(
                    "a new document's id must start with its owner's member id",
                ));
            }
        }
        Some(current) if *current == remote.owner_member_id => {
            if sig.signer_member_id != *current {
                return Err(GroupSyncError::Refused(
                    "it is not signed by the document's owner",
                ));
            }
        }
        // The owner changes. Either the current owner hands the document to a
        // member, or the admin takes the document of an owner who was removed.
        Some(current) => {
            let handed_over = sig.signer_member_id == *current
                && group_member_store::is_active(&mut conn, &remote.owner_member_id).await?;
            let claimed = signer.is_admin
                && sig.signer_member_id == remote.owner_member_id
                && group_member_store::is_removed(&mut conn, current).await?;
            if !(handed_over || claimed) {
                return Err(GroupSyncError::Refused("it changes the document's owner"));
            }
        }
    }

    let owner_local = group_member_store::local_id(&mut conn, &remote.owner_member_id).await?;
    drop(conn);
    group_store::apply_synced_document(
        persona_id,
        group_id,
        key_hex,
        &group_store::SyncedDocumentFields {
            document_id: &remote.id,
            title: &remote.title,
            content: &remote.content,
            owner_persona_id: &owner_local,
            created_at: &remote.created_at,
            updated_at: &remote.updated_at,
            extra_metadata: &remote.extra_metadata,
            version: remote.version,
        },
    )
    .await?;

    Ok(true)
}

/// Sweep the configured shared folder's permissions/ subdirectory for
/// grant manifests differing from what's already stored locally, applying
/// any found. Structurally identical to pull_if_newer -- same settings/
/// NotFound/per-file-error handling, same record_sync_result bookkeeping,
/// same PullSummary shape.
pub async fn pull_permissions_if_newer(
    ctx: &GroupSyncCtx<'_>,
    persona_id: &str,
    group_id: &str,
    key_hex: &str,
) -> Result<PullSummary, GroupSyncError> {
    let Some(settings) = settings_store::get_group_sync_settings(ctx, persona_id, group_id).await?
    else {
        return Ok(PullSummary::default());
    };

    if group_is_closed(persona_id, group_id, key_hex).await? {
        return Ok(PullSummary::default());
    }

    let perms_dir = sync_permissions_dir(&settings.folder_path, group_id);
    let mut summary = PullSummary::default();

    let mut entries = match tokio::fs::read_dir(&perms_dir).await {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if let Err(e2) =
                settings_store::record_sync_result(ctx, persona_id, group_id, Ok(())).await
            {
                log::warn!("group_sync: could not record permissions pull result: {e2}");
            }
            return Ok(summary);
        }
        Err(e) => {
            let msg = e.to_string();
            log::warn!(
                "group_sync: permissions pull failed to read sync folder for \
                 persona={persona_id} group={group_id}: {e}"
            );
            if let Err(e2) =
                settings_store::record_sync_result(ctx, persona_id, group_id, Err(msg.as_str()))
                    .await
            {
                log::warn!("group_sync: could not record permissions pull failure: {e2}");
            }
            return Ok(summary);
        }
    };

    loop {
        let entry = match entries.next_entry().await {
            Ok(Some(e)) => e,
            Ok(None) => break,
            Err(e) => {
                log::warn!(
                    "group_sync: error walking permissions sync folder entries for \
                     persona={persona_id} group={group_id}, stopping this sweep: {e}"
                );
                break;
            }
        };

        let path = entry.path();
        if path.extension().and_then(std::ffi::OsStr::to_str) != Some("qrsync") {
            continue;
        }

        match apply_one_synced_permissions_file(persona_id, group_id, key_hex, &path).await {
            Ok(true) => summary.applied += 1,
            Ok(false) => summary.skipped += 1,
            Err(e) => {
                // File name only, never the full path (items.id=661).
                let file_name = path.file_name().unwrap_or_default();
                warn_once(
                    format!("{persona_id}/{group_id}/perm/{file_name:?}/{e}"),
                    &format!(
                        "group_sync: skipping permissions sync file {file_name:?} for \
                         persona={persona_id} group={group_id}: {e}"
                    ),
                );
                summary.skipped += 1;
            }
        }
    }

    if let Err(e) = settings_store::record_sync_result(ctx, persona_id, group_id, Ok(())).await {
        log::warn!("group_sync: could not record permissions pull result: {e}");
    }

    Ok(summary)
}

/// Returns Ok(true) if the pulled manifest was applied, Ok(false) if it was
/// read successfully but skipped (own document, document not synced locally
/// yet, or not a higher manifest version).
///
/// items.id=660 (decisions.id=920 and 1000, audit R42-3, L-25, L-27): the
/// manifest is signed over its own document id, version, owner and grants,
/// and is valid only if it is signed by the document's CURRENT owner as this
/// install has it. Grants name members, never Personas.
async fn apply_one_synced_permissions_file(
    persona_id: &str,
    group_id: &str,
    key_hex: &str,
    path: &std::path::Path,
) -> Result<bool, GroupSyncError> {
    // document_id comes from the filename, and the manifest must name the same
    // one inside its signed bytes (see write_permissions_sync_file).
    let Some(document_id) = path.file_stem().and_then(std::ffi::OsStr::to_str) else {
        return Ok(false);
    };

    // A permissions manifest presupposes the document itself already
    // exists locally -- it can race ahead of the content pull that creates
    // it (separate artifact, separate sweep). Treat "not here yet" as a
    // normal, self-healing case: skip, the next sweep (after a content
    // pull has landed the document) will pick it up. This also doubles as
    // the source for the owner check below, avoiding a second query.
    let Some(local_doc) =
        group_store::get_document_unchecked(persona_id, group_id, key_hex, document_id).await?
    else {
        return Ok(false);
    };

    let mut conn = group_store::open_group_db(persona_id, group_id, key_hex).await?;
    let Some((own_member, _)) = group_member_store::self_member(&mut conn).await? else {
        return Err(GroupSyncError::NoIdentity);
    };
    let local_owner = group_member_store::wire_id(&mut conn, &local_doc.owner_persona_id)
        .await?
        .ok_or(GroupSyncError::Refused("the local owner has no member id"))?;

    // Never apply our own document's permissions manifest back over
    // ourselves -- mirrors apply_one_synced_file's identical guard for
    // content.
    if local_owner == own_member {
        return Ok(false);
    }

    let (manifest, sig) = read_permissions_sync_file(path, key_hex).await?;
    if manifest.document_id != document_id {
        return Err(GroupSyncError::Refused(
            "the manifest inside is for another document",
        ));
    }
    if manifest.version == 0 {
        return Err(GroupSyncError::Refused("it has no version"));
    }
    let pinned_version =
        group_store::get_document_versions(persona_id, group_id, key_hex, document_id)
            .await?
            .map_or(0, |(_, p)| p);
    if manifest.version <= pinned_version {
        return Ok(false);
    }

    let signer = pinned_signer_for(&mut conn, &sig, None).await?;
    if !signed_files::verify(
        &signer.key,
        &signed_files::manifest_bytes(group_id, &manifest),
        &sig.signature,
    ) {
        return Err(GroupSyncError::Refused("its signature does not verify"));
    }
    if sig.signer_member_id != local_owner || manifest.owner_member_id != local_owner {
        return Err(GroupSyncError::Refused(
            "a manifest must be signed by the document's current owner",
        ));
    }

    let mut grants = Vec::with_capacity(manifest.grants.len());
    for g in &manifest.grants {
        grants.push(PermissionGrant {
            persona_id: group_member_store::local_id(&mut conn, &g.member_id).await?,
            tier: g.tier.clone(),
            granted_at: g.granted_at.clone(),
        });
    }
    drop(conn);

    group_store::apply_synced_permissions(
        persona_id,
        group_id,
        key_hex,
        document_id,
        &grants,
        manifest.version,
    )
    .await?;

    Ok(true)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
#[path = "engine_657_tests.rs"]
mod i657_tests;

#[cfg(test)]
mod tests {
    use super::*;

    const KEY_HEX: &str = "deadbeef00112233445566778899aabbccddeeff00112233445566778899aabb";

    /// The account whose encrypted settings the engine reads (items.id=661).
    /// KEY_HEX above is the GROUP's key, a different key. The personas
    /// "alice", "bob" and "carol" are all this one account's, which is how
    /// one install holds several Personas' settings.
    const CTX: GroupSyncCtx<'static> = GroupSyncCtx {
        user_id: "user-1",
        data_key_hex: "0101010101010101010101010101010101010101010101010101010101010101",
    };

    struct TestEnv {
        _tempdir: tempfile::TempDir,
        _lock: tokio::sync::MutexGuard<'static, ()>,
        saved_root: Option<String>,
    }

    impl Drop for TestEnv {
        fn drop(&mut self) {
            match &self.saved_root {
                Some(v) => std::env::set_var("QR_DATA_ROOT", v),
                None => std::env::remove_var("QR_DATA_ROOT"),
            }
        }
    }

    async fn setup() -> TestEnv {
        let lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());
        // items.id=660: signed files need each Persona's member identity and
        // the others' keys pinned (alice is the admin).
        crate::group_sync::engine_test_support::seed_group(
            &CTX,
            "group-1",
            KEY_HEX,
            &["alice", "bob", "carol"],
        )
        .await;

        TestEnv {
            _tempdir: tempdir,
            _lock: lock,
            saved_root,
        }
    }

    #[tokio::test]
    async fn push_is_a_silent_noop_when_folder_is_unset() {
        let _env = setup().await;
        let ctx = &CTX;
        // No set_group_sync_folder call -- sync not configured.
        let doc_id =
            create_and_push_document(ctx, "alice", "group-1", KEY_HEX, "alice", "Doc", "v1")
                .await
                .expect(
                    "create_and_push_document must succeed even with no sync folder configured",
                );

        let doc = group_store::get_document("alice", "group-1", KEY_HEX, &doc_id)
            .await
            .expect("the local write must have succeeded regardless of sync config");
        assert_eq!(doc.content, "v1");
    }

    #[tokio::test]
    async fn push_then_pull_round_trips_a_new_document_between_two_installs() {
        let _env = setup().await;
        let ctx = &CTX;
        let shared_folder = tempfile::tempdir().expect("failed to create shared folder tempdir");
        let shared_path = shared_folder.path().to_str().unwrap();

        settings_store::set_group_sync_folder(ctx, "alice", "group-1", shared_path)
            .await
            .unwrap();
        settings_store::set_group_sync_folder(ctx, "bob", "group-1", shared_path)
            .await
            .unwrap();

        let doc_id = create_and_push_document(
            ctx,
            "alice",
            "group-1",
            KEY_HEX,
            "alice",
            "Family Budget",
            "original content",
        )
        .await
        .expect("create_and_push_document must succeed");

        // Bob has never seen this document before -- his local group.db has
        // no row for it at all.
        let before = group_store::get_document_unchecked("bob", "group-1", KEY_HEX, &doc_id)
            .await
            .unwrap();
        assert!(before.is_none());

        let summary = pull_if_newer(ctx, "bob", "group-1", KEY_HEX)
            .await
            .expect("pull_if_newer must succeed");
        assert_eq!(
            summary,
            PullSummary {
                applied: 1,
                skipped: 0
            }
        );

        let after = group_store::get_document_unchecked("bob", "group-1", KEY_HEX, &doc_id)
            .await
            .unwrap()
            .expect("bob must now have a local copy of alice's pushed document");
        assert_eq!(after.content, "original content");
        assert_eq!(
            after.owner_persona_id,
            crate::group_sync::engine_test_support::member_id_for("alice")
        );
    }

    #[tokio::test]
    async fn a_second_push_is_picked_up_by_the_next_pull_an_unchanged_doc_is_not_reapplied() {
        let _env = setup().await;
        let ctx = &CTX;
        let shared_folder = tempfile::tempdir().expect("failed to create shared folder tempdir");
        let shared_path = shared_folder.path().to_str().unwrap();
        settings_store::set_group_sync_folder(ctx, "alice", "group-1", shared_path)
            .await
            .unwrap();
        settings_store::set_group_sync_folder(ctx, "bob", "group-1", shared_path)
            .await
            .unwrap();

        let doc_id =
            create_and_push_document(ctx, "alice", "group-1", KEY_HEX, "alice", "Doc", "v1")
                .await
                .unwrap();
        pull_if_newer(ctx, "bob", "group-1", KEY_HEX).await.unwrap();

        // Pulling again with nothing new pushed must not re-apply.
        let repeat = pull_if_newer(ctx, "bob", "group-1", KEY_HEX).await.unwrap();
        assert_eq!(
            repeat,
            PullSummary {
                applied: 0,
                skipped: 1
            }
        );

        // updated_at is a timestamp with second-ish granularity in some
        // environments -- force a strictly-later value so the "newer" check
        // is unambiguous rather than racing the clock.
        update_and_push_document(ctx, "alice", "group-1", KEY_HEX, &doc_id, "v2")
            .await
            .unwrap();
        {
            let mut conn = group_store::open_group_db("alice", "group-1", KEY_HEX)
                .await
                .unwrap();
            // items.id=657: a minute ahead, not 2099: a pull now refuses a
            // time more than a few minutes in the future.
            let later = (chrono::Utc::now() + chrono::Duration::minutes(1)).to_rfc3339();
            sqlx::query("UPDATE documents SET updated_at = ? WHERE id = ?")
                .bind(&later)
                .bind(&doc_id)
                .execute(&mut conn)
                .await
                .unwrap();
        }
        // Re-push the forced-later timestamp (update_and_push_document
        // above already pushed the pre-forced version; push again so the
        // shared-folder copy reflects the forced updated_at too).
        push_if_owner(ctx, "alice", "group-1", KEY_HEX, &doc_id).await;

        let after_second_pull = pull_if_newer(ctx, "bob", "group-1", KEY_HEX).await.unwrap();
        assert_eq!(
            after_second_pull,
            PullSummary {
                applied: 1,
                skipped: 0
            }
        );

        let doc = group_store::get_document_unchecked("bob", "group-1", KEY_HEX, &doc_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(doc.content, "v2");
    }

    #[tokio::test]
    async fn pull_never_applies_a_document_owned_by_the_pulling_persona() {
        let _env = setup().await;
        let ctx = &CTX;
        let shared_folder = tempfile::tempdir().expect("failed to create shared folder tempdir");
        let shared_path = shared_folder.path().to_str().unwrap();
        settings_store::set_group_sync_folder(ctx, "alice", "group-1", shared_path)
            .await
            .unwrap();

        create_and_push_document(ctx, "alice", "group-1", KEY_HEX, "alice", "Doc", "v1")
            .await
            .unwrap();

        // Alice pulling her own group must not error or attempt to apply
        // her own pushed document back over herself -- the file is seen
        // (hence skipped: 1, not 0), just never applied (applied: 0).
        let summary = pull_if_newer(ctx, "alice", "group-1", KEY_HEX)
            .await
            .unwrap();
        assert_eq!(
            summary,
            PullSummary {
                applied: 0,
                skipped: 1
            }
        );
    }

    #[tokio::test]
    async fn pull_preserves_a_local_checkout_across_an_applied_update() {
        let _env = setup().await;
        let ctx = &CTX;
        let shared_folder = tempfile::tempdir().expect("failed to create shared folder tempdir");
        let shared_path = shared_folder.path().to_str().unwrap();
        settings_store::set_group_sync_folder(ctx, "alice", "group-1", shared_path)
            .await
            .unwrap();
        settings_store::set_group_sync_folder(ctx, "bob", "group-1", shared_path)
            .await
            .unwrap();

        let doc_id =
            create_and_push_document(ctx, "alice", "group-1", KEY_HEX, "alice", "Doc", "v1")
                .await
                .unwrap();
        pull_if_newer(ctx, "bob", "group-1", KEY_HEX).await.unwrap();

        // Bob grants himself no permission (irrelevant to checkout, which
        // is independent of document_permissions) and checks the document
        // out locally -- group_store::checkout_document requires owner-or-
        // write access, which bob doesn't have on alice's document, so
        // exercise the checkout directly against bob's local row via the
        // *_conn helper is not accessible from here; instead force the
        // checkout columns directly to simulate an in-progress local
        // checkout state that pull must not disturb.
        {
            let mut conn = group_store::open_group_db("bob", "group-1", KEY_HEX)
                .await
                .unwrap();
            sqlx::query(
                "UPDATE documents SET checked_out_by_persona_id = ?, checked_out_at = ? \
                 WHERE id = ?",
            )
            .bind("bob")
            .bind("2026-08-01T00:00:00Z")
            .bind(&doc_id)
            .execute(&mut conn)
            .await
            .unwrap();
        }

        update_and_push_document(ctx, "alice", "group-1", KEY_HEX, &doc_id, "v2")
            .await
            .unwrap();
        let summary = pull_if_newer(ctx, "bob", "group-1", KEY_HEX).await.unwrap();
        assert_eq!(
            summary,
            PullSummary {
                applied: 1,
                skipped: 0
            }
        );

        let doc = group_store::get_document_unchecked("bob", "group-1", KEY_HEX, &doc_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(doc.content, "v2", "the content update must still apply");
        assert_eq!(
            doc.checked_out_by_persona_id,
            Some("bob".to_owned()),
            "pull must not silently release bob's local checkout"
        );
    }

    #[tokio::test]
    async fn pull_against_a_missing_shared_folder_does_not_error_or_panic() {
        let _env = setup().await;
        let ctx = &CTX;
        settings_store::set_group_sync_folder(
            ctx,
            "bob",
            "group-1",
            "/nonexistent/path/for/testing",
        )
        .await
        .unwrap();

        let summary = pull_if_newer(ctx, "bob", "group-1", KEY_HEX)
            .await
            .expect("pull_if_newer must return Ok even when the folder doesn't exist");
        assert_eq!(summary, PullSummary::default());

        let settings = settings_store::get_group_sync_settings(ctx, "bob", "group-1")
            .await
            .unwrap()
            .unwrap();
        assert!(
            settings.last_error.is_none(),
            "a simply-not-yet-created folder (nobody has pushed anything) is not \
             a failure -- only a real I/O error other than NotFound should record one"
        );
    }

    #[tokio::test]
    async fn pull_is_a_noop_when_sync_is_not_configured() {
        let _env = setup().await;
        let ctx = &CTX;
        // No set_group_sync_folder call at all for this pair.
        let summary = pull_if_newer(ctx, "nobody", "group-1", KEY_HEX)
            .await
            .expect("pull_if_newer must succeed with no configured folder");
        assert_eq!(summary, PullSummary::default());
    }

    // -- items.id=292: document_permissions grant sync ----------------------

    #[tokio::test]
    async fn permissions_push_is_a_silent_noop_when_folder_is_unset() {
        let _env = setup().await;
        let ctx = &CTX;
        let doc_id =
            create_and_push_document(ctx, "alice", "group-1", KEY_HEX, "alice", "Doc", "v1")
                .await
                .unwrap();

        // No set_group_sync_folder call -- sync not configured.
        grant_and_push_permission(ctx, "alice", "group-1", KEY_HEX, &doc_id, "bob", "write")
            .await
            .expect("grant_and_push_permission must succeed even with no sync folder configured");
    }

    #[tokio::test]
    async fn grant_then_pull_round_trips_a_new_grant_to_a_second_install() {
        let _env = setup().await;
        let ctx = &CTX;
        let shared_folder = tempfile::tempdir().expect("failed to create shared folder tempdir");
        let shared_path = shared_folder.path().to_str().unwrap();
        settings_store::set_group_sync_folder(ctx, "alice", "group-1", shared_path)
            .await
            .unwrap();
        settings_store::set_group_sync_folder(ctx, "carol", "group-1", shared_path)
            .await
            .unwrap();

        let doc_id =
            create_and_push_document(ctx, "alice", "group-1", KEY_HEX, "alice", "Doc", "v1")
                .await
                .unwrap();
        // Carol must have the document locally before her own permissions
        // pull can attach a grant to it (documents/ and permissions/ are
        // independent sweeps).
        pull_if_newer(ctx, "carol", "group-1", KEY_HEX)
            .await
            .unwrap();

        grant_and_push_permission(ctx, "alice", "group-1", KEY_HEX, &doc_id, "carol", "write")
            .await
            .unwrap();

        let summary = pull_permissions_if_newer(ctx, "carol", "group-1", KEY_HEX)
            .await
            .expect("pull_permissions_if_newer must succeed");
        assert_eq!(
            summary,
            PullSummary {
                applied: 1,
                skipped: 0
            }
        );

        let carol_grants =
            group_store::list_permissions_for_document("carol", "group-1", KEY_HEX, &doc_id)
                .await
                .unwrap();
        assert_eq!(carol_grants.len(), 1);
        assert_eq!(carol_grants[0].persona_id, "carol");
        assert_eq!(carol_grants[0].tier, "write");
    }

    #[tokio::test]
    async fn revoke_then_pull_removes_the_grantees_local_row_on_another_install() {
        let _env = setup().await;
        let ctx = &CTX;
        let shared_folder = tempfile::tempdir().expect("failed to create shared folder tempdir");
        let shared_path = shared_folder.path().to_str().unwrap();
        settings_store::set_group_sync_folder(ctx, "alice", "group-1", shared_path)
            .await
            .unwrap();
        settings_store::set_group_sync_folder(ctx, "carol", "group-1", shared_path)
            .await
            .unwrap();

        let doc_id =
            create_and_push_document(ctx, "alice", "group-1", KEY_HEX, "alice", "Doc", "v1")
                .await
                .unwrap();
        pull_if_newer(ctx, "carol", "group-1", KEY_HEX)
            .await
            .unwrap();

        grant_and_push_permission(ctx, "alice", "group-1", KEY_HEX, &doc_id, "carol", "write")
            .await
            .unwrap();
        pull_permissions_if_newer(ctx, "carol", "group-1", KEY_HEX)
            .await
            .unwrap();
        assert_eq!(
            group_store::list_permissions_for_document("carol", "group-1", KEY_HEX, &doc_id)
                .await
                .unwrap()
                .len(),
            1,
            "carol must have the grant locally before it can be revoked away"
        );

        revoke_and_push_permission(ctx, "alice", "group-1", KEY_HEX, &doc_id, "carol")
            .await
            .unwrap();
        let summary = pull_permissions_if_newer(ctx, "carol", "group-1", KEY_HEX)
            .await
            .expect("pull_permissions_if_newer must succeed");
        assert_eq!(
            summary,
            PullSummary {
                applied: 1,
                skipped: 0
            }
        );

        let carol_grants =
            group_store::list_permissions_for_document("carol", "group-1", KEY_HEX, &doc_id)
                .await
                .unwrap();
        assert!(
            carol_grants.is_empty(),
            "carol's local grant row must be gone after the revoke propagates"
        );
    }

    #[tokio::test]
    async fn an_unchanged_permissions_manifest_is_not_reapplied_on_a_repeat_pull() {
        let _env = setup().await;
        let ctx = &CTX;
        let shared_folder = tempfile::tempdir().expect("failed to create shared folder tempdir");
        let shared_path = shared_folder.path().to_str().unwrap();
        settings_store::set_group_sync_folder(ctx, "alice", "group-1", shared_path)
            .await
            .unwrap();
        settings_store::set_group_sync_folder(ctx, "carol", "group-1", shared_path)
            .await
            .unwrap();

        let doc_id =
            create_and_push_document(ctx, "alice", "group-1", KEY_HEX, "alice", "Doc", "v1")
                .await
                .unwrap();
        pull_if_newer(ctx, "carol", "group-1", KEY_HEX)
            .await
            .unwrap();
        grant_and_push_permission(ctx, "alice", "group-1", KEY_HEX, &doc_id, "carol", "write")
            .await
            .unwrap();

        let first = pull_permissions_if_newer(ctx, "carol", "group-1", KEY_HEX)
            .await
            .unwrap();
        assert_eq!(
            first,
            PullSummary {
                applied: 1,
                skipped: 0
            }
        );

        let second = pull_permissions_if_newer(ctx, "carol", "group-1", KEY_HEX)
            .await
            .unwrap();
        assert_eq!(
            second,
            PullSummary {
                applied: 0,
                skipped: 1
            },
            "nothing changed since the last pull -- must not reapply"
        );
    }

    #[tokio::test]
    async fn permissions_pull_never_applies_a_manifest_for_a_document_the_puller_owns() {
        let _env = setup().await;
        let ctx = &CTX;
        let shared_folder = tempfile::tempdir().expect("failed to create shared folder tempdir");
        let shared_path = shared_folder.path().to_str().unwrap();
        settings_store::set_group_sync_folder(ctx, "alice", "group-1", shared_path)
            .await
            .unwrap();

        let doc_id =
            create_and_push_document(ctx, "alice", "group-1", KEY_HEX, "alice", "Doc", "v1")
                .await
                .unwrap();
        grant_and_push_permission(ctx, "alice", "group-1", KEY_HEX, &doc_id, "bob", "write")
            .await
            .unwrap();

        // Alice pulling her own group must see the file (skipped: 1) but
        // never apply her own document's manifest back over herself.
        let summary = pull_permissions_if_newer(ctx, "alice", "group-1", KEY_HEX)
            .await
            .unwrap();
        assert_eq!(
            summary,
            PullSummary {
                applied: 0,
                skipped: 1
            }
        );
    }

    #[tokio::test]
    async fn a_permissions_manifest_ahead_of_its_document_is_skipped_then_applied_once_the_document_exists(
    ) {
        let _env = setup().await;
        let ctx = &CTX;
        let shared_folder = tempfile::tempdir().expect("failed to create shared folder tempdir");
        let shared_path = shared_folder.path().to_str().unwrap();
        settings_store::set_group_sync_folder(ctx, "alice", "group-1", shared_path)
            .await
            .unwrap();
        settings_store::set_group_sync_folder(ctx, "carol", "group-1", shared_path)
            .await
            .unwrap();

        let doc_id =
            create_and_push_document(ctx, "alice", "group-1", KEY_HEX, "alice", "Doc", "v1")
                .await
                .unwrap();
        grant_and_push_permission(ctx, "alice", "group-1", KEY_HEX, &doc_id, "carol", "write")
            .await
            .unwrap();

        // Carol pulls permissions before ever having pulled the document
        // itself -- the manifest must be skipped, not applied, and must not
        // error the sweep.
        let before = pull_permissions_if_newer(ctx, "carol", "group-1", KEY_HEX)
            .await
            .expect("pull_permissions_if_newer must not error on an unsynced document");
        assert_eq!(
            before,
            PullSummary {
                applied: 0,
                skipped: 1
            }
        );
        assert!(
            group_store::list_permissions_for_document("carol", "group-1", KEY_HEX, &doc_id)
                .await
                .unwrap()
                .is_empty()
        );

        // Once the document itself has synced, a later sweep picks the
        // already-waiting manifest up.
        pull_if_newer(ctx, "carol", "group-1", KEY_HEX)
            .await
            .unwrap();
        let after = pull_permissions_if_newer(ctx, "carol", "group-1", KEY_HEX)
            .await
            .unwrap();
        assert_eq!(
            after,
            PullSummary {
                applied: 1,
                skipped: 0
            }
        );
        assert_eq!(
            group_store::list_permissions_for_document("carol", "group-1", KEY_HEX, &doc_id)
                .await
                .unwrap()
                .len(),
            1
        );
    }
}
