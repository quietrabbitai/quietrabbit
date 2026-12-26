//! A second copy of each Persona's name, type and colour, in that Persona's own
//! personal.db (items.id=1083, personal_020.sql). persona_registry_store stays
//! the authority: the copy is read only for a Persona that has no registry
//! entry, and then fills the registry again.
//!
//! It never leaves this computer, and this is the only file that names the
//! table, so that no export, sync, share or view copy can carry it.
//!
//! Nothing changes a Persona's type after it is made, so a copy cannot hold a
//! looser type than the registry did.

use sqlx::{ConnectOptions, Connection, Row, SqliteConnection};

use crate::auth::subkeys::{self, DbPurpose};
use crate::persistence::persona_registry_store::{self as registry, PersonaRegistryEntry};
use crate::persistence::personal_store;
use crate::providers::utils::connect_options_encrypted;

/// Whether the copy already says what `entry` says. Read-only and without a
/// migration run, so that a facts file with nothing to change is not written
/// to. Anything that stops the read answers `false`, and `copy` deals with it.
async fn is_current(user_id: &str, key_hex: &str, entry: &PersonaRegistryEntry) -> bool {
    peek(user_id, key_hex, &entry.persona_id)
        .await
        .is_ok_and(|found| found.as_ref() == Some(entry))
}

async fn peek(
    user_id: &str,
    key_hex: &str,
    persona_id: &str,
) -> Result<Option<PersonaRegistryEntry>, String> {
    crate::auth::epoch_guard::ensure_current(user_id)
        .await
        .map_err(|e| e.to_string())?;
    let path = facts_file(user_id, persona_id)?;
    if !path.is_file() {
        return Ok(None);
    }
    let key = subkeys::db_key_hex(user_id, key_hex, DbPurpose::Personal, persona_id)
        .map_err(|e| e.to_string())?;
    let mut conn = connect_options_encrypted(&path, &key)
        .map_err(|e| e.to_string())?
        .create_if_missing(false)
        .read_only(true)
        .connect()
        .await
        .map_err(|e| e.to_string())?;
    let found = select(&mut conn, persona_id).await;
    conn.close().await.map_err(|e| e.to_string())?;
    found
}

fn facts_file(user_id: &str, persona_id: &str) -> Result<std::path::PathBuf, String> {
    Ok(
        crate::persistence::path_segment::persona_dir(user_id, persona_id)
            .map_err(|e| e.to_string())?
            .join("personal.db"),
    )
}

async fn select(
    conn: &mut SqliteConnection,
    persona_id: &str,
) -> Result<Option<PersonaRegistryEntry>, String> {
    let row = sqlx::query(
        "SELECT display_name, persona_type, color, created_at
         FROM persona_label WHERE persona_id = ?",
    )
    .bind(persona_id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(|e| e.to_string())?;
    let Some(row) = row else {
        return Ok(None);
    };
    let text = |name| row.try_get::<String, _>(name).map_err(|e| e.to_string());
    Ok(Some(PersonaRegistryEntry {
        persona_id: persona_id.to_owned(),
        display_name: text("display_name")?,
        persona_type: text("persona_type")?,
        color: row.try_get("color").map_err(|e| e.to_string())?,
        created_at: text("created_at")?,
    }))
}

/// Write the copy of `entry`.
pub async fn copy(
    user_id: &str,
    key_hex: &str,
    entry: &PersonaRegistryEntry,
) -> Result<(), String> {
    let mut conn = personal_store::open_personal_db(user_id, &entry.persona_id, key_hex)
        .await
        .map_err(|e| e.to_string())?;
    sqlx::query(
        "INSERT OR REPLACE INTO persona_label
         (persona_id, display_name, persona_type, color, created_at)
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(&entry.persona_id)
    .bind(&entry.display_name)
    .bind(&entry.persona_type)
    .bind(&entry.color)
    .bind(&entry.created_at)
    .execute(&mut conn)
    .await
    .map_err(|e| e.to_string())?;
    conn.close().await.map_err(|e| e.to_string())
}

/// The copy for one Persona, without making the file when it is not there.
pub async fn read(
    user_id: &str,
    key_hex: &str,
    persona_id: &str,
) -> Result<Option<PersonaRegistryEntry>, String> {
    if !facts_file(user_id, persona_id)?.is_file() {
        return Ok(None);
    }
    let mut conn = personal_store::open_personal_db(user_id, persona_id, key_hex)
        .await
        .map_err(|e| e.to_string())?;
    let found = select(&mut conn, persona_id).await;
    conn.close().await.map_err(|e| e.to_string())?;
    found
}

/// Bring the registry and the copies of this account's Personas into step: a
/// registry entry is copied, and a missing one is filled from its copy. Then the
/// waiting damage notice says names were lost only if some still are.
///
/// Best effort: a facts file that does not open is left for its own screen, and
/// nothing here keeps the person out.
pub async fn reconcile(pool: &sqlx::SqlitePool, user_id: &str, key_hex: &str) {
    if let Err(e) = try_reconcile(pool, user_id, key_hex).await {
        log::warn!("persona_label: Persona names were not checked: {e}");
    }
}

async fn try_reconcile(
    pool: &sqlx::SqlitePool,
    user_id: &str,
    key_hex: &str,
) -> Result<(), String> {
    let personas: Vec<String> =
        sqlx::query_scalar("SELECT persona_id FROM user_personas WHERE user_id = ?")
            .bind(user_id)
            .fetch_all(pool)
            .await
            .map_err(|e| e.to_string())?;
    let mut keys = registry::open(user_id, key_hex)
        .await
        .map_err(|e| e.to_string())?;
    let mut unnamed = false;
    for persona_id in &personas {
        let known = registry::get_conn(&mut keys, persona_id)
            .await
            .map_err(|e| e.to_string())?;
        let done = match known {
            Some(entry) if is_current(user_id, key_hex, &entry).await => Ok(()),
            Some(entry) => copy(user_id, key_hex, &entry).await,
            None => match read(user_id, key_hex, persona_id).await {
                Ok(Some(entry)) => registry::insert_conn(&mut keys, &entry)
                    .await
                    .map_err(|e| e.to_string()),
                Ok(None) => {
                    unnamed = true;
                    Ok(())
                }
                Err(e) => {
                    unnamed = true;
                    Err(e)
                }
            },
        };
        // The error can hold a path: it is not written to the log.
        if done.is_err() {
            log::warn!("persona_label: a Persona's copy of its name could not be used");
        }
    }
    let dir = crate::persistence::path_segment::user_dir(user_id).map_err(|e| e.to_string())?;
    crate::auth::keys_salvage::settle_names_notice(&dir, unnamed).map_err(|e| e.to_string())
}
