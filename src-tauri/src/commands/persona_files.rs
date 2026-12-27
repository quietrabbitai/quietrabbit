//! One damaged file of a Persona (items.id=1083, Jason's ruling 5): the
//! screen says so and offers to set it aside and start a new one. Nothing is
//! deleted, and nobody is told to change their password.

use tauri::State;

use crate::auth::account_files::{self, Trouble};
use crate::auth::key_rotation_io::{self as io, ItemTarget};
use crate::auth::registry::KeyRegistry;
use crate::commands::key_rotation::DamagedKind;
use crate::persistence::migrations::{self, MigrationError};

const FILES: [(DamagedKind, &str); 3] = [
    (DamagedKind::PersonalFacts, "personal.db"),
    (DamagedKind::ChatHistory, "messages.db"),
    (DamagedKind::SavedResults, "outputs.db"),
];

struct Found {
    path: std::path::PathBuf,
    target: io::DbTarget,
}

/// The ordinary open of the file of `kind`, under the account's data key.
async fn opened(
    user_id: &str,
    data_key: &str,
    persona_id: &str,
    kind: DamagedKind,
) -> Result<u32, MigrationError> {
    match kind {
        DamagedKind::PersonalFacts => {
            migrations::migrate_personal_db(user_id, persona_id, data_key).await
        }
        DamagedKind::ChatHistory => {
            migrations::migrate_messages_db(user_id, persona_id, data_key).await
        }
        _ => migrations::migrate_outputs_db(user_id, persona_id, data_key).await,
    }
}

/// The file of `kind`, only if it is there, does not open and is damaged. A
/// busy file, a full disk or a newer schema is not damage.
async fn damaged(
    user_id: &str,
    dek: &[u8; 32],
    epoch: u64,
    persona_id: &str,
    kind: DamagedKind,
) -> Option<Found> {
    let (_, name) = FILES.iter().find(|(k, _)| *k == kind)?;
    let rel = format!("personas/{persona_id}/{name}");
    let ItemTarget::Db(target) = io::target_for_rel_path(&rel)? else {
        return None;
    };
    let path = crate::persistence::path_segment::user_dir(user_id)
        .ok()?
        .join(rel);
    if !path.is_file() {
        return None;
    }
    let key = io::db_key_for(&target, dek, user_id, epoch).ok()?;
    // The open takes the data key and derives `key` itself; diagnose takes `key`.
    let data_key = crate::auth::registry::key_hex(dek);
    let e = opened(user_id, &data_key, persona_id, kind).await.err()?;
    match account_files::diagnose(&path, &key, &e).await {
        Trouble::PagesDamaged | Trouble::StructureDamaged => Some(Found { path, target }),
        _ => None,
    }
}

async fn resident(
    key_registry: &KeyRegistry,
) -> Result<(String, zeroize::Zeroizing<[u8; 32]>, u64), String> {
    key_registry
        .with_key(|k| {
            (
                k.user_id.clone(),
                zeroize::Zeroizing::new(k.data_key),
                k.key_epoch,
            )
        })
        .await
        .ok_or_else(|| "not logged in".to_owned())
}

/// The damaged files of one Persona. Empty almost always.
#[tauri::command]
#[specta::specta]
pub async fn list_damaged_persona_files(
    persona_id: String,
    key_registry: State<'_, KeyRegistry>,
    pool: State<'_, sqlx::SqlitePool>,
) -> Result<Vec<DamagedKind>, String> {
    let session = crate::auth::session::require_session(&key_registry).await?;
    crate::auth::session::require_persona_of(&pool, session.user_id(), &persona_id).await?;
    let (user_id, dek, epoch) = resident(&key_registry).await?;
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    let mut found = Vec::new();
    for (kind, _) in FILES {
        if damaged(&user_id, &dek, epoch, &persona_id, kind)
            .await
            .is_some()
        {
            found.push(kind);
        }
    }
    Ok(found)
}

