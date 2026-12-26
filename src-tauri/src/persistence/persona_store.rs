// src-tauri/src/persistence/persona_store.rs
//
// Persona CRUD operations. The Persona's shape is split across two stores
// (items.id=661, decisions.id=862):
//   shared.db (unencrypted)  personas(id, created_at), user_personas,
//                            focus_settings: ids and membership only
//   integration_keys.db      persona_registry: display name, type and colour
//                            (persona_registry_store.rs)
// shared.db is readable without the password, so a Persona's name and type
// (the domain information contextual separation protects) live only in the
// encrypted registry. Anything that needs a name or type therefore needs the
// user's data key; anything that only needs ids or membership (the lock path,
// the sweeps, access checks) uses list_persona_ids_for_user and
// is_user_in_persona and needs none.
//
// Replaces life_store.py as part of Phase C Persona model migration (D6-298).
//
// Persona is a personalization grouping only (D6-289, D6-291).
// No tier fields on the Persona record: tier enforcement is Focus-level.
// get_persona_for_user() performs membership validation plus the label lookup.
// Tier ceiling and privacy settings are read from focus_settings via
// focus_settings_store::get_focus_settings() at AUTHORIZE.
//
// floor_consent_preference lives in the Persona's personal.db
// (persona_floor_consent, personal_009.sql; personal_store.rs).
//
// QUERY STYLE: runtime sqlx::query() only, no query!() macros.
//
// CONNECTION MODEL: the shared.db part is pooled (items.id=483): shared.db is
// the one genuinely unencrypted DB in this topology, so it is the one
// exception to the per-call-connection rule the rest of persistence/ follows.
// Callers pass a &sqlx::SqlitePool in; every fn here does pool.acquire(). The
// registry part is one encrypted connection per call.

use crate::persistence::persona_registry_store::{
    self, PersonaRegistryEntry, UNNAMED_PERSONA_NAME, UNNAMED_PERSONA_TYPE,
};
use crate::persistence::savepoint::end_savepoint;
use sqlx::Row;
use thiserror::Error;

// ---------------------------------------------------------------------------
// Error type
// ---------------------------------------------------------------------------

