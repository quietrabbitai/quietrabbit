//! items.id=659 step 8: the member list and the fingerprint check.

use super::*;
use crate::auth::group_signing::{self, SuccessorStatement};
use crate::group_sync::engine_test_support::{
    mark_removed, member_id_for, seed_group, seed_invited_group, signing_key_for,
};
use crate::group_sync::settings_store::GroupSyncCtx;
use crate::persistence::group_member_store::SuccessorOutcome;

const KEY_HEX: &str = "deadbeef00112233445566778899aabbccddeeff00112233445566778899aabb";
const CTX: GroupSyncCtx<'static> = GroupSyncCtx {
    user_id: "user-1",
    data_key_hex: "0101010101010101010101010101010101010101010101010101010101010101",
};
const G: &str = "group-1";

struct Env {
    _root: tempfile::TempDir,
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

/// Alice (admin), Bob and Carol, all active, each in their own group.db.
async fn env() -> Env {
    let lock = crate::test_support::ENV_MUTEX.lock().await;
    let saved_root = std::env::var("QR_DATA_ROOT").ok();
    let root = tempfile::tempdir().unwrap();
    std::env::set_var("QR_DATA_ROOT", root.path());
    seed_group(&CTX, G, KEY_HEX, &["alice", "bob", "carol"]).await;
    Env {
        _root: root,
        _lock: lock,
        saved_root,
    }
}

fn labels() -> HashMap<String, String> {
    [("alice", "Alice"), ("bob", "Bob")]
        .iter()
        .map(|(p, n)| ((*p).to_owned(), (*n).to_owned()))
        .collect()
}

async fn conn(persona: &str) -> SqliteConnection {
    open(persona, G, KEY_HEX).await.unwrap()
}

async fn list_for(persona: &str) -> Vec<GroupMemberInfo> {
    list(&mut conn(persona).await, G, &labels()).await.unwrap()
}

fn info<'a>(l: &'a [GroupMemberInfo], persona: &str) -> &'a GroupMemberInfo {
    let id = member_id_for(persona);
    l.iter()
        .find(|m| m.member_id.as_deref() == Some(id.as_str()))
        .unwrap()
}

fn fp(persona: &str, epoch: u64) -> String {
    member_fingerprint(
        &signing_key_for(&CTX, G, persona, epoch)
            .verifying_key()
            .to_bytes(),
    )
}

async fn verify(persona: &str, member: &str, fingerprint: &str) -> Result<(), MemberViewError> {
    set_verified(
        &mut conn(persona).await,
        G,
        persona,
        &member_id_for(member),
        fingerprint,
    )
    .await
}

/// `member`'s successor statement to a key of epoch `new_epoch` (the test key
/// of that epoch, or `other` when given), signed by their epoch-1 key.
fn statement(
    member: &str,
    new_epoch: u64,
    other: Option<[u8; 32]>,
) -> (SuccessorStatement, [u8; 64]) {
    let new = other.unwrap_or_else(|| {
        signing_key_for(&CTX, G, member, new_epoch)
            .verifying_key()
            .to_bytes()
    });
    let stmt = SuccessorStatement {
        group_id: G.into(),
        member_id: member_id_for(member),
        old_epoch: 1,
        new_epoch,
        new_public_key: new,
    };
    let sig = group_signing::sign_successor(&stmt, &signing_key_for(&CTX, G, member, 1)).unwrap();
    (stmt, sig)
}

async fn apply(
    viewer: &str,
    member: &str,
    new_epoch: u64,
    other: Option<[u8; 32]>,
) -> SuccessorOutcome {
    let (stmt, sig) = statement(member, new_epoch, other);
    store::apply_successor(&mut conn(viewer).await, G, &stmt, &sig, "t")
        .await
        .unwrap()
}

#[tokio::test]
async fn the_list_has_the_admin_first_and_the_fingerprint_of_each_current_key() {
    let _env = env().await;
    let l = list_for("bob").await;
    assert_eq!(l.len(), 3);
    assert_eq!(
        l[0].member_id.as_deref(),
        Some(member_id_for("alice").as_str())
    );
    assert!(l[0].is_admin && !l[1].is_admin);
    for p in ["alice", "bob", "carol"] {
        let m = info(&l, p);
        assert_eq!(m.fingerprint.as_deref(), Some(fp(p, 1).as_str()));
        assert_eq!(m.key_epoch, 1);
        assert_eq!(m.status, MemberStatusView::Active);
        assert!(!m.verified && !m.key_changed && !m.conflicted);
        assert_eq!(m.previous_fingerprint, None);
    }
    assert!(info(&l, "bob").is_self && !info(&l, "alice").is_self);
    // A name only where this install has one.
    assert_eq!(info(&l, "alice").label.as_deref(), Some("Alice"));
    assert_eq!(info(&l, "carol").label, None);
}