/// Rename one damaged file of a Persona `<name>.damaged-e<epoch>`; the next
/// use makes a new one.
#[tauri::command]
#[specta::specta]
pub async fn set_aside_damaged_persona_file(
    persona_id: String,
    kind: DamagedKind,
    key_registry: State<'_, KeyRegistry>,
    pool: State<'_, sqlx::SqlitePool>,
) -> Result<(), String> {
    let session = crate::auth::session::require_session(&key_registry).await?;
    crate::auth::session::require_persona_of(&pool, session.user_id(), &persona_id).await?;
    let (user_id, dek, epoch) = resident(&key_registry).await?;
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    let _one = account_files::ONE_AT_A_TIME.lock().await;
    // Judged again: only a file that is damaged now is moved.
    let Some(file) = damaged(&user_id, &dek, epoch, &persona_id, kind).await else {
        return Ok(());
    };
    // First, so that no empty copy of it is ever pushed to the people it is
    // shared with.
    if kind == DamagedKind::PersonalFacts {
        let dir =
            crate::persistence::path_segment::user_dir(&user_id).map_err(|e| e.to_string())?;
        let keys = dir.join("integration_keys.db");
        let Some(ItemTarget::Db(target)) = io::target_for_rel_path("integration_keys.db") else {
            return Err("integration_keys.db is not a known database".to_owned());
        };
        let key = io::db_key_for(&target, &dek, &user_id, epoch).map_err(|e| e.to_string())?;
        io::delete_owner_share_settings(&keys, &key, std::slice::from_ref(&file.target.scope))
            .await
            .map_err(|e| {
                log::warn!("persona_files: couldn't stop the live sharing: {e}");
                "account_file_unreadable".to_owned()
            })?;
    }
    io::set_aside(&file.path, epoch).map_err(|e| {
        log::warn!("persona_files: couldn't set a damaged file aside: {e}");
        "account_file_unreadable".to_owned()
    })?;
    migrations::forget_migrated_files_of_user(&user_id);
    if kind == DamagedKind::PersonalFacts {
        // The new file gets its copy of the Persona's name back.
        crate::persistence::persona_label_store::reconcile(
            &pool,
            &user_id,
            &crate::auth::registry::key_hex(&dek),
        )
        .await;
    }
    log::warn!("persona_files: a damaged Persona file was set aside");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::ENV_MUTEX;

    /// items.id=1083 rider: the open takes the account's data key and derives the
    /// file's key itself, so a healthy file opens at once and is never read page
    /// by page to find out that it is healthy.
    #[tokio::test]
    async fn a_healthy_file_opens_at_the_first_try() {
        const USER: &str = "user-persona-files";
        const PERSONA: &str = "6f1c2b9e-4d3a-4c1e-9b7f-0a5e8d2c1b41";
        let _lock = ENV_MUTEX.lock().await;
        let saved = std::env::var_os("QR_DATA_ROOT");
        let dir = tempfile::tempdir().unwrap();
        std::env::set_var("QR_DATA_ROOT", dir.path());
        let dek = [0x5Au8; 32];
        let data_key = crate::auth::registry::key_hex(&dek);
        for (kind, _) in FILES {
            opened(USER, &data_key, PERSONA, kind).await.expect("made");
        }
        migrations::forget_migrated_files_of_user(USER);

        let mut found = Vec::new();
        for (kind, _) in FILES {
            found.push(damaged(USER, &dek, 1, PERSONA, kind).await.is_some());
            // Recorded as opened: an open under a wrong key records nothing.
            let (_, name) = FILES.iter().find(|(k, _)| *k == kind).unwrap();
            let path = crate::persistence::path_segment::persona_dir(USER, PERSONA)
                .unwrap()
                .join(name);
            assert!(
                migrations::migrated_this_run_for_test(&path),
                "{name} did not open"
            );
        }
        match saved {
            Some(v) => std::env::set_var("QR_DATA_ROOT", v),
            None => std::env::remove_var("QR_DATA_ROOT"),
        }
        assert_eq!(found, [false; 3]);
    }
}
