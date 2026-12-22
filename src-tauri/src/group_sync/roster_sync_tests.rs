//! items.id=659 step 5: join statements and roster sync.

use super::*;
use crate::group_sync::engine_test_support::{member_id_for, seed_invited_group, signing_key_for};
use crate::persistence::group_member_store::{MemberStatus, MemberStoreError};

const KEY_HEX: &str = "deadbeef00112233445566778899aabbccddeeff00112233445566778899aabb";
const CTX: GroupSyncCtx<'static> = GroupSyncCtx {
    user_id: "user-1",
    data_key_hex: "0101010101010101010101010101010101010101010101010101010101010101",
};
const G: &str = "group-1";

struct Env {
    _root: tempfile::TempDir,
    shared: tempfile::TempDir,
    _lock: tokio::sync::MutexGuard<'static, ()>,
    saved_root: Option<String>,
}

impl Drop for Env {
    fn drop(&mut self) {
        match &self.saved_root {
            Some(v) => std::env::set_var("QR_DATA_ROOT", v),
            None => std::env::remove_var("QR_DATA_ROOT"),
        }
    }
}

impl Env {
    fn folder(&self) -> &str {
        self.shared.path().to_str().unwrap()
    }
}

/// Alice is the admin. Bob and Carol were invited and have accepted.
async fn env() -> Env {
    let lock = crate::test_support::ENV_MUTEX.lock().await;
    let saved_root = std::env::var("QR_DATA_ROOT").ok();
    std::env::remove_var("QR_NETWORK_STORAGE");
    let root = tempfile::tempdir().unwrap();
    std::env::set_var("QR_DATA_ROOT", root.path());
    let shared = tempfile::tempdir().unwrap();
    let env = Env {
        _root: root,
        shared,
        _lock: lock,
        saved_root,
    };
    seed_invited_group(&CTX, G, KEY_HEX, "alice", &["bob", "carol"]).await;
    for p in ["alice", "bob", "carol"] {
        settings_store::set_group_sync_folder(&CTX, p, G, env.folder())
            .await
            .unwrap();
    }
    env
}

async fn sweep(persona: &str) -> MembersSummary {
    sync_members(&CTX, persona, G, KEY_HEX).await.unwrap()
}

async fn members(persona: &str) -> Vec<group_member_store::Member> {
    let mut c = group_store::open_group_db(persona, G, KEY_HEX)
        .await
        .unwrap();
    group_member_store::list_members(&mut c).await.unwrap()
}

async fn generation(persona: &str) -> u64 {
    let mut c = group_store::open_group_db(persona, G, KEY_HEX)
        .await
        .unwrap();
    group_member_store::roster_state(&mut c)
        .await
        .unwrap()
        .unwrap()
        .generation
}

fn status_of(ms: &[group_member_store::Member], persona: &str) -> Option<MemberStatus> {
    ms.iter()
        .find(|m| m.member_id == member_id_for(persona) && m.signing_public_key.is_some())
        .map(|m| m.status)
}

#[tokio::test]
async fn a_member_joins_through_a_statement_and_the_admins_roster() {
    let _env = env().await;
    // Before: Alice has Bob and Carol only as invited rows, no keys.
    assert_eq!(status_of(&members("alice").await, "bob"), None);
    assert!(members("alice")
        .await
        .iter()
        .any(|m| m.member_id == "invited:inv-bob"));

    let s = sweep("bob").await;
    assert!(s.join_published && !s.roster_applied, "{s:?}");
    sweep("carol").await;

    let s = sweep("alice").await;
    assert_eq!(s.joins_applied, 2, "{s:?}");
    assert!(s.roster_published);
    let alice = members("alice").await;
    assert_eq!(status_of(&alice, "bob"), Some(MemberStatus::Active));
    assert_eq!(status_of(&alice, "carol"), Some(MemberStatus::Active));
    assert!(!alice.iter().any(|m| m.member_id.starts_with("invited:")));
    // The invited row kept the local Persona it stood for.
    let bob_row = alice
        .iter()
        .find(|m| m.member_id == member_id_for("bob"))
        .unwrap();
    assert_eq!(bob_row.local_persona_id.as_deref(), Some("bob"));
    assert_eq!(generation("alice").await, 3, "one generation per join");

    // Bob learns Carol's key from the roster: a non-admin's key reaches him.
    assert_eq!(status_of(&members("bob").await, "carol"), None);
    let s = sweep("bob").await;
    assert!(s.roster_applied, "{s:?}");
    let bob = members("bob").await;
    let carol = bob
        .iter()
        .find(|m| m.member_id == member_id_for("carol"))
        .unwrap();
    assert_eq!(
        carol.signing_public_key,
        Some(
            signing_key_for(&CTX, G, "carol", 1)
                .verifying_key()
                .to_bytes()
        )
    );
    assert_eq!(generation("bob").await, 3);
    // A second sweep changes nothing and writes nothing.
    let s = sweep("bob").await;
    assert_eq!(s, MembersSummary::default());
    assert_eq!(sweep("alice").await, MembersSummary::default());
}

#[tokio::test]
async fn a_statement_for_an_invitation_the_admin_never_made_is_not_applied() {
    let env = env().await;
    let key = signing_key_for(&CTX, G, "mallory", 1);
    let mid = group_signing::new_member_id().unwrap();
    let stmt = JoinStatement {
        group_id: G.into(),
        invitation_id: "inv-nobody".into(),
        member_id: mid.clone(),
        key_epoch: 1,
        public_key: key.verifying_key().to_bytes(),
    };
    let sig = group_signing::sign_join(&stmt, &key).unwrap();
    write_join_file(&join_path(env.folder(), G, &mid), KEY_HEX, &stmt, &sig)
        .await
        .unwrap();
    let before = generation("alice").await;
    assert_eq!(sweep("alice").await.joins_applied, 0);
    assert_eq!(generation("alice").await, before);
    assert!(!members("alice").await.iter().any(|m| m.member_id == mid));
}

#[tokio::test]
async fn a_tampered_or_misnamed_statement_is_not_applied() {
    let env = env().await;
    // Bob's real statement, then the member id inside it changed.
    sweep("bob").await;
    let path = join_path(env.folder(), G, &member_id_for("bob"));
    let (mut stmt, sig) = read_join_file(&path, KEY_HEX).await.unwrap();
    let other = group_signing::new_member_id().unwrap();
    stmt.member_id = other.clone();
    write_join_file(&join_path(env.folder(), G, &other), KEY_HEX, &stmt, &sig)
        .await
        .unwrap();
    // And Bob's statement moved under Carol's file name.
    let (real, real_sig) = read_join_file(&path, KEY_HEX).await.unwrap();
    write_join_file(
        &join_path(env.folder(), G, &member_id_for("carol")),
        KEY_HEX,
        &real,
        &real_sig,
    )
    .await
    .unwrap();
    std::fs::remove_file(&path).unwrap();
    let s = sweep("alice").await;
    assert_eq!(s.joins_applied, 0, "{s:?}");
    assert_eq!(status_of(&members("alice").await, "bob"), None);
}

