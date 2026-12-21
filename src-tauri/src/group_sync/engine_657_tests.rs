//! items.id=657 (handoff 5 task 25), with the riders NET-1, NET-6, S-3 and
//! L-17: group sync files are written atomically as fresh files with no
//! -wal or -shm beside them, the permissions manifest is all-or-nothing, and
//! a pulled file is checked before it is applied.

use super::*;
use crate::group_sync::engine_test_support::{member_id_for, signing_key_for};
use crate::group_sync::signed_files::{WireDocument, WireGrant, WireManifest};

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
    crate::group_sync::engine_test_support::seed_group(
        &CTX,
        "group-1",
        KEY_HEX,
        &["alice", "bob", "carol"],
    )
    .await;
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

/// A document file's content as `owner` (a test Persona) wrote it.
fn doc(id: &str, owner: &str, updated_at: &str, content: &str) -> WireDocument {
    WireDocument {
        id: id.to_string(),
        version: 1,
        title: "Budget".to_string(),
        content: content.to_string(),
        owner_member_id: member_id_for(owner),
        created_at: "2026-12-01T10:00:00+00:00".to_string(),
        updated_at: updated_at.to_string(),
        extra_metadata: "{}".to_string(),
    }
}

/// `d` signed by test Persona `signer`'s epoch-1 key.
fn sign_doc(signer: &str, d: &WireDocument) -> FileSignature {
    let key = signing_key_for(&CTX, "group-1", signer, 1);
    FileSignature {
        signer_member_id: member_id_for(signer),
        signer_epoch: 1,
        signature: signed_files::sign(&key, &signed_files::document_bytes("group-1", d)),
    }
}

/// Write `d` to `path` signed by its own owner.
async fn write_signed(path: &std::path::Path, key_hex: &str, d: &WireDocument, signer: &str) {
    write_sync_file(path, key_hex, d, &sign_doc(signer, d))
        .await
        .unwrap();
}

fn grant(persona: &str, tier: &str) -> WireGrant {
    WireGrant {
        member_id: member_id_for(persona),
        tier: tier.to_string(),
        granted_at: "2026-12-01T10:00:00+00:00".to_string(),
    }
}

fn manifest(doc_id: &str, owner: &str, version: u64, grants: Vec<WireGrant>) -> WireManifest {
    WireManifest {
        document_id: doc_id.to_string(),
        version,
        owner_member_id: member_id_for(owner),
        grants,
    }
}

