// src-tauri/src/persistence/recovery_confirmation_store.rs
//
// Which recovery phrase an account has confirmed (items.id=637; keys_009.sql),
// in the account's encrypted integration_keys.db. A phrase is named by its
// recovery PUBLIC key, which shared.db already holds.
//
// THE CALLER STATES THE KEY EPOCH. A restore by phrase writes here with no
// session, so nothing may be taken from the resident epoch.
//
// NEVER CREATES THE DATABASE. A restore proves an unsealed data key by opening
// an existing database (auth::key_rotation); a file made here under that key
// would vouch for it. No file reads as "not confirmed" and a write is refused.

use sqlx::{ConnectOptions, Connection};
use thiserror::Error;

use crate::auth::registry::key_hex;
use crate::auth::subkeys::{self, DbPurpose};
use crate::auth::{kdf, sharing_keypair};

#[derive(Debug, Error)]
pub enum RecoveryConfirmationError {
    #[error("the account has no integration_keys.db")]
    NoDatabase,
    #[error(transparent)]
    Path(#[from] crate::persistence::path_segment::UnsafePathSegment),
    #[error(transparent)]
    Epoch(#[from] crate::auth::epoch_guard::KeyEpochError),
    #[error(transparent)]
    Subkey(#[from] subkeys::SubkeyError),
    #[error(transparent)]
    Sqlcipher(#[from] crate::persistence::sqlcipher_guard::SqlcipherUnavailable),
    #[error(transparent)]
    Migration(#[from] crate::persistence::migrations::MigrationError),
    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),
}

async fn open(
    user_id: &str,
    dek: &[u8; kdf::MASTER_KEY_LEN],
    key_epoch: u64,
) -> Result<sqlx::SqliteConnection, RecoveryConfirmationError> {
    crate::auth::epoch_guard::ensure_current(user_id).await?;
    let path = crate::providers::utils::db_path_integration_keys(user_id)?;
    if !path.exists() {
        return Err(RecoveryConfirmationError::NoDatabase);
    }
    let dek_hex = zeroize::Zeroizing::new(key_hex(dek));
    let db_key = subkeys::derive_db_key_hex(
        &dek_hex,
        DbPurpose::IntegrationKeys,
        subkeys::ACCOUNT_SCOPE,
        user_id,
        key_epoch,
    )?;
    crate::persistence::migrations::migrate_keys_db_with_key(&path, &db_key).await?;
    Ok(
        crate::providers::utils::connect_options_encrypted(&path, &db_key)?
            .create_if_missing(false)
            .connect()
            .await?,
    )
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Record `recovery_public_key` as confirmed. Safe to repeat.
pub async fn record(
    user_id: &str,
    dek: &[u8; kdf::MASTER_KEY_LEN],
    key_epoch: u64,
    recovery_public_key: &[u8; sharing_keypair::PUBLIC_KEY_LEN],
) -> Result<(), RecoveryConfirmationError> {
    let mut conn = open(user_id, dek, key_epoch).await?;
    sqlx::query(
        "INSERT OR IGNORE INTO recovery_confirmations (recovery_public_key_hex, confirmed_at)
         VALUES (?, ?)",
    )
    .bind(hex(recovery_public_key))
    .bind(crate::providers::utils::now())
    .execute(&mut conn)
    .await?;
    conn.close().await?;
    // items.id=1083: a confirmation is on record again.
    crate::auth::keys_salvage::forget_confirmation_lost(user_id);
    Ok(())
}

/// Whether `recovery_public_key` is on record.
pub async fn is_confirmed(
    user_id: &str,
    dek: &[u8; kdf::MASTER_KEY_LEN],
    key_epoch: u64,
    recovery_public_key: &[u8; sharing_keypair::PUBLIC_KEY_LEN],
) -> Result<bool, RecoveryConfirmationError> {
    let mut conn = match open(user_id, dek, key_epoch).await {
        Ok(conn) => conn,
        Err(RecoveryConfirmationError::NoDatabase) => return Ok(false),
        Err(e) => return Err(e),
    };
    let found: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM recovery_confirmations WHERE recovery_public_key_hex = ?",
    )
    .bind(hex(recovery_public_key))
    .fetch_optional(&mut conn)
    .await?;
    conn.close().await?;
    Ok(found.is_some())
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    fn rust_files(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                rust_files(&path, out);
            } else if path.extension().is_some_and(|e| e == "rs") {
                out.push(path);
            }
        }
    }

    /// Nothing exports, imports or syncs the confirmations (items.id=637): no
    /// other source names the table, except migrations.rs's tests and the
    /// copy into the file that replaces a damaged one (items.id=1083).
    #[test]
    fn only_this_store_reads_or_writes_the_table() {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        rust_files(&src, &mut files);
        let mut named: Vec<String> = files
            .into_iter()
            .filter(|p| {
                std::fs::read_to_string(p)
                    .unwrap()
                    .contains("recovery_confirmations")
            })
            .map(|p| {
                p.strip_prefix(&src)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect();
        named.sort();
        assert_eq!(
            named,
            [
                "auth/keys_salvage.rs",
                "auth/keys_salvage_tests.rs",
                "persistence/migrations.rs",
                "persistence/recovery_confirmation_store.rs"
            ]
        );
    }
}