#[tokio::test]
async fn a_member_id_already_in_use_cannot_be_taken_by_a_statement() {
    let env = env().await;
    sweep("bob").await;
    sweep("alice").await;
    // Carol's invitation answered with BOB's member id and her own key.
    let key = signing_key_for(&CTX, G, "carol", 1);
    let stmt = JoinStatement {
        group_id: G.into(),
        invitation_id: "inv-carol".into(),
        member_id: member_id_for("bob"),
        key_epoch: 1,
        public_key: key.verifying_key().to_bytes(),
    };
    let sig = group_signing::sign_join(&stmt, &key).unwrap();
    let path = join_path(env.folder(), G, &member_id_for("bob"));
    write_join_file(&path, KEY_HEX, &stmt, &sig).await.unwrap();
    let before = generation("alice").await;
    sweep("alice").await;
    assert_eq!(generation("alice").await, before);
    assert_eq!(
        members("alice")
            .await
            .iter()
            .find(|m| m.member_id == member_id_for("bob"))
            .unwrap()
            .signing_public_key,
        Some(
            signing_key_for(&CTX, G, "bob", 1)
                .verifying_key()
                .to_bytes()
        )
    );
}

#[tokio::test]
async fn only_the_admin_applies_a_join() {
    let _env = env().await;
    let mut c = group_store::open_group_db("bob", G, KEY_HEX).await.unwrap();
    let key = signing_key_for(&CTX, G, "carol", 1);
    let stmt = JoinStatement {
        group_id: G.into(),
        invitation_id: "inv-carol".into(),
        member_id: member_id_for("carol"),
        key_epoch: 1,
        public_key: key.verifying_key().to_bytes(),
    };
    let sig = group_signing::sign_join(&stmt, &key).unwrap();
    let bobs = signing_key_for(&CTX, G, "bob", 1);
    let r = group_member_store::apply_join(&mut c, G, &stmt, &sig, &bobs).await;
    assert!(matches!(r, Err(MemberStoreError::Refused(_))), "{r:?}");
}

/// A roster from the file, mutated, re-signed by `key`, and written back.
async fn forge_roster(env: &Env, key: &ed25519_dalek::SigningKey, edit: impl FnOnce(&mut Roster)) {
    let path = roster_path(env.folder(), G);
    let (mut roster, _) = read_roster_file(&path, KEY_HEX).await.unwrap();
    edit(&mut roster);
    let sig = group_signing::sign_roster_unchecked_for_test(&roster, key);
    write_roster_file(&path, KEY_HEX, &roster, &sig)
        .await
        .unwrap();
}

async fn admin_published_everything(env: &Env) {
    sweep("bob").await;
    sweep("carol").await;
    sweep("alice").await;
    assert!(roster_path(env.folder(), G).exists());
}

#[tokio::test]
async fn a_roster_signed_by_anyone_but_the_admin_is_not_applied() {
    let env = env().await;
    admin_published_everything(&env).await;
    let bobs = signing_key_for(&CTX, G, "bob", 1);
    // Bob names himself the signer: his key signs a roster that still names
    // Alice as admin, and one that names himself.
    forge_roster(&env, &bobs, |r| r.generation = 9).await;
    assert!(!sweep("carol").await.roster_applied);
    assert_eq!(generation("carol").await, 1);
    forge_roster(&env, &bobs, |r| {
        r.generation = 9;
        r.admin_member_id = member_id_for("bob");
        for e in &mut r.entries {
            e.is_admin = e.member_id == member_id_for("bob");
        }
    })
    .await;
    assert!(!sweep("carol").await.roster_applied);
    assert_eq!(generation("carol").await, 1);
}

#[tokio::test]
async fn a_roster_cannot_change_a_pinned_key_or_revive_a_removed_member() {
    let env = env().await;
    admin_published_everything(&env).await;
    // Carol takes the real roster first, so she pins Bob.
    assert!(sweep("carol").await.roster_applied);
    let alices = signing_key_for(&CTX, G, "alice", 1);
    // The admin's own signature over a changed key for Bob, whom Carol has
    // pinned: refused anyway.
    forge_roster(&env, &alices, |r| {
        r.generation = 10;
        let e = r
            .entries
            .iter_mut()
            .find(|e| e.member_id == member_id_for("bob"))
            .unwrap();
        e.public_key = [9u8; 32];
    })
    .await;
    assert!(!sweep("carol").await.roster_applied);
    assert_eq!(generation("carol").await, 3);
    // Revival: Carol marks Bob removed locally, and a newer roster lists him active.
    group_member_store::mark_departed(
        &mut group_store::open_group_db("carol", G, KEY_HEX)
            .await
            .unwrap(),
        G,
        &member_id_for("bob"),
        "2026-12-20T00:00:00+00:00",
        None,
    )
    .await
    .unwrap()
    .is_none()
    .then_some(())
    .expect("a member's own marking does not sign");
    assert_eq!(
        status_of(&members("carol").await, "bob"),
        Some(MemberStatus::Removed)
    );
    // Alice's own current roster, which lists Bob active, as generation 11.
    let path = roster_path(env.folder(), G);
    let mut a = group_store::open_group_db("alice", G, KEY_HEX)
        .await
        .unwrap();
    let mut honest = group_member_store::current_roster(&mut a, G)
        .await
        .unwrap()
        .unwrap();
    drop(a);
    honest.generation = 11;
    let sig = group_signing::sign_roster_unchecked_for_test(&honest, &alices);
    write_roster_file(&path, KEY_HEX, &honest, &sig)
        .await
        .unwrap();
    assert!(!sweep("carol").await.roster_applied);
    assert_eq!(
        status_of(&members("carol").await, "bob"),
        Some(MemberStatus::Removed)
    );
}

#[tokio::test]
async fn an_older_roster_put_back_is_not_applied() {
    let env = env().await;
    admin_published_everything(&env).await;
    assert!(sweep("bob").await.roster_applied);
    let path = roster_path(env.folder(), G);
    let (mut old, _) = read_roster_file(&path, KEY_HEX).await.unwrap();
    // Alice's own earlier roster at generation 1 (before anyone joined), as signed.
    let mut c = group_store::open_group_db("carol", G, KEY_HEX)
        .await
        .unwrap();
    let sig1 = group_member_store::roster_state(&mut c)
        .await
        .unwrap()
        .unwrap()
        .signature;
    old.generation = 1;
    old.entries
        .retain(|e| e.member_id == member_id_for("alice"));
    write_roster_file(&path, KEY_HEX, &old, &sig1)
        .await
        .unwrap();
    let before = generation("bob").await;
    assert!(!sweep("bob").await.roster_applied);
    assert_eq!(generation("bob").await, before);
}