fn sign_manifest(signer: &str, m: &WireManifest) -> FileSignature {
    let key = signing_key_for(&CTX, "group-1", signer, 1);
    FileSignature {
        signer_member_id: member_id_for(signer),
        signer_epoch: 1,
        signature: signed_files::sign(&key, &signed_files::manifest_bytes("group-1", m)),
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
    write_signed(
        &path,
        KEY_HEX,
        &doc("doc-1", "alice", "2026-12-01T10:00:00+00:00", "v1"),
        "alice",
    )
    .await;
    let perms = permission_sync_file_path(env.shared(), "group-1", "doc-1");
    let m = manifest("doc-1", "alice", 1, vec![grant("bob", "read_only")]);
    write_permissions_sync_file(&perms, KEY_HEX, &m, &sign_manifest("alice", &m))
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
    let first = manifest("doc-1", "alice", 1, vec![grant("bob", "read_only")]);
    write_permissions_sync_file(&perms, KEY_HEX, &first, &sign_manifest("alice", &first))
        .await
        .unwrap();
    // The same grantee twice breaks the primary key on the second INSERT,
    // after the DELETE: a crash between the two, in effect.
    let broken = manifest(
        "doc-1",
        "alice",
        2,
        vec![grant("carol", "write"), grant("carol", "read_only")],
    );
    assert!(write_permissions_sync_file(
        &perms,
        KEY_HEX,
        &broken,
        &sign_manifest("alice", &broken)
    )
    .await
    .is_err());
    let (now, _) = read_permissions_sync_file(&perms, KEY_HEX).await.unwrap();
    assert_eq!(
        now.grants.len(),
        1,
        "the previous manifest must still be there"
    );
    assert_eq!(now.grants[0].member_id, member_id_for("bob"));
    assert_eq!(now.version, 1);
}

#[tokio::test]
async fn i657_net1_a_file_from_before_a_key_rotation_is_replaced() {
    let env = env().await;
    let path = sync_file_path(env.shared(), "group-1", "doc-1");
    write_signed(
        &path,
        KEY_HEX,
        &doc("doc-1", "alice", "2026-12-01T10:00:00+00:00", "v1"),
        "alice",
    )
    .await;
    let v2 = doc("doc-1", "alice", "2026-12-02T10:00:00+00:00", "v2");
    write_sync_file(&path, NEW_KEY_HEX, &v2, &sign_doc("alice", &v2))
        .await
        .expect("a push after a key rotation must replace the old-key file");
    let (read, _) = read_sync_file(&path, NEW_KEY_HEX).await.unwrap();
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
    let d = doc("doc-1", "alice", "2026-12-01T10:00:00+00:00", "v1");
    let _ = write_sync_file(&path, KEY_HEX, &d, &sign_doc("alice", &d)).await;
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
    write_signed(
        &path,
        KEY_HEX,
        &doc("doc-B", "alice", "2026-12-01T10:00:00+00:00", "v1"),
        "alice",
    )
    .await;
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
    let mut forged = doc(&id, "carol", &later, "forged");
    forged.version = 2;
    write_signed(&path, KEY_HEX, &forged, "carol").await;
    let s = pull_if_newer(&CTX, "bob", "group-1", KEY_HEX)
        .await
        .unwrap();
    assert_eq!(s.applied, 0);
    let local = group_store::get_document_unchecked("bob", "group-1", KEY_HEX, &id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(local.owner_persona_id, member_id_for("alice"));
    assert_eq!(local.content, "v1");
}

#[tokio::test]
async fn i657_a_far_future_timestamp_is_not_applied() {
    let env = env().await;
    let id = alice_shares_a_document(&env).await;
    let path = sync_file_path(env.shared(), "group-1", &id);
    let future = (chrono::Utc::now() + chrono::Duration::days(1)).to_rfc3339();
    let mut d = doc(&id, "alice", &future, "from the future");
    d.version = 2;
    write_signed(&path, KEY_HEX, &d, "alice").await;
    let s = pull_if_newer(&CTX, "bob", "group-1", KEY_HEX)
        .await
        .unwrap();
    assert_eq!(s.applied, 0);

    // A brand-new document with a far-future time is refused too: once
    // stored, nothing newer could ever replace it.
    let new_path = sync_file_path(env.shared(), "group-1", "doc-new");
    write_signed(
        &new_path,
        KEY_HEX,
        &doc("doc-new", "alice", &future, "x"),
        "alice",
    )
    .await;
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
    let mut d = doc(&id, "alice", &later, "v2");
    d.version = 2;
    write_signed(&path, KEY_HEX, &d, "alice").await;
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
    write_signed(&path, KEY_HEX, &doc("doc-x", "alice", "zzzz", "x"), "alice").await;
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
    write_signed(
        &real,
        KEY_HEX,
        &doc("doc-l", "alice", "2026-12-01T10:00:00+00:00", "x"),
        "alice",
    )
    .await;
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
    write_signed(
        &path,
        KEY_HEX,
        &doc("doc-1", "alice", "2026-12-01T10:00:00+00:00", "v1"),
        "alice",
    )
    .await;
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
    fill_sync_file(&mut conn, &d, &sign_doc("alice", &d))
        .await
        .unwrap();
    sqlx::Connection::close(conn).await.unwrap();
    assert_eq!(stored_journal_mode(&path, KEY_HEX).await, "wal");
    let (read, _) = read_sync_file(&path, KEY_HEX).await.unwrap();
    assert_eq!(read.content, "old");
    assert_eq!(
        names_under(env.shared.path()),
        vec!["doc-old.qrsync".to_string()],
        "reading must not create -wal or -shm beside the file"
    );
}

/// items.id=660: the store writes the owner it is given (a transfer or an
/// admin claim is a real change), and the version with it. Whether a file may
/// change the owner is decided by the engine, from the file's signature: see
/// i657_a_forged_owner_change_is_not_applied and the U4 tests.
#[tokio::test]
async fn i660_the_store_writes_the_owner_and_version_it_is_given() {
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
            version: 7,
        },
    )
    .await
    .unwrap();
    let local = group_store::get_document_unchecked("bob", "group-1", KEY_HEX, &id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(local.owner_persona_id, "carol");
    let (v, _) = group_store::get_document_versions("bob", "group-1", KEY_HEX, &id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(v, 7);
}

// --- items.id=660 U2 and U3: signed documents and manifests -----------------

async fn also_sync(env: &Env, persona: &str) {
    settings_store::set_group_sync_folder(&CTX, persona, "group-1", env.shared())
        .await
        .unwrap();
}

async fn pulled(persona: &str) -> PullSummary {
    pull_if_newer(&CTX, persona, "group-1", KEY_HEX)
        .await
        .unwrap()
}

async fn pulled_manifests(persona: &str) -> PullSummary {
    pull_permissions_if_newer(&CTX, persona, "group-1", KEY_HEX)
        .await
        .unwrap()
}

async fn content_of(persona: &str, id: &str) -> Option<String> {
    group_store::get_document_unchecked(persona, "group-1", KEY_HEX, id)
        .await
        .unwrap()
        .map(|d| d.content)
}

/// An id and key for a member nobody has pinned.
fn mallory() -> (String, ed25519_dalek::SigningKey) {
    (
        "e".repeat(32),
        ed25519_dalek::SigningKey::from_bytes(&[7u8; 32]),
    )
}

fn sign_as(member: &str, key: &ed25519_dalek::SigningKey, d: &WireDocument) -> FileSignature {
    FileSignature {
        signer_member_id: member.to_owned(),
        signer_epoch: 1,
        signature: signed_files::sign(key, &signed_files::document_bytes("group-1", d)),
    }
}

/// R42-3, inverted. A permissions manifest written by someone who does not own
/// the document is NOT applied: Bob keeps his access and his grants.
#[tokio::test]
async fn r42_3_a_manifest_written_by_someone_other_than_the_owner_is_refused() {
    let env = env().await;
    let id = alice_shares_a_document(&env).await;
    grant_and_push_permission(&CTX, "alice", "group-1", KEY_HEX, &id, "bob", "read_only")
        .await
        .unwrap();
    assert_eq!(pulled_manifests("bob").await.applied, 1);
    assert!(group_store::get_document("bob", "group-1", KEY_HEX, &id)
        .await
        .is_ok());

    let path = sync_permissions_dir(env.shared(), "group-1").join(format!("{id}.qrsync"));
    // Carol, who holds the group key, writes one claiming Alice as owner and
    // one naming herself. Both carry a higher version and a valid signature.
    for owner in ["alice", "carol"] {
        let m = manifest(&id, owner, 9, vec![grant("carol", "write")]);
        write_permissions_sync_file(&path, KEY_HEX, &m, &sign_manifest("carol", &m))
            .await
            .unwrap();
        assert_eq!(pulled_manifests("bob").await.applied, 0, "owner {owner}");
    }
    let grants = group_store::list_permissions_for_document("bob", "group-1", KEY_HEX, &id)
        .await
        .unwrap();
    let set: Vec<(String, String)> = grants.into_iter().map(|g| (g.persona_id, g.tier)).collect();
    assert_eq!(set, vec![("bob".to_string(), "read_only".to_string())]);
    assert!(group_store::get_document("bob", "group-1", KEY_HEX, &id)
        .await
        .is_ok());
}

#[tokio::test]
async fn an_old_manifest_replayed_after_a_revoke_is_not_applied() {
    let env = env().await;
    let id = alice_shares_a_document(&env).await;
    grant_and_push_permission(&CTX, "alice", "group-1", KEY_HEX, &id, "bob", "write")
        .await
        .unwrap();
    pulled_manifests("bob").await;
    let path = sync_permissions_dir(env.shared(), "group-1").join(format!("{id}.qrsync"));
    let old = std::fs::read(&path).unwrap();

    revoke_and_push_permission(&CTX, "alice", "group-1", KEY_HEX, &id, "bob")
        .await
        .unwrap();
    assert_eq!(pulled_manifests("bob").await.applied, 1);
    assert!(
        group_store::update_document("bob", "group-1", KEY_HEX, &id, "x")
            .await
            .is_err()
    );

    // The earlier, validly signed manifest is put back.
    std::fs::write(&path, old).unwrap();
    assert_eq!(pulled_manifests("bob").await.applied, 0);
    assert!(
        group_store::update_document("bob", "group-1", KEY_HEX, &id, "x")
            .await
            .is_err(),
        "the revoked grant must not come back"
    );
}

#[tokio::test]
async fn a_manifest_moved_to_another_documents_file_name_is_refused() {
    let env = env().await;
    let one = alice_shares_a_document(&env).await;
    let two = create_and_push_document(&CTX, "alice", "group-1", KEY_HEX, "alice", "Two", "t")
        .await
        .unwrap();
    pulled("bob").await;
    grant_and_push_permission(&CTX, "alice", "group-1", KEY_HEX, &one, "bob", "write")
        .await
        .unwrap();
    assert_eq!(pulled_manifests("bob").await.applied, 1, "the honest one");
    let dir = sync_permissions_dir(env.shared(), "group-1");
    std::fs::copy(
        dir.join(format!("{one}.qrsync")),
        dir.join(format!("{two}.qrsync")),
    )
    .unwrap();
    assert_eq!(pulled_manifests("bob").await.applied, 0);
    assert!(
        group_store::update_document("bob", "group-1", KEY_HEX, &two, "x")
            .await
            .is_err()
    );
}

#[tokio::test]
async fn a_tampered_manifest_is_refused() {
    let env = env().await;
    let id = alice_shares_a_document(&env).await;
    let path = sync_permissions_dir(env.shared(), "group-1").join(format!("{id}.qrsync"));
    let honest = manifest(&id, "alice", 1, vec![grant("bob", "read_only")]);
    let sig = sign_manifest("alice", &honest);
    let widened = manifest(&id, "alice", 1, vec![grant("bob", "write")]);
    write_permissions_sync_file(&path, KEY_HEX, &widened, &sig)
        .await
        .unwrap();
    assert_eq!(pulled_manifests("bob").await.applied, 0);
}

#[tokio::test]
async fn an_unknown_signer_is_held_and_other_files_are_unaffected() {
    let env = env().await;
    let good = alice_shares_a_document(&env).await;
    let (m, key) = mallory();
    let doc_m = format!("{m}-m");
    let mut d = doc(
        &doc_m,
        "alice",
        "2026-12-01T10:00:00+00:00",
        "from a stranger",
    );
    d.owner_member_id = m.clone();
    let path = sync_file_path(env.shared(), "group-1", &doc_m);
    write_sync_file(&path, KEY_HEX, &d, &sign_as(&m, &key, &d))
        .await
        .unwrap();
    let before = std::fs::read(&path).unwrap();
    // A second good document from Alice, after the held one.
    let two = create_and_push_document(&CTX, "alice", "group-1", KEY_HEX, "alice", "Two", "two")
        .await
        .unwrap();

    let s = pulled("bob").await;
    assert_eq!(s.applied, 1, "the good document is applied: {s:?}");
    // Skipped: the stranger's file (held) and the document Bob already has.
    assert_eq!(s.skipped, 2, "{s:?}");
    assert_eq!(content_of("bob", &doc_m).await, None);
    assert_eq!(content_of("bob", &two).await.as_deref(), Some("two"));
    assert!(content_of("bob", &good).await.is_some());
    assert_eq!(
        std::fs::read(&path).unwrap(),
        before,
        "the file is untouched"
    );

    // Held, not discarded: once the member is pinned the same file applies.
    let mut conn = group_store::open_group_db("bob", "group-1", KEY_HEX)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO group_members (member_id, key_epoch, signing_public_key, status,
            added_by_member_id, is_admin, first_seen_at)
         VALUES (?, 1, ?, 'active', ?, 0, 't')",
    )
    .bind(&m)
    .bind(key.verifying_key().to_bytes().to_vec())
    .bind(member_id_for("alice"))
    .execute(&mut conn)
    .await
    .unwrap();
    drop(conn);
    assert_eq!(pulled("bob").await.applied, 1);
    assert_eq!(
        content_of("bob", &doc_m).await.as_deref(),
        Some("from a stranger")
    );
}

#[tokio::test]
async fn a_document_changed_after_it_was_signed_is_refused() {
    let env = env().await;
    let path = sync_file_path(env.shared(), "group-1", "doc-t");
    let honest = doc("doc-t", "alice", "2026-12-01T10:00:00+00:00", "honest");
    let sig = sign_doc("alice", &honest);
    let mut changed = honest.clone();
    changed.content = "changed".into();
    write_sync_file(&path, KEY_HEX, &changed, &sig)
        .await
        .unwrap();
    assert_eq!(pulled("bob").await.applied, 0);
    assert_eq!(content_of("bob", "doc-t").await, None);
}

#[tokio::test]
async fn a_new_document_must_be_signed_by_its_own_owner() {
    let env = env().await;
    let path = sync_file_path(env.shared(), "group-1", "doc-o");
    // Carol signs a document that names Alice as owner.
    write_signed(
        &path,
        KEY_HEX,
        &doc("doc-o", "alice", "2026-12-01T10:00:00+00:00", "x"),
        "carol",
    )
    .await;
    assert_eq!(pulled("bob").await.applied, 0);
    assert_eq!(content_of("bob", "doc-o").await, None);
}

#[tokio::test]
async fn a_file_signed_for_another_group_is_refused() {
    let env = env().await;
    let path = sync_file_path(env.shared(), "group-1", "doc-g");
    let d = doc("doc-g", "alice", "2026-12-01T10:00:00+00:00", "x");
    let key = signing_key_for(&CTX, "group-1", "alice", 1);
    let sig = FileSignature {
        signer_member_id: member_id_for("alice"),
        signer_epoch: 1,
        signature: signed_files::sign(&key, &signed_files::document_bytes("group-2", &d)),
    };
    write_sync_file(&path, KEY_HEX, &d, &sig).await.unwrap();
    assert_eq!(pulled("bob").await.applied, 0);
}

/// R42-3's content half: a replayed or rolled-back document is not applied,
/// even though it is validly signed.
#[tokio::test]
async fn a_lower_or_equal_version_is_not_applied() {
    let env = env().await;
    let id = alice_shares_a_document(&env).await;
    update_and_push_document(&CTX, "alice", "group-1", KEY_HEX, &id, "v2")
        .await
        .unwrap();
    assert_eq!(pulled("bob").await.applied, 1);
    assert_eq!(content_of("bob", &id).await.as_deref(), Some("v2"));
    let path = sync_file_path(env.shared(), "group-1", &id);
    let later = (chrono::Utc::now() - chrono::Duration::seconds(1)).to_rfc3339();

    // Version 1 again, and version 2 with other content: both validly signed.
    let mut old = doc(&id, "alice", &later, "v1 again");
    old.version = 1;
    write_signed(&path, KEY_HEX, &old, "alice").await;
    assert_eq!(pulled("bob").await.applied, 0);
    let mut same = doc(&id, "alice", &later, "same version, other content");
    same.version = 2;
    write_signed(&path, KEY_HEX, &same, "alice").await;
    assert_eq!(pulled("bob").await.applied, 0);
    assert_eq!(content_of("bob", &id).await.as_deref(), Some("v2"));

    let mut next = doc(&id, "alice", &later, "v3");
    next.version = 3;
    write_signed(&path, KEY_HEX, &next, "alice").await;
    assert_eq!(pulled("bob").await.applied, 1);
}

#[tokio::test]
async fn a_removed_members_file_counts_only_if_signed_before_the_removal() {
    let env = env().await;
    also_sync(&env, "carol").await;
    let id = create_and_push_document(&CTX, "carol", "group-1", KEY_HEX, "carol", "C", "early")
        .await
        .unwrap();
    // Bob learned of Carol's removal at a fixed time.
    crate::group_sync::engine_test_support::mark_removed(
        "bob",
        "group-1",
        KEY_HEX,
        &member_id_for("carol"),
        "2026-12-10T00:00:00+00:00",
    )
    .await;
    let path = sync_file_path(env.shared(), "group-1", &id);

    let mut late = doc(
        &id,
        "carol",
        &chrono::Utc::now().to_rfc3339(),
        "after removal",
    );
    late.version = 2;
    write_signed(&path, KEY_HEX, &late, "carol").await;
    assert_eq!(
        pulled("bob").await.applied,
        0,
        "signed after the removal: refused"
    );
    assert_eq!(content_of("bob", &id).await, None);

    let mut early = doc(&id, "carol", "2026-12-05T00:00:00+00:00", "before removal");
    early.version = 2;
    write_signed(&path, KEY_HEX, &early, "carol").await;
    assert_eq!(
        pulled("bob").await.applied,
        1,
        "signed before the removal: still verifies"
    );
}

#[tokio::test]
async fn a_group_with_no_signed_roster_is_not_pushed() {
    let env = env().await;
    // Dave has a group.db but no member identity (made before signed rosters).
    settings_store::set_group_sync_folder(&CTX, "dave", "group-1", env.shared())
        .await
        .unwrap();
    let id = create_and_push_document(&CTX, "dave", "group-1", KEY_HEX, "dave", "D", "local only")
        .await
        .expect("the local write succeeds");
    assert!(group_store::get_document("dave", "group-1", KEY_HEX, &id)
        .await
        .is_ok());
    assert!(
        !sync_file_path(env.shared(), "group-1", &id).exists(),
        "nothing is signed, so nothing is written to the shared folder"
    );
}

// --- items.id=660 U4: owner transfer and admin claim ------------------------

#[tokio::test]
async fn the_owner_hands_a_document_to_a_member_and_every_install_follows() {
    let env = env().await;
    also_sync(&env, "carol").await;
    let id = alice_shares_a_document(&env).await;
    pulled("carol").await;

    transfer_and_push_owner(
        &CTX,
        "alice",
        "group-1",
        KEY_HEX,
        &id,
        &member_id_for("carol"),
    )
    .await
    .unwrap();
    assert_eq!(pulled("bob").await.applied, 1);
    assert_eq!(pulled("carol").await.applied, 1);
    let at = |p: &'static str| {
        let id = id.clone();
        async move {
            group_store::get_document_unchecked(p, "group-1", KEY_HEX, &id)
                .await
                .unwrap()
                .unwrap()
                .owner_persona_id
        }
    };
    assert_eq!(at("bob").await, member_id_for("carol"));
    assert_eq!(at("carol").await, "carol", "Carol sees herself as owner");
    assert_eq!(at("alice").await, member_id_for("carol"));

    // The new owner edits and pushes, and others accept it.
    update_and_push_document(&CTX, "carol", "group-1", KEY_HEX, &id, "by carol")
        .await
        .unwrap();
    assert_eq!(pulled("bob").await.applied, 1);
    assert_eq!(content_of("bob", &id).await.as_deref(), Some("by carol"));

    // The old owner can no longer sign it back: her file is refused.
    let path = sync_file_path(env.shared(), "group-1", &id);
    let mut back = doc(
        &id,
        "alice",
        &(chrono::Utc::now() - chrono::Duration::seconds(1)).to_rfc3339(),
        "taken back",
    );
    back.version = 99;
    write_signed(&path, KEY_HEX, &back, "alice").await;
    assert_eq!(pulled("bob").await.applied, 0);
    assert_eq!(content_of("bob", &id).await.as_deref(), Some("by carol"));
}

