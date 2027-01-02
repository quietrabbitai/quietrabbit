// src-tauri/src/persistence/model_update_store.rs
//
// items.id=1085 U6: the answers to a newer model version (model_update_choice,
// keys_014.sql) and the reads and moves the summary needs in the account's
// encrypted integration_keys.db. The caller holds the connection (opened with
// provider_spend_store::open) and, for a write, a writer lease and the
// transaction.
//
// CONNECTION STYLE: the caller's open connection. Runtime sqlx::query() only.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use sqlx::{Row, SqliteConnection};

use crate::persistence::provider_spend_store::{ledger_timestamp, SpendStoreError};
use crate::spend::model_updates::StoredChoice;

/// Every provider at which the account uses a model: a stored selection at any
/// scope, or the model it follows.
pub async fn providers_in_use_conn(
    conn: &mut SqliteConnection,
    user_id: &str,
) -> Result<BTreeSet<String>, SpendStoreError> {
    let mut out: BTreeSet<String> = sqlx::query_scalar(
        "SELECT DISTINCT provider_id FROM user_provider_preference
         WHERE user_id = ? AND model_id IS NOT NULL",
    )
    .bind(user_id)
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .collect();
    let followed: Vec<String> = sqlx::query_scalar("SELECT provider_id FROM model_followed")
        .fetch_all(&mut *conn)
        .await?;
    out.extend(followed);
    Ok(out)
}

/// The models the account uses at `provider_id`, each once, in name order.
pub async fn used_models_conn(
    conn: &mut SqliteConnection,
    user_id: &str,
    provider_id: &str,
) -> Result<Vec<String>, SpendStoreError> {
    let mut out: BTreeSet<String> = sqlx::query_scalar(
        "SELECT DISTINCT model_id FROM user_provider_preference
         WHERE user_id = ? AND provider_id = ? AND model_id IS NOT NULL",
    )
    .bind(user_id)
    .bind(provider_id)
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .collect();
    let followed: Option<String> =
        sqlx::query_scalar("SELECT model_id FROM model_followed WHERE provider_id = ?")
            .bind(provider_id)
            .fetch_optional(&mut *conn)
            .await?;
    out.extend(followed);
    Ok(out.into_iter().collect())
}

/// Every stored baseline of the provider, by model, as its text.
pub async fn baselines_conn(
    conn: &mut SqliteConnection,
    provider_id: &str,
) -> Result<BTreeMap<String, String>, SpendStoreError> {
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT model_id, document FROM model_baseline WHERE provider_id = ?")
            .bind(provider_id)
            .fetch_all(&mut *conn)
            .await?;
    Ok(rows.into_iter().collect())
}

pub async fn choices_conn(
    conn: &mut SqliteConnection,
    provider_id: &str,
) -> Result<BTreeMap<String, StoredChoice>, SpendStoreError> {
    let rows = sqlx::query(
        "SELECT from_model, to_model, answer FROM model_update_choice WHERE provider_id = ?",
    )
    .bind(provider_id)
    .fetch_all(&mut *conn)
    .await?;
    let mut out = BTreeMap::new();
    for row in rows {
        out.insert(
            row.try_get::<String, _>("from_model")?,
            StoredChoice {
                answer: row.try_get("answer")?,
                to_model: row.try_get("to_model")?,
            },
        );
    }
    Ok(out)
}

/// Store the answer for (provider, from_model), replacing an earlier one.
pub async fn put_choice_conn(
    conn: &mut SqliteConnection,
    provider_id: &str,
    from_model: &str,
    to_model: &str,
    answer: &str,
    terms_hash: &str,
    now: DateTime<Utc>,
) -> Result<(), SpendStoreError> {
    sqlx::query(
        "INSERT INTO model_update_choice
            (provider_id, from_model, to_model, answer, terms_hash, answered_at)
         VALUES (?, ?, ?, ?, ?, ?)
         ON CONFLICT (provider_id, from_model) DO UPDATE SET
            to_model = excluded.to_model, answer = excluded.answer,
            terms_hash = excluded.terms_hash, answered_at = excluded.answered_at",
    )
    .bind(provider_id)
    .bind(from_model)
    .bind(to_model)
    .bind(answer)
    .bind(terms_hash)
    .bind(ledger_timestamp(now))
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Every stored selection of the account that names `from` at the provider
/// now names `to` (account, Persona and Focus rows alike). The number moved.
pub async fn move_selections_conn(
    conn: &mut SqliteConnection,
    user_id: &str,
    provider_id: &str,
    from: &str,
    to: &str,
) -> Result<u64, SpendStoreError> {
    Ok(sqlx::query(
        "UPDATE user_provider_preference SET model_id = ?
         WHERE user_id = ? AND provider_id = ? AND model_id = ?",
    )
    .bind(to)
    .bind(user_id)
    .bind(provider_id)
    .bind(from)
    .execute(&mut *conn)
    .await?
    .rows_affected())
}

/// Whether the provider's newest live consent row confirmed "no spending
/// limit".
pub async fn latest_no_cap_conn(
    conn: &mut SqliteConnection,
    provider_id: &str,
) -> Result<bool, SpendStoreError> {
    let v: Option<i64> = sqlx::query_scalar(
        "SELECT no_cap_confirmed FROM provider_consent
         WHERE provider_id = ? AND revoked_at IS NULL
         ORDER BY consented_at DESC, rowid DESC LIMIT 1",
    )
    .bind(provider_id)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(v == Some(1))
}