#[tokio::test]
async fn a_departure_is_marked_removed_with_a_time_and_the_admin_re_signs() {
    let env = env().await;
    admin_published_everything(&env).await;
    sweep("bob").await;
    let g = generation("alice").await;
    // The admin applies a rotation that names Bob.
    let mut a = group_store::open_group_db("alice", G, KEY_HEX)
        .await
        .unwrap();
    let alices = signing_key_for(&CTX, G, "alice", 1);
    let signed = group_member_store::mark_departed(
        &mut a,
        G,
        &member_id_for("bob"),
        "2026-12-21T00:00:00+00:00",
        Some(&alices),
    )
    .await
    .unwrap();
    assert!(signed.is_some());
    drop(a);
    assert_eq!(generation("alice").await, g + 1);
    let row = members("alice")
        .await
        .into_iter()
        .find(|m| m.member_id == member_id_for("bob"))
        .unwrap();
    assert_eq!(row.status, MemberStatus::Removed);
    assert_eq!(row.removed_at.as_deref(), Some("2026-12-21T00:00:00+00:00"));
    // Publishing is the next sweep: the file is behind what Alice holds.
    let s = sweep("alice").await;
    assert!(s.roster_published, "{s:?}");
    let s = sweep("carol").await;
    assert!(s.roster_applied, "{s:?}");
    let carol_view = members("carol").await;
    assert_eq!(status_of(&carol_view, "bob"), Some(MemberStatus::Removed));
    // Marking again keeps the first time, and the admin is never marked.
    let mut a = group_store::open_group_db("alice", G, KEY_HEX)
        .await
        .unwrap();
    assert!(
        group_member_store::mark_departed(&mut a, G, &member_id_for("bob"), "later", None)
            .await
            .unwrap()
            .is_none()
    );
    let r = group_member_store::mark_departed(&mut a, G, &member_id_for("alice"), "t", None).await;
    assert!(matches!(r, Err(MemberStoreError::Refused(_))), "{r:?}");
}

#[tokio::test]
async fn a_group_with_no_signed_roster_has_nothing_to_sync() {
    let env = env().await;
    // Dave has a group.db for the group but no identity (made before 659).
    drop(
        group_store::open_group_db("dave", G, KEY_HEX)
            .await
            .unwrap(),
    );
    settings_store::set_group_sync_folder(&CTX, "dave", G, env.folder())
        .await
        .unwrap();
    let r = sync_members(&CTX, "dave", G, KEY_HEX).await;
    assert!(matches!(r, Err(GroupSyncError::NoIdentity)), "{r:?}");
    // No file was written for him.
    assert!(!join_path(env.folder(), G, &member_id_for("dave")).exists());
}

/// A member who already pins Bob as active learns from the admin's roster that
/// he was removed: the row changes, with a time.
#[tokio::test]
async fn a_roster_that_lists_a_pinned_member_removed_marks_him_removed() {
    let env = env().await;
    admin_published_everything(&env).await;
    assert!(sweep("carol").await.roster_applied);
    assert_eq!(
        status_of(&members("carol").await, "bob"),
        Some(MemberStatus::Active)
    );
    let mut a = group_store::open_group_db("alice", G, KEY_HEX)
        .await
        .unwrap();
    let alices = signing_key_for(&CTX, G, "alice", 1);
    group_member_store::mark_departed(
        &mut a,
        G,
        &member_id_for("bob"),
        "2026-12-21T00:00:00+00:00",
        Some(&alices),
    )
    .await
    .unwrap();
    drop(a);
    assert!(sweep("alice").await.roster_published);
    assert!(sweep("carol").await.roster_applied);
    let bob = members("carol")
        .await
        .into_iter()
        .find(|m| m.member_id == member_id_for("bob"))
        .unwrap();
    assert_eq!(bob.status, MemberStatus::Removed);
    assert!(bob.removed_at.is_some());
}

#[tokio::test]
async fn a_roster_naming_another_admin_or_a_second_one_is_not_applied() {
    let env = env().await;
    admin_published_everything(&env).await;
    let alices = signing_key_for(&CTX, G, "alice", 1);
    // Bob's entry made the admin, carrying ALICE's key so the signature check
    // alone would let it through.
    forge_roster(&env, &alices, |r| {
        r.generation = 7;
        r.admin_member_id = member_id_for("bob");
        for e in &mut r.entries {
            e.is_admin = e.member_id == member_id_for("bob");
            if e.is_admin {
                e.public_key = alices.verifying_key().to_bytes();
            }
        }
    })
    .await;
    assert!(!sweep("carol").await.roster_applied);
    // A second admin flag beside the pinned one.
    forge_roster(&env, &alices, |r| {
        r.generation = 8;
        for e in &mut r.entries {
            e.is_admin =
                e.member_id == member_id_for("alice") || e.member_id == member_id_for("bob");
        }
    })
    .await;
    assert!(!sweep("carol").await.roster_applied);
    assert_eq!(generation("carol").await, 1);
}

#[tokio::test]
async fn the_join_rules_hold_for_the_statement_itself() {
    let _env = env().await;
    let mut a = group_store::open_group_db("alice", G, KEY_HEX)
        .await
        .unwrap();
    let alices = signing_key_for(&CTX, G, "alice", 1);
    let bobs = signing_key_for(&CTX, G, "bob", 1);
    let stmt = |group: &str, member: &str, epoch: u64, key: &ed25519_dalek::SigningKey| {
        let s = JoinStatement {
            group_id: group.into(),
            invitation_id: "inv-bob".into(),
            member_id: member.into(),
            key_epoch: epoch,
            public_key: key.verifying_key().to_bytes(),
        };
        let sig = group_signing::sign_join(&s, key).unwrap();
        (s, sig)
    };
    // Another group, signed properly.
    let (s, sig) = stmt("other-group", &member_id_for("bob"), 1, &bobs);
    let r = group_member_store::apply_join(&mut a, G, &s, &sig, &alices).await;
    assert!(matches!(r, Err(MemberStoreError::WrongGroup)), "{r:?}");
    // Epoch 0.
    let (s, sig) = stmt(G, &member_id_for("bob"), 0, &bobs);
    let r = group_member_store::apply_join(&mut a, G, &s, &sig, &alices).await;
    assert!(matches!(r, Err(MemberStoreError::Refused(_))), "{r:?}");
    // Not a member id.
    let (s, sig) = stmt(G, "persona-uuid", 1, &bobs);
    let r = group_member_store::apply_join(&mut a, G, &s, &sig, &alices).await;
    assert!(matches!(r, Err(MemberStoreError::NotAMemberId)), "{r:?}");
    // The real one joins, and again is AlreadyJoined.
    let (s, sig) = stmt(G, &member_id_for("bob"), 1, &bobs);
    let r = group_member_store::apply_join(&mut a, G, &s, &sig, &alices).await;
    assert!(matches!(r, Ok(JoinOutcome::Joined { .. })), "{r:?}");
    let r = group_member_store::apply_join(&mut a, G, &s, &sig, &alices).await;
    assert!(matches!(r, Ok(JoinOutcome::AlreadyJoined)), "{r:?}");
    // The same member id and epoch with ANOTHER key, and the same member id at
    // another epoch, are refused: nobody takes a joined member's id.
    let carols = signing_key_for(&CTX, G, "carol", 1);
    let (s, sig) = stmt(G, &member_id_for("bob"), 1, &carols);
    let r = group_member_store::apply_join(&mut a, G, &s, &sig, &alices).await;
    assert!(matches!(r, Err(MemberStoreError::MemberIdTaken)), "{r:?}");
    let (s, sig) = stmt(G, &member_id_for("bob"), 2, &carols);
    let r = group_member_store::apply_join(&mut a, G, &s, &sig, &alices).await;
    assert!(matches!(r, Err(MemberStoreError::MemberIdTaken)), "{r:?}");
}