#[tokio::test]
async fn an_invited_row_has_no_member_id_no_fingerprint_and_leaks_no_invitation_id() {
    let _env = env().await;
    sqlx::query(
        "INSERT INTO group_members (member_id, local_persona_id, key_epoch, signing_public_key,
          status, added_by_member_id, is_admin, first_seen_at, invitation_id)
         VALUES ('invited:inv-secret-1', 'dave', 0, NULL, 'invited', ?, 0, 't', 'inv-secret-1')",
    )
    .bind(member_id_for("alice"))
    .execute(&mut conn("alice").await)
    .await
    .unwrap();
    let l = list_for("alice").await;
    let invited: Vec<_> = l
        .iter()
        .filter(|m| m.status == MemberStatusView::Invited)
        .collect();
    assert_eq!(invited.len(), 1);
    assert_eq!(invited[0].member_id, None);
    assert_eq!(invited[0].fingerprint, None);
    let shown = format!("{l:?}");
    assert!(!shown.contains("inv-secret-1"), "{shown}");
    assert!(
        !shown.contains("dave"),
        "a Persona id is never shown: {shown}"
    );
    // And it cannot be verified.
    let r = set_verified(
        &mut conn("alice").await,
        G,
        "alice",
        "invited:inv-secret-1",
        &fp("bob", 1),
    )
    .await;
    assert!(matches!(r, Err(MemberViewError::NoSuchMember)));
}

#[tokio::test]
async fn the_right_fingerprint_marks_one_members_current_key_checked_in_any_spelling() {
    let _env = env().await;
    let typed = fp("carol", 1).to_uppercase().replace(' ', "");
    verify("bob", "carol", &typed).await.unwrap();
    let l = list_for("bob").await;
    assert!(info(&l, "carol").verified);
    assert!(!info(&l, "alice").verified, "only the one member");
    assert!(
        !list_for("carol").await.iter().any(|m| m.verified),
        "only bob's own view"
    );
}

#[tokio::test]
async fn a_wrong_fingerprint_writes_nothing_and_says_the_fixed_text() {
    let _env = env().await;
    for wrong in [
        fp("alice", 1),
        String::new(),
        "zz".to_owned(),
        fp("carol", 1)[..10].to_owned(),
    ] {
        let e = verify("bob", "carol", &wrong).await.unwrap_err();
        assert!(matches!(e, MemberViewError::DoesNotMatch), "{wrong:?}");
        assert_eq!(
            e.to_string(),
            "That fingerprint does not match this member's key."
        );
    }
    assert!(!info(&list_for("bob").await, "carol").verified);
}

#[tokio::test]
async fn the_checks_that_refuse_before_any_fingerprint_is_compared() {
    let _env = env().await;
    // Another Persona's view, or a group this Persona has not got.
    assert!(matches!(
        set_verified(
            &mut conn("bob").await,
            G,
            "carol",
            &member_id_for("alice"),
            &fp("alice", 1)
        )
        .await,
        Err(MemberViewError::GroupUnavailable)
    ));
    assert!(matches!(
        open("dave", G, KEY_HEX).await,
        Err(MemberViewError::GroupUnavailable)
    ));
    assert!(matches!(
        open("bob", "no-such-group", KEY_HEX).await,
        Err(MemberViewError::GroupUnavailable)
    ));
    // A member this group does not have.
    assert!(matches!(
        verify("bob", "zed", &fp("alice", 1)).await,
        Err(MemberViewError::NoSuchMember)
    ));
    // Your own key.
    assert!(matches!(
        verify("bob", "bob", &fp("bob", 1)).await,
        Err(MemberViewError::OwnKey)
    ));
    // A removed member.
    mark_removed("bob", G, KEY_HEX, &member_id_for("carol"), "t").await;
    let l = list_for("bob").await;
    assert_eq!(info(&l, "carol").status, MemberStatusView::Removed);
    assert_eq!(
        info(&l, "carol").fingerprint.as_deref(),
        Some(fp("carol", 1).as_str())
    );
    assert!(matches!(
        verify("bob", "carol", &fp("carol", 1)).await,
        Err(MemberViewError::NotActive)
    ));
    assert!(!info(&list_for("bob").await, "carol").verified);
}

#[tokio::test]
async fn a_group_made_before_signed_rosters_has_no_member_list() {
    let _env = env().await;
    // A group.db with no member identity at all.
    let mut c = group_store::open_group_db("old", "old-group", KEY_HEX)
        .await
        .unwrap();
    assert!(list(&mut c, "old-group", &labels())
        .await
        .unwrap()
        .is_empty());
    let r = set_verified(
        &mut c,
        "old-group",
        "old",
        &member_id_for("alice"),
        &fp("alice", 1),
    )
    .await;
    assert!(matches!(r, Err(MemberViewError::NoMemberList)));
}