#[derive(Debug, Error)]
pub enum PersonaStoreError {
    #[error("Database error: {0}")]
    Database(#[from] sqlx::Error),
    #[error("Persona '{0}' already exists")]
    AlreadyExists(String),
    #[error("Persona '{0}' not found")]
    NotFound(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// The user's encrypted registry could not be opened (no key, key epoch
    /// changed, migration failure).
    #[error("Persona registry unavailable: {0}")]
    Registry(String),
}

// ---------------------------------------------------------------------------
// Data type
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Persona {
    pub id: String,
    pub display_name: String,
    pub persona_type: String,
    pub created_at: String,
    /// The Persona colour (items.id=237), from the encrypted registry.
    pub color: Option<String>,
    /// COUNT of this persona's focus_settings rows (items.id=237). Computed
    /// via LEFT JOIN in every read query below; hardcoded to
    /// SEEDED_FOCUS_IDS.len() in create_persona, which seeds exactly those
    /// rows for every new persona (see create_persona's own doc comment).
    pub focus_count: i64,
}

/// The stored name of the Persona a new account starts with, and that the
/// empty-state card creates (items.id=685, decisions.id=867). Stored data, not a
/// translated string.
pub(crate) const PERSONAL_PERSONA_NAME: &str = "Personal";

/// Plain chat's Focus id, shown as "Quiet Rabbit Chat" (items.id=1079).
pub(crate) const PLAIN_CHAT_FOCUS_ID: &str = "quiet-rabbit-chat";

/// The key of Cloud Chat's per-Persona ceiling: a focus_settings row only, there
/// is no Focus of this id (commands::consent::request_chat_copy_gate3_review).
pub(crate) const CLOUD_CHAT_SETTINGS_ID: &str = "cloud-chat";

/// Focuses provisioned with default focus_settings for every persona at
/// creation time (create_persona below). The two chat keys stay whatever
/// starter set items.id=687 picks: a Persona without its row cannot chat, or
/// cannot copy for a Cloud Chat. role-assessment is not here: shared_001.sql's
/// seed covers every persona for it.
pub(crate) const SEEDED_FOCUS_IDS: [&str; 4] = [
    "research-and-buy",
    PLAIN_CHAT_FOCUS_ID,
    CLOUD_CHAT_SETTINGS_ID,
    "writing-assistant",
];

// ---------------------------------------------------------------------------
// Constraint error classifier
// ---------------------------------------------------------------------------

/// Classify a sqlx database error as AlreadyExists (UNIQUE violation) or
/// propagate as Database.
///
/// SQLite base constraint code is 19 (SQLITE_CONSTRAINT). With extended result
/// codes enabled, UNIQUE violations may surface as 1555 (SQLITE_CONSTRAINT_PRIMARYKEY)
/// or 2067 (SQLITE_CONSTRAINT_UNIQUE). We check both the numeric code and the
/// error message to be safe across sqlx versions and SQLite build configurations.
fn classify_constraint_error(persona_id: &str, e: sqlx::Error) -> PersonaStoreError {
    if let Some(db_err) = e.as_database_error() {
        let code = db_err.code().unwrap_or_default();
        let msg = db_err.message().to_lowercase();
        let is_unique = matches!(code.as_ref(), "19" | "1555" | "2067")
            || msg.contains("unique constraint failed");
        if is_unique {
            return PersonaStoreError::AlreadyExists(persona_id.to_owned());
        }
    }
    PersonaStoreError::Database(e)
}

fn registry_unavailable(e: impl std::fmt::Display) -> PersonaStoreError {
    PersonaStoreError::Registry(e.to_string())
}

// ---------------------------------------------------------------------------
// Read operations
// ---------------------------------------------------------------------------

/// Does a Persona with this id exist at all (any member)? shared.db only.
pub async fn persona_exists(
    pool: &sqlx::SqlitePool,
    persona_id: &str,
) -> Result<bool, PersonaStoreError> {
    let mut conn = pool.acquire().await?;
    let row = sqlx::query("SELECT 1 FROM personas WHERE id = ?")
        .bind(persona_id)
        .fetch_optional(&mut *conn)
        .await?;
    Ok(row.is_some())
}

/// The ids of every Persona the user belongs to, in join order. Needs neither
/// a key nor the registry: this is what the lock path, the sweeps and the
/// login recovery use, because they only need to know which Personas exist.
pub async fn list_persona_ids_for_user(
    pool: &sqlx::SqlitePool,
    user_id: &str,
) -> Result<Vec<String>, PersonaStoreError> {
    let mut conn = pool.acquire().await?;
    let ids: Vec<String> = sqlx::query_scalar(
        "SELECT persona_id FROM user_personas WHERE user_id = ? ORDER BY joined_at, persona_id",
    )
    .bind(user_id)
    .fetch_all(&mut *conn)
    .await?;
    Ok(ids)
}

fn assemble(
    id: String,
    created_at: String,
    focus_count: i64,
    entry: Option<&PersonaRegistryEntry>,
) -> Persona {
    match entry {
        Some(e) => Persona {
            id,
            display_name: e.display_name.clone(),
            persona_type: e.persona_type.clone(),
            created_at,
            color: e.color.clone(),
            focus_count,
        },
        None => Persona {
            id,
            display_name: UNNAMED_PERSONA_NAME.to_owned(),
            persona_type: UNNAMED_PERSONA_TYPE.to_owned(),
            created_at,
            color: None,
            focus_count,
        },
    }
}

/// Fetch a persona only if the user has membership.
/// Returns None if not found or user is not a member.
/// Membership validation plus the encrypted label (needs the data key). A
/// caller that only needs the membership answer uses is_user_in_persona.
pub async fn get_persona_for_user(
    pool: &sqlx::SqlitePool,
    user_id: &str,
    key_hex: &str,
    persona_id: &str,
) -> Result<Option<Persona>, PersonaStoreError> {
    let row = {
        let mut conn = pool.acquire().await?;
        sqlx::query(
            "SELECT p.id, p.created_at, COUNT(fs.focus_id) AS focus_count
             FROM personas p
             JOIN user_personas up ON up.persona_id = p.id
             LEFT JOIN focus_settings fs ON fs.persona_id = p.id
             WHERE up.user_id = ? AND p.id = ?
             GROUP BY p.id",
        )
        .bind(user_id)
        .bind(persona_id)
        .fetch_optional(&mut *conn)
        .await?
    };
    let Some(r) = row else {
        return Ok(None);
    };

    let mut keys = persona_registry_store::open(user_id, key_hex)
        .await
        .map_err(registry_unavailable)?;
    let entry = persona_registry_store::get_conn(&mut keys, persona_id).await?;
    Ok(Some(assemble(
        r.try_get("id")?,
        r.try_get("created_at")?,
        r.try_get("focus_count")?,
        entry.as_ref(),
    )))
}

/// Return all personas accessible to a user, ordered by display_name (needs
/// the data key for the names).
pub async fn list_personas_for_user(
    pool: &sqlx::SqlitePool,
    user_id: &str,
    key_hex: &str,
) -> Result<Vec<Persona>, PersonaStoreError> {
    let rows = {
        let mut conn = pool.acquire().await?;
        sqlx::query(
            "SELECT p.id, p.created_at, COUNT(fs.focus_id) AS focus_count
             FROM personas p
             JOIN user_personas up ON up.persona_id = p.id
             LEFT JOIN focus_settings fs ON fs.persona_id = p.id
             WHERE up.user_id = ?
             GROUP BY p.id",
        )
        .bind(user_id)
        .fetch_all(&mut *conn)
        .await?
    };

    let mut keys = persona_registry_store::open(user_id, key_hex)
        .await
        .map_err(registry_unavailable)?;
    let registry = persona_registry_store::all_conn(&mut keys).await?;

    let mut personas = Vec::with_capacity(rows.len());
    for r in &rows {
        let id: String = r.try_get("id")?;
        let entry = registry.get(&id);
        personas.push(assemble(
            id,
            r.try_get("created_at")?,
            r.try_get("focus_count")?,
            entry,
        ));
    }
    personas.sort_by(|a, b| a.display_name.cmp(&b.display_name));
    Ok(personas)
}

// ---------------------------------------------------------------------------
// Write operations
// ---------------------------------------------------------------------------

/// The shared.db half of create_persona: the personas anchor row, the
/// creator's membership and the seeded focus_settings, atomically under one
/// SAVEPOINT.
async fn insert_shared_rows(
    pool: &sqlx::SqlitePool,
    persona_id: &str,
    creator_user_id: &str,
    created_at: &str,
) -> Result<(), PersonaStoreError> {
    let mut conn = pool.acquire().await?;

    sqlx::query("SAVEPOINT create_persona")
        .execute(&mut *conn)
        .await?;

    let step: Result<(), sqlx::Error> = async {
        sqlx::query("INSERT INTO personas (id, created_at) VALUES (?, ?)")
            .bind(persona_id)
            .bind(created_at)
            .execute(&mut *conn)
            .await?;

        sqlx::query(
            "INSERT INTO user_personas (user_id, persona_id, joined_at)
             VALUES (?, ?, ?)",
        )
        .bind(creator_user_id)
        .bind(persona_id)
        .bind(created_at)
        .execute(&mut *conn)
        .await?;

        // Seed focus_settings for this persona (see SEEDED_FOCUS_IDS doc
        // comment) -- Open profile defaults matching shared_001.sql's
        // original seed: bidirectional, shared, privacy_tier=2,
        // focus_profile='open'. max_permitted_tier is each Focus's own
        // default user ceiling (items.id=762, tier_manifest::
        // default_user_ceiling; all are still 'anonymous_required', the
        // string-native form of the old numeric 2, items.id=529).
        // Inserted on the same `conn` inside this savepoint (not via
        // focus_settings_store::create_focus_settings, which would acquire
        // a separate pooled connection -- shared.db enforces
        // foreign_keys(true), and a separate connection cannot see this
        // persona row until this savepoint commits).
        for focus_id in SEEDED_FOCUS_IDS {
            sqlx::query(
                "INSERT INTO focus_settings
                 (persona_id, focus_id, context_flow, library_visibility,
                  privacy_tier, max_permitted_tier, focus_profile, voice_override,
                  created_at, updated_at)
                 VALUES (?, ?, 'bidirectional', 'shared', 2, ?, 'open', NULL, ?, ?)",
            )
            .bind(persona_id)
            .bind(focus_id)
            .bind(crate::conductor::tier_manifest::default_user_ceiling(focus_id).as_str())
            .bind(created_at)
            .bind(created_at)
            .execute(&mut *conn)
            .await?;
        }

        Ok(())
    }
    .await;

    // end_savepoint RELEASEs on success and otherwise undoes the savepoint
    // (also after a failed RELEASE), so the pooled connection goes back to
    // the pool outside any transaction.
    let step = step.map_err(|e| classify_constraint_error(persona_id, e));
    end_savepoint(conn, "create_persona", step).await
}

/// Create a new persona and atomically add the creator as a member.
/// Returns Err(AlreadyExists) if persona_id already exists.
/// Atomic: INSERT personas + INSERT user_personas under a SAVEPOINT.
/// No tier parameters — tier settings belong to focus_settings (D6-297).
///
/// ORDER (the account-creation rule of items.id=614): the encrypted registry
/// entry is written FIRST and the shared.db rows second, so a Persona row never
/// exists without a place for its name. If the shared.db part fails the entry is
/// removed again. The registry insert is a plain INSERT, so an id that already
/// has an entry fails there and nothing existing is overwritten.
///
/// color (items.id=237, HANDOFF_IPC_SURFACE.md row 15: "create_persona |
/// name, color?"): stored in the registry entry.
pub async fn create_persona(
    pool: &sqlx::SqlitePool,
    persona_id: &str,
    display_name: &str,
    persona_type: &str,
    creator_user_id: &str,
    key_hex: &str,
    color: Option<&str>,
) -> Result<Persona, PersonaStoreError> {
    let created_at = crate::providers::utils::now();

    let mut keys = persona_registry_store::open(creator_user_id, key_hex)
        .await
        .map_err(registry_unavailable)?;
    let entry = PersonaRegistryEntry {
        persona_id: persona_id.to_owned(),
        display_name: display_name.to_owned(),
        persona_type: persona_type.to_owned(),
        color: color.map(str::to_owned),
        created_at: created_at.clone(),
    };
    persona_registry_store::insert_conn(&mut keys, &entry)
        .await
        .map_err(|e| classify_constraint_error(persona_id, e))?;

    if let Err(e) = insert_shared_rows(pool, persona_id, creator_user_id, &created_at).await {
        // Best effort: an entry left behind is inert (no shared.db row points
        // at it) but would block a retry with the same id.
        if let Err(cleanup) = persona_registry_store::delete_conn(&mut keys, persona_id).await {
            log::warn!("create_persona: could not remove registry entry after failure: {cleanup}");
        }
        return Err(e);
    }

    // items.id=1083: the second copy. A failure is made good at the next
    // sign-in.
    if crate::persistence::persona_label_store::copy(creator_user_id, key_hex, &entry)
        .await
        .is_err()
    {
        log::warn!("create_persona: the copy of the name was not written");
    }

    Ok(Persona {
        id: persona_id.to_owned(),
        display_name: display_name.to_owned(),
        persona_type: persona_type.to_owned(),
        created_at,
        color: color.map(str::to_owned),
        focus_count: SEEDED_FOCUS_IDS.len() as i64,
    })
}

/// Delete a persona and all user_persona memberships (CASCADE), and the
/// calling user's registry entry. Other members' entries (if any) are left:
/// they are inert once the shared.db row is gone.
/// Returns true if deleted, false if not found.
/// Does NOT delete per-persona databases (personal.db, outputs.db) --
/// those require explicit user confirmation and a separate cleanup operation.
pub async fn delete_persona(
    pool: &sqlx::SqlitePool,
    user_id: &str,
    key_hex: &str,
    persona_id: &str,
) -> Result<bool, PersonaStoreError> {
    let deleted = {
        let mut conn = pool.acquire().await?;
        let result = sqlx::query("DELETE FROM personas WHERE id = ?")
            .bind(persona_id)
            .execute(&mut *conn)
            .await?;
        result.rows_affected() > 0
    };
    if deleted {
        let mut keys = persona_registry_store::open(user_id, key_hex)
            .await
            .map_err(registry_unavailable)?;
        persona_registry_store::delete_conn(&mut keys, persona_id).await?;
    }
    Ok(deleted)
}

// ---------------------------------------------------------------------------
// User-persona membership
// ---------------------------------------------------------------------------

/// Add a user to a persona.
/// Returns true if added, false if already a member.
/// Returns Err(NotFound) if persona does not exist.
/// Membership only: the added user's own registry entry (their label for the
/// Persona) is written from that user's session; until then they see the
/// placeholder name.
pub async fn add_user_to_persona(
    pool: &sqlx::SqlitePool,
    user_id: &str,
    persona_id: &str,
) -> Result<bool, PersonaStoreError> {
    // Verify persona exists first — mirrors Python LookupError behavior.
    if !persona_exists(pool, persona_id).await? {
        return Err(PersonaStoreError::NotFound(persona_id.to_owned()));
    }

    let mut conn = pool.acquire().await?;
    let timestamp = crate::providers::utils::now();

    let result = sqlx::query(
        "INSERT OR IGNORE INTO user_personas (user_id, persona_id, joined_at)
         VALUES (?, ?, ?)",
    )
    .bind(user_id)
    .bind(persona_id)
    .bind(&timestamp)
    .execute(&mut *conn)
    .await?;

    // rows_affected == 0 means OR IGNORE fired — already a member.
    Ok(result.rows_affected() > 0)
}

/// Remove a user from a persona.
/// Returns true if removed, false if not a member.
pub async fn remove_user_from_persona(
    pool: &sqlx::SqlitePool,
    user_id: &str,
    persona_id: &str,
) -> Result<bool, PersonaStoreError> {
    let mut conn = pool.acquire().await?;

    let result = sqlx::query("DELETE FROM user_personas WHERE user_id = ? AND persona_id = ?")
        .bind(user_id)
        .bind(persona_id)
        .execute(&mut *conn)
        .await?;

    Ok(result.rows_affected() > 0)
}

/// Check if a user is a member of a persona.
pub async fn is_user_in_persona(
    pool: &sqlx::SqlitePool,
    user_id: &str,
    persona_id: &str,
) -> Result<bool, PersonaStoreError> {
    let mut conn = pool.acquire().await?;

    let row = sqlx::query("SELECT 1 FROM user_personas WHERE user_id = ? AND persona_id = ?")
        .bind(user_id)
        .bind(persona_id)
        .fetch_optional(&mut *conn)
        .await?;

    Ok(row.is_some())
}

/// Test-only: create a Persona, registry entry included, under a fixed test
/// data key. For a fixture whose user opens integration_keys.db under that one
/// key only (the key of a file is fixed by its first open). Fixtures with
/// their own keys use create_persona with it, or the anchor-only helper below.
/// The data root must already point at a tempdir (get_data_root panics
/// otherwise, so a test can never write user data to a real location).
#[cfg(test)]
pub(crate) const TEST_PERSONA_KEY_HEX: &str =
    "0101010101010101010101010101010101010101010101010101010101010101";

/// Test-only: the shared.db rows of a Persona with NO registry entry, for the
/// many fixtures that need a Persona (membership, focus_settings) but never
/// read its name, and that run under their own data key. The Persona lists
/// with the placeholder name. Same shared.db rows and SAVEPOINT as
/// create_persona.
#[cfg(test)]
pub(crate) async fn create_persona_anchor_for_test(
    pool: &sqlx::SqlitePool,
    persona_id: &str,
    creator_user_id: &str,
) -> Result<(), PersonaStoreError> {
    let created_at = crate::providers::utils::now();
    insert_shared_rows(pool, persona_id, creator_user_id, &created_at).await
}

#[cfg(test)]
pub(crate) async fn create_persona_for_test(
    pool: &sqlx::SqlitePool,
    persona_id: &str,
    display_name: &str,
    persona_type: &str,
    creator_user_id: &str,
    color: Option<&str>,
) -> Result<Persona, PersonaStoreError> {
    create_persona(
        pool,
        persona_id,
        display_name,
        persona_type,
        creator_user_id,
        TEST_PERSONA_KEY_HEX,
        color,
    )
    .await
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::ENV_MUTEX;
    use sqlx::sqlite::SqlitePoolOptions;
    use sqlx::ConnectOptions;

    /// Points QR_DATA_ROOT at a temp dir and restores it on drop, including
    /// when an assertion panics.
    struct RootGuard(Option<String>);

    impl RootGuard {
        fn set(path: &std::path::Path) -> Self {
            let saved = std::env::var("QR_DATA_ROOT").ok();
            std::env::set_var("QR_DATA_ROOT", path);
            RootGuard(saved)
        }
    }

    impl Drop for RootGuard {
        fn drop(&mut self) {
            match &self.0 {
                Some(v) => std::env::set_var("QR_DATA_ROOT", v),
                None => std::env::remove_var("QR_DATA_ROOT"),
            }
        }
    }

    /// items.id=615: a failed create_persona must hand its pooled connection
    /// back outside any transaction. The pool has ONE connection so the
    /// failed call's connection is the one the next call reuses; a second,
    /// independent connection proves the later write really committed.
    #[tokio::test]
    async fn a_failed_create_persona_leaves_the_pooled_connection_reusable() {
        let _lock = ENV_MUTEX.lock().await;
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        let _root = RootGuard::set(tempdir.path());

        {
            crate::persistence::migrations::migrate_shared_db()
                .await
                .expect("shared.db migration must succeed in test setup");
            let opts = crate::providers::utils::connect_options_unencrypted(
                &crate::providers::utils::db_path_shared(),
            );
            let pool = SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with(opts.clone())
                .await
                .expect("single-connection shared.db pool must connect");

            // The personas INSERT succeeds, then user_personas fails its
            // foreign key (no such user): a real mid-savepoint failure.
            let failed =
                create_persona_for_test(&pool, "p-fail", "Fails", "personal", "no-such-user", None)
                    .await;
            assert!(
                matches!(failed, Err(PersonaStoreError::Database(_))),
                "{failed:?}"
            );
            assert!(!persona_exists(&pool, "p-fail").await.unwrap());
            // items.id=661: the encrypted registry entry written first is
            // removed again when the shared.db part fails.
            let mut keys = persona_registry_store::open("no-such-user", TEST_PERSONA_KEY_HEX)
                .await
                .unwrap();
            assert!(persona_registry_store::get_conn(&mut keys, "p-fail")
                .await
                .unwrap()
                .is_none());

            crate::auth::user_store::create_user(
                &pool,
                "u1",
                "Alice",
                "admin",
                true,
                b"salt1234",
                1024,
                1,
                1,
                &[0u8; 32],
            )
            .await
            .expect("create_user should succeed");
            create_persona_for_test(&pool, "p-ok", "Works", "personal", "u1", None)
                .await
                .expect("a second create_persona on the same pool must succeed");

            // A fresh connection sees it. Were the first connection still
            // inside the failed savepoint's transaction, the second
            // persona would be uncommitted and invisible here.
            let mut fresh = opts.connect().await.expect("fresh connection must open");
            let (n,): (i64,) = sqlx::query_as("SELECT count(*) FROM personas WHERE id = 'p-ok'")
                .fetch_one(&mut fresh)
                .await
                .unwrap();
            assert_eq!(n, 1, "the second persona must be committed");
            drop(fresh);

            // And the pooled connection can open a write transaction.
            sqlx::query("BEGIN IMMEDIATE").execute(&pool).await.unwrap();
            sqlx::query("ROLLBACK").execute(&pool).await.unwrap();
        }
    }

    /// items.id=822: when the RELEASE itself fails (a deferred foreign key
    /// failing at commit), create_persona must undo the savepoint and hand
    /// its pooled connection back outside any transaction.
    #[tokio::test]
    async fn a_failed_release_in_create_persona_leaves_the_pooled_connection_reusable() {
        let _lock = ENV_MUTEX.lock().await;
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        let _root = RootGuard::set(tempdir.path());

        crate::persistence::migrations::migrate_shared_db()
            .await
            .expect("shared.db migration must succeed in test setup");
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(crate::providers::utils::connect_options_unencrypted(
                &crate::providers::utils::db_path_shared(),
            ))
            .await
            .expect("single-connection shared.db pool must connect");
        crate::auth::user_store::create_user(
            &pool,
            "u1",
            "Alice",
            "admin",
            true,
            b"salt1234",
            1024,
            1,
            1,
            &[0u8; 32],
        )
        .await
        .expect("create_user should succeed");
        {
            let mut conn = pool.acquire().await.unwrap();
            crate::persistence::savepoint::arm_release_failure(&mut conn, "personas").await;
        }

        let failed = create_persona_for_test(&pool, "p-rel", "Rel", "personal", "u1", None).await;
        assert!(
            matches!(failed, Err(PersonaStoreError::Database(_))),
            "{failed:?}"
        );

        // Same (only) connection: outside a transaction, the write undone.
        sqlx::query("BEGIN IMMEDIATE").execute(&pool).await.unwrap();
        sqlx::query("ROLLBACK").execute(&pool).await.unwrap();
        assert!(!persona_exists(&pool, "p-rel").await.unwrap());
    }

    async fn one_user_pool(tempdir: &std::path::Path) -> (RootGuard, sqlx::SqlitePool) {
        let root = RootGuard::set(tempdir);
        crate::persistence::migrations::migrate_shared_db()
            .await
            .expect("shared.db migration must succeed in test setup");
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(crate::providers::utils::connect_options_unencrypted(
                &crate::providers::utils::db_path_shared(),
            ))
            .await
            .expect("shared.db pool must connect");
        crate::auth::user_store::create_user(
            &pool,
            "u1",
            "Alice",
            "admin",
            true,
            b"salt1234",
            1024,
            1,
            1,
            &[0u8; 32],
        )
        .await
        .expect("create_user should succeed");
        (root, pool)
    }

    /// items.id=661: names and types are readable only through the encrypted
    /// registry, never from the shared.db rows.
    /// items.id=762 C2: a new Persona's focus_settings rows take each Focus's own
    /// default user ceiling (tier_manifest::default_user_ceiling). Every shipped
    /// value equals the old literal, so the seed is proved with the test
    /// override: the old literal ignores it.
    #[tokio::test]
    async fn a_new_persona_takes_each_focus_default_user_ceiling() {
        use crate::conductor::tier_manifest::{default_user_ceiling, test_override};
        use crate::conductor::tokens::ExternalAccess;
        let _lock = ENV_MUTEX.lock().await;
        let tempdir = tempfile::tempdir().unwrap();
        let (_root, pool) = one_user_pool(tempdir.path()).await;

        create_persona_for_test(&pool, "p-1", "One", "standard", "u1", None)
            .await
            .unwrap();
        let guard = test_override::set("writing-assistant", ExternalAccess::LocalOnly);
        create_persona_for_test(&pool, "p-2", "Two", "standard", "u1", None)
            .await
            .unwrap();
        drop(guard);

        let rows = |persona: &'static str| {
            let pool = pool.clone();
            async move {
                sqlx::query_as::<_, (String, String)>(
                    "SELECT focus_id, max_permitted_tier FROM focus_settings
                     WHERE persona_id = ? ORDER BY focus_id",
                )
                .bind(persona)
                .fetch_all(&pool)
                .await
                .unwrap()
            }
        };
        let mut want: Vec<(String, String)> = SEEDED_FOCUS_IDS
            .iter()
            .map(|id| (id.to_string(), default_user_ceiling(id).as_str().to_owned()))
            .collect();
        want.sort();
        assert_eq!(rows("p-1").await, want, "no default changes value");
        assert!(want.iter().all(|(_, t)| t == "anonymous_required"));

        let second = rows("p-2").await;
        assert!(second.contains(&("writing-assistant".to_owned(), "local_only".to_owned())));
        assert_eq!(
            second
                .iter()
                .filter(|(_, t)| t == "anonymous_required")
                .count(),
            SEEDED_FOCUS_IDS.len() - 1,
            "only the overridden Focus moved"
        );
    }

    #[tokio::test]
    async fn names_and_types_live_only_in_the_registry() {
        let _lock = ENV_MUTEX.lock().await;
        let tempdir = tempfile::tempdir().unwrap();
        let (_root, pool) = one_user_pool(tempdir.path()).await;

        let made = create_persona_for_test(&pool, "p-1", "Zeta", "protected", "u1", Some("#fff"))
            .await
            .unwrap();
        create_persona_for_test(&pool, "p-2", "Alpha", "standard", "u1", None)
            .await
            .unwrap();
        assert_eq!(made.display_name, "Zeta");

        let listed = list_personas_for_user(&pool, "u1", TEST_PERSONA_KEY_HEX)
            .await
            .unwrap();
        let names: Vec<&str> = listed.iter().map(|p| p.display_name.as_str()).collect();
        assert_eq!(names, vec!["Alpha", "Zeta"], "ordered by name");
        let zeta = listed.iter().find(|p| p.id == "p-1").unwrap();
        assert_eq!(zeta.persona_type, "protected");
        assert_eq!(zeta.color.as_deref(), Some("#fff"));
        assert_eq!(zeta.focus_count, SEEDED_FOCUS_IDS.len() as i64);

        // The shared.db row carries no name, type or colour column at all.
        let columns: Vec<(i64, String, String, i64, Option<String>, i64)> =
            sqlx::query_as("PRAGMA table_info(personas)")
                .fetch_all(&pool)
                .await
                .unwrap();
        let names: Vec<&str> = columns.iter().map(|c| c.1.as_str()).collect();
        assert_eq!(names, vec!["id", "created_at"]);

        let one = get_persona_for_user(&pool, "u1", TEST_PERSONA_KEY_HEX, "p-1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(one.display_name, "Zeta");
        assert!(
            get_persona_for_user(&pool, "other", TEST_PERSONA_KEY_HEX, "p-1")
                .await
                .unwrap()
                .is_none(),
            "a non-member gets nothing"
        );
    }

    /// The ids-only listing needs no key and no registry, which is what the
    /// lock path relies on after the key registry has been cleared.
    #[tokio::test]
    async fn the_ids_only_listing_needs_no_key() {
        let _lock = ENV_MUTEX.lock().await;
        let tempdir = tempfile::tempdir().unwrap();
        let (_root, pool) = one_user_pool(tempdir.path()).await;
        create_persona_for_test(&pool, "p-1", "One", "standard", "u1", None)
            .await
            .unwrap();
        create_persona_for_test(&pool, "p-2", "Two", "standard", "u1", None)
            .await
            .unwrap();

        let mut ids = list_persona_ids_for_user(&pool, "u1").await.unwrap();
        ids.sort();
        assert_eq!(ids, vec!["p-1".to_owned(), "p-2".to_owned()]);
        assert!(is_user_in_persona(&pool, "u1", "p-1").await.unwrap());
        assert!(list_persona_ids_for_user(&pool, "nobody")
            .await
            .unwrap()
            .is_empty());
    }

    /// A Persona with a shared.db row but no registry entry for this user
    /// lists with the placeholder instead of failing the whole list.
    #[tokio::test]
    async fn a_persona_without_a_registry_entry_lists_with_the_placeholder() {
        let _lock = ENV_MUTEX.lock().await;
        let tempdir = tempfile::tempdir().unwrap();
        let (_root, pool) = one_user_pool(tempdir.path()).await;
        create_persona_for_test(&pool, "p-1", "Named", "protected", "u1", None)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO personas (id, created_at) VALUES ('p-bare', '2026-01-01T00:00:00Z')",
        )
        .execute(&pool)
        .await
        .unwrap();
        add_user_to_persona(&pool, "u1", "p-bare").await.unwrap();

        let listed = list_personas_for_user(&pool, "u1", TEST_PERSONA_KEY_HEX)
            .await
            .unwrap();
        assert_eq!(listed.len(), 2);
        let bare = listed.iter().find(|p| p.id == "p-bare").unwrap();
        assert_eq!(bare.display_name, UNNAMED_PERSONA_NAME);
        assert_eq!(bare.persona_type, UNNAMED_PERSONA_TYPE);
    }

    /// A second create with an id that already has an entry fails without
    /// touching the existing entry.
    #[tokio::test]
    async fn creating_an_existing_id_is_refused_and_changes_nothing() {
        let _lock = ENV_MUTEX.lock().await;
        let tempdir = tempfile::tempdir().unwrap();
        let (_root, pool) = one_user_pool(tempdir.path()).await;
        create_persona_for_test(&pool, "p-1", "Original", "standard", "u1", None)
            .await
            .unwrap();
        let again = create_persona_for_test(&pool, "p-1", "Other", "standard", "u1", None).await;
        assert!(
            matches!(again, Err(PersonaStoreError::AlreadyExists(_))),
            "{again:?}"
        );
        let one = get_persona_for_user(&pool, "u1", TEST_PERSONA_KEY_HEX, "p-1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(one.display_name, "Original");
    }

    #[tokio::test]
    async fn delete_persona_removes_the_shared_row_and_the_callers_entry() {
        let _lock = ENV_MUTEX.lock().await;
        let tempdir = tempfile::tempdir().unwrap();
        let (_root, pool) = one_user_pool(tempdir.path()).await;
        create_persona_for_test(&pool, "p-1", "Gone", "standard", "u1", None)
            .await
            .unwrap();
        assert!(delete_persona(&pool, "u1", TEST_PERSONA_KEY_HEX, "p-1")
            .await
            .unwrap());
        assert!(!persona_exists(&pool, "p-1").await.unwrap());
        let mut keys = persona_registry_store::open("u1", TEST_PERSONA_KEY_HEX)
            .await
            .unwrap();
        assert!(persona_registry_store::all_conn(&mut keys)
            .await
            .unwrap()
            .is_empty());
        assert!(!delete_persona(&pool, "u1", TEST_PERSONA_KEY_HEX, "p-1")
            .await
            .unwrap());
    }
}