#[tokio::test]
async fn a_listed_member_does_not_write_a_join_statement_again() {
    let env = env().await;
    admin_published_everything(&env).await;
    let path = join_path(env.folder(), G, &member_id_for("bob"));
    assert!(path.exists());
    assert!(sweep("bob").await.roster_applied);
    std::fs::remove_file(&path).unwrap();
    // The roster lists Bob now: there is nothing left to tell the admin.
    let s = sweep("bob").await;
    assert!(!s.join_published, "{s:?}");
    assert!(!path.exists());
}

// --- key successors (items.id=659 step 6) -----------------------------------

/// `persona` changes its key: epoch 1 to `new_epoch`, the statement signed by
/// the old key, applied to its own group.db.
async fn change_key(persona: &str, new_epoch: u64) -> group_member_store::SuccessorOutcome {
    let mut c = group_store::open_group_db(persona, G, KEY_HEX)
        .await
        .unwrap();
    group_member_store::record_own_successor(
        &mut c,
        G,
        &member_id_for(persona),
        1,
        &signing_key_for(&CTX, G, persona, 1),
        new_epoch,
        &signing_key_for(&CTX, G, persona, new_epoch),
        "2026-12-22T00:00:00+00:00",
    )
    .await
    .unwrap()
}

fn key_at(ms: &[group_member_store::Member], persona: &str, epoch: u64) -> Option<[u8; 32]> {
    ms.iter()
        .find(|m| m.member_id == member_id_for(persona) && m.key_epoch == epoch)
        .and_then(|m| m.signing_public_key)
}

#[tokio::test]
async fn a_members_new_key_reaches_the_admin_and_the_others() {
    let env = env().await;
    admin_published_everything(&env).await;
    sweep("bob").await;
    sweep("carol").await;
    let g = generation("alice").await;
    assert_eq!(
        change_key("bob", 2).await,
        group_member_store::SuccessorOutcome::Pinned
    );
    // Bob's own sweep writes the statement.
    assert_eq!(sweep("bob").await.successors_published, 1);
    assert_eq!(sweep("bob").await.successors_published, 0, "once");
    // The admin pins it and signs a roster that carries the new key.
    let s = sweep("alice").await;
    assert_eq!(s.successors_applied, 1, "{s:?}");
    assert!(s.roster_published);
    let new_key = signing_key_for(&CTX, G, "bob", 2)
        .verifying_key()
        .to_bytes();
    assert_eq!(key_at(&members("alice").await, "bob", 2), Some(new_key));
    assert_eq!(generation("alice").await, g + 1);
    // Carol learns it from the statement, and the roster agrees with it.
    let s = sweep("carol").await;
    assert_eq!(s.successors_applied, 1, "{s:?}");
    assert!(s.roster_applied, "{s:?}");
    assert_eq!(key_at(&members("carol").await, "bob", 2), Some(new_key));
    // The old key stays pinned for the files it already signed.
    assert!(key_at(&members("carol").await, "bob", 1).is_some());
    // A second sweep changes nothing.
    assert_eq!(sweep("carol").await.successors_applied, 0);
}

#[tokio::test]
async fn a_statement_not_signed_by_the_pinned_old_key_is_not_applied() {
    let env = env().await;
    admin_published_everything(&env).await;
    let mut a = group_store::open_group_db("alice", G, KEY_HEX)
        .await
        .unwrap();
    let new = signing_key_for(&CTX, G, "bob", 2);
    let stmt = SuccessorStatement {
        group_id: G.into(),
        member_id: member_id_for("bob"),
        old_epoch: 1,
        new_epoch: 2,
        new_public_key: new.verifying_key().to_bytes(),
    };
    let now = "2026-12-22T00:00:00+00:00";
    // Signed by Carol's key, by the new key itself, and for an epoch nobody pins.
    for signer in [
        signing_key_for(&CTX, G, "carol", 1),
        signing_key_for(&CTX, G, "bob", 2),
    ] {
        let sig = group_signing::sign_successor(&stmt, &signer).unwrap();
        let r = group_member_store::apply_successor(&mut a, G, &stmt, &sig, now).await;
        assert!(r.is_err(), "{r:?}");
    }
    let mut far = stmt.clone();
    far.old_epoch = 5;
    far.new_epoch = 6;
    let sig = group_signing::sign_successor(&far, &signing_key_for(&CTX, G, "bob", 1)).unwrap();
    assert!(
        group_member_store::apply_successor(&mut a, G, &far, &sig, now)
            .await
            .is_err()
    );
    // Another group's statement.
    let mut other = stmt.clone();
    other.group_id = "other".into();
    let sig = group_signing::sign_successor(&other, &signing_key_for(&CTX, G, "bob", 1)).unwrap();
    assert!(matches!(
        group_member_store::apply_successor(&mut a, G, &other, &sig, now).await,
        Err(MemberStoreError::WrongGroup)
    ));
    drop(a);
    assert_eq!(key_at(&members("alice").await, "bob", 2), None);
}

#[tokio::test]
async fn a_removed_member_has_no_successor() {
    let env = env().await;
    admin_published_everything(&env).await;
    let mut a = group_store::open_group_db("alice", G, KEY_HEX)
        .await
        .unwrap();
    group_member_store::mark_departed(&mut a, G, &member_id_for("bob"), "t", None)
        .await
        .unwrap();
    let new = signing_key_for(&CTX, G, "bob", 2);
    let stmt = SuccessorStatement {
        group_id: G.into(),
        member_id: member_id_for("bob"),
        old_epoch: 1,
        new_epoch: 2,
        new_public_key: new.verifying_key().to_bytes(),
    };
    let sig = group_signing::sign_successor(&stmt, &signing_key_for(&CTX, G, "bob", 1)).unwrap();
    let r = group_member_store::apply_successor(&mut a, G, &stmt, &sig, "t").await;
    assert!(matches!(r, Err(MemberStoreError::Refused(_))), "{r:?}");
}

#[tokio::test]
async fn two_statements_for_one_old_key_leave_neither_new_key_trusted() {
    let env = env().await;
    admin_published_everything(&env).await;
    let mut a = group_store::open_group_db("alice", G, KEY_HEX)
        .await
        .unwrap();
    let old = signing_key_for(&CTX, G, "bob", 1);
    let make = |epoch: u64, who: &str| {
        let new = signing_key_for(&CTX, G, who, epoch);
        let stmt = SuccessorStatement {
            group_id: G.into(),
            member_id: member_id_for("bob"),
            old_epoch: 1,
            new_epoch: 2,
            new_public_key: new.verifying_key().to_bytes(),
        };
        let sig = group_signing::sign_successor(&stmt, &old).unwrap();
        (stmt, sig)
    };
    let (honest, honest_sig) = make(2, "bob");
    let (rival, rival_sig) = make(2, "mallory");
    let now = "2026-12-22T00:00:00+00:00";
    assert_eq!(
        group_member_store::apply_successor(&mut a, G, &honest, &honest_sig, now)
            .await
            .unwrap(),
        group_member_store::SuccessorOutcome::Pinned
    );
    assert_eq!(
        group_member_store::apply_successor(&mut a, G, &rival, &rival_sig, now)
            .await
            .unwrap(),
        group_member_store::SuccessorOutcome::Conflict
    );
    // Repeating either does not clear it.
    assert_eq!(
        group_member_store::apply_successor(&mut a, G, &honest, &honest_sig, now)
            .await
            .unwrap(),
        group_member_store::SuccessorOutcome::Conflict
    );
    let stored = group_member_store::list_successors(&mut a, G)
        .await
        .unwrap();
    assert_eq!(stored.len(), 2);
    assert!(stored.iter().all(|s| s.conflict));
    let bob = member_id_for("bob");
    assert!(
        group_member_store::pinned_signer(&mut a, &bob, 2)
            .await
            .unwrap()
            .is_none(),
        "no new key is trusted"
    );
    assert_eq!(
        group_member_store::pinned_key(&mut a, &member_id_for("bob"), 2)
            .await
            .unwrap(),
        None
    );
    // The old key still stands for what it already signed, and the roster this
    // install signs does not carry either new key.
    assert!(
        group_member_store::pinned_key(&mut a, &member_id_for("bob"), 1)
            .await
            .unwrap()
            .is_some()
    );
    let roster = group_member_store::current_roster(&mut a, G)
        .await
        .unwrap()
        .unwrap();
    assert!(!roster
        .entries
        .iter()
        .any(|e| e.member_id == member_id_for("bob") && e.key_epoch == 2));
}

