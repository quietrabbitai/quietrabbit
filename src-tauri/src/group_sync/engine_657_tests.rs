//! items.id=657 (handoff 5 task 25), with the riders NET-1, NET-6, S-3 and
//! L-17: group sync files are written atomically as fresh files with no
//! -wal or -shm beside them, the permissions manifest is all-or-nothing, and
//! a pulled file is checked before it is applied.

use super::*;
use crate::persistence::group_store::{DocumentRecord, PermissionGrant};

const KEY_HEX: &str = "deadbeef00112233445566778899aabbccddeeff00112233445566778899aabb";
const NEW_KEY_HEX: &str = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";

const CTX: GroupSyncCtx<'static> = GroupSyncCtx {
    user_id: "user-1",
    data_key_hex: "0101010101010101010101010101010101010101010101010101010101010101",
};

struct Env {
    _root: tempfile::TempDir,
    shared: tempfile::TempDir,
    _lock: tokio::sync::MutexGuard<'static, ()>,
    saved_root: Option<String>,
    saved_storage: Option<String>,
}

impl Drop for Env {
    fn drop(&mut self) {
        match &self.saved_root {
            Some(v) => std::env::set_var("QR_DATA_ROOT", v),
            None => std::env::remove_var("QR_DATA_ROOT"),
        }
        match &self.saved_storage {
            Some(v) => std::env::set_var("QR_NETWORK_STORAGE", v),
            None => std::env::remove_var("QR_NETWORK_STORAGE"),
        }
    }
}

impl Env {
    fn shared(&self) -> &str {
        self.shared.path().to_str().unwrap()
    }
}

/// Alice and Bob both point group-1 at one shared folder. WAL is the default
/// journal mode (QR_NETWORK_STORAGE unset), the case NET-6 is about.
async fn env() -> Env {
    let lock = crate::test_support::ENV_MUTEX.lock().await;
    let saved_root = std::env::var("QR_DATA_ROOT").ok();
    let saved_storage = std::env::var("QR_NETWORK_STORAGE").ok();
    std::env::remove_var("QR_NETWORK_STORAGE");
    let root = tempfile::tempdir().unwrap();
    std::env::set_var("QR_DATA_ROOT", root.path());
    let shared = tempfile::tempdir().unwrap();
    let env = Env {
        _root: root,
        shared,
        _lock: lock,
        saved_root,
        saved_storage,
    };
    for persona in ["alice", "bob"] {
        settings_store::set_group_sync_folder(&CTX, persona, "group-1", env.shared())
            .await
            .unwrap();
    }
    // The push path makes these folders; tests that call the writers
    // directly need them to exist on the unpatched code too.
    std::fs::create_dir_all(sync_documents_dir(env.shared(), "group-1")).unwrap();
    std::fs::create_dir_all(sync_permissions_dir(env.shared(), "group-1")).unwrap();
    env
}

fn doc(id: &str, owner: &str, updated_at: &str, content: &str) -> DocumentRecord {
    DocumentRecord {
        id: id.to_string(),
        title: "Budget".to_string(),
        content: content.to_string(),
        owner_persona_id: owner.to_string(),
        checked_out_by_persona_id: None,
        checked_out_at: None,
        created_at: "2026-12-01T10:00:00+00:00".to_string(),
        updated_at: updated_at.to_string(),
        extra_metadata: "{}".to_string(),
    }
}

fn grant(persona: &str, tier: &str) -> PermissionGrant {
    PermissionGrant {
        persona_id: persona.to_string(),
        tier: tier.to_string(),
        granted_at: "2026-12-01T10:00:00+00:00".to_string(),
    }
}

