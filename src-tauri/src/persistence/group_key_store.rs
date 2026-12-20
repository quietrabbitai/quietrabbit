// src-tauri/src/persistence/group_key_store.rs
//
// items.id=290 (group.db 266g): durable group-key storage, per
// decisions.id=718. Operates on the `group_keys` table in personal.db
// (personal_005.sql) -- reuses personal_store::open_personal_db and
// PersonalStoreError directly rather than duplicating the opener or
// wrapping it in a new error enum, same convention as dedup_store.rs/
// entity_store.rs/document_fork_store.rs: a second opener would be a P4
// (One Home) violation on the same physical database file.
//
// CALL SITES (not built here -- this module is CRUD only):
//   save_group_key: auth::group_invitations::accept_invitation and
//     auth::group_membership::apply_pending_rotations, alongside their
//     existing GroupKeyRegistry::replace calls.
//   list_group_keys: commands::auth::finish_login, to rehydrate
//     GroupKeyRegistry at login (the registry itself stays deliberately
//     volatile -- see auth/registry.rs's own module header).
//   delete_group_key: auth::group_membership::remove_member, alongside its
//     existing GroupKeyRegistry::clear call.
//   save_pending_group_key / promote_pending_group_key / get_group_key
//     (items.id=635): auth::group_membership's two-phase rotation and its
//     recovery on login.
//
// TWO-PHASE ROTATION (items.id=635, personal_013.sql): a rotation first
// records its new key in pending_group_key_hex next to the key group.db is
// under now, re-keys group.db, and only then promotes the pending key. The
// old key is never overwritten before group.db is known to open under the
// new one, so one of the two stored keys always opens it.
//
// UPSERT, not plain INSERT: group_id is the table's PRIMARY KEY, and both
// write call sites can legitimately retarget the same row -- accept_
// invitation retried after a previously failed write, and apply_pending_
// rotations replacing an already-durable key with a freshly rotated one.
//
// QUERY STYLE: runtime sqlx::query() only -- no query!() macros (many-
// small-encrypted-DB topology, no static DATABASE_URL).

use sqlx::Row;

use crate::persistence::personal_store::{open_personal_db, PersonalStoreError};

// ---------------------------------------------------------------------------
// Data type
// ---------------------------------------------------------------------------

pub struct GroupKeyRow {
    pub group_id: String,
    pub group_key_hex: String,
    pub created_at: String,
    /// The group's name, written when the Persona joined (items.id=661). ''
    /// for a row written before the column existed.
    pub group_display_name: String,
    /// The new key of a rotation that has not finished (items.id=635), or
    /// None. See this module's header (TWO-PHASE ROTATION).
    pub pending_group_key_hex: Option<String>,
    /// How many times the group's key has been replaced (items.id=660 U5,
    /// personal_014.sql). 0 for a row written before the counter existed.
    pub key_generation: u64,
    /// The generation of `pending_group_key_hex`, when one was recorded.
    pub pending_key_generation: Option<u64>,
}

// ---------------------------------------------------------------------------
// Write
// ---------------------------------------------------------------------------

/// Upsert one group's durable key for `persona_id`. See this module's own
/// header for why upsert rather than plain INSERT.
///
/// `group_display_name` (items.id=661): the group's name, now kept here in the
/// Persona's encrypted personal.db instead of in the plaintext shared.db
/// invitation row. `Some` sets it (joining or creating a group), `None` leaves
/// an existing name as it is.
///
/// Saving a key outright also clears any pending rotation key for the group
/// (items.id=635): the caller is stating the key group.db is under.
pub async fn save_group_key(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    group_id: &str,
    group_key_hex: &str,
    created_at: &str,
    group_display_name: Option<&str>,
) -> Result<(), PersonalStoreError> {
    upsert_group_key(
        user_id,
        persona_id,
        key_hex,
        group_id,
        group_key_hex,
        created_at,
        group_display_name,
        None,
    )
    .await
}