#[tokio::test]
async fn a_conflict_is_reached_from_the_folder_in_either_order_and_said_once() {
    let env = env().await;
    admin_published_everything(&env).await;
    sweep("carol").await;
    let old = signing_key_for(&CTX, G, "bob", 1);
    for who in ["bob", "mallory"] {
        let new = signing_key_for(&CTX, G, who, 2);
        let stmt = SuccessorStatement {
            group_id: G.into(),
            member_id: member_id_for("bob"),
            old_epoch: 1,
            new_epoch: 2,
            new_public_key: new.verifying_key().to_bytes(),
        };
        let sig = group_signing::sign_successor(&stmt, &old).unwrap();
        write_successor_file(
            &successor_path(env.folder(), G, &stmt),
            KEY_HEX,
            &stmt,
            &sig,
        )
        .await
        .unwrap();
    }
    let s = sweep("carol").await;
    assert!(s.conflicts >= 1, "{s:?}");
    assert_eq!(key_at(&members("carol").await, "bob", 2), None);
    // The admin lands in the same place whatever it read first.
    sweep("alice").await;
    assert_eq!(key_at(&members("alice").await, "bob", 2), None);
    // And a file signed by either new key is now an unknown signer.
    let pinned = group_member_store::pinned_signer(
        &mut group_store::open_group_db("carol", G, KEY_HEX)
            .await
            .unwrap(),
        &member_id_for("bob"),
        2,
    )
    .await
    .unwrap();
    assert!(pinned.is_none());
}

#[tokio::test]
async fn the_admins_new_key_re_signs_the_roster_and_members_follow() {
    let env = env().await;
    admin_published_everything(&env).await;
    assert!(sweep("bob").await.roster_applied);
    let g = generation("alice").await;
    assert_eq!(
        change_key("alice", 2).await,
        group_member_store::SuccessorOutcome::Pinned
    );
    // The roster is at the next generation and names the new admin epoch.
    assert_eq!(generation("alice").await, g + 1);
    let mut a = group_store::open_group_db("alice", G, KEY_HEX)
        .await
        .unwrap();
    let state = group_member_store::roster_state(&mut a)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(state.admin_epoch, 2);
    let roster = group_member_store::current_roster(&mut a, G)
        .await
        .unwrap()
        .unwrap();
    group_signing::verify_roster(
        &roster,
        &state.signature,
        &signing_key_for(&CTX, G, "alice", 2)
            .verifying_key()
            .to_bytes(),
    )
    .expect("signed by the new admin key");
    drop(a);
    // Alice's sweep publishes both the statement and the roster.
    let s = sweep("alice").await;
    assert_eq!(s.successors_published, 1, "{s:?}");
    assert!(s.roster_published, "{s:?}");
    // Bob takes the statement first, then the roster that only it makes verifiable.
    let s = sweep("bob").await;
    assert_eq!(s.successors_applied, 1, "{s:?}");
    assert!(s.roster_applied, "{s:?}");
    assert_eq!(generation("bob").await, g + 1);
    let mut b = group_store::open_group_db("bob", G, KEY_HEX).await.unwrap();
    assert_eq!(
        group_member_store::roster_state(&mut b)
            .await
            .unwrap()
            .unwrap()
            .admin_epoch,
        2
    );
    // The admin keeps working at the new epoch: a join is applied and signed by it.
    let signer = load_signer_for("alice").await;
    assert_eq!(signer, 2);
}

async fn load_signer_for(persona: &str) -> u64 {
    crate::group_sync::engine::load_signer(&CTX, persona, G, KEY_HEX)
        .await
        .map(|s| s.epoch)
        .unwrap_or(0)
}

#[tokio::test]
async fn a_roster_at_a_new_admin_epoch_waits_for_the_statement() {
    let env = env().await;
    admin_published_everything(&env).await;
    change_key("alice", 2).await;
    sweep("alice").await;
    // Carol has the roster file but not the statement.
    let stmt_file = std::fs::read_dir(
        env.shared
            .path()
            .join("quietrabbit/groups")
            .join(G)
            .join("members"),
    )
    .unwrap()
    .filter_map(Result::ok)
    .find(|e| e.file_name().to_string_lossy().starts_with("successor-"))
    .unwrap()
    .path();
    let kept = std::fs::read(&stmt_file).unwrap();
    std::fs::remove_file(&stmt_file).unwrap();
    let s = sweep("carol").await;
    assert!(!s.roster_applied, "{s:?}");
    assert_eq!(generation("carol").await, 1);
    // Once the statement is there, the same roster applies.
    std::fs::write(&stmt_file, kept).unwrap();
    let s = sweep("carol").await;
    assert!(s.roster_applied, "{s:?}");
    assert_eq!(generation("carol").await, generation("alice").await);
}

#[tokio::test]
async fn a_statement_whose_new_epoch_is_already_pinned_to_another_key_is_a_conflict() {
    let env = env().await;
    admin_published_everything(&env).await;
    let mut a = group_store::open_group_db("alice", G, KEY_HEX)
        .await
        .unwrap();
    // Something already pinned a different key for Bob at epoch 2.
    sqlx::query(
        "INSERT INTO group_members
         (member_id, key_epoch, signing_public_key, status, added_by_member_id,
          is_admin, first_seen_at)
         VALUES (?, 2, ?, 'active', 'x', 0, 't')",
    )
    .bind(member_id_for("bob"))
    .bind(vec![7u8; 32])
    .execute(&mut a)
    .await
    .unwrap();
    let new = signing_key_for(&CTX, G, "bob", 2);
    let stmt = SuccessorStatement {
        group_id: G.into(),
        member_id: member_id_for("bob"),
        old_epoch: 1,
        new_epoch: 2,
        new_public_key: new.verifying_key().to_bytes(),
    };
    let sig = group_signing::sign_successor(&stmt, &signing_key_for(&CTX, G, "bob", 1)).unwrap();
    assert_eq!(
        group_member_store::apply_successor(&mut a, G, &stmt, &sig, "t")
            .await
            .unwrap(),
        group_member_store::SuccessorOutcome::Conflict
    );
}