#[tokio::test]
async fn a_transfer_to_a_stranger_or_to_oneself_is_refused() {
    let env = env().await;
    let id = alice_shares_a_document(&env).await;
    let (m, _) = mallory();
    for target in [m, member_id_for("alice")] {
        let r = transfer_and_push_owner(&CTX, "alice", "group-1", KEY_HEX, &id, &target).await;
        assert!(matches!(r, Err(GroupSyncError::Refused(_))), "{r:?}");
    }
    // Not the owner: Bob cannot hand it on.
    let r = transfer_and_push_owner(
        &CTX,
        "bob",
        "group-1",
        KEY_HEX,
        &id,
        &member_id_for("carol"),
    )
    .await;
    assert!(r.is_err(), "{r:?}");
    let doc = group_store::get_document_unchecked("alice", "group-1", KEY_HEX, &id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(doc.owner_persona_id, "alice");
}

#[tokio::test]
async fn a_member_cannot_take_a_document_by_signing_it_over_to_themselves() {
    let env = env().await;
    let id = alice_shares_a_document(&env).await;
    let path = sync_file_path(env.shared(), "group-1", &id);
    let mut grab = doc(
        &id,
        "carol",
        &(chrono::Utc::now() - chrono::Duration::seconds(1)).to_rfc3339(),
        "mine now",
    );
    grab.version = 5;
    write_signed(&path, KEY_HEX, &grab, "carol").await;
    assert_eq!(pulled("bob").await.applied, 0);
    assert_eq!(content_of("bob", &id).await.as_deref(), Some("v1"));
}

#[tokio::test]
async fn the_admin_takes_a_removed_members_document_and_others_accept_it() {
    let env = env().await;
    also_sync(&env, "carol").await;
    let id = create_and_push_document(&CTX, "carol", "group-1", KEY_HEX, "carol", "C", "carol's")
        .await
        .unwrap();
    pulled("alice").await;
    pulled("bob").await;
    let carol = member_id_for("carol");

    // Not removed yet: the admin may not claim it, and a claim file is refused.
    let r = claim_document_as_admin(&CTX, "alice", "group-1", KEY_HEX, &id).await;
    assert!(matches!(r, Err(GroupSyncError::Refused(_))), "{r:?}");

    for who in ["alice", "bob"] {
        crate::group_sync::engine_test_support::mark_removed(
            who,
            "group-1",
            KEY_HEX,
            &carol,
            "2026-12-10T00:00:00+00:00",
        )
        .await;
    }
    // Bob, not the admin, may not claim.
    let r = claim_document_as_admin(&CTX, "bob", "group-1", KEY_HEX, &id).await;
    assert!(r.is_err(), "{r:?}");

    claim_document_as_admin(&CTX, "alice", "group-1", KEY_HEX, &id)
        .await
        .unwrap();
    assert_eq!(pulled("bob").await.applied, 1);
    let owner = group_store::get_document_unchecked("bob", "group-1", KEY_HEX, &id)
        .await
        .unwrap()
        .unwrap()
        .owner_persona_id;
    assert_eq!(owner, member_id_for("alice"));
}

#[tokio::test]
async fn an_admin_claim_is_refused_while_the_owner_is_still_a_member() {
    let env = env().await;
    also_sync(&env, "carol").await;
    let id = create_and_push_document(&CTX, "carol", "group-1", KEY_HEX, "carol", "C", "carol's")
        .await
        .unwrap();
    pulled("bob").await;
    // Alice (the admin) signs a file taking Carol's document. Bob still has
    // Carol as an active member, so he refuses it.
    let path = sync_file_path(env.shared(), "group-1", &id);
    let mut claim = doc(
        &id,
        "alice",
        &(chrono::Utc::now() - chrono::Duration::seconds(1)).to_rfc3339(),
        "claimed",
    );
    claim.version = 5;
    write_signed(&path, KEY_HEX, &claim, "alice").await;
    assert_eq!(pulled("bob").await.applied, 0);
    assert_eq!(content_of("bob", &id).await.as_deref(), Some("carol's"));
}

#[test]
fn a_refused_file_is_logged_once_per_key_per_process() {
    let key = format!("test/{}", uuid::Uuid::new_v4());
    assert!(warn_once(key.clone(), "first"), "the first time is logged");
    assert!(
        !warn_once(key.clone(), "again"),
        "the same key is not logged again"
    );
    assert!(
        warn_once(format!("{key}/other"), "another file"),
        "another key is"
    );
}

/// HOLD, not refuse: an unknown signer is its own error, so the caller can
/// tell a file to wait for from a file that is bad.
#[tokio::test]
async fn an_unknown_signer_is_reported_as_held_not_as_refused() {
    let env = env().await;
    let (m, key) = mallory();
    let mut d = doc("doc-h", "alice", "2026-12-01T10:00:00+00:00", "x");
    d.owner_member_id = m.clone();
    let path = sync_file_path(env.shared(), "group-1", "doc-h");
    write_sync_file(&path, KEY_HEX, &d, &sign_as(&m, &key, &d))
        .await
        .unwrap();
    let r = apply_one_synced_file("bob", "group-1", KEY_HEX, &path).await;
    assert!(matches!(r, Err(GroupSyncError::UnknownSigner)), "{r:?}");
    // A bad signature from a KNOWN signer is a refusal.
    let known = doc("doc-r", "alice", "2026-12-01T10:00:00+00:00", "x");
    let sig = sign_doc("alice", &known);
    let mut changed = known.clone();
    changed.content = "y".into();
    let path = sync_file_path(env.shared(), "group-1", "doc-r");
    write_sync_file(&path, KEY_HEX, &changed, &sig)
        .await
        .unwrap();
    let r = apply_one_synced_file("bob", "group-1", KEY_HEX, &path).await;
    assert!(matches!(r, Err(GroupSyncError::Refused(_))), "{r:?}");
}

#[tokio::test]
async fn a_changed_signing_key_stops_the_push() {
    let env = env().await;
    // Alice's pinned key for her own member is no longer the one her data key derives.
    let mut conn = group_store::open_group_db("alice", "group-1", KEY_HEX)
        .await
        .unwrap();
    sqlx::query("UPDATE group_members SET signing_public_key = ? WHERE member_id = ?")
        .bind(vec![9u8; 32])
        .bind(member_id_for("alice"))
        .execute(&mut conn)
        .await
        .unwrap();
    drop(conn);
    let id = create_and_push_document(&CTX, "alice", "group-1", KEY_HEX, "alice", "A", "x")
        .await
        .expect("the local write still succeeds");
    assert!(!sync_file_path(env.shared(), "group-1", &id).exists());
    let r = load_signer(&CTX, "alice", "group-1", KEY_HEX).await;
    assert!(
        matches!(r, Err(GroupSyncError::SignerKeyChanged)),
        "a changed key must stop signing"
    );
}

#[tokio::test]
async fn a_group_with_no_member_identity_is_not_pulled_into() {
    let env = env().await;
    let id = alice_shares_a_document(&env).await;
    // Dave has no member identity in this group.
    let path = sync_file_path(env.shared(), "group-1", &id);
    let r = apply_one_synced_file("dave", "group-1", KEY_HEX, &path).await;
    assert!(matches!(r, Err(GroupSyncError::NoIdentity)), "{r:?}");
    assert_eq!(content_of("dave", &id).await, None);
}

/// One owner-change file, written by `signer` over `d`, pulled by `puller`.
async fn pulled_after_writing(
    env: &Env,
    puller: &str,
    id: &str,
    signer: &str,
    owner: &str,
    content: &str,
) -> (PullSummary, Option<String>) {
    let path = sync_file_path(env.shared(), "group-1", id);
    let at = (chrono::Utc::now() - chrono::Duration::seconds(1)).to_rfc3339();
    let mut d = doc(id, owner, &at, content);
    d.version = 50;
    write_signed(&path, KEY_HEX, &d, signer).await;
    let s = pulled(puller).await;
    (s, content_of(puller, id).await)
}

#[tokio::test]
async fn a_member_cannot_rewrite_a_document_that_still_names_its_real_owner() {
    let env = env().await;
    let id = alice_shares_a_document(&env).await;
    // Carol signs a new version that still says Alice is the owner.
    let (s, content) = pulled_after_writing(&env, "bob", &id, "carol", "alice", "by carol").await;
    assert_eq!(s.applied, 0);
    assert_eq!(content.as_deref(), Some("v1"));
}

#[tokio::test]
async fn the_owner_cannot_hand_a_document_to_someone_who_is_not_a_member() {
    let env = env().await;
    let id = alice_shares_a_document(&env).await;
    let (m, _) = mallory();
    let path = sync_file_path(env.shared(), "group-1", &id);
    let at = (chrono::Utc::now() - chrono::Duration::seconds(1)).to_rfc3339();
    let mut d = doc(&id, "alice", &at, "to a stranger");
    d.version = 50;
    d.owner_member_id = m;
    write_signed(&path, KEY_HEX, &d, "alice").await;
    assert_eq!(pulled("bob").await.applied, 0);
    assert_eq!(content_of("bob", &id).await.as_deref(), Some("v1"));
}

#[tokio::test]
async fn only_the_admin_may_take_a_removed_members_document() {
    let env = env().await;
    also_sync(&env, "carol").await;
    let id = create_and_push_document(&CTX, "carol", "group-1", KEY_HEX, "carol", "C", "carol's")
        .await
        .unwrap();
    pulled("alice").await;
    pulled("bob").await;
    for who in ["alice", "bob"] {
        crate::group_sync::engine_test_support::mark_removed(
            who,
            "group-1",
            KEY_HEX,
            &member_id_for("carol"),
            "2026-12-10T00:00:00+00:00",
        )
        .await;
    }
    // Bob is not the admin, and names himself owner.
    let (s, content) = pulled_after_writing(&env, "alice", &id, "bob", "bob", "bob takes it").await;
    assert_eq!(s.applied, 0);
    assert_eq!(content.as_deref(), Some("carol's"));
    // The admin may not hand it to someone else: she takes it herself or not at all.
    let (s, content) =
        pulled_after_writing(&env, "bob", &id, "alice", "bob", "alice assigns it").await;
    assert_eq!(s.applied, 0);
    assert_eq!(content.as_deref(), Some("carol's"));
    // The admin taking it herself is accepted.
    let (s, content) =
        pulled_after_writing(&env, "bob", &id, "alice", "alice", "alice's now").await;
    assert_eq!(s.applied, 1);
    assert_eq!(content.as_deref(), Some("alice's now"));
}

#[tokio::test]
async fn a_new_documents_id_must_start_with_its_owners_member_id() {
    let env = env().await;
    // Alice signs a new document under an id that does not carry her member id:
    // it is her file, but the id is one anybody could have written first.
    let path = sync_file_path(env.shared(), "group-1", "doc-plain");
    write_signed(
        &path,
        KEY_HEX,
        &doc("doc-plain", "alice", "2026-12-01T10:00:00+00:00", "x"),
        "alice",
    )
    .await;
    assert_eq!(pulled("bob").await.applied, 0);
    assert_eq!(content_of("bob", "doc-plain").await, None);
    // Carol cannot pre-empt Alice's real id: it names Alice, and Carol is not Alice.
    let alices = format!("{}-fixed", member_id_for("alice"));
    let path = sync_file_path(env.shared(), "group-1", &alices);
    let mut stolen = doc(&alices, "carol", "2026-12-01T10:00:00+00:00", "carol's");
    stolen.owner_member_id = member_id_for("carol");
    write_signed(&path, KEY_HEX, &stolen, "carol").await;
    assert_eq!(pulled("bob").await.applied, 0);
    assert_eq!(content_of("bob", &alices).await, None);
    // Alice's own file under that id applies.
    let real = doc(&alices, "alice", "2026-12-01T10:00:00+00:00", "alice's");
    write_signed(&path, KEY_HEX, &real, "alice").await;
    assert_eq!(pulled("bob").await.applied, 1);
    assert_eq!(content_of("bob", &alices).await.as_deref(), Some("alice's"));
}

#[tokio::test]
async fn a_document_made_in_a_signed_group_has_its_creators_member_id_in_its_id() {
    let _env = env().await;
    let id = create_and_push_document(&CTX, "alice", "group-1", KEY_HEX, "alice", "A", "x")
        .await
        .unwrap();
    assert!(
        signed_files::id_is_bound_to(&id, &member_id_for("alice")),
        "{id}"
    );
    assert!(!signed_files::id_is_bound_to(&id, &member_id_for("bob")));
    assert!(!signed_files::id_is_bound_to("abc", "abc"));
    assert!(!signed_files::id_is_bound_to("abc-", "abc"));
}

#[tokio::test]
async fn a_lower_version_is_said_once_not_applied() {
    let env = env().await;
    let id = alice_shares_a_document(&env).await;
    pulled("bob").await;
    update_and_push_document(&CTX, "alice", "group-1", KEY_HEX, &id, "v2")
        .await
        .unwrap();
    pulled("bob").await;
    // Put the version-1 file back: a rollback.
    let path = sync_file_path(env.shared(), "group-1", &id);
    let mut old = doc(&id, "alice", "2026-12-01T10:00:00+00:00", "v1");
    old.owner_member_id = member_id_for("alice");
    write_signed(&path, KEY_HEX, &old, "alice").await;
    assert_eq!(pulled("bob").await.applied, 0);
    assert_eq!(content_of("bob", &id).await.as_deref(), Some("v2"));
    // The warning was recorded for this file, so the same key is not new.
    assert!(!warn_once(
        format!("lower-version/{}", path.display()),
        "again"
    ));
}

#[tokio::test]
async fn an_equal_version_is_the_normal_echo_and_is_not_warned_about() {
    let env = env().await;
    let id = alice_shares_a_document(&env).await;
    pulled("bob").await;
    pulled("bob").await;
    let path = sync_file_path(env.shared(), "group-1", &id);
    assert!(
        warn_once(format!("lower-version/{}", path.display()), "first"),
        "nothing was said about an equal version"
    );
}

/// items.id=1069 T1 (Duet task 131, mutation M04). The tests above that change
/// a file after it was signed use ids that carry no member id, so the id check
/// refuses them even with no signature check at all. Here the id is Alice's own
/// and every other rule holds: only the signature check can refuse the file.
#[tokio::test]
async fn t1_a_bound_document_changed_by_one_byte_after_signing_is_refused() {
    let env = env().await;
    let id = format!("{}-t1-flip", member_id_for("alice"));
    let path = sync_file_path(env.shared(), "group-1", &id);
    let honest = doc(&id, "alice", "2026-12-01T10:00:00+00:00", "honest");
    let sig = sign_doc("alice", &honest);
    let mut changed = honest.clone();
    changed.content = "hones!".into();
    write_sync_file(&path, KEY_HEX, &changed, &sig)
        .await
        .unwrap();
    assert_eq!(pulled("bob").await.applied, 0);
    assert_eq!(content_of("bob", &id).await, None);
    // The same file as Alice signed it applies: only the changed byte refused it.
    write_sync_file(&path, KEY_HEX, &honest, &sig)
        .await
        .unwrap();
    assert_eq!(pulled("bob").await.applied, 1);
    assert_eq!(content_of("bob", &id).await.as_deref(), Some("honest"));
}

/// items.id=1069 T1 (M04), the other half: a key nobody pins signs a file that
/// names Alice as its signer. The signer's member id and epoch are pinned, so
/// only the check of the signature against Alice's pinned key refuses it.
#[tokio::test]
async fn t1_a_bound_document_signed_by_a_strangers_key_in_alices_name_is_refused() {
    let env = env().await;
    let id = format!("{}-t1-stranger", member_id_for("alice"));
    let path = sync_file_path(env.shared(), "group-1", &id);
    let d = doc(&id, "alice", "2026-12-01T10:00:00+00:00", "not alice's");
    let (_, stranger_key) = mallory();
    let forged = sign_as(&member_id_for("alice"), &stranger_key, &d);
    write_sync_file(&path, KEY_HEX, &d, &forged).await.unwrap();
    assert_eq!(pulled("bob").await.applied, 0);
    assert_eq!(content_of("bob", &id).await, None);
}

/// items.id=1069 T2 (Duet task 131, mutation M02). `a_new_document_must_be_signed_by_its_own_owner`
/// above uses an id with no member id, so the id check refuses it on its own.
/// Here the id and the owner are both Alice's and Carol, a pinned member, signs
/// it correctly with her own key: only "a new document must be signed by its
/// owner" refuses it.
#[tokio::test]
async fn t2_a_new_bound_document_signed_by_another_member_is_refused() {
    let env = env().await;
    let id = format!("{}-t2", member_id_for("alice"));
    let path = sync_file_path(env.shared(), "group-1", &id);
    let d = doc(
        &id,
        "alice",
        "2026-12-01T10:00:00+00:00",
        "carol wrote this",
    );
    write_signed(&path, KEY_HEX, &d, "carol").await;
    assert_eq!(pulled("bob").await.applied, 0);
    assert_eq!(content_of("bob", &id).await, None);
    // Signed by Alice, the same document applies.
    write_signed(&path, KEY_HEX, &d, "alice").await;
    assert_eq!(pulled("bob").await.applied, 1);
}

/// `persona` changes its key and `reader` applies the statement.
async fn learns_new_key(reader: &str, persona: &str) {
    let mut c = group_store::open_group_db(reader, "group-1", KEY_HEX)
        .await
        .unwrap();
    group_member_store::record_own_successor(
        &mut c,
        "group-1",
        &member_id_for(persona),
        1,
        &signing_key_for(&CTX, "group-1", persona, 1),
        2,
        &signing_key_for(&CTX, "group-1", persona, 2),
        "2026-12-22T00:00:00+00:00",
    )
    .await
    .unwrap();
}

/// items.id=1070 H1, probe P4 turned around: once Alice's successor is known
/// here, a new document version or manifest signed with her old key is refused,
/// and the same one signed with the new key applies.
#[tokio::test]
async fn p4_after_a_successor_the_old_key_signs_no_new_file() {
    let env = env().await;
    let id = alice_shares_a_document(&env).await;
    learns_new_key("bob", "alice").await;
    let now = (chrono::Utc::now() - chrono::Duration::seconds(1)).to_rfc3339();
    let mut next = doc(&id, "alice", &now, "v2");
    next.version = 2;
    let path = sync_file_path(env.shared(), "group-1", &id);
    write_signed(&path, KEY_HEX, &next, "alice").await;
    assert_eq!(pulled("bob").await.applied, 0);
    assert_eq!(content_of("bob", &id).await.as_deref(), Some("v1"));

    let at_two = |bytes: &[u8]| FileSignature {
        signer_member_id: member_id_for("alice"),
        signer_epoch: 2,
        signature: signed_files::sign(&signing_key_for(&CTX, "group-1", "alice", 2), bytes),
    };
    let sig = at_two(&signed_files::document_bytes("group-1", &next));
    write_sync_file(&path, KEY_HEX, &next, &sig).await.unwrap();
    assert_eq!(pulled("bob").await.applied, 1);
    assert_eq!(content_of("bob", &id).await.as_deref(), Some("v2"));

    let m = manifest(&id, "alice", 1, vec![grant("bob", "read_only")]);
    let path = permission_sync_file_path(env.shared(), "group-1", &id);
    write_permissions_sync_file(&path, KEY_HEX, &m, &sign_manifest("alice", &m))
        .await
        .unwrap();
    assert_eq!(pulled_manifests("bob").await.applied, 0);
    let sig = at_two(&signed_files::manifest_bytes("group-1", &m));
    write_permissions_sync_file(&path, KEY_HEX, &m, &sig)
        .await
        .unwrap();
    assert_eq!(pulled_manifests("bob").await.applied, 1);
}