/// Every file name in `dir` and below, sorted.
fn names_under(dir: &std::path::Path) -> Vec<String> {
    fn walk(dir: &std::path::Path, out: &mut Vec<String>) {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        for e in rd {
            let p = e.unwrap().path();
            if p.is_dir() {
                walk(&p, out);
            } else {
                out.push(p.file_name().unwrap().to_string_lossy().to_string());
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, &mut out);
    out.sort();
    out
}

/// Alice creates and pushes a document; Bob pulls it. Returns its id.
async fn alice_shares_a_document(env: &Env) -> String {
    let id = create_and_push_document(&CTX, "alice", "group-1", KEY_HEX, "alice", "Budget", "v1")
        .await
        .unwrap();
    let s = pull_if_newer(&CTX, "bob", "group-1", KEY_HEX)
        .await
        .unwrap();
    assert_eq!(s.applied, 1);
    let _ = env;
    id
}

/// The journal mode stored in the file, read without setting one.
async fn stored_journal_mode(path: &std::path::Path, key_hex: &str) -> String {
    use sqlx::{ConnectOptions, Row};
    let copy_dir = tempfile::tempdir().unwrap();
    let copy = copy_dir.path().join("copy.db");
    std::fs::copy(path, &copy).unwrap();
    let opts = crate::persistence::sqlcipher_guard::keyed(
        crate::providers::utils::quiet_connect_options().filename(&copy),
        key_hex,
    )
    .unwrap();
    let mut conn = opts.connect().await.unwrap();
    let row = sqlx::query("PRAGMA journal_mode")
        .fetch_one(&mut conn)
        .await
        .unwrap();
    row.get::<String, _>(0).to_lowercase()
}

// --- write side ------------------------------------------------------------

#[tokio::test]
async fn i657_no_wal_shm_or_tmp_file_is_left_in_the_sync_folder() {
    let env = env().await;
    let path = sync_file_path(env.shared(), "group-1", "doc-1");
    write_sync_file(
        &path,
        KEY_HEX,
        &doc("doc-1", "alice", "2026-12-01T10:00:00+00:00", "v1"),
    )
    .await
    .unwrap();
    let perms = permission_sync_file_path(env.shared(), "group-1", "doc-1");
    write_permissions_sync_file(&perms, KEY_HEX, &[grant("bob", "read")])
        .await
        .unwrap();
    // A reader on another install opens the files too.
    read_sync_file(&path, KEY_HEX).await.unwrap();
    read_permissions_sync_file(&perms, KEY_HEX).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    // A file left in WAL mode makes every later reader create -wal and -shm
    // beside it, so the mode stored in each file must be a rollback journal.
    for p in [&path, &perms] {
        assert_eq!(stored_journal_mode(p, KEY_HEX).await, "delete", "{p:?}");
    }
    assert_eq!(
        names_under(env.shared.path()),
        vec!["doc-1.qrsync".to_string(), "doc-1.qrsync".to_string()],
        "only the two sync files may be in the shared folder"
    );
}

#[tokio::test]
async fn i657_a_failed_manifest_write_keeps_the_previous_manifest() {
    let env = env().await;
    let perms = permission_sync_file_path(env.shared(), "group-1", "doc-1");
    write_permissions_sync_file(&perms, KEY_HEX, &[grant("bob", "read")])
        .await
        .unwrap();
    // The same grantee twice breaks the primary key on the second INSERT,
    // after the DELETE: a crash between the two, in effect.
    let broken = [grant("carol", "write"), grant("carol", "read")];
    assert!(write_permissions_sync_file(&perms, KEY_HEX, &broken)
        .await
        .is_err());
    let now = read_permissions_sync_file(&perms, KEY_HEX).await.unwrap();
    assert_eq!(now.len(), 1, "the previous manifest must still be there");
    assert_eq!(now[0].persona_id, "bob");
}

#[tokio::test]
async fn i657_net1_a_file_from_before_a_key_rotation_is_replaced() {
    let env = env().await;
    let path = sync_file_path(env.shared(), "group-1", "doc-1");
    write_sync_file(
        &path,
        KEY_HEX,
        &doc("doc-1", "alice", "2026-12-01T10:00:00+00:00", "v1"),
    )
    .await
    .unwrap();
    write_sync_file(
        &path,
        NEW_KEY_HEX,
        &doc("doc-1", "alice", "2026-12-02T10:00:00+00:00", "v2"),
    )
    .await
    .expect("a push after a key rotation must replace the old-key file");
    let read = read_sync_file(&path, NEW_KEY_HEX).await.unwrap();
    assert_eq!(read.content, "v2");
}

#[cfg(unix)]
#[tokio::test]
async fn i657_s3_a_symlinked_sync_file_does_not_write_through_to_its_target() {
    let env = env().await;
    let victim_dir = tempfile::tempdir().unwrap();
    let victim = victim_dir.path().join("victim.txt");
    // Empty, so SQLite would happily turn it into a database.
    std::fs::write(&victim, b"").unwrap();
    let path = sync_file_path(env.shared(), "group-1", "doc-1");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&victim, &path).unwrap();
    let _ = write_sync_file(
        &path,
        KEY_HEX,
        &doc("doc-1", "alice", "2026-12-01T10:00:00+00:00", "v1"),
    )
    .await;
    assert!(
        std::fs::read(&victim).unwrap().is_empty(),
        "the file the link points to must not be written"
    );
}

// --- pull side -------------------------------------------------------------

#[tokio::test]
async fn i657_a_file_whose_id_differs_from_its_name_is_not_applied() {
    let env = env().await;
    let path = sync_file_path(env.shared(), "group-1", "doc-A");
    write_sync_file(
        &path,
        KEY_HEX,
        &doc("doc-B", "alice", "2026-12-01T10:00:00+00:00", "v1"),
    )
    .await
    .unwrap();
    let s = pull_if_newer(&CTX, "bob", "group-1", KEY_HEX)
        .await
        .unwrap();
    assert_eq!(s.applied, 0);
    for id in ["doc-A", "doc-B"] {
        assert!(
            group_store::get_document_unchecked("bob", "group-1", KEY_HEX, id)
                .await
                .unwrap()
                .is_none()
        );
    }
}

#[tokio::test]
async fn i657_a_forged_owner_change_is_not_applied() {
    let env = env().await;
    let id = alice_shares_a_document(&env).await;
    let path = sync_file_path(env.shared(), "group-1", &id);
    let local = group_store::get_document_unchecked("bob", "group-1", KEY_HEX, &id)
        .await
        .unwrap()
        .unwrap();
    // Newer than Bob's copy and not in the future: only the owner differs.
    let later = (chrono::DateTime::parse_from_rfc3339(&local.updated_at).unwrap()
        + chrono::Duration::milliseconds(1))
    .to_rfc3339();
    write_sync_file(&path, KEY_HEX, &doc(&id, "carol", &later, "forged"))
        .await
        .unwrap();
    let s = pull_if_newer(&CTX, "bob", "group-1", KEY_HEX)
        .await
        .unwrap();
    assert_eq!(s.applied, 0);
    let local = group_store::get_document_unchecked("bob", "group-1", KEY_HEX, &id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(local.owner_persona_id, "alice");
    assert_eq!(local.content, "v1");
}

#[tokio::test]
async fn i657_a_far_future_timestamp_is_not_applied() {
    let env = env().await;
    let id = alice_shares_a_document(&env).await;
    let path = sync_file_path(env.shared(), "group-1", &id);
    let future = (chrono::Utc::now() + chrono::Duration::days(1)).to_rfc3339();
    write_sync_file(
        &path,
        KEY_HEX,
        &doc(&id, "alice", &future, "from the future"),
    )
    .await
    .unwrap();
    let s = pull_if_newer(&CTX, "bob", "group-1", KEY_HEX)
        .await
        .unwrap();
    assert_eq!(s.applied, 0);

    // A brand-new document with a far-future time is refused too: once
    // stored, nothing newer could ever replace it.
    let new_path = sync_file_path(env.shared(), "group-1", "doc-new");
    write_sync_file(&new_path, KEY_HEX, &doc("doc-new", "alice", &future, "x"))
        .await
        .unwrap();
    pull_if_newer(&CTX, "bob", "group-1", KEY_HEX)
        .await
        .unwrap();
    assert!(
        group_store::get_document_unchecked("bob", "group-1", KEY_HEX, "doc-new")
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn i657_times_are_compared_as_instants_not_strings() {
    let env = env().await;
    let id = alice_shares_a_document(&env).await;
    let path = sync_file_path(env.shared(), "group-1", &id);
    let local = group_store::get_document_unchecked("bob", "group-1", KEY_HEX, &id)
        .await
        .unwrap()
        .unwrap();
    let local_at = chrono::DateTime::parse_from_rfc3339(&local.updated_at).unwrap();
    // One second later, written with a -01:00 offset, so the string sorts
    // before the local one.
    let tz = chrono::FixedOffset::west_opt(3600).unwrap();
    let later = (local_at + chrono::Duration::seconds(1))
        .with_timezone(&tz)
        .to_rfc3339();
    assert!(later.as_str() < local.updated_at.as_str());
    write_sync_file(&path, KEY_HEX, &doc(&id, "alice", &later, "v2"))
        .await
        .unwrap();
    let s = pull_if_newer(&CTX, "bob", "group-1", KEY_HEX)
        .await
        .unwrap();
    assert_eq!(s.applied, 1, "a later instant must be applied");
    let now = group_store::get_document_unchecked("bob", "group-1", KEY_HEX, &id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(now.content, "v2");
}

#[tokio::test]
async fn i657_an_unparseable_timestamp_is_not_applied() {
    let env = env().await;
    let path = sync_file_path(env.shared(), "group-1", "doc-x");
    write_sync_file(&path, KEY_HEX, &doc("doc-x", "alice", "zzzz", "x"))
        .await
        .unwrap();
    let s = pull_if_newer(&CTX, "bob", "group-1", KEY_HEX)
        .await
        .unwrap();
    assert_eq!(s.applied, 0);
}

#[tokio::test]
async fn i657_l17_an_oversized_sync_file_is_skipped_unread() {
    let env = env().await;
    let path = sync_file_path(env.shared(), "group-1", "doc-big");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let f = std::fs::File::create(&path).unwrap();
    f.set_len(MAX_SYNC_FILE_BYTES + 1).unwrap();
    drop(f);
    let s = pull_if_newer(&CTX, "bob", "group-1", KEY_HEX)
        .await
        .unwrap();
    assert_eq!(s.applied, 0);
    assert_eq!(s.skipped, 1);
    assert!(
        matches!(
            read_sync_file(&path, KEY_HEX).await,
            Err(GroupSyncError::Refused("larger than a sync file may be"))
        ),
        "refused for its size, not for failing to open"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn i657_l17_a_symlinked_sync_file_is_not_read() {
    let env = env().await;
    // A valid sync file outside the shared folder, linked in.
    let outside = tempfile::tempdir().unwrap();
    let real = outside.path().join("doc-l.qrsync");
    write_sync_file(
        &real,
        KEY_HEX,
        &doc("doc-l", "alice", "2026-12-01T10:00:00+00:00", "x"),
    )
    .await
    .unwrap();
    let path = sync_file_path(env.shared(), "group-1", "doc-l");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&real, &path).unwrap();
    let s = pull_if_newer(&CTX, "bob", "group-1", KEY_HEX)
        .await
        .unwrap();
    assert_eq!(s.applied, 0);
}

#[tokio::test]
async fn i657_l17_reading_never_changes_the_sync_file() {
    let env = env().await;
    let path = sync_file_path(env.shared(), "group-1", "doc-1");
    write_sync_file(
        &path,
        KEY_HEX,
        &doc("doc-1", "alice", "2026-12-01T10:00:00+00:00", "v1"),
    )
    .await
    .unwrap();
    let before = std::fs::read(&path).unwrap();
    read_sync_file(&path, KEY_HEX).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[tokio::test]
async fn i657_a_wal_mode_file_from_an_older_version_can_still_be_read() {
    use sqlx::ConnectOptions;
    let env = env().await;
    let path = sync_file_path(env.shared(), "group-1", "doc-old");
    // The old writer: the default options, WAL unless network storage.
    let mut conn = crate::providers::utils::connect_options_encrypted(&path, KEY_HEX)
        .unwrap()
        .connect()
        .await
        .unwrap();
    let d = doc("doc-old", "alice", "2026-12-01T10:00:00+00:00", "old");
    fill_sync_file(&mut conn, &d).await.unwrap();
    sqlx::Connection::close(conn).await.unwrap();
    assert_eq!(stored_journal_mode(&path, KEY_HEX).await, "wal");
    let read = read_sync_file(&path, KEY_HEX).await.unwrap();
    assert_eq!(read.content, "old");
    assert_eq!(
        names_under(env.shared.path()),
        vec!["doc-old.qrsync".to_string()],
        "reading must not create -wal or -shm beside the file"
    );
}

#[tokio::test]
async fn i657_the_store_never_changes_an_existing_owner() {
    let env = env().await;
    let id = alice_shares_a_document(&env).await;
    group_store::apply_synced_document(
        "bob",
        "group-1",
        KEY_HEX,
        &group_store::SyncedDocumentFields {
            document_id: &id,
            title: "t",
            content: "c",
            owner_persona_id: "carol",
            created_at: "2026-12-01T10:00:00+00:00",
            updated_at: "2026-12-01T10:00:00+00:00",
            extra_metadata: "{}",
        },
    )
    .await
    .unwrap();
    let local = group_store::get_document_unchecked("bob", "group-1", KEY_HEX, &id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(local.owner_persona_id, "alice");
}