#[tokio::test]
async fn a_statement_filed_under_another_name_is_not_applied() {
    let env = env().await;
    admin_published_everything(&env).await;
    let new = signing_key_for(&CTX, G, "bob", 2);
    let stmt = SuccessorStatement {
        group_id: G.into(),
        member_id: member_id_for("bob"),
        old_epoch: 1,
        new_epoch: 2,
        new_public_key: new.verifying_key().to_bytes(),
    };
    let sig = group_signing::sign_successor(&stmt, &signing_key_for(&CTX, G, "bob", 1)).unwrap();
    let wrong = members_dir(env.folder(), G).join("successor-not-its-name.qrsync");
    write_successor_file(&wrong, KEY_HEX, &stmt, &sig)
        .await
        .unwrap();
    assert_eq!(sweep("alice").await.successors_applied, 0);
    assert_eq!(key_at(&members("alice").await, "bob", 2), None);
}

// --- a replaced key and the files it signed (items.id=1070) -----------------

use crate::group_sync::{engine, signed_files};

/// Alice's document, pushed with a grant to Bob, at version 1.
async fn alice_pushes_a_document() -> String {
    let id = engine::create_and_push_document(&CTX, "alice", G, KEY_HEX, "alice", "Budget", "v1")
        .await
        .unwrap();
    engine::grant_and_push_permission(&CTX, "alice", G, KEY_HEX, &id, "bob", "read_only")
        .await
        .unwrap();
    id
}

async fn pull(persona: &str) -> usize {
    engine::pull_if_newer(&CTX, persona, G, KEY_HEX)
        .await
        .unwrap()
        .applied
}

async fn pull_manifests(persona: &str) -> usize {
    engine::pull_permissions_if_newer(&CTX, persona, G, KEY_HEX)
        .await
        .unwrap()
        .applied
}

async fn held(persona: &str, id: &str) -> Option<group_store::DocumentRecord> {
    group_store::get_document_unchecked(persona, G, KEY_HEX, id)
        .await
        .unwrap()
}

fn folder_file(env: &Env, dir: &str, id: &str) -> std::path::PathBuf {
    env.shared
        .path()
        .join("quietrabbit/groups")
        .join(G)
        .join(dir)
        .join(format!("{id}.qrsync"))
}

#[tokio::test]
async fn files_pushed_before_a_key_change_still_reach_a_peer_that_learns_of_it_first() {
    let env = env().await;
    admin_published_everything(&env).await;
    let id = alice_pushes_a_document().await;
    assert_eq!(pull("carol").await, 1);
    change_key("alice", 2).await;
    sweep("alice").await;

    // Bob had not pulled. He learns the successor first, then the files.
    assert_eq!(pull("bob").await, 1);
    assert_eq!(pull_manifests("bob").await, 1);
    assert_eq!(held("bob", &id).await.unwrap().content, "v1");
    // Carol had it: the same version again changes nothing.
    assert_eq!(pull("carol").await, 0);
}

#[tokio::test]
async fn a_handed_over_document_is_signed_again_by_the_member_who_handed_it_over() {
    let env = env().await;
    admin_published_everything(&env).await;
    let id = alice_pushes_a_document().await;
    assert_eq!(pull("bob").await, 1);
    engine::transfer_and_push_owner(&CTX, "alice", G, KEY_HEX, &id, &member_id_for("carol"))
        .await
        .unwrap();
    change_key("alice", 2).await;
    sweep("alice").await;

    // Bob still holds it under Alice: the hand-over applies.
    assert_eq!(pull("bob").await, 1);
    assert_eq!(
        held("bob", &id).await.unwrap().owner_persona_id,
        member_id_for("carol")
    );
    // The limit: Carol never saw the document, and a new one must be signed by
    // its owner.
    assert_eq!(pull("carol").await, 0);
    assert!(held("carol", &id).await.is_none());
}

#[tokio::test]
async fn a_newer_file_is_not_replaced_with_an_older_version() {
    let env = env().await;
    admin_published_everything(&env).await;
    let owned = alice_pushes_a_document().await;
    let handed = alice_pushes_a_document().await;
    engine::transfer_and_push_owner(&CTX, "alice", G, KEY_HEX, &handed, &member_id_for("carol"))
        .await
        .unwrap();
    // Folder files ahead of what Alice holds, under her old key.
    let mut planted = Vec::new();
    for (id, owner) in [(&owned, "alice"), (&handed, "carol")] {
        let wire = signed_files::WireDocument {
            id: id.clone(),
            version: 9,
            title: "Budget".into(),
            content: "later".into(),
            owner_member_id: member_id_for(owner),
            created_at: "2026-12-01T10:00:00+00:00".into(),
            updated_at: "2026-12-01T10:00:00+00:00".into(),
            extra_metadata: "{}".into(),
        };
        let sig = signed_files::FileSignature {
            signer_member_id: member_id_for("alice"),
            signer_epoch: 1,
            signature: signed_files::sign(
                &signing_key_for(&CTX, G, "alice", 1),
                &signed_files::document_bytes(G, &wire),
            ),
        };
        let path = folder_file(&env, "documents", id);
        engine::write_sync_file_for_test(&path, KEY_HEX, &wire, &sig)
            .await
            .unwrap();
        planted.push((path.clone(), std::fs::read(&path).unwrap()));
    }
    change_key("alice", 2).await;
    sweep("alice").await;
    for (path, before) in planted {
        assert_eq!(std::fs::read(&path).unwrap(), before, "{}", path.display());
    }
}

#[tokio::test]
async fn a_failed_re_sign_is_done_on_a_later_sweep() {
    let env = env().await;
    admin_published_everything(&env).await;
    let id = alice_pushes_a_document().await;
    change_key("alice", 2).await;
    // A directory where the staging file goes: the write fails.
    let mut blocked = folder_file(&env, "documents", &id).into_os_string();
    blocked.push(".tmp");
    std::fs::create_dir(&blocked).unwrap();
    assert_eq!(sweep("alice").await.successors_published, 1);
    assert_eq!(pull("bob").await, 0, "still signed with the old key");
    std::fs::remove_dir(&blocked).unwrap();
    assert_eq!(sweep("alice").await.successors_published, 0);
    assert_eq!(pull("bob").await, 1);
}

// --- closing the group (items.id=1073) --------------------------------------------

async fn alice_closes() {
    use sqlx::Connection;
    let mut c = group_store::open_group_db("alice", G, KEY_HEX)
        .await
        .unwrap();
    group_member_store::close_roster(
        &mut c,
        G,
        &signing_key_for(&CTX, G, "alice", 1),
        "2026-12-21T00:00:00+00:00",
    )
    .await
    .unwrap();
    c.close().await.unwrap();
}

async fn is_closed_for(persona: &str) -> bool {
    engine::group_is_closed(persona, G, KEY_HEX).await.unwrap()
}