#[tokio::test]
async fn a_changed_key_is_a_new_unverified_row_and_key_changed_stays_after_it_is_checked() {
    let _env = env().await;
    verify("alice", "bob", &fp("bob", 1)).await.unwrap();
    assert!(info(&list_for("alice").await, "bob").verified);

    assert_eq!(
        apply("alice", "bob", 2, None).await,
        SuccessorOutcome::Pinned
    );
    let l = list_for("alice").await;
    let bob = info(&l, "bob");
    assert_eq!(bob.key_epoch, 2);
    assert_eq!(bob.fingerprint.as_deref(), Some(fp("bob", 2).as_str()));
    assert!(
        !bob.verified,
        "the old check says nothing about the new key"
    );
    assert!(bob.key_changed);
    assert_eq!(
        bob.previous_fingerprint.as_deref(),
        Some(fp("bob", 1).as_str())
    );

    // The old fingerprint no longer passes, the new one does.
    assert!(matches!(
        verify("alice", "bob", &fp("bob", 1)).await,
        Err(MemberViewError::DoesNotMatch)
    ));
    verify("alice", "bob", &fp("bob", 2)).await.unwrap();
    let l = list_for("alice").await;
    let bob = info(&l, "bob");
    assert!(bob.verified && bob.key_changed, "key_changed stays true");
    assert_eq!(
        bob.previous_fingerprint.as_deref(),
        Some(fp("bob", 1).as_str())
    );
}

#[tokio::test]
async fn the_previous_fingerprint_is_always_the_key_immediately_before() {
    let _env = env().await;
    apply("alice", "bob", 2, None).await;
    // A third epoch: signed by the epoch-2 key.
    let stmt = SuccessorStatement {
        group_id: G.into(),
        member_id: member_id_for("bob"),
        old_epoch: 2,
        new_epoch: 3,
        new_public_key: signing_key_for(&CTX, G, "bob", 3)
            .verifying_key()
            .to_bytes(),
    };
    let sig = group_signing::sign_successor(&stmt, &signing_key_for(&CTX, G, "bob", 2)).unwrap();
    store::apply_successor(&mut conn("alice").await, G, &stmt, &sig, "t")
        .await
        .unwrap();
    let l = list_for("alice").await;
    let bob = info(&l, "bob");
    assert_eq!(bob.key_epoch, 3);
    assert_eq!(
        bob.previous_fingerprint.as_deref(),
        Some(fp("bob", 2).as_str())
    );
}

#[tokio::test]
async fn a_disputed_key_shows_both_candidates_and_cannot_be_checked() {
    let _env = env().await;
    apply("alice", "bob", 2, None).await;
    assert_eq!(
        apply("alice", "bob", 2, Some([9u8; 32])).await,
        SuccessorOutcome::Conflict
    );
    let l = list_for("alice").await;
    let bob = info(&l, "bob");
    assert!(bob.conflicted);
    assert_eq!(
        bob.fingerprint.as_deref(),
        Some(fp("bob", 1).as_str()),
        "the old key stays the trusted one"
    );
    assert_eq!(bob.key_epoch, 1);
    let mut both = bob.conflicting_fingerprints.clone();
    both.sort();
    let mut want = vec![fp("bob", 2), member_fingerprint(&[9u8; 32])];
    want.sort();
    assert_eq!(both, want);
    let e = verify("alice", "bob", &fp("bob", 1)).await.unwrap_err();
    assert!(matches!(e, MemberViewError::Disputed));
    assert_eq!(
        e.to_string(),
        "This member's key is in dispute. Remove them and invite them again."
    );
    assert!(!info(&list_for("alice").await, "bob").verified);
}

#[tokio::test]
async fn checking_a_key_changes_no_signed_or_synced_bytes() {
    let _env = env().await;
    // A group with a real signed roster (the admin made it, bob accepted).
    seed_invited_group(&CTX, "group-2", KEY_HEX, "alice", &["bob"]).await;
    let roster_before = {
        let mut c = group_store::open_group_db("bob", "group-2", KEY_HEX)
            .await
            .unwrap();
        (
            store::current_roster(&mut c, "group-2").await.unwrap(),
            store::roster_state(&mut c).await.unwrap(),
            store::list_successors(&mut c, "group-2").await.unwrap(),
        )
    };
    let mut c = group_store::open_group_db("bob", "group-2", KEY_HEX)
        .await
        .unwrap();
    let alice_key = signing_key_for(&CTX, "group-2", "alice", 1)
        .verifying_key()
        .to_bytes();
    set_verified(
        &mut c,
        "group-2",
        "bob",
        &member_id_for("alice"),
        &member_fingerprint(&alice_key),
    )
    .await
    .unwrap();
    let roster_after = (
        store::current_roster(&mut c, "group-2").await.unwrap(),
        store::roster_state(&mut c).await.unwrap(),
        store::list_successors(&mut c, "group-2").await.unwrap(),
    );
    assert_eq!(roster_before, roster_after);
}
