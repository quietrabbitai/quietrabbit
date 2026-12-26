// src-tauri/src/persona_sync/settings_store.rs
//
// persona_share_sync_settings CRUD -- items.id=303, decisions.id=722. Where this install's folder-sync
// destination for a (persona_id, share_id) pair is, which role this
// persona plays for that share (owner pushes / recipient pulls -- never
// both for the same share_id), and the outcome of the most recent
// push/pull attempt. Directly modeled on group_sync::settings_store.rs, with
// the explicit role column that group's symmetric membership never needed.
//
// The table lives in the user's encrypted integration_keys.db (keys_006.sql),
// not in shared.db (items.id=661, decisions.id=862): the folder path is a
// user-chosen location and last_error can embed one, and shared.db is
// readable without the password. Every function takes the owning user's id and
// data key and opens that file.
//
// PK is (persona_id, share_id) -- full PK required for all reads, same
// shape group_sync_settings/focus_settings_store already establish.
//
// QUERY STYLE: runtime sqlx::query() only -- no query!() macros.
//
// CONNECTION MODEL: one encrypted connection per call
// (integration_keys_store::open_integration_keys_db).

use crate::persistence::integration_keys_store::{
    open_integration_keys_db, IntegrationKeysStoreError,
};
use sqlx::Row;
use thiserror::Error;

// ---------------------------------------------------------------------------
// Error type
// ---------------------------------------------------------------------------