/// T6. Bob sees the close and then applies nothing, though Carol, who has not
/// seen it, pushed a document after it.
#[tokio::test]
async fn a_closed_group_pushes_and_pulls_nothing() {
    let env = env().await;
    admin_published_everything(&env).await;
    sweep("bob").await;
    sweep("carol").await;
    alice_closes().await;
    sweep("alice").await;

    // Carol has not learned of the close: she writes and pushes as before.
    let id = engine::create_and_push_document(&CTX, "carol", G, KEY_HEX, "carol", "Late", "v1")
        .await
        .unwrap();
    assert!(folder_file(&env, "documents", &id).exists());

    assert!(!is_closed_for("bob").await);
    assert_eq!(pull("bob").await, 0);
    assert!(
        is_closed_for("bob").await,
        "the pull learned the close first"
    );
    assert!(
        held("bob", &id).await.is_none(),
        "a file after the close is not applied"
    );
    assert_eq!(pull_manifests("bob").await, 0);
    // Alice's own install pulls nothing either.
    assert_eq!(pull("alice").await, 0);
    assert!(held("alice", &id).await.is_none());
}

/// T7 and T14. The closed admin writes the closing roster again only when the
/// folder's copy is missing or is another roster, and needs no signer to do it.
#[tokio::test]
async fn the_admin_writes_the_closing_roster_again_when_it_is_gone() {
    let env = env().await;
    admin_published_everything(&env).await;
    let before_close = std::fs::read(roster_path(env.folder(), G)).unwrap();
    alice_closes().await;

    let s = sweep("alice").await;
    assert!(s.roster_published, "{s:?}");
    let closing = std::fs::read(roster_path(env.folder(), G)).unwrap();
    assert_ne!(closing, before_close);
    // Not on every sweep.
    assert_eq!(sweep("alice").await, MembersSummary::default());
    assert_eq!(
        std::fs::read(roster_path(env.folder(), G)).unwrap(),
        closing
    );

    // The file is gone.
    std::fs::remove_file(roster_path(env.folder(), G)).unwrap();
    assert!(sweep("alice").await.roster_published);
    let (r, _) = read_roster_file(&roster_path(env.folder(), G), KEY_HEX)
        .await
        .unwrap();
    assert!(r.is_closing());
    assert_eq!(sweep("alice").await, MembersSummary::default());

    // It is replaced by the older roster.
    std::fs::write(roster_path(env.folder(), G), &before_close).unwrap();
    assert!(sweep("alice").await.roster_published);
    let (r, _) = read_roster_file(&roster_path(env.folder(), G), KEY_HEX)
        .await
        .unwrap();
    assert!(r.is_closing());
    // A member does not write it.
    sweep("bob").await;
    assert!(is_closed_for("bob").await);
    std::fs::remove_file(roster_path(env.folder(), G)).unwrap();
    assert_eq!(sweep("bob").await, MembersSummary::default());
    assert!(!roster_path(env.folder(), G).exists());
}

/// T8. An admin install restored from a backup, still open, learns the close
/// from the folder.
#[tokio::test]
async fn a_restored_admin_install_learns_the_close_from_the_folder() {
    let env = env().await;
    admin_published_everything(&env).await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let path = group_store::get_group_db_path("alice", G).unwrap();
    let backup = env.shared.path().join("alice-backup.db");
    std::fs::copy(&path, &backup).unwrap();
    alice_closes().await;
    sweep("alice").await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    for ext in ["-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{ext}", path.display()));
    }
    std::fs::copy(&backup, &path).unwrap();
    assert!(!is_closed_for("alice").await, "restored: open again");

    let s = sweep("alice").await;
    assert!(s.roster_applied, "{s:?}");
    assert!(is_closed_for("alice").await);
}

/// T14b. An invitee the admin never listed learns the close and writes no join
/// statement after it.
#[tokio::test]
async fn an_unlisted_invitee_writes_no_join_statement_after_the_close() {
    let env = env().await;
    alice_closes().await;
    sweep("alice").await;
    let s = sweep("bob").await;
    assert!(s.roster_applied && !s.join_published, "{s:?}");
    assert!(is_closed_for("bob").await);
    assert!(!join_path(env.folder(), G, &member_id_for("bob")).exists());
    assert_eq!(
        status_of(&members("bob").await, "bob"),
        Some(MemberStatus::Removed)
    );
}

fn is_closed_error(e: &engine::GroupSyncError) -> bool {
    use crate::persistence::group_store::GroupStoreError;
    matches!(
        e,
        engine::GroupSyncError::Store(GroupStoreError::Closed)
            | engine::GroupSyncError::Members(MemberStoreError::Closed)
    )
}

/// T9, T10 and T16. A closed group refuses every write, at the store and at the
/// engine, on the admin's install and a member's, and its local copy stays
/// readable.
#[tokio::test]
async fn writers_refuse_on_a_closed_group_and_the_local_copy_stays_readable() {
    use crate::persistence::group_store::GroupStoreError;
    let env = env().await;
    admin_published_everything(&env).await;
    let id = alice_pushes_a_document().await;
    assert_eq!(pull("bob").await, 1);
    assert_eq!(pull_manifests("bob").await, 1);
    alice_closes().await;
    sweep("alice").await;
    assert_eq!(pull("bob").await, 0);
    assert!(is_closed_for("bob").await);
    let file_before = std::fs::read(folder_file(&env, "documents", &id)).unwrap();

    for persona in ["alice", "bob"] {
        // The engine's writers.
        let e = engine::create_and_push_document(&CTX, persona, G, KEY_HEX, persona, "New", "v1")
            .await
            .unwrap_err();
        assert!(is_closed_error(&e), "{persona} create: {e:?}");
        let e = engine::update_and_push_document(&CTX, persona, G, KEY_HEX, &id, "v2")
            .await
            .unwrap_err();
        assert!(is_closed_error(&e), "{persona} update: {e:?}");
        let e = engine::grant_and_push_permission(&CTX, persona, G, KEY_HEX, &id, "carol", "write")
            .await
            .unwrap_err();
        assert!(is_closed_error(&e), "{persona} grant: {e:?}");
        let e = engine::revoke_and_push_permission(&CTX, persona, G, KEY_HEX, &id, "bob")
            .await
            .unwrap_err();
        assert!(is_closed_error(&e), "{persona} revoke: {e:?}");
        let e =
            engine::transfer_and_push_owner(&CTX, persona, G, KEY_HEX, &id, &member_id_for("bob"))
                .await
                .unwrap_err();
        assert!(is_closed_error(&e), "{persona} transfer: {e:?}");
        let e = engine::claim_document_as_admin(&CTX, persona, G, KEY_HEX, &id)
            .await
            .unwrap_err();
        assert!(is_closed_error(&e), "{persona} claim: {e:?}");

        // The store's writers, with no engine in front.
        assert!(matches!(
            group_store::create_document(persona, G, KEY_HEX, persona, "N", "c").await,
            Err(GroupStoreError::Closed)
        ));
        assert!(matches!(
            group_store::update_document(persona, G, KEY_HEX, &id, "x").await,
            Err(GroupStoreError::Closed)
        ));
        assert!(matches!(
            group_store::grant_permission(persona, G, KEY_HEX, &id, "carol", "write").await,
            Err(GroupStoreError::Closed)
        ));
        assert!(matches!(
            group_store::revoke_permission(persona, G, KEY_HEX, &id, "bob").await,
            Err(GroupStoreError::Closed)
        ));
        assert!(matches!(
            group_store::checkout_document(persona, G, KEY_HEX, &id).await,
            Err(GroupStoreError::Closed)
        ));
    }
    // Nothing was written to the folder.
    engine::republish_owned_documents(&CTX, "alice", G, KEY_HEX)
        .await
        .unwrap();
    assert_eq!(
        std::fs::read(folder_file(&env, "documents", &id)).unwrap(),
        file_before
    );

    // The local copy reads, for the admin and for the member.
    for persona in ["alice", "bob"] {
        let doc = group_store::get_document(persona, G, KEY_HEX, &id)
            .await
            .unwrap();
        assert_eq!(doc.content, "v1");
        assert!(group_store::list_documents(persona, G, KEY_HEX)
            .await
            .unwrap()
            .iter()
            .any(|d| d.id == id));
    }
}