/// `save_group_key` that also sets the key's generation (items.id=660 U5): 1
/// for a group just created, the generation of the invitation for one just
/// joined.
#[allow(clippy::too_many_arguments)]
pub async fn save_group_key_at_generation(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    group_id: &str,
    group_key_hex: &str,
    created_at: &str,
    group_display_name: Option<&str>,
    generation: u64,
) -> Result<(), PersonalStoreError> {
    upsert_group_key(
        user_id,
        persona_id,
        key_hex,
        group_id,
        group_key_hex,
        created_at,
        group_display_name,
        Some(generation),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn upsert_group_key(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    group_id: &str,
    group_key_hex: &str,
    created_at: &str,
    group_display_name: Option<&str>,
    generation: Option<u64>,
) -> Result<(), PersonalStoreError> {
    let mut conn = open_personal_db(user_id, persona_id, key_hex).await?;
    let generation = generation.map(to_i64).transpose()?;

    sqlx::query(
        "INSERT INTO group_keys
             (group_id, group_key_hex, created_at, group_display_name, key_generation)
         VALUES (?, ?, ?, COALESCE(?, ''), COALESCE(?, 0))
         ON CONFLICT(group_id) DO UPDATE SET
             group_key_hex = excluded.group_key_hex,
             created_at = excluded.created_at,
             group_display_name = COALESCE(?, group_display_name),
             key_generation = COALESCE(?, key_generation),
             pending_group_key_hex = NULL,
             pending_key_generation = NULL",
    )
    .bind(group_id)
    .bind(group_key_hex)
    .bind(created_at)
    .bind(group_display_name)
    .bind(generation)
    .bind(group_display_name)
    .bind(generation)
    .execute(&mut conn)
    .await?;

    Ok(())
}

fn to_i64(v: u64) -> Result<i64, PersonalStoreError> {
    i64::try_from(v).map_err(|_| {
        PersonalStoreError::from(sqlx::Error::Protocol(
            "a key generation is out of range".to_owned(),
        ))
    })
}

/// Phase one of a rotation (items.id=635): record `new_key_hex` as the
/// group's pending key, leaving the key group.db is under now in
/// group_key_hex. Where the group has no row yet, one is written with
/// `current_key_hex` as its key, so both keys are on record before group.db
/// is touched. An existing group_key_hex is never changed here.
pub async fn save_pending_group_key(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    group_id: &str,
    current_key_hex: &str,
    new_key_hex: &str,
    created_at: &str,
) -> Result<(), PersonalStoreError> {
    save_pending_group_key_at_generation(
        user_id,
        persona_id,
        key_hex,
        group_id,
        current_key_hex,
        new_key_hex,
        created_at,
        None,
    )
    .await
}

/// `save_pending_group_key` that also records the generation the new key
/// creates (items.id=660 U5). `promote_pending_group_key` moves it into
/// `key_generation` in the same statement that moves the key. None records no
/// generation, and a later promote then leaves `key_generation` as it was.
#[allow(clippy::too_many_arguments)]
pub async fn save_pending_group_key_at_generation(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    group_id: &str,
    current_key_hex: &str,
    new_key_hex: &str,
    created_at: &str,
    pending_generation: Option<u64>,
) -> Result<(), PersonalStoreError> {
    let mut conn = open_personal_db(user_id, persona_id, key_hex).await?;
    let generation = pending_generation.map(to_i64).transpose()?;

    sqlx::query(
        "INSERT INTO group_keys
             (group_id, group_key_hex, created_at, pending_group_key_hex, pending_key_generation)
         VALUES (?, ?, ?, ?, ?)
         ON CONFLICT(group_id) DO UPDATE SET
             pending_group_key_hex = excluded.pending_group_key_hex,
             pending_key_generation = excluded.pending_key_generation",
    )
    .bind(group_id)
    .bind(current_key_hex)
    .bind(created_at)
    .bind(new_key_hex)
    .bind(generation)
    .execute(&mut conn)
    .await?;

    Ok(())
}

/// The last phase of a rotation (items.id=635): `new_key_hex` becomes the
/// group's key and the pending key is cleared. Call only once group.db is
/// known to open under `new_key_hex` (or does not exist yet).
pub async fn promote_pending_group_key(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    group_id: &str,
    new_key_hex: &str,
    created_at: &str,
) -> Result<(), PersonalStoreError> {
    let mut conn = open_personal_db(user_id, persona_id, key_hex).await?;

    // ONE statement moves the key and its generation together (items.id=660
    // U5), so after a stop at any point the counter is the generation of the
    // key beside it. A pending generation of NULL leaves the counter as it was.
    sqlx::query(
        "INSERT INTO group_keys (group_id, group_key_hex, created_at)
         VALUES (?, ?, ?)
         ON CONFLICT(group_id) DO UPDATE SET
             group_key_hex = excluded.group_key_hex,
             created_at = excluded.created_at,
             key_generation = COALESCE(pending_key_generation, key_generation),
             pending_group_key_hex = NULL,
             pending_key_generation = NULL",
    )
    .bind(group_id)
    .bind(new_key_hex)
    .bind(created_at)
    .execute(&mut conn)
    .await?;

    Ok(())
}

// ---------------------------------------------------------------------------
// Delete
// ---------------------------------------------------------------------------

/// Remove `persona_id`'s durable key for one group, if present. A no-op
/// (not an error) if no row exists -- matches GroupKeyRegistry::clear's own
/// no-op-on-missing-entry semantics, which this call is meant to mirror.
pub async fn delete_group_key(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    group_id: &str,
) -> Result<(), PersonalStoreError> {
    let mut conn = open_personal_db(user_id, persona_id, key_hex).await?;

    sqlx::query("DELETE FROM group_keys WHERE group_id = ?")
        .bind(group_id)
        .execute(&mut conn)
        .await?;

    Ok(())
}

// ---------------------------------------------------------------------------
// Read
// ---------------------------------------------------------------------------

/// Every durable group key recorded for `persona_id`, in no particular
/// order. The only consumer (commands::auth::finish_login) is responsible
/// for validating each row's group_key_hex before use -- this function
/// returns raw stored TEXT values as-is, no decode/length validation here.
pub async fn list_group_keys(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
) -> Result<Vec<GroupKeyRow>, PersonalStoreError> {
    let mut conn = open_personal_db(user_id, persona_id, key_hex).await?;

    let rows = sqlx::query(
        "SELECT group_id, group_key_hex, created_at, group_display_name, \
         pending_group_key_hex, key_generation, pending_key_generation FROM group_keys",
    )
    .fetch_all(&mut conn)
    .await?;

    let mut result = Vec::with_capacity(rows.len());
    for r in rows {
        result.push(row_from(&r)?);
    }
    Ok(result)
}

/// One group's durable key row for `persona_id`, if any (items.id=635).
pub async fn get_group_key(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    group_id: &str,
) -> Result<Option<GroupKeyRow>, PersonalStoreError> {
    let mut conn = open_personal_db(user_id, persona_id, key_hex).await?;

    let row = sqlx::query(
        "SELECT group_id, group_key_hex, created_at, group_display_name, \
         pending_group_key_hex, key_generation, pending_key_generation \
         FROM group_keys WHERE group_id = ?",
    )
    .bind(group_id)
    .fetch_optional(&mut conn)
    .await?;

    Ok(match row {
        Some(r) => Some(row_from(&r)?),
        None => None,
    })
}

fn row_from(r: &sqlx::sqlite::SqliteRow) -> Result<GroupKeyRow, sqlx::Error> {
    Ok(GroupKeyRow {
        group_id: r.try_get("group_id")?,
        group_key_hex: r.try_get("group_key_hex")?,
        created_at: r.try_get("created_at")?,
        group_display_name: r.try_get("group_display_name")?,
        pending_group_key_hex: r.try_get("pending_group_key_hex")?,
        key_generation: u64::try_from(r.try_get::<i64, _>("key_generation")?).unwrap_or(0),
        pending_key_generation: r
            .try_get::<Option<i64>, _>("pending_key_generation")?
            .and_then(|g| u64::try_from(g).ok()),
    })
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    const PERSONAL_KEY_HEX: &str =
        "aabbccddeeff00112233445566778899aabbccddeeff0011223344556677aabb";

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
        TestEnv {
            _tempdir: tempdir,
            _lock: lock,
            saved_root,
        }
    }

    #[tokio::test]
    async fn save_then_list_round_trips() {
        let _env = setup().await;
        let user_id = "gk-user";
        let persona_id = "gk-persona";

        save_group_key(
            user_id,
            persona_id,
            PERSONAL_KEY_HEX,
            "group-1",
            "aa11",
            "2026-01-01T00:00:00Z",
            None,
        )
        .await
        .expect("save_group_key must succeed");

        let rows = list_group_keys(user_id, persona_id, PERSONAL_KEY_HEX)
            .await
            .expect("list_group_keys must succeed");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].group_id, "group-1");
        assert_eq!(rows[0].group_key_hex, "aa11");
        assert_eq!(rows[0].created_at, "2026-01-01T00:00:00Z");
    }

    #[tokio::test]
    async fn save_upserts_rather_than_duplicating() {
        let _env = setup().await;
        let user_id = "gk-user";
        let persona_id = "gk-persona";

        save_group_key(
            user_id,
            persona_id,
            PERSONAL_KEY_HEX,
            "group-1",
            "aa11",
            "2026-01-01T00:00:00Z",
            None,
        )
        .await
        .unwrap();
        save_group_key(
            user_id,
            persona_id,
            PERSONAL_KEY_HEX,
            "group-1",
            "bb22",
            "2026-02-02T00:00:00Z",
            None,
        )
        .await
        .unwrap();

        let rows = list_group_keys(user_id, persona_id, PERSONAL_KEY_HEX)
            .await
            .unwrap();
        assert_eq!(rows.len(), 1, "same group_id must overwrite, not duplicate");
        assert_eq!(rows[0].group_key_hex, "bb22");
        assert_eq!(rows[0].created_at, "2026-02-02T00:00:00Z");
    }

    #[tokio::test]
    async fn save_keeps_different_groups_independent() {
        let _env = setup().await;
        let user_id = "gk-user";
        let persona_id = "gk-persona";

        save_group_key(
            user_id,
            persona_id,
            PERSONAL_KEY_HEX,
            "group-1",
            "aa11",
            "2026-01-01T00:00:00Z",
            None,
        )
        .await
        .unwrap();
        save_group_key(
            user_id,
            persona_id,
            PERSONAL_KEY_HEX,
            "group-2",
            "cc33",
            "2026-01-02T00:00:00Z",
            None,
        )
        .await
        .unwrap();

        let mut rows = list_group_keys(user_id, persona_id, PERSONAL_KEY_HEX)
            .await
            .unwrap();
        rows.sort_by(|a, b| a.group_id.cmp(&b.group_id));
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].group_id, "group-1");
        assert_eq!(rows[1].group_id, "group-2");
    }

    #[tokio::test]
    async fn delete_removes_only_the_targeted_group() {
        let _env = setup().await;
        let user_id = "gk-user";
        let persona_id = "gk-persona";

        save_group_key(
            user_id,
            persona_id,
            PERSONAL_KEY_HEX,
            "group-1",
            "aa11",
            "2026-01-01T00:00:00Z",
            None,
        )
        .await
        .unwrap();
        save_group_key(
            user_id,
            persona_id,
            PERSONAL_KEY_HEX,
            "group-2",
            "cc33",
            "2026-01-02T00:00:00Z",
            None,
        )
        .await
        .unwrap();

        delete_group_key(user_id, persona_id, PERSONAL_KEY_HEX, "group-1")
            .await
            .expect("delete_group_key must succeed");

        let rows = list_group_keys(user_id, persona_id, PERSONAL_KEY_HEX)
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].group_id, "group-2");
    }

    #[tokio::test]
    async fn delete_on_missing_row_is_a_no_op() {
        let _env = setup().await;
        let user_id = "gk-user";
        let persona_id = "gk-persona";

        delete_group_key(user_id, persona_id, PERSONAL_KEY_HEX, "nonexistent")
            .await
            .expect("delete_group_key must not error when the row doesn't exist");
    }

    #[tokio::test]
    async fn list_on_fresh_persona_is_empty() {
        let _env = setup().await;
        let rows = list_group_keys("gk-user", "gk-fresh-persona", PERSONAL_KEY_HEX)
            .await
            .expect("list_group_keys must succeed on a never-written persona");
        assert!(rows.is_empty());
    }
}