#[derive(Debug, Error)]
pub enum PersonaShareSyncSettingsError {
    #[error("Database error: {0}")]
    Database(#[from] sqlx::Error),
    #[error("Validation error: {0}")]
    Validation(String),
    /// The folder is refused; the text is the whole message.
    #[error(transparent)]
    Folder(#[from] crate::persistence::untrusted_folder_io::ShareFolderError),
    /// The encrypted file could not be opened (no key, epoch changed).
    #[error("{0}")]
    Keys(#[from] IntegrationKeysStoreError),
}

// ---------------------------------------------------------------------------
// Data type
// ---------------------------------------------------------------------------

/// Which side of a directed SYNCED persona share this settings row
/// represents. Never both for the same share_id -- a given persona is
/// either the share's owner (pushes) or its recipient (pulls), fixed for
/// the share's lifetime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncRole {
    Owner,
    Recipient,
}

impl SyncRole {
    pub fn as_str(self) -> &'static str {
        match self {
            SyncRole::Owner => "owner",
            SyncRole::Recipient => "recipient",
        }
    }

    pub fn parse(s: &str) -> Result<Self, PersonaShareSyncSettingsError> {
        match s {
            "owner" => Ok(SyncRole::Owner),
            "recipient" => Ok(SyncRole::Recipient),
            other => Err(PersonaShareSyncSettingsError::Validation(format!(
                "Unknown persona_share_sync_settings.role '{other}'. Must be owner or recipient."
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersonaShareSyncSettings {
    pub persona_id: String,
    pub share_id: String,
    pub role: SyncRole,
    pub folder_path: String,
    pub last_synced_at: Option<String>,
    pub last_pushed_at: Option<String>,
    pub last_content_hash: Option<String>,
    pub last_error: Option<String>,
    pub updated_at: String,
}

fn row_to_settings(
    r: &sqlx::sqlite::SqliteRow,
) -> Result<PersonaShareSyncSettings, PersonaShareSyncSettingsError> {
    let role_raw: String = r.try_get("role")?;
    Ok(PersonaShareSyncSettings {
        persona_id: r.try_get("persona_id")?,
        share_id: r.try_get("share_id")?,
        role: SyncRole::parse(&role_raw)?,
        folder_path: r.try_get("folder_path")?,
        last_synced_at: r.try_get("last_synced_at")?,
        last_pushed_at: r.try_get("last_pushed_at")?,
        last_content_hash: r.try_get("last_content_hash")?,
        last_error: r.try_get("last_error")?,
        updated_at: r.try_get("updated_at")?,
    })
}

// ---------------------------------------------------------------------------
// Read
// ---------------------------------------------------------------------------

/// Fetch this install's folder-sync settings for (persona_id, share_id).
/// Returns None if sync has never been configured for this pair -- callers
/// (engine.rs's push/pull) treat that as "sync not set up yet", a silent
/// no-op, not an error.
pub async fn get_persona_share_sync_settings(
    user_id: &str,
    key_hex: &str,
    persona_id: &str,
    share_id: &str,
) -> Result<Option<PersonaShareSyncSettings>, PersonaShareSyncSettingsError> {
    let mut conn = open_integration_keys_db(user_id, key_hex).await?;

    let row = sqlx::query(
        "SELECT persona_id, share_id, role, folder_path, last_synced_at,
                last_pushed_at, last_content_hash, last_error, updated_at
         FROM persona_share_sync_settings WHERE persona_id = ? AND share_id = ?",
    )
    .bind(persona_id)
    .bind(share_id)
    .fetch_optional(&mut conn)
    .await?;

    match row {
        None => Ok(None),
        Some(r) => Ok(Some(row_to_settings(&r)?)),
    }
}

// ---------------------------------------------------------------------------
// Write
// ---------------------------------------------------------------------------

/// Set (or replace) the folder-sync destination and role for
/// (persona_id, share_id). Upsert -- reconfiguring an already-set pair just
/// points it somewhere else, not an error. A reconfigure may not change
/// role -- a share's direction is fixed for its lifetime -- so `role` is
/// bound but excluded from the DO UPDATE clause on purpose: the first
/// set_persona_share_sync_folder call for a pair establishes its role, and
/// every later call for the same pair must therefore pass the same role or
/// this becomes a silent, confusing no-op on that column. Does not touch
/// last_synced_at/last_pushed_at/last_content_hash/last_error: pointing at
/// a new folder doesn't retroactively change the outcome of the last
/// attempt against the old one.
pub async fn set_persona_share_sync_folder(
    user_id: &str,
    key_hex: &str,
    persona_id: &str,
    share_id: &str,
    role: SyncRole,
    folder_path: &str,
) -> Result<(), PersonaShareSyncSettingsError> {
    if folder_path.trim().is_empty() {
        return Err(PersonaShareSyncSettingsError::Validation(
            "folder_path must not be empty".to_owned(),
        ));
    }
    crate::persistence::untrusted_folder_io::prepare_folder(folder_path).await?;

    let now = crate::providers::utils::now();
    let mut conn = open_integration_keys_db(user_id, key_hex).await?;

    sqlx::query(
        "INSERT INTO persona_share_sync_settings
            (persona_id, share_id, role, folder_path, updated_at)
         VALUES (?, ?, ?, ?, ?)
         ON CONFLICT(persona_id, share_id)
         DO UPDATE SET folder_path = excluded.folder_path, updated_at = excluded.updated_at,
         last_content_hash = NULL",
    )
    .bind(persona_id)
    .bind(share_id)
    .bind(role.as_str())
    .bind(folder_path)
    .bind(&now)
    .execute(&mut conn)
    .await?;

    Ok(())
}

/// Record the outcome of a pull attempt for (persona_id, share_id). Ok(())
/// sets last_error back to NULL and refreshes last_synced_at to the
/// pulled update's own emitted_at (not "now" -- so a later, out-of-order
/// pull attempt can still compare against the actual content timestamp
/// last applied, not merely the last time a sweep ran). Err(msg) leaves
/// last_synced_at untouched and sets last_error. No-op if no settings row
/// exists yet for this pair.
pub async fn record_pull_result(
    user_id: &str,
    key_hex: &str,
    persona_id: &str,
    share_id: &str,
    result: Result<&str, &str>,
) -> Result<(), PersonaShareSyncSettingsError> {
    let mut conn = open_integration_keys_db(user_id, key_hex).await?;

    match result {
        Ok(emitted_at) => {
            sqlx::query(
                "UPDATE persona_share_sync_settings
                 SET last_synced_at = ?, last_error = NULL
                 WHERE persona_id = ? AND share_id = ?",
            )
            .bind(emitted_at)
            .bind(persona_id)
            .bind(share_id)
            .execute(&mut conn)
            .await?;
        }
        Err(msg) => {
            sqlx::query(
                "UPDATE persona_share_sync_settings
                 SET last_error = ?
                 WHERE persona_id = ? AND share_id = ?",
            )
            .bind(msg)
            .bind(persona_id)
            .bind(share_id)
            .execute(&mut conn)
            .await?;
        }
    }

    Ok(())
}

/// Record the outcome of a push attempt for (persona_id, share_id).
/// Ok(Some(hash)) means a write actually happened -- stamps last_pushed_at
/// and last_content_hash. Ok(None) means the sweep found nothing changed
/// (content hash unchanged) and skipped the write entirely -- clears
/// last_error (a prior failure is no longer relevant once content is
/// confirmed unchanged and reachable) but leaves last_pushed_at/
/// last_content_hash exactly as they were, since nothing was actually
/// (re)written. Err(msg) leaves all three untouched and sets last_error.
pub async fn record_push_result(
    user_id: &str,
    key_hex: &str,
    persona_id: &str,
    share_id: &str,
    result: Result<Option<&str>, &str>,
) -> Result<(), PersonaShareSyncSettingsError> {
    let now = crate::providers::utils::now();
    let mut conn = open_integration_keys_db(user_id, key_hex).await?;

    match result {
        Ok(Some(content_hash)) => {
            sqlx::query(
                "UPDATE persona_share_sync_settings
                 SET last_pushed_at = ?, last_content_hash = ?, last_error = NULL
                 WHERE persona_id = ? AND share_id = ?",
            )
            .bind(&now)
            .bind(content_hash)
            .bind(persona_id)
            .bind(share_id)
            .execute(&mut conn)
            .await?;
        }
        Ok(None) => {
            sqlx::query(
                "UPDATE persona_share_sync_settings
                 SET last_error = NULL
                 WHERE persona_id = ? AND share_id = ?",
            )
            .bind(persona_id)
            .bind(share_id)
            .execute(&mut conn)
            .await?;
        }
        Err(msg) => {
            sqlx::query(
                "UPDATE persona_share_sync_settings
                 SET last_error = ?
                 WHERE persona_id = ? AND share_id = ?",
            )
            .bind(msg)
            .bind(persona_id)
            .bind(share_id)
            .execute(&mut conn)
            .await?;
        }
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::ENV_MUTEX;

    const USER: &str = "user-1";
    const KEY: &str = "0101010101010101010101010101010101010101010101010101010101010101";

    struct TestEnv {
        _tempdir: tempfile::TempDir,
        folders: tempfile::TempDir,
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

    impl TestEnv {
        /// An existing folder outside the data root.
        fn folder(&self, name: &str) -> String {
            let path = self.folders.path().join(name);
            std::fs::create_dir_all(&path).unwrap();
            path.to_str().unwrap().to_owned()
        }
    }

    async fn setup() -> TestEnv {
        let lock = ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        TestEnv {
            _tempdir: tempdir,
            folders: tempfile::tempdir().expect("failed to create tempdir"),
            _lock: lock,
            saved_root,
        }
    }

    #[tokio::test]
    async fn get_settings_returns_none_when_unconfigured() {
        let _env = setup().await;
        let result = get_persona_share_sync_settings(USER, KEY, "persona-1", "share-1")
            .await
            .expect("get_persona_share_sync_settings must succeed");
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn set_then_get_round_trips() {
        let env = setup().await;
        set_persona_share_sync_folder(
            USER,
            KEY,
            "persona-1",
            "share-1",
            SyncRole::Owner,
            &env.folder("nas/family"),
        )
        .await
        .expect("set_persona_share_sync_folder must succeed");

        let settings = get_persona_share_sync_settings(USER, KEY, "persona-1", "share-1")
            .await
            .expect("get must succeed")
            .expect("settings must exist after set");
        assert_eq!(settings.folder_path, env.folder("nas/family"));
        assert_eq!(settings.role, SyncRole::Owner);
        assert!(settings.last_synced_at.is_none());
        assert!(settings.last_pushed_at.is_none());
        assert!(settings.last_content_hash.is_none());
        assert!(settings.last_error.is_none());
    }

    #[tokio::test]
    async fn set_rejects_empty_path() {
        let _env = setup().await;
        let result = set_persona_share_sync_folder(
            USER,
            KEY,
            "persona-1",
            "share-1",
            SyncRole::Owner,
            "   ",
        )
        .await;
        assert!(matches!(
            result,
            Err(PersonaShareSyncSettingsError::Validation(_))
        ));
    }

    #[tokio::test]
    async fn set_reconfigures_folder_path_rather_than_erroring() {
        let env = setup().await;
        set_persona_share_sync_folder(
            USER,
            KEY,
            "persona-1",
            "share-1",
            SyncRole::Recipient,
            &env.folder("old"),
        )
        .await
        .unwrap();
        set_persona_share_sync_folder(
            USER,
            KEY,
            "persona-1",
            "share-1",
            SyncRole::Recipient,
            &env.folder("new"),
        )
        .await
        .expect("reconfiguring an already-set pair must not error");

        let settings = get_persona_share_sync_settings(USER, KEY, "persona-1", "share-1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(settings.folder_path, env.folder("new"));
    }

    #[tokio::test]
    async fn record_pull_result_ok_sets_last_synced_at_to_the_given_timestamp() {
        let env = setup().await;
        set_persona_share_sync_folder(
            USER,
            KEY,
            "persona-1",
            "share-1",
            SyncRole::Recipient,
            &env.folder("nas"),
        )
        .await
        .unwrap();
        record_pull_result(USER, KEY, "persona-1", "share-1", Err("unreachable"))
            .await
            .unwrap();
        record_pull_result(
            USER,
            KEY,
            "persona-1",
            "share-1",
            Ok("2026-08-20T00:00:00Z"),
        )
        .await
        .expect("record_pull_result must succeed");

        let settings = get_persona_share_sync_settings(USER, KEY, "persona-1", "share-1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            settings.last_synced_at,
            Some("2026-08-20T00:00:00Z".to_owned())
        );
        assert!(
            settings.last_error.is_none(),
            "a later success must clear an earlier failure"
        );
    }

    #[tokio::test]
    async fn record_push_result_some_stamps_pushed_at_and_hash() {
        let env = setup().await;
        set_persona_share_sync_folder(
            USER,
            KEY,
            "persona-1",
            "share-1",
            SyncRole::Owner,
            &env.folder("nas"),
        )
        .await
        .unwrap();
        record_push_result(USER, KEY, "persona-1", "share-1", Ok(Some("abc123")))
            .await
            .expect("record_push_result must succeed");

        let settings = get_persona_share_sync_settings(USER, KEY, "persona-1", "share-1")
            .await
            .unwrap()
            .unwrap();
        assert!(settings.last_pushed_at.is_some());
        assert_eq!(settings.last_content_hash, Some("abc123".to_owned()));
    }

    #[tokio::test]
    async fn record_push_result_none_leaves_hash_and_pushed_at_untouched() {
        let env = setup().await;
        set_persona_share_sync_folder(
            USER,
            KEY,
            "persona-1",
            "share-1",
            SyncRole::Owner,
            &env.folder("nas"),
        )
        .await
        .unwrap();
        record_push_result(USER, KEY, "persona-1", "share-1", Ok(Some("abc123")))
            .await
            .unwrap();
        let after_write = get_persona_share_sync_settings(USER, KEY, "persona-1", "share-1")
            .await
            .unwrap()
            .unwrap();

        record_push_result(USER, KEY, "persona-1", "share-1", Ok(None))
            .await
            .expect("a skipped push must still succeed");
        let after_skip = get_persona_share_sync_settings(USER, KEY, "persona-1", "share-1")
            .await
            .unwrap()
            .unwrap();

        assert_eq!(after_skip.last_pushed_at, after_write.last_pushed_at);
        assert_eq!(after_skip.last_content_hash, after_write.last_content_hash);
    }

    #[tokio::test]
    async fn record_result_on_unconfigured_pair_is_a_noop_not_an_error() {
        let _env = setup().await;
        assert!(record_pull_result(
            USER,
            KEY,
            "persona-1",
            "share-1",
            Ok("2026-01-01T00:00:00Z")
        )
        .await
        .is_ok());
        assert!(
            record_push_result(USER, KEY, "persona-1", "share-1", Ok(Some("x")))
                .await
                .is_ok()
        );
        assert!(
            get_persona_share_sync_settings(USER, KEY, "persona-1", "share-1")
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn the_path_is_not_readable_from_disk_without_the_key() {
        let env = setup().await;
        set_persona_share_sync_folder(
            USER,
            KEY,
            "persona-1",
            "share-1",
            SyncRole::Owner,
            &env.folder("SENTINEL-SHARE-PATH"),
        )
        .await
        .unwrap();
        record_push_result(
            USER,
            KEY,
            "persona-1",
            "share-1",
            Err("cannot write /mnt/SENTINEL-SHARE-PATH"),
        )
        .await
        .unwrap();

        let db = crate::providers::utils::db_path_integration_keys(USER).unwrap();
        let mut raw = std::fs::read(&db).unwrap();
        for sidecar in ["-wal", "-shm"] {
            let mut name = db.clone().into_os_string();
            name.push(sidecar);
            if let Ok(more) = std::fs::read(std::path::PathBuf::from(name)) {
                raw.extend(more);
            }
        }
        assert!(
            !raw.windows(b"SENTINEL-SHARE-PATH".len())
                .any(|w| w == b"SENTINEL-SHARE-PATH"),
            "the folder path must not appear in the file's bytes"
        );
        let got = get_persona_share_sync_settings(USER, KEY, "persona-1", "share-1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got.folder_path, env.folder("SENTINEL-SHARE-PATH"));
    }

    /// items.id=1038: the folder must exist, and the refusal is the whole text.
    #[tokio::test]
    async fn set_refuses_a_folder_that_does_not_exist_and_stores_nothing() {
        let env = setup().await;
        let missing = format!("{}/missing", env.folder("nas"));
        let error = set_persona_share_sync_folder(
            USER,
            KEY,
            "persona-1",
            "share-1",
            SyncRole::Owner,
            &missing,
        )
        .await
        .unwrap_err();
        assert_eq!(error.to_string(), "Choose a folder that already exists.");
        assert!(!std::path::Path::new(&missing).exists());
        assert!(
            get_persona_share_sync_settings(USER, KEY, "persona-1", "share-1")
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn set_refuses_the_data_root_folder() {
        let env = setup().await;
        let data = env._tempdir.path().to_str().unwrap().to_owned();
        let error = set_persona_share_sync_folder(
            USER,
            KEY,
            "persona-1",
            "share-1",
            SyncRole::Owner,
            &data,
        )
        .await
        .unwrap_err();
        assert!(matches!(error, PersonaShareSyncSettingsError::Folder(_)));
    }

    /// NET-5: choosing a folder, the same one again included, forgets the
    /// last content hash, so the next push writes there.
    #[tokio::test]
    async fn choosing_a_folder_forgets_the_content_hash() {
        let env = setup().await;
        for next in ["other", "other"] {
            for folder in ["nas", next] {
                set_persona_share_sync_folder(
                    USER,
                    KEY,
                    "persona-1",
                    "share-1",
                    SyncRole::Owner,
                    &env.folder(folder),
                )
                .await
                .unwrap();
                let settings = get_persona_share_sync_settings(USER, KEY, "persona-1", "share-1")
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(settings.last_content_hash, None);
                record_push_result(USER, KEY, "persona-1", "share-1", Ok(Some("abc")))
                    .await
                    .unwrap();
            }
        }
    }
}
