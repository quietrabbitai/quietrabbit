// src-tauri/src/group_sync/engine_test_support.rs
//
// Test-only helpers for group sync (items.id=660 U2 and U3). A signed sync
// file needs the signer pinned in the receiver's group.db, so a test that
// pushes and pulls first gives each Persona a member identity and pins the
// others' keys. Personas share one account here (one data key), the way the
// engine tests already did, so every key is derivable from the context.

use sha2::{Digest, Sha256};
use sqlx::Connection;

use crate::auth::group_signing;
use crate::group_sync::settings_store::GroupSyncCtx;
use crate::persistence::group_store;

/// The member id a test Persona has in every test group: stable, 32 hex digits.
pub(crate) fn member_id_for(persona: &str) -> String {
    Sha256::digest(format!("test-member|{persona}").as_bytes())[..16]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub(crate) fn signing_key_for(
    ctx: &GroupSyncCtx<'_>,
    group_id: &str,
    persona: &str,
    epoch: u64,
) -> ed25519_dalek::SigningKey {
    let mut dek = [0u8; 32];
    for (i, b) in dek.iter_mut().enumerate() {
        *b = u8::from_str_radix(&ctx.data_key_hex[i * 2..i * 2 + 2], 16).unwrap();
    }
    group_signing::signing_key(&dek, group_id, persona, ctx.user_id, epoch).unwrap()
}

/// Give every Persona in `personas` a member identity in `group_id` and pin
/// every Persona's epoch-1 key in every other's group.db. The first Persona is
/// the group's admin.
pub(crate) async fn seed_group(
    ctx: &GroupSyncCtx<'_>,
    group_id: &str,
    key_hex: &str,
    personas: &[&str],
) {
    for own in personas {
        let mut conn = group_store::open_group_db(own, group_id, key_hex)
            .await
            .unwrap();
        sqlx::query(
            "INSERT OR REPLACE INTO group_self (id, persona_id, member_id) VALUES (1, ?, ?)",
        )
        .bind(own)
        .bind(member_id_for(own))
        .execute(&mut conn)
        .await
        .unwrap();
        for (i, other) in personas.iter().enumerate() {
            let key = signing_key_for(ctx, group_id, other, 1);
            sqlx::query(
                "INSERT OR REPLACE INTO group_members
                 (member_id, local_persona_id, key_epoch, signing_public_key, status,
                  added_by_member_id, is_admin, first_seen_at)
                 VALUES (?, ?, 1, ?, 'active', ?, ?, '2026-01-01T00:00:00+00:00')",
            )
            .bind(member_id_for(other))
            .bind(other)
            .bind(key.verifying_key().to_bytes().to_vec())
            .bind(member_id_for(personas[0]))
            .bind(i64::from(i == 0))
            .execute(&mut conn)
            .await
            .unwrap();
        }
        conn.close().await.unwrap();
    }
}

/// Mark `member` removed in `persona`'s view, learned at `removed_at`.
pub(crate) async fn mark_removed(
    persona: &str,
    group_id: &str,
    key_hex: &str,
    member: &str,
    removed_at: &str,
) {
    let mut conn = group_store::open_group_db(persona, group_id, key_hex)
        .await
        .unwrap();
    sqlx::query("UPDATE group_members SET status = 'removed', removed_at = ? WHERE member_id = ?")
        .bind(removed_at)
        .bind(member)
        .execute(&mut conn)
        .await
        .unwrap();
    conn.close().await.unwrap();
}

/// A group built through the real store, so there is a signed roster and the
/// joins can be exercised (items.id=659 step 5): `admin` creates the group,
/// and each of `joiners` has been invited by the admin (an 'invited' row there,
/// invitation id `inv-<persona>`) and has accepted (the snapshot pinned, its own
/// row active) but has NOT yet been listed by the admin's roster.
pub(crate) async fn seed_invited_group(
    ctx: &GroupSyncCtx<'_>,
    group_id: &str,
    key_hex: &str,
    admin: &str,
    joiners: &[&str],
) {
    use crate::persistence::group_member_store as store;
    let now = "2026-12-20T00:00:00+00:00";
    let mut a = group_store::open_group_db(admin, group_id, key_hex)
        .await
        .unwrap();
    let admin_key = signing_key_for(ctx, group_id, admin, 1);
    store::seed_creator(
        &mut a,
        group_id,
        admin,
        &member_id_for(admin),
        1,
        &admin_key,
        now,
    )
    .await
    .unwrap();
    let roster = store::current_roster(&mut a, group_id)
        .await
        .unwrap()
        .unwrap();
    let signature = store::roster_state(&mut a)
        .await
        .unwrap()
        .unwrap()
        .signature;
    for j in joiners {
        store::mark_invited(&mut a, j, &member_id_for(admin), &format!("inv-{j}"), now)
            .await
            .unwrap();
        let mut c = group_store::open_group_db(j, group_id, key_hex)
            .await
            .unwrap();
        let key = signing_key_for(ctx, group_id, j, 1);
        store::pin_snapshot(
            &mut c,
            group_id,
            &roster,
            &signature,
            j,
            &member_id_for(j),
            1,
            &key.verifying_key().to_bytes(),
            &format!("inv-{j}"),
            now,
        )
        .await
        .unwrap();
        c.close().await.unwrap();
    }
    a.close().await.unwrap();
}
