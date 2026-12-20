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