// --- task 158 (items.id=659, task 155 L1): two closed-group rules no test pinned --

/// Task 155 L1 (a), mutation k08. Carol pushes a document BEFORE the close and
/// Bob has not pulled it when he learns of the close. Her file is signed before
/// Bob marked her removed, so her pinned key alone would still accept it
/// (`pinned_signer_for`). Bob's pull stops at the closed gate before it reads
/// any file: nothing applied, nothing even skipped. Applying a synced document
/// refuses on a closed group too (`ensure_open_conn`), so the gate is the first
/// of two stops, and this test pins the first.
#[tokio::test]
async fn a_closed_install_pulls_nothing_not_even_a_file_signed_before_the_close() {
    let env = env().await;
    admin_published_everything(&env).await;
    sweep("bob").await;
    sweep("carol").await;
    let id = engine::create_and_push_document(&CTX, "carol", G, KEY_HEX, "carol", "Early", "v1")
        .await
        .unwrap();
    assert!(folder_file(&env, "documents", &id).exists());
    let signed_at = held("carol", &id).await.unwrap().updated_at;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    alice_closes().await;
    sweep("alice").await;
    sweep("bob").await;
    assert!(is_closed_for("bob").await);
    let carol_removed_at = members("bob")
        .await
        .into_iter()
        .find(|m| m.member_id == member_id_for("carol"))
        .and_then(|m| m.removed_at)
        .unwrap();
    let at = |s: &str| chrono::DateTime::parse_from_rfc3339(s).unwrap();
    assert!(
        at(&signed_at) < at(&carol_removed_at),
        "the file is signed before Bob marked Carol removed"
    );

    let s = engine::pull_if_newer(&CTX, "bob", G, KEY_HEX)
        .await
        .unwrap();
    assert_eq!(s, engine::PullSummary::default(), "no file is read");
    assert!(held("bob", &id).await.is_none());
}

/// Task 155 L1 (b), mutation k16. The closed admin writes the stored closing
/// roster to the folder again only if it still verifies against the pinned
/// admin key: a stored signature with one byte changed is not written.
#[tokio::test]
async fn the_closed_admin_does_not_write_a_stored_roster_whose_signature_fails() {
    use sqlx::Connection;
    let env = env().await;
    admin_published_everything(&env).await;
    alice_closes().await;
    assert!(sweep("alice").await.roster_published);
    {
        let mut c = group_store::open_group_db("alice", G, KEY_HEX)
            .await
            .unwrap();
        let mut sig = group_member_store::roster_state(&mut c)
            .await
            .unwrap()
            .unwrap()
            .signature;
        sig[0] ^= 0x01;
        sqlx::query("UPDATE group_roster_state SET signature = ? WHERE id = 1")
            .bind(sig.to_vec())
            .execute(&mut c)
            .await
            .unwrap();
        c.close().await.unwrap();
    }
    std::fs::remove_file(roster_path(env.folder(), G)).unwrap();
    let s = sweep("alice").await;
    assert!(!s.roster_published, "{s:?}");
    assert!(!roster_path(env.folder(), G).exists());
}

// --- task 158 (items.id=659, task 155 M1): a behind admin install catches up -------

/// Alice's install is copied, she signs two more rosters that Bob applies, and
/// the copy is put back: her install is now two generations behind its own
/// members (a restored backup).
async fn alice_restored_behind_bob(env: &Env) -> u64 {
    use sqlx::Connection;
    admin_published_everything(env).await;
    sweep("bob").await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let path = group_store::get_group_db_path("alice", G).unwrap();
    let backup = env.shared.path().join("alice-backup.db");
    std::fs::copy(&path, &backup).unwrap();
    let behind = generation("alice").await;
    {
        let mut c = group_store::open_group_db("alice", G, KEY_HEX)
            .await
            .unwrap();
        for _ in 0..2 {
            group_member_store::re_sign_roster(&mut c, G, &signing_key_for(&CTX, G, "alice", 1))
                .await
                .unwrap();
        }
        c.close().await.unwrap();
    }
    assert!(sweep("alice").await.roster_published);
    sweep("bob").await;
    assert_eq!(generation("bob").await, behind + 2);
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    for ext in ["-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{ext}", path.display()));
    }
    std::fs::copy(&backup, &path).unwrap();
    assert_eq!(generation("alice").await, behind, "restored: behind again");
    behind
}

/// Task 155 k17, the rule as it now stands: an admin install that is behind the
/// folder applies ANY newer roster there that verifies against its own pinned
/// admin key (an ordinary one too, not only a closing one), and nothing signed
/// by another key.
#[tokio::test]
async fn a_behind_admin_install_applies_its_own_newer_roster_from_the_folder() {
    let env = env().await;
    let behind = alice_restored_behind_bob(&env).await;
    let (folder_roster, folder_sig) = read_roster_file(&roster_path(env.folder(), G), KEY_HEX)
        .await
        .unwrap();
    // Signed by Bob: not taken, and the restored install stays where it was.
    forge_roster(&env, &signing_key_for(&CTX, G, "bob", 1), |r| {
        r.generation += 1
    })
    .await;
    let s = sweep("alice").await;
    assert!(!s.roster_applied, "{s:?}");
    assert_eq!(generation("alice").await, behind);
    // Alice's own roster, ordinary, newer: taken.
    write_roster_file(
        &roster_path(env.folder(), G),
        KEY_HEX,
        &folder_roster,
        &folder_sig,
    )
    .await
    .unwrap();
    assert!(!folder_roster.is_closing());
    let s = sweep("alice").await;
    assert!(s.roster_applied, "{s:?}");
    assert_eq!(generation("alice").await, behind + 2);
    assert!(!is_closed_for("alice").await);
}

/// Task 155 M1 (its X1 as a test). After that sweep, the restored admin install
/// closes at a generation its members have not reached, so the close reaches
/// Bob. Before, it closed at behind + 1, which Bob had passed: NotNewer, and he
/// stayed open while Alice's install was closed for good.
#[tokio::test]
async fn a_close_from_a_restored_admin_install_reaches_a_member_ahead_of_it() {
    let env = env().await;
    let behind = alice_restored_behind_bob(&env).await;
    sweep("alice").await;
    alice_closes().await;
    assert!(sweep("alice").await.roster_published);
    let s = sweep("bob").await;
    assert!(s.roster_applied, "{s:?}");
    assert!(is_closed_for("bob").await);
    assert_eq!(generation("bob").await, behind + 3);
}
