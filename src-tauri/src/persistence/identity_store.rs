//! items.id=1038 (decisions.id=1015): the sharing identity, checked codes and
//! share keys in the account's encrypted integration_keys.db (keys_009.sql),
//! and the public half in shared.db (shared_057.sql). Rows only: what may be
//! trusted is decided by auth::persona_identity.

use sqlx::{Row, SqliteConnection};
use zeroize::Zeroizing;

use crate::persistence::integration_keys_store::{
    open_integration_keys_db, IntegrationKeysStoreError,
};

#[derive(Debug, thiserror::Error)]
pub enum IdentityStoreError {
    #[error("Database error: {0}")]
    Database(#[from] sqlx::Error),
    #[error("{0}")]
    Keys(#[from] IntegrationKeysStoreError),
    #[error("A stored sharing key has the wrong form")]
    Corrupt,
}

pub struct StoredIdentity {
    pub seed: Zeroizing<[u8; 32]>,
    /// Another identity was published for this account before this one.
    pub replaced_previous: bool,
}

pub struct Contact {
    pub code: String,
    pub public_key: Option<[u8; 32]>,
    pub sharing_epoch: u64,
}

/// shared.db's row for one account. Nothing in it is trusted as it stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishedKeys {
    pub identity: [u8; 32],
    pub sharing: [u8; 32],
    pub epoch: u64,
    pub signature: [u8; 64],
}

fn array<const N: usize>(bytes: Vec<u8>) -> Result<[u8; N], IdentityStoreError> {
    bytes.try_into().map_err(|_| IdentityStoreError::Corrupt)
}

pub(crate) fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn hex_array<const N: usize>(s: &str) -> Result<[u8; N], IdentityStoreError> {
    if s.len() != N * 2 || !s.is_ascii() {
        return Err(IdentityStoreError::Corrupt);
    }
    let mut out = [0u8; N];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16)
            .map_err(|_| IdentityStoreError::Corrupt)?;
    }
    Ok(out)
}

pub async fn open(user_id: &str, key_hex: &str) -> Result<SqliteConnection, IdentityStoreError> {
    Ok(open_integration_keys_db(user_id, key_hex).await?)
}

pub async fn identity_conn(
    conn: &mut SqliteConnection,
) -> Result<Option<StoredIdentity>, IdentityStoreError> {
    let row = sqlx::query("SELECT seed, replaced_previous FROM identity_key WHERE id = 1")
        .fetch_optional(&mut *conn)
        .await?;
    row.map(|row| {
        let seed: Zeroizing<Vec<u8>> = Zeroizing::new(row.try_get("seed")?);
        Ok(StoredIdentity {
            seed: Zeroizing::new(array(seed.to_vec())?),
            replaced_previous: row.try_get::<i64, _>("replaced_previous")? != 0,
        })
    })
    .transpose()
}

/// Keeps the identity that is already there.
pub async fn insert_identity_conn(
    conn: &mut SqliteConnection,
    seed: &[u8; 32],
    replaced_previous: bool,
) -> Result<(), IdentityStoreError> {
    sqlx::query(
        "INSERT OR IGNORE INTO identity_key (id, seed, replaced_previous, created_at)
         VALUES (1, ?, ?, ?)",
    )
    .bind(seed.as_slice())
    .bind(i64::from(replaced_previous))
    .bind(crate::providers::utils::now())
    .execute(&mut *conn)
    .await?;
    Ok(())
}

pub async fn contact_conn(
    conn: &mut SqliteConnection,
    peer_user_id: &str,
) -> Result<Option<Contact>, IdentityStoreError> {
    let row = sqlx::query(
        "SELECT code, public_key_hex, sharing_epoch FROM identity_contacts WHERE user_id = ?",
    )
    .bind(peer_user_id)
    .fetch_optional(&mut *conn)
    .await?;
    row.map(|row| {
        let key: Option<String> = row.try_get("public_key_hex")?;
        Ok(Contact {
            code: row.try_get("code")?,
            public_key: key.as_deref().map(hex_array::<32>).transpose()?,
            sharing_epoch: row.try_get::<i64, _>("sharing_epoch")?.max(0) as u64,
        })
    })
    .transpose()
}

/// Replaces what is on file for this person.
pub async fn put_contact_conn(
    conn: &mut SqliteConnection,
    peer_user_id: &str,
    contact: &Contact,
) -> Result<(), IdentityStoreError> {
    sqlx::query(
        "INSERT OR REPLACE INTO identity_contacts
         (user_id, code, public_key_hex, sharing_epoch, checked_at)
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(peer_user_id)
    .bind(&contact.code)
    .bind(contact.public_key.map(|k| hex_encode(&k)))
    .bind(contact.sharing_epoch as i64)
    .bind(crate::providers::utils::now())
    .execute(&mut *conn)
    .await?;
    Ok(())
}

pub async fn published(
    pool: &sqlx::SqlitePool,
    user_id: &str,
) -> Result<Option<PublishedKeys>, IdentityStoreError> {
    let row = sqlx::query(
        "SELECT identity_public_key_hex, sharing_public_key_hex, sharing_key_epoch,
         signature_hex FROM identity_public_keys WHERE user_id = ?",
    )
    .bind(user_id)
    .fetch_optional(pool)
    .await?;
    row.map(|row| {
        Ok(PublishedKeys {
            identity: hex_array(&row.try_get::<String, _>("identity_public_key_hex")?)?,
            sharing: hex_array(&row.try_get::<String, _>("sharing_public_key_hex")?)?,
            epoch: row.try_get::<i64, _>("sharing_key_epoch")?.max(0) as u64,
            signature: hex_array(&row.try_get::<String, _>("signature_hex")?)?,
        })
    })
    .transpose()
}

pub async fn put_published(
    pool: &sqlx::SqlitePool,
    user_id: &str,
    keys: &PublishedKeys,
) -> Result<(), IdentityStoreError> {
    sqlx::query(
        "INSERT OR REPLACE INTO identity_public_keys
         (user_id, identity_public_key_hex, sharing_public_key_hex, sharing_key_epoch,
          signature_hex, updated_at)
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(user_id)
    .bind(hex_encode(&keys.identity))
    .bind(hex_encode(&keys.sharing))
    .bind(keys.epoch as i64)
    .bind(hex_encode(&keys.signature))
    .bind(crate::providers::utils::now())
    .execute(pool)
    .await?;
    Ok(())
}

/// The name a person is shown by, or their id when there is no row.
pub async fn account_name(pool: &sqlx::SqlitePool, user_id: &str) -> String {
    sqlx::query_scalar::<_, String>("SELECT display_name FROM users WHERE id = ?")
        .bind(user_id)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| user_id.to_owned())
}
