//! items.id=659 step 8: the member list and the fingerprint check.

use super::*;
use crate::group_sync::engine_test_support::{member_id_for, seed_group, signing_key_for};
use crate::group_sync::settings_store::GroupSyncCtx;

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
}
