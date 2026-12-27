// src-tauri/src/persistence/user_provider_preference_store.rs
//
// user_provider_preference CRUD -- items.id=428. The table lives in the user's
// encrypted integration_keys.db (keys migrations, items.id=661), opened through
// provider_spend_store::open; it was in shared.db before that move
// (PROVIDER_REGISTRY_AND_TIER_MODEL_SPEC.md Part 2b). Per-user configuration
// scoped User x Persona x Focus, cascading most-specific-match-wins
// (Focus > Persona > account-wide). See shared_013.sql's own
// user_provider_preference header for full column-by-column rationale; not
// re-derived here.
//
// PRECEDENCE IMPLEMENTATION NOTE: the spec describes this as "the same
// pattern user_capabilities already does precedence" -- verified this
// session that no such Rust implementation actually exists anywhere in
// this codebase. shared_001.sql's user_capabilities comment describes
// Focus>Persona>account-wide precedence in prose but defers the real
// algorithm to AUTH_MULTIUSER_ARCHITECTURE.md (not present in this repo),
// and R1 only ever writes account-wide user_capabilities rows -- there is
// no existing Rust function to port. resolve_preference() below is written
// fresh from the spec's own text (most-specific-match-wins: Focus row,
// then Persona row, then account-wide row, then None), not a mirror of
// prior code.
//
// SCOPE: this module provides the table's CRUD and the precedence read
// (items.id=428's stated scope). No IPC command surface is exposed --
// writing real rows here is onboarding-flow work (Part 4) and Focus
// Builder UI work (Part 3c), both explicitly out of scope this session,
// matching provider_store.rs's own precedent of full CRUD with no IPC
// surface until a real caller needs one.
//
// QUERY STYLE / CONNECTION MODEL: runtime sqlx::query() only, on a connection the
// caller passes in: the user's encrypted integration_keys.db (items.id=661), keyed by
// the session, never shared.db.

use sqlx::{Row, SqliteConnection};
use thiserror::Error;

// ---------------------------------------------------------------------------
// Error type
// ---------------------------------------------------------------------------

#[derive(Debug, Error)]
pub enum UserProviderPreferenceStoreError {
    #[error("Database error: {0}")]
    Database(#[from] sqlx::Error),
    #[error("Preference row '{0}' not found")]
    NotFound(String),
    #[error("Validation error: {0}")]
    Validation(String),
}

// ---------------------------------------------------------------------------
// Data types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "lowercase")]
pub enum UserPreference {
    Preferred,
    Allowed,
    Declined,
}

impl UserPreference {
    fn as_str(self) -> &'static str {
        match self {
            UserPreference::Preferred => "preferred",
            UserPreference::Allowed => "allowed",
            UserPreference::Declined => "declined",
        }
    }

    fn from_str(s: &str) -> Result<Self, UserProviderPreferenceStoreError> {
        match s {
            "preferred" => Ok(UserPreference::Preferred),
            "allowed" => Ok(UserPreference::Allowed),
            "declined" => Ok(UserPreference::Declined),
            other => Err(UserProviderPreferenceStoreError::Validation(format!(
                "user_preference must be 'preferred', 'allowed', or 'declined', got '{other}' \
                 -- schema CHECK should have rejected this at write time."
            ))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "lowercase")]
pub enum SubscriptionStatus {
    Free,
    Paid,
}

impl SubscriptionStatus {
    fn as_str(self) -> &'static str {
        match self {
            SubscriptionStatus::Free => "free",
            SubscriptionStatus::Paid => "paid",
        }
    }

    fn from_str(s: &str) -> Result<Self, UserProviderPreferenceStoreError> {
        match s {
            "free" => Ok(SubscriptionStatus::Free),
            "paid" => Ok(SubscriptionStatus::Paid),
            other => Err(UserProviderPreferenceStoreError::Validation(format!(
                "subscription_status must be 'free' or 'paid', got '{other}' -- schema CHECK \
                 should have rejected this at write time."
            ))),
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, specta::Type)]
pub struct UserProviderPreference {
    pub id: String,
    pub user_id: String,
    /// NULL = account-wide default (Part 2b's NULL-means-account-wide
    /// convention, mirroring user_capabilities).
    pub persona_id: Option<String>,
    /// NULL = Persona-wide default; set = Focus-specific override.
    pub focus_id: Option<String>,
    pub provider_id: String,
    pub login_available: bool,
    pub user_preference: UserPreference,
    pub enabled_at: Option<String>,
    pub declined_at: Option<String>,
    pub local_model_version: Option<String>,
    pub installed_at: Option<String>,
    pub last_verified_at: Option<String>,
    pub subscription_status: Option<SubscriptionStatus>,
    pub created_at: String,
    /// items.id=708 (shared_026.sql, decisions.id=875): the user's plan at
    /// this provider, matched against providers.plan_inclusion.
    pub plan_key: Option<String>,
    /// items.id=708: the selected model, resolved Focus, then Persona, then
    /// account like every other column. No FK: an uncurated model from a
    /// live list is allowed.
    pub model_id: Option<String>,
}

/// Input to upsert_preference(). A plain struct rather than a long
/// positional argument list, matching provider_store::NewProvider's own
/// precedent for a row shape this wide.
pub struct NewUserProviderPreference<'a> {
    pub user_id: &'a str,
    pub persona_id: Option<&'a str>,
    pub focus_id: Option<&'a str>,
    pub provider_id: &'a str,
    pub login_available: bool,
    pub user_preference: UserPreference,
    pub local_model_version: Option<&'a str>,
    pub subscription_status: Option<SubscriptionStatus>,
    /// items.id=708. upsert_preference overwrites these two on an existing
    /// row exactly as it overwrites subscription_status: a caller that does
    /// not mean to change the selection must pass the current values.
    pub plan_key: Option<&'a str>,
    pub model_id: Option<&'a str>,
}

// ---------------------------------------------------------------------------
// Columns (the caller opens the encrypted store; items.id=926 corrected this heading)
// ---------------------------------------------------------------------------

const SELECT_COLUMNS: &str = "id, user_id, persona_id, focus_id, provider_id,
                login_available, user_preference, enabled_at, declined_at,
                local_model_version, installed_at, last_verified_at,
                subscription_status, created_at, plan_key, model_id";

// ---------------------------------------------------------------------------
// Row extraction
// ---------------------------------------------------------------------------

fn row_to_preference(
    row: &sqlx::sqlite::SqliteRow,
) -> Result<UserProviderPreference, UserProviderPreferenceStoreError> {
    let login_available_raw: i64 = row
        .try_get("login_available")
        .map_err(UserProviderPreferenceStoreError::Database)?;
    let user_preference_raw: String = row
        .try_get("user_preference")
        .map_err(UserProviderPreferenceStoreError::Database)?;
    let subscription_status_raw: Option<String> = row
        .try_get("subscription_status")
        .map_err(UserProviderPreferenceStoreError::Database)?;

    let subscription_status = subscription_status_raw
        .as_deref()
        .map(SubscriptionStatus::from_str)
        .transpose()?;

    Ok(UserProviderPreference {
        id: row
            .try_get("id")
            .map_err(UserProviderPreferenceStoreError::Database)?,
        user_id: row
            .try_get("user_id")
            .map_err(UserProviderPreferenceStoreError::Database)?,
        persona_id: row
            .try_get("persona_id")
            .map_err(UserProviderPreferenceStoreError::Database)?,
        focus_id: row
            .try_get("focus_id")
            .map_err(UserProviderPreferenceStoreError::Database)?,
        provider_id: row
            .try_get("provider_id")
            .map_err(UserProviderPreferenceStoreError::Database)?,
        login_available: login_available_raw != 0,
        user_preference: UserPreference::from_str(&user_preference_raw)?,
        enabled_at: row
            .try_get("enabled_at")
            .map_err(UserProviderPreferenceStoreError::Database)?,
        declined_at: row
            .try_get("declined_at")
            .map_err(UserProviderPreferenceStoreError::Database)?,
        local_model_version: row
            .try_get("local_model_version")
            .map_err(UserProviderPreferenceStoreError::Database)?,
        installed_at: row
            .try_get("installed_at")
            .map_err(UserProviderPreferenceStoreError::Database)?,
        last_verified_at: row
            .try_get("last_verified_at")
            .map_err(UserProviderPreferenceStoreError::Database)?,
        subscription_status,
        created_at: row
            .try_get("created_at")
            .map_err(UserProviderPreferenceStoreError::Database)?,
        plan_key: row
            .try_get("plan_key")
            .map_err(UserProviderPreferenceStoreError::Database)?,
        model_id: row
            .try_get("model_id")
            .map_err(UserProviderPreferenceStoreError::Database)?,
    })
}

// ---------------------------------------------------------------------------
// Read operations
// ---------------------------------------------------------------------------

/// items.id=428: the most-specific-match-wins read (Part 2b) -- tries the
/// Focus-scoped row first (only if focus_id given), then the Persona-scoped
/// row (only if persona_id given), then the account-wide row. Returns None
/// if no row exists at any scope -- per Part 2b's explicit new-user
/// convention, callers must apply a system-wide hardcoded default in that
/// case, never inherit from another user's rows.
///
/// Three sequential queries rather than one UNION/priority-ordered query:
/// simplest direct reading of "most-specific-match-wins," and matches this
/// codebase's own preference for small explicit queries over CTEs
/// (persona_store.rs style) at this data volume (at most 3 rows could ever
/// match for a given user+provider).
pub async fn resolve_preference(
    conn: &mut SqliteConnection,
    user_id: &str,
    persona_id: Option<&str>,
    focus_id: Option<&str>,
    provider_id: &str,
) -> Result<Option<UserProviderPreference>, UserProviderPreferenceStoreError> {
    if let Some(focus_id) = focus_id {
        let sql = format!(
            "SELECT {SELECT_COLUMNS} FROM user_provider_preference
             WHERE user_id = ? AND focus_id = ? AND provider_id = ?"
        );
        if let Some(row) = sqlx::query(&sql)
            .bind(user_id)
            .bind(focus_id)
            .bind(provider_id)
            .fetch_optional(&mut *conn)
            .await?
        {
            return Ok(Some(row_to_preference(&row)?));
        }
    }

    if let Some(persona_id) = persona_id {
        let sql = format!(
            "SELECT {SELECT_COLUMNS} FROM user_provider_preference
             WHERE user_id = ? AND persona_id = ? AND focus_id IS NULL AND provider_id = ?"
        );
        if let Some(row) = sqlx::query(&sql)
            .bind(user_id)
            .bind(persona_id)
            .bind(provider_id)
            .fetch_optional(&mut *conn)
            .await?
        {
            return Ok(Some(row_to_preference(&row)?));
        }
    }

    let sql = format!(
        "SELECT {SELECT_COLUMNS} FROM user_provider_preference
         WHERE user_id = ? AND persona_id IS NULL AND focus_id IS NULL AND provider_id = ?"
    );
    let row = sqlx::query(&sql)
        .bind(user_id)
        .bind(provider_id)
        .fetch_optional(&mut *conn)
        .await?;

    match row {
        None => Ok(None),
        Some(r) => Ok(Some(row_to_preference(&r)?)),
    }
}

/// items.id=432: picks the Preferred provider across several candidates
/// (e.g. the qr_hosted set -- resolve_preference() itself only answers "what
/// is the preference for this ONE provider_id," but lifecycle.rs needs to
/// choose BETWEEN hosted providers, not resolve one named provider).
/// Resolves each candidate independently at the given scope and returns the
/// single one whose resolved preference is Preferred. Zero matches -> None,
/// matching this codebase's existing "no prescribed default" behavior
/// (surfaces MissingQrHostedConfig downstream, same as today). More than one
/// match returns None rather than an arbitrary pick, consistent with this
/// codebase's existing unreachable!()-guarded "never silently guess"
/// pattern in executor.rs. Since items.id=756 upsert_preference keeps one
/// Preferred per scope, so two can only meet across scopes (a narrower row of
/// one provider and a wider row of another) or in rows written before it.
pub async fn find_preferred_provider(
    conn: &mut SqliteConnection,
    user_id: &str,
    persona_id: Option<&str>,
    focus_id: Option<&str>,
    candidate_provider_ids: &[String],
) -> Result<Option<String>, UserProviderPreferenceStoreError> {
    let mut preferred = preferred_providers(
        &mut *conn,
        user_id,
        persona_id,
        focus_id,
        candidate_provider_ids,
    )
    .await?;
    match preferred.len() {
        1 => Ok(preferred.pop()),
        _ => Ok(None),
    }
}

/// Every candidate whose resolved preference at the given scope is
/// Preferred, in candidate order. find_preferred_provider() is the
/// "exactly one" view of this; conductor::provider_selection also needs the
/// full set so it can tell "nothing preferred" apart from "the preferred
/// provider is excluded by the Focus's external-access ceiling".
pub async fn preferred_providers(
    conn: &mut SqliteConnection,
    user_id: &str,
    persona_id: Option<&str>,
    focus_id: Option<&str>,
    candidate_provider_ids: &[String],
) -> Result<Vec<String>, UserProviderPreferenceStoreError> {
    let mut preferred: Vec<String> = Vec::new();
    for provider_id in candidate_provider_ids {
        if let Some(pref) =
            resolve_preference(&mut *conn, user_id, persona_id, focus_id, provider_id).await?
        {
            if pref.user_preference == UserPreference::Preferred {
                preferred.push(provider_id.clone());
            }
        }
    }
    Ok(preferred)
}

/// Raw lookup at an exact scope (no cascading) -- for callers that need to
/// know whether a specific-scope override row exists, distinct from
/// resolve_preference()'s cascading result.
pub async fn get_preference_at_scope(
    conn: &mut SqliteConnection,
    user_id: &str,
    persona_id: Option<&str>,
    focus_id: Option<&str>,
    provider_id: &str,
) -> Result<Option<UserProviderPreference>, UserProviderPreferenceStoreError> {
    let sql = format!(
        "SELECT {SELECT_COLUMNS} FROM user_provider_preference
         WHERE user_id = ?
           AND ((? IS NULL AND persona_id IS NULL) OR persona_id = ?)
           AND ((? IS NULL AND focus_id IS NULL) OR focus_id = ?)
           AND provider_id = ?"
    );
    let row = sqlx::query(&sql)
        .bind(user_id)
        .bind(persona_id)
        .bind(persona_id)
        .bind(focus_id)
        .bind(focus_id)
        .bind(provider_id)
        .fetch_optional(&mut *conn)
        .await?;

    match row {
        None => Ok(None),
        Some(r) => Ok(Some(row_to_preference(&r)?)),
    }
}

/// All preference rows for a user, across every scope -- for a future
/// settings-surface listing, not a hot read path.
pub async fn list_preferences_for_user(
    conn: &mut SqliteConnection,
    user_id: &str,
) -> Result<Vec<UserProviderPreference>, UserProviderPreferenceStoreError> {
    let sql = format!(
        "SELECT {SELECT_COLUMNS} FROM user_provider_preference
         WHERE user_id = ?
         ORDER BY provider_id ASC, persona_id ASC, focus_id ASC"
    );
    let rows = sqlx::query(&sql)
        .bind(user_id)
        .fetch_all(&mut *conn)
        .await?;

    let mut prefs = Vec::new();
    for r in rows {
        prefs.push(row_to_preference(&r)?);
    }
    Ok(prefs)
}

// ---------------------------------------------------------------------------
// Write operations
// ---------------------------------------------------------------------------

/// Insert or replace the preference row at the given scope (user_id x
/// persona_id x focus_id x provider_id) -- explicit check-then-write, not
/// `INSERT ... ON CONFLICT`, since the partial unique indexes are keyed
/// per scope level and SQLite can't target a partial index with a single
/// ON CONFLICT clause that covers all three. Mirrors
/// get_preference_at_scope()'s own scope-matching WHERE shape so "does a
/// row exist here" and "write to that exact row" never drift apart.
///
/// items.id=756 C1 (decisions on that record, option A): at most ONE provider is
/// Preferred at a scope. Writing Preferred first demotes every OTHER provider's
/// row at exactly this scope from Preferred to Allowed, in the same savepoint as
/// the write, so no reader sees two and a failure changes nothing. A demoted row
/// keeps every other column (enabled_at, plan_key, model_id). Allowed and
/// Declined demote nothing at that scope. The resolver's rule is unchanged: two
/// Preferred is NotConfigured (conductor::provider_selection).
///
/// At the ACCOUNT scope the provider's copies (copied_from_scope set) follow the
/// choice: a Preferred brings them back to Preferred where no other provider is
/// Preferred, and a Preferred account row that becomes Allowed or Declined takes
/// them to Allowed (items.id=756, rider of 2026-12-26).
pub async fn upsert_preference(
    conn: &mut SqliteConnection,
    new: NewUserProviderPreference<'_>,
) -> Result<UserProviderPreference, UserProviderPreferenceStoreError> {
    sqlx::query("SAVEPOINT upsert_preference")
        .execute(&mut *conn)
        .await?;
    let result = upsert_preference_in_savepoint(&mut *conn, new).await;
    match result {
        Ok(row) => match sqlx::query("RELEASE upsert_preference")
            .execute(&mut *conn)
            .await
        {
            Ok(_) => Ok(row),
            Err(e) => {
                crate::persistence::savepoint::rollback_to_and_release(
                    &mut *conn,
                    "upsert_preference",
                )
                .await;
                Err(e.into())
            }
        },
        Err(e) => {
            crate::persistence::savepoint::rollback_to_and_release(&mut *conn, "upsert_preference")
                .await;
            Err(e)
        }
    }
}

/// Demote every other provider's Preferred row at exactly this scope (the
/// scope shape of get_preference_at_scope) to Allowed. Returns how many.
async fn demote_other_preferred_at_scope(
    conn: &mut SqliteConnection,
    user_id: &str,
    persona_id: Option<&str>,
    focus_id: Option<&str>,
    provider_id: &str,
) -> Result<u64, UserProviderPreferenceStoreError> {
    let done = sqlx::query(
        "UPDATE user_provider_preference SET user_preference = 'allowed'
         WHERE user_id = ?
           AND ((? IS NULL AND persona_id IS NULL) OR persona_id = ?)
           AND ((? IS NULL AND focus_id IS NULL) OR focus_id = ?)
           AND provider_id <> ?
           AND user_preference = 'preferred'",
    )
    .bind(user_id)
    .bind(persona_id)
    .bind(persona_id)
    .bind(focus_id)
    .bind(focus_id)
    .bind(provider_id)
    .execute(&mut *conn)
    .await?;
    Ok(done.rows_affected())
}

/// items.id=756 C2 (D1 (b)): a new account-wide Preferred also demotes, at every
/// narrower scope, another provider's Preferred row that set_model_selection
/// COPIED (copied_from_scope set; keys_013.sql), so the newest account choice
/// wins over copies of an older one. A row the user's own choice wrote
/// (copied_from_scope NULL) is never touched here. Both kinds of copy are
/// demoted, 'persona' as well as 'account' (built on recommendation: in Release 1
/// no screen writes a Persona preference, so a Persona row a Focus copied was
/// itself a copy of the account choice; a Persona preference screen decides
/// this again, see the RETURN of handoff 25 task 166).
async fn demote_other_copied_preferred(
    conn: &mut SqliteConnection,
    user_id: &str,
    provider_id: &str,
) -> Result<u64, UserProviderPreferenceStoreError> {
    let done = sqlx::query(
        "UPDATE user_provider_preference SET user_preference = 'allowed'
         WHERE user_id = ?
           AND provider_id <> ?
           AND user_preference = 'preferred'
           AND copied_from_scope IS NOT NULL
           AND (persona_id IS NOT NULL OR focus_id IS NOT NULL)",
    )
    .bind(user_id)
    .bind(provider_id)
    .execute(&mut *conn)
    .await?;
    Ok(done.rows_affected())
}

/// items.id=756 (rider of 2026-12-26): an account-wide Preferred also brings
/// back this provider's own COPIED rows at narrower scopes to Preferred, so a
/// copy follows the account choice back as it followed it away. Only where no
/// other provider is Preferred at that scope: demote_other_copied_preferred has
/// already taken the other copies down, so what is left there is a row the user
/// chose, and it stays the only Preferred. A row the user chose for this provider
/// (copied_from_scope NULL) is never touched.
async fn bring_back_own_copies(
    conn: &mut SqliteConnection,
    user_id: &str,
    provider_id: &str,
) -> Result<u64, UserProviderPreferenceStoreError> {
    let done = sqlx::query(
        "UPDATE user_provider_preference AS own SET user_preference = 'preferred'
         WHERE own.user_id = ?
           AND own.provider_id = ?
           AND own.user_preference = 'allowed'
           AND own.copied_from_scope IS NOT NULL
           AND (own.persona_id IS NOT NULL OR own.focus_id IS NOT NULL)
           AND NOT EXISTS (
               SELECT 1 FROM user_provider_preference AS other
               WHERE other.user_id = own.user_id
                 AND other.provider_id <> own.provider_id
                 AND other.persona_id IS own.persona_id
                 AND other.focus_id IS own.focus_id
                 AND other.user_preference = 'preferred')",
    )
    .bind(user_id)
    .bind(provider_id)
    .execute(&mut *conn)
    .await?;
    Ok(done.rows_affected())
}

/// items.id=756 (built on recommendation, see the RETURN of handoff 26 task 185):
/// when the account-wide choice of a provider ends (its account row leaves
/// Preferred and no other provider is chosen in its place), that provider's
/// COPIED Preferred rows end with it, so no Persona or Focus keeps sending to a
/// provider the user no longer chose. A row the user chose is never touched.
async fn end_own_copies(
    conn: &mut SqliteConnection,
    user_id: &str,
    provider_id: &str,
) -> Result<u64, UserProviderPreferenceStoreError> {
    let done = sqlx::query(
        "UPDATE user_provider_preference SET user_preference = 'allowed'
         WHERE user_id = ?
           AND provider_id = ?
           AND user_preference = 'preferred'
           AND copied_from_scope IS NOT NULL
           AND (persona_id IS NOT NULL OR focus_id IS NOT NULL)",
    )
    .bind(user_id)
    .bind(provider_id)
    .execute(&mut *conn)
    .await?;
    Ok(done.rows_affected())
}

async fn upsert_preference_in_savepoint(
    conn: &mut SqliteConnection,
    new: NewUserProviderPreference<'_>,
) -> Result<UserProviderPreference, UserProviderPreferenceStoreError> {
    let existing = get_preference_at_scope(
        &mut *conn,
        new.user_id,
        new.persona_id,
        new.focus_id,
        new.provider_id,
    )
    .await?;
    let account_scope = new.persona_id.is_none() && new.focus_id.is_none();
    if new.user_preference == UserPreference::Preferred {
        demote_other_preferred_at_scope(
            &mut *conn,
            new.user_id,
            new.persona_id,
            new.focus_id,
            new.provider_id,
        )
        .await?;
        if account_scope {
            demote_other_copied_preferred(&mut *conn, new.user_id, new.provider_id).await?;
            bring_back_own_copies(&mut *conn, new.user_id, new.provider_id).await?;
        }
    } else if account_scope
        && existing
            .as_ref()
            .is_some_and(|e| e.user_preference == UserPreference::Preferred)
    {
        end_own_copies(&mut *conn, new.user_id, new.provider_id).await?;
    }

    let now = crate::providers::utils::now();
    if let Some(existing) = existing {
        sqlx::query(
            "UPDATE user_provider_preference
             SET login_available = ?, user_preference = ?, local_model_version = ?,
                 subscription_status = ?, plan_key = ?, model_id = ?,
                 copied_from_scope = NULL,
                 enabled_at = CASE WHEN ? = 'declined' THEN enabled_at ELSE ? END,
                 declined_at = CASE WHEN ? = 'declined' THEN ? ELSE declined_at END
             WHERE id = ?",
        )
        .bind(new.login_available as i64)
        .bind(new.user_preference.as_str())
        .bind(new.local_model_version)
        .bind(new.subscription_status.map(|s| s.as_str()))
        .bind(new.plan_key)
        .bind(new.model_id)
        .bind(new.user_preference.as_str())
        .bind(&now)
        .bind(new.user_preference.as_str())
        .bind(&now)
        .bind(&existing.id)
        .execute(&mut *conn)
        .await?;

        return get_preference_at_scope(
            &mut *conn,
            new.user_id,
            new.persona_id,
            new.focus_id,
            new.provider_id,
        )
        .await?
        .ok_or_else(|| UserProviderPreferenceStoreError::NotFound(existing.id.clone()));
    }

    let id = uuid::Uuid::new_v4().to_string();
    let (enabled_at, declined_at) = if new.user_preference == UserPreference::Declined {
        (None, Some(now.clone()))
    } else {
        (Some(now.clone()), None)
    };

    sqlx::query(
        "INSERT INTO user_provider_preference
         (id, user_id, persona_id, focus_id, provider_id, login_available,
          user_preference, enabled_at, declined_at, local_model_version,
          installed_at, last_verified_at, subscription_status, created_at,
          plan_key, model_id)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, NULL, NULL, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(new.user_id)
    .bind(new.persona_id)
    .bind(new.focus_id)
    .bind(new.provider_id)
    .bind(new.login_available as i64)
    .bind(new.user_preference.as_str())
    .bind(&enabled_at)
    .bind(&declined_at)
    .bind(new.local_model_version)
    .bind(new.subscription_status.map(|s| s.as_str()))
    .bind(&now)
    .bind(new.plan_key)
    .bind(new.model_id)
    .execute(&mut *conn)
    .await?;

    Ok(UserProviderPreference {
        id,
        user_id: new.user_id.to_owned(),
        persona_id: new.persona_id.map(|s| s.to_owned()),
        focus_id: new.focus_id.map(|s| s.to_owned()),
        provider_id: new.provider_id.to_owned(),
        login_available: new.login_available,
        user_preference: new.user_preference,
        enabled_at,
        declined_at,
        local_model_version: new.local_model_version.map(|s| s.to_owned()),
        installed_at: None,
        last_verified_at: None,
        subscription_status: new.subscription_status,
        created_at: now,
        plan_key: new.plan_key.map(|s| s.to_owned()),
        model_id: new.model_id.map(|s| s.to_owned()),
    })
}

// ---------------------------------------------------------------------------
// Model selection (items.id=711, decisions.id=875 point 5)
// ---------------------------------------------------------------------------
//
// The selected model lives in `model_id` (shared_026.sql) on the same rows as
// the provider preference. It resolves PER COLUMN: the first non-NULL
// `model_id` among the Focus row, the Persona row and the account row, for the
// provider already chosen. That is deliberately not resolve_preference()'s
// whole-row rule: a narrower row created only to hold a model must not hide
// the account row's model.
//
// A narrower row IS a preference override (resolve_preference() returns the
// narrowest row whole), so set_model_selection() never invents a preference:
// a new narrower row copies `user_preference` and `login_available` from what
// the scope resolves to now, or is `allowed` when the provider has no row at
// all (never Preferred, so it cannot make a provider the choice by itself), or
// when another provider already resolves Preferred there (items.id=756).
// items.id=756 C2 (D1 (b)): the copy is marked (copied_from_scope), it copies
// Preferred only when no other provider already resolves Preferred at that
// scope, and a later account-wide Preferred of another provider demotes it, so
// the copy no longer goes stale (pinned in conductor::provider_selection). A
// copy made before keys_013 carries no mark and can still go stale: two
// Preferred then resolve at that scope and the resolver returns NotConfigured,
// which fails closed (the step stops and asks).

/// Where a model selection is stored.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SelectionScope {
    Account,
    Persona { persona_id: String },
    Focus { focus_id: String },
}

/// Which level a resolved selection came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "snake_case")]
pub enum SelectionSource {
    Focus,
    Persona,
    Account,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedModelSelection {
    pub model_id: String,
    pub source: SelectionSource,
}

/// The selected model for a provider at this Persona and Focus, per column
/// (see the section comment). `None` when no level selects one; the caller
/// then uses the provider's default model.
pub async fn resolve_model_selection(
    conn: &mut SqliteConnection,
    user_id: &str,
    persona_id: Option<&str>,
    focus_id: Option<&str>,
    provider_id: &str,
) -> Result<Option<ResolvedModelSelection>, UserProviderPreferenceStoreError> {
    if let Some(focus_id) = focus_id.filter(|s| !s.is_empty()) {
        let model: Option<Option<String>> = sqlx::query_scalar(
            "SELECT model_id FROM user_provider_preference
             WHERE user_id = ? AND focus_id = ? AND provider_id = ?",
        )
        .bind(user_id)
        .bind(focus_id)
        .bind(provider_id)
        .fetch_optional(&mut *conn)
        .await?;
        if let Some(Some(model_id)) = model {
            return Ok(Some(ResolvedModelSelection {
                model_id,
                source: SelectionSource::Focus,
            }));
        }
    }

    if let Some(persona_id) = persona_id.filter(|s| !s.is_empty()) {
        let model: Option<Option<String>> = sqlx::query_scalar(
            "SELECT model_id FROM user_provider_preference
             WHERE user_id = ? AND persona_id = ? AND focus_id IS NULL AND provider_id = ?",
        )
        .bind(user_id)
        .bind(persona_id)
        .bind(provider_id)
        .fetch_optional(&mut *conn)
        .await?;
        if let Some(Some(model_id)) = model {
            return Ok(Some(ResolvedModelSelection {
                model_id,
                source: SelectionSource::Persona,
            }));
        }
    }

    let model: Option<Option<String>> = sqlx::query_scalar(
        "SELECT model_id FROM user_provider_preference
         WHERE user_id = ? AND persona_id IS NULL AND focus_id IS NULL AND provider_id = ?",
    )
    .bind(user_id)
    .bind(provider_id)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(model.flatten().map(|model_id| ResolvedModelSelection {
        model_id,
        source: SelectionSource::Account,
    }))
}

/// Set (or, with `None`, clear) the model selected for `provider_id` at one
/// scope. Writes ONLY `model_id` on an existing row at exactly that scope.
/// With no row there, a selection creates one that copies the preference the
/// scope resolves to (see the section comment); clearing with no row is a
/// no-op. `persona_context` is the Persona a Focus belongs to, used only to
/// find the preference to copy for a new Focus row.
pub async fn set_model_selection(
    conn: &mut SqliteConnection,
    user_id: &str,
    scope: &SelectionScope,
    persona_context: Option<&str>,
    provider_id: &str,
    model_id: Option<&str>,
) -> Result<(), UserProviderPreferenceStoreError> {
    let (persona_id, focus_id): (Option<&str>, Option<&str>) = match scope {
        SelectionScope::Account => (None, None),
        SelectionScope::Persona { persona_id } => (Some(persona_id.as_str()), None),
        SelectionScope::Focus { focus_id } => (None, Some(focus_id.as_str())),
    };
    if matches!(scope, SelectionScope::Persona { persona_id } if persona_id.is_empty())
        || matches!(scope, SelectionScope::Focus { focus_id } if focus_id.is_empty())
    {
        return Err(UserProviderPreferenceStoreError::Validation(
            "a model selection scope needs a non-empty id".to_owned(),
        ));
    }

    let existing =
        get_preference_at_scope(&mut *conn, user_id, persona_id, focus_id, provider_id).await?;

    if let Some(existing) = existing {
        sqlx::query("UPDATE user_provider_preference SET model_id = ? WHERE id = ?")
            .bind(model_id)
            .bind(&existing.id)
            .execute(&mut *conn)
            .await?;
        return Ok(());
    }
    let Some(model_id) = model_id else {
        return Ok(());
    };

    // Nothing at this scope yet: copy what it resolves to today, in one
    // savepoint with its copy mark.
    sqlx::query("SAVEPOINT set_model_selection")
        .execute(&mut *conn)
        .await?;
    let copied = copy_for_selection(
        &mut *conn,
        user_id,
        persona_id,
        focus_id,
        persona_id.or(persona_context),
        provider_id,
        model_id,
    )
    .await;
    match copied {
        Ok(()) => match sqlx::query("RELEASE set_model_selection")
            .execute(&mut *conn)
            .await
        {
            Ok(_) => Ok(()),
            Err(e) => {
                crate::persistence::savepoint::rollback_to_and_release(
                    &mut *conn,
                    "set_model_selection",
                )
                .await;
                Err(e.into())
            }
        },
        Err(e) => {
            crate::persistence::savepoint::rollback_to_and_release(
                &mut *conn,
                "set_model_selection",
            )
            .await;
            Err(e)
        }
    }
}

/// The new narrower row of set_model_selection. It copies what the scope
/// resolves to, with two items.id=756 rules (D1 (b)): Preferred is copied only
/// when no OTHER provider already resolves Preferred at that scope (otherwise
/// the copy is Allowed, so storing a model never makes two Preferred), and the
/// row is marked with the scope it was copied from (copied_from_scope), so a
/// later account-wide choice of another provider demotes it.
async fn copy_for_selection(
    conn: &mut SqliteConnection,
    user_id: &str,
    persona_id: Option<&str>,
    focus_id: Option<&str>,
    resolve_persona: Option<&str>,
    provider_id: &str,
    model_id: &str,
) -> Result<(), UserProviderPreferenceStoreError> {
    let inherited =
        resolve_preference(&mut *conn, user_id, resolve_persona, focus_id, provider_id).await?;
    let (login_available, mut user_preference, subscription_status, plan_key) = match &inherited {
        Some(p) => (
            p.login_available,
            p.user_preference,
            p.subscription_status,
            p.plan_key.clone(),
        ),
        None => (false, UserPreference::Allowed, None, None),
    };
    if user_preference == UserPreference::Preferred
        && another_provider_resolves_preferred(
            &mut *conn,
            user_id,
            resolve_persona,
            focus_id,
            provider_id,
        )
        .await?
    {
        user_preference = UserPreference::Allowed;
    }
    let row = upsert_preference(
        &mut *conn,
        NewUserProviderPreference {
            user_id,
            persona_id,
            focus_id,
            provider_id,
            login_available,
            user_preference,
            local_model_version: None,
            subscription_status,
            plan_key: plan_key.as_deref(),
            model_id: Some(model_id),
        },
    )
    .await?;
    // A provider with no row at all resolves to the account default (Allowed),
    // so its row is a copy of the account scope too (task 199): it follows a
    // later account choice like any other copy. Never NULL here: NULL marks a
    // row the user's own choice wrote.
    let source = match inherited.as_ref() {
        Some(p) if p.persona_id.is_some() || p.focus_id.is_some() => "persona",
        _ => "account",
    };
    sqlx::query("UPDATE user_provider_preference SET copied_from_scope = ? WHERE id = ?")
        .bind(source)
        .bind(&row.id)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// Whether a provider other than `provider_id` resolves Preferred at this scope.
/// The candidates are every provider this user has a row for.
async fn another_provider_resolves_preferred(
    conn: &mut SqliteConnection,
    user_id: &str,
    persona_id: Option<&str>,
    focus_id: Option<&str>,
    provider_id: &str,
) -> Result<bool, UserProviderPreferenceStoreError> {
    let others: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT provider_id FROM user_provider_preference
         WHERE user_id = ? AND provider_id <> ?",
    )
    .bind(user_id)
    .bind(provider_id)
    .fetch_all(&mut *conn)
    .await?;
    Ok(
        !preferred_providers(&mut *conn, user_id, persona_id, focus_id, &others)
            .await?
            .is_empty(),
    )
}

/// Record a live install/verification check (Ollama digest/tag, timestamp)
/// -- local providers only. Never a trusted cache: callers must call this
/// only right after an actual live check, matching
/// get_capability_profile's own live-check-never-cached convention.
pub async fn record_local_install(
    conn: &mut SqliteConnection,
    user_id: &str,
    provider_id: &str,
    local_model_version: &str,
) -> Result<(), UserProviderPreferenceStoreError> {
    let now = crate::providers::utils::now();
    let result = sqlx::query(
        "UPDATE user_provider_preference
         SET local_model_version = ?, installed_at = COALESCE(installed_at, ?),
             last_verified_at = ?
         WHERE user_id = ? AND persona_id IS NULL AND focus_id IS NULL AND provider_id = ?",
    )
    .bind(local_model_version)
    .bind(&now)
    .bind(&now)
    .bind(user_id)
    .bind(provider_id)
    .execute(&mut *conn)
    .await?;

    if result.rows_affected() == 0 {
        return Err(UserProviderPreferenceStoreError::NotFound(format!(
            "{user_id}/{provider_id}"
        )));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::sqlite::SqliteConnectOptions;
    use sqlx::ConnectOptions;

    /// A fresh in-memory integration_keys.db shape (keys_006.sql): the store
    /// now takes the per-user encrypted connection, so tests need neither
    /// QR_DATA_ROOT nor a users or personas row (items.id=661).
    async fn setup_conn() -> SqliteConnection {
        let mut conn = SqliteConnectOptions::new()
            .filename(":memory:")
            .connect()
            .await
            .expect("in-memory connection");
        crate::persistence::migrations::run_migrations(&mut conn, "keys", None)
            .await
            .expect("keys migrations must apply");
        conn
    }

    /// items.id=428: most-specific-match-wins -- a Focus row must win over
    /// a Persona row, which must win over an account-wide row, exercised
    /// via the real resolve_preference() public API.
    #[tokio::test]
    async fn resolve_preference_focus_beats_persona_beats_account() {
        let mut conn = setup_conn().await;

        let outcome = async {
            upsert_preference(
                &mut conn,
                NewUserProviderPreference {
                    user_id: "u1",
                    persona_id: None,
                    focus_id: None,
                    provider_id: "duckai",
                    login_available: false,
                    user_preference: UserPreference::Allowed,
                    local_model_version: None,
                    subscription_status: None,
                    plan_key: None,
                    model_id: None,
                },
            )
            .await?;
            upsert_preference(
                &mut conn,
                NewUserProviderPreference {
                    user_id: "u1",
                    persona_id: Some("p1"),
                    focus_id: None,
                    provider_id: "duckai",
                    login_available: false,
                    user_preference: UserPreference::Preferred,
                    local_model_version: None,
                    subscription_status: None,
                    plan_key: None,
                    model_id: None,
                },
            )
            .await?;
            upsert_preference(
                &mut conn,
                NewUserProviderPreference {
                    user_id: "u1",
                    persona_id: Some("p1"),
                    focus_id: Some("f1"),
                    provider_id: "duckai",
                    login_available: false,
                    user_preference: UserPreference::Declined,
                    local_model_version: None,
                    subscription_status: None,
                    plan_key: None,
                    model_id: None,
                },
            )
            .await?;

            let focus_scoped =
                resolve_preference(&mut conn, "u1", Some("p1"), Some("f1"), "duckai").await?;
            assert_eq!(
                focus_scoped.unwrap().user_preference,
                UserPreference::Declined,
                "the Focus-scoped row must win when a focus_id is given"
            );

            let persona_scoped =
                resolve_preference(&mut conn, "u1", Some("p1"), None, "duckai").await?;
            assert_eq!(
                persona_scoped.unwrap().user_preference,
                UserPreference::Preferred,
                "the Persona-scoped row must win when no focus_id is given"
            );

            let account_scoped = resolve_preference(&mut conn, "u1", None, None, "duckai").await?;
            assert_eq!(
                account_scoped.unwrap().user_preference,
                UserPreference::Allowed,
                "the account-wide row must win when neither persona_id nor focus_id is given"
            );

            // A focus_id belonging to a *different*, override-free persona
            // scope must NOT see the p1/f1 override -- falls through focus
            // (no match under a different persona_id combination isn't
            // queried here) to persona p1's own row.
            let persona_p1_no_focus_override =
                resolve_preference(&mut conn, "u1", Some("p1"), Some("f-unrelated"), "duckai")
                    .await?;
            assert_eq!(
                persona_p1_no_focus_override.unwrap().user_preference,
                UserPreference::Preferred,
                "an unrelated focus_id under the same persona must fall back to the persona row"
            );

            Ok::<(), UserProviderPreferenceStoreError>(())
        }
        .await;

        outcome.expect("precedence assertions must pass");
    }

    /// No row at any scope -- resolve_preference() must return None so the
    /// caller applies its own system-wide hardcoded default, never
    /// inheriting from another user (Part 2b's explicit new-user
    /// convention).
    #[tokio::test]
    async fn no_row_at_any_scope_means_no_match() {
        let mut conn = setup_conn().await;

        let result = resolve_preference(&mut conn, "u1", Some("p1"), Some("f1"), "duckai").await;

        assert!(result.expect("query must succeed").is_none());
    }

    /// items.id=432: zero/one/many-candidates cases for
    /// find_preferred_provider -- this is the function lifecycle.rs uses to
    /// choose between hosted providers instead of resolving one named provider.
    #[tokio::test]
    async fn find_preferred_provider_zero_one_many_candidates() {
        let mut conn = setup_conn().await;

        let outcome = async {
            // Two neutral candidate ids: the provider rows live in shared.db
            // now, the preference rows do not need them (no foreign key).
            let first = "fixture-provider-a".to_owned();
            let second = "fixture-provider-b".to_owned();
            let candidates = vec![first.clone(), second.clone()];

            // Zero: neither candidate has any row at all.
            let none =
                find_preferred_provider(&mut conn, "u1", Some("p1"), None, &candidates).await?;
            assert_eq!(none, None, "no preference set for either candidate -> None");

            // One: the first candidate marked Preferred, the second untouched.
            upsert_preference(
                &mut conn,
                NewUserProviderPreference {
                    user_id: "u1",
                    persona_id: None,
                    focus_id: None,
                    provider_id: &first,
                    login_available: true,
                    user_preference: UserPreference::Preferred,
                    local_model_version: None,
                    subscription_status: None,
                    plan_key: None,
                    model_id: None,
                },
            )
            .await?;
            let one =
                find_preferred_provider(&mut conn, "u1", Some("p1"), None, &candidates).await?;
            assert_eq!(one, Some(first.clone()));

            // Many: the second candidate ALSO marked Preferred -> ambiguous, must
            // return None rather than guess. Since items.id=756 the store keeps one
            // Preferred per scope, so the fixture is written as rows written before
            // it could be.
            raw_preferred(&mut conn, None, None, &second).await;
            let many =
                find_preferred_provider(&mut conn, "u1", Some("p1"), None, &candidates).await?;
            assert_eq!(
                many, None,
                "two candidates both Preferred is ambiguous -> None"
            );

            Ok::<(), UserProviderPreferenceStoreError>(())
        }
        .await;
        outcome.expect("find_preferred_provider assertions must pass");
    }

    /// The three partial unique indexes must actually reject a second
    /// account-wide row for the same (user_id, provider_id) -- this is the
    /// concrete enforcement judgment call 2 in this session's plan rests on.
    #[tokio::test]
    async fn duplicate_account_wide_row_is_rejected() {
        let mut conn = setup_conn().await;
        let outcome = async {
            sqlx::query(
                "INSERT INTO user_provider_preference
                 (id, user_id, persona_id, focus_id, provider_id, login_available,
                  user_preference, created_at)
                 VALUES (?, 'u1', NULL, NULL, 'duckai', 0, 'allowed', '2026-01-01T00:00:00Z')",
            )
            .bind(uuid::Uuid::new_v4().to_string())
            .execute(&mut conn)
            .await
            .expect("first account-wide row must insert cleanly");

            sqlx::query(
                "INSERT INTO user_provider_preference
                 (id, user_id, persona_id, focus_id, provider_id, login_available,
                  user_preference, created_at)
                 VALUES (?, 'u1', NULL, NULL, 'duckai', 0, 'declined', '2026-01-01T00:00:00Z')",
            )
            .bind(uuid::Uuid::new_v4().to_string())
            .execute(&mut conn)
            .await
        }
        .await;

        assert!(
            outcome.is_err(),
            "a second account-wide row for the same user+provider must violate \
             idx_user_provider_pref_account"
        );
    }

    /// items.id=708: plan_key and model_id round-trip through both upsert
    /// paths (insert, then update) and the Focus > Persona > account read.
    #[tokio::test]
    async fn plan_key_and_model_id_round_trip() {
        let mut conn = setup_conn().await;

        let outcome = async {
            let inserted = upsert_preference(
                &mut conn,
                NewUserProviderPreference {
                    user_id: "u1",
                    persona_id: None,
                    focus_id: None,
                    provider_id: "duckai",
                    login_available: true,
                    user_preference: UserPreference::Allowed,
                    local_model_version: None,
                    subscription_status: None,
                    plan_key: Some("fixture-plan"),
                    model_id: Some("fixture-model-a"),
                },
            )
            .await?;
            assert_eq!(inserted.plan_key.as_deref(), Some("fixture-plan"));
            assert_eq!(inserted.model_id.as_deref(), Some("fixture-model-a"));

            let read = resolve_preference(&mut conn, "u1", None, None, "duckai")
                .await?
                .expect("row exists");
            assert_eq!(read.plan_key.as_deref(), Some("fixture-plan"));
            assert_eq!(read.model_id.as_deref(), Some("fixture-model-a"));

            let updated = upsert_preference(
                &mut conn,
                NewUserProviderPreference {
                    user_id: "u1",
                    persona_id: None,
                    focus_id: None,
                    provider_id: "duckai",
                    login_available: true,
                    user_preference: UserPreference::Allowed,
                    local_model_version: None,
                    subscription_status: None,
                    plan_key: None,
                    model_id: Some("fixture-model-b"),
                },
            )
            .await?;
            assert_eq!(updated.plan_key, None);
            assert_eq!(updated.model_id.as_deref(), Some("fixture-model-b"));
            Ok::<_, UserProviderPreferenceStoreError>(())
        }
        .await;
        outcome.expect("plan_key and model_id must round-trip");
    }

    // -- items.id=711: model selection ---------------------------------------

    async fn pref_of(
        conn: &mut SqliteConnection,
        persona: Option<&str>,
        focus: Option<&str>,
        provider: &str,
    ) -> Option<UserProviderPreference> {
        get_preference_at_scope(conn, "u1", persona, focus, provider)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn setting_a_model_on_an_existing_row_changes_only_the_model() {
        let mut conn = setup_conn().await;

        let outcome = async {
            upsert_preference(
                &mut conn,
                NewUserProviderPreference {
                    user_id: "u1",
                    persona_id: None,
                    focus_id: None,
                    provider_id: "duckai",
                    login_available: true,
                    user_preference: UserPreference::Preferred,
                    local_model_version: Some("v1"),
                    subscription_status: Some(SubscriptionStatus::Paid),
                    plan_key: Some("plan-x"),
                    model_id: None,
                },
            )
            .await?;
            set_model_selection(
                &mut conn,
                "u1",
                &SelectionScope::Account,
                None,
                "duckai",
                Some("m-1"),
            )
            .await?;
            let row = pref_of(&mut conn, None, None, "duckai").await.unwrap();
            assert_eq!(row.model_id.as_deref(), Some("m-1"));
            assert_eq!(row.user_preference, UserPreference::Preferred);
            assert!(row.login_available);
            assert_eq!(row.local_model_version.as_deref(), Some("v1"));
            assert_eq!(row.subscription_status, Some(SubscriptionStatus::Paid));
            assert_eq!(row.plan_key.as_deref(), Some("plan-x"));

            // Clearing leaves the row and its preference.
            set_model_selection(
                &mut conn,
                "u1",
                &SelectionScope::Account,
                None,
                "duckai",
                None,
            )
            .await?;
            let row = pref_of(&mut conn, None, None, "duckai").await.unwrap();
            assert_eq!(row.model_id, None);
            assert_eq!(row.user_preference, UserPreference::Preferred);
            Ok::<(), UserProviderPreferenceStoreError>(())
        }
        .await;
        outcome.expect("model selection must succeed");
    }

    #[tokio::test]
    async fn a_new_narrower_row_copies_the_resolved_preference_or_is_allowed() {
        let mut conn = setup_conn().await;

        let outcome = async {
            upsert_preference(
                &mut conn,
                NewUserProviderPreference {
                    user_id: "u1",
                    persona_id: None,
                    focus_id: None,
                    provider_id: "duckai",
                    login_available: true,
                    user_preference: UserPreference::Preferred,
                    local_model_version: None,
                    subscription_status: None,
                    plan_key: Some("plan-x"),
                    model_id: Some("account-model"),
                },
            )
            .await?;
            let persona = SelectionScope::Persona {
                persona_id: "p1".into(),
            };
            set_model_selection(
                &mut conn,
                "u1",
                &persona,
                None,
                "duckai",
                Some("persona-model"),
            )
            .await?;
            let row = pref_of(&mut conn, Some("p1"), None, "duckai")
                .await
                .unwrap();
            assert_eq!(row.model_id.as_deref(), Some("persona-model"));
            assert_eq!(row.user_preference, UserPreference::Preferred, "copied");
            assert!(row.login_available);
            assert_eq!(row.plan_key.as_deref(), Some("plan-x"));
            // The account row is untouched.
            let account = pref_of(&mut conn, None, None, "duckai").await.unwrap();
            assert_eq!(account.model_id.as_deref(), Some("account-model"));

            // A provider with no row anywhere: allowed, never Preferred.
            set_model_selection(&mut conn, "u1", &persona, None, "claude", Some("m")).await?;
            let row = pref_of(&mut conn, Some("p1"), None, "claude")
                .await
                .unwrap();
            assert_eq!(row.user_preference, UserPreference::Allowed);

            // Clearing where no row exists writes nothing.
            set_model_selection(
                &mut conn,
                "u1",
                &SelectionScope::Focus {
                    focus_id: "f9".into(),
                },
                Some("p1"),
                "duckai",
                None,
            )
            .await?;
            assert!(pref_of(&mut conn, None, Some("f9"), "duckai")
                .await
                .is_none());

            // A Focus row copies what the Focus resolves to with its Persona.
            set_model_selection(
                &mut conn,
                "u1",
                &SelectionScope::Focus {
                    focus_id: "f1".into(),
                },
                Some("p1"),
                "duckai",
                Some("focus-model"),
            )
            .await?;
            let row = pref_of(&mut conn, None, Some("f1"), "duckai")
                .await
                .unwrap();
            assert_eq!(row.user_preference, UserPreference::Preferred);
            let resolved =
                resolve_model_selection(&mut conn, "u1", Some("p1"), Some("f1"), "duckai").await?;
            assert_eq!(
                resolved,
                Some(ResolvedModelSelection {
                    model_id: "focus-model".into(),
                    source: SelectionSource::Focus
                })
            );
            Ok::<(), UserProviderPreferenceStoreError>(())
        }
        .await;
        outcome.expect("model selection must succeed");
    }

    #[tokio::test]
    async fn an_empty_scope_id_is_refused() {
        let mut conn = setup_conn().await;
        let err = set_model_selection(
            &mut conn,
            "u1",
            &SelectionScope::Persona {
                persona_id: String::new(),
            },
            None,
            "duckai",
            Some("m"),
        )
        .await;
        assert!(matches!(
            err,
            Err(UserProviderPreferenceStoreError::Validation(_))
        ));
    }

    /// items.id=661: the foreign key to providers is gone (the catalog lives
    /// in shared.db). A preference for an id that is not a current candidate
    /// is inert: it never surfaces through the candidate-driven readers.
    #[tokio::test]
    async fn a_preference_for_a_provider_outside_the_candidates_never_surfaces() {
        let mut conn = setup_conn().await;
        upsert_preference(
            &mut conn,
            NewUserProviderPreference {
                user_id: "u1",
                persona_id: None,
                focus_id: None,
                provider_id: "retired-provider",
                login_available: true,
                user_preference: UserPreference::Preferred,
                local_model_version: None,
                subscription_status: None,
                plan_key: None,
                model_id: None,
            },
        )
        .await
        .expect("a row for an id with no providers row must be accepted");

        let candidates = vec!["fixture-provider-a".to_owned()];
        let found = preferred_providers(&mut conn, "u1", None, None, &candidates)
            .await
            .unwrap();
        assert!(found.is_empty());
        assert_eq!(
            find_preferred_provider(&mut conn, "u1", None, None, &candidates)
                .await
                .unwrap(),
            None
        );
    }

    /// Model selection resolves per column and keeps the Focus, Persona,
    /// account order: a narrower row without a model does not hide the
    /// account row's model.
    #[tokio::test]
    async fn model_resolves_per_column_through_a_narrower_row_without_one() {
        let mut conn = setup_conn().await;
        upsert_preference(
            &mut conn,
            NewUserProviderPreference {
                user_id: "u1",
                persona_id: None,
                focus_id: None,
                provider_id: "duckai",
                login_available: true,
                user_preference: UserPreference::Allowed,
                local_model_version: None,
                subscription_status: None,
                plan_key: None,
                model_id: Some("account-model"),
            },
        )
        .await
        .unwrap();
        upsert_preference(
            &mut conn,
            NewUserProviderPreference {
                user_id: "u1",
                persona_id: Some("p1"),
                focus_id: None,
                provider_id: "duckai",
                login_available: true,
                user_preference: UserPreference::Allowed,
                local_model_version: None,
                subscription_status: None,
                plan_key: None,
                model_id: None,
            },
        )
        .await
        .unwrap();
        let resolved = resolve_model_selection(&mut conn, "u1", Some("p1"), None, "duckai")
            .await
            .unwrap();
        assert_eq!(
            resolved,
            Some(ResolvedModelSelection {
                model_id: "account-model".into(),
                source: SelectionSource::Account
            })
        );
    }

    // -- items.id=756 C1: one Preferred per scope at write time ---------------

    /// A Preferred row written straight into the table, as rows written before
    /// items.id=756 could be (the store no longer writes two at one scope).
    async fn raw_preferred(
        conn: &mut SqliteConnection,
        persona: Option<&str>,
        focus: Option<&str>,
        provider: &str,
    ) {
        sqlx::query(
            "INSERT INTO user_provider_preference
             (id, user_id, persona_id, focus_id, provider_id, login_available,
              user_preference, enabled_at, created_at)
             VALUES (?, 'u1', ?, ?, ?, 1, 'preferred', ?, ?)",
        )
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(persona)
        .bind(focus)
        .bind(provider)
        .bind(crate::providers::utils::now())
        .bind(crate::providers::utils::now())
        .execute(&mut *conn)
        .await
        .expect("raw preferred row");
    }

    async fn write(
        conn: &mut SqliteConnection,
        persona: Option<&str>,
        focus: Option<&str>,
        provider: &str,
        user_preference: UserPreference,
    ) {
        upsert_preference(
            conn,
            NewUserProviderPreference {
                user_id: "u1",
                persona_id: persona,
                focus_id: focus,
                provider_id: provider,
                login_available: true,
                user_preference,
                local_model_version: None,
                subscription_status: None,
                plan_key: Some("plan-of-the-row"),
                model_id: Some("model-of-the-row"),
            },
        )
        .await
        .expect("upsert_preference");
    }

    #[tokio::test]
    async fn a_second_preferred_at_one_scope_demotes_the_first_at_every_scope() {
        let mut conn = setup_conn().await;
        for (persona, focus) in [(None, None), (Some("p1"), None), (None, Some("f1"))] {
            write(
                &mut conn,
                persona,
                focus,
                "prov-a",
                UserPreference::Preferred,
            )
            .await;
            let before = pref_of(&mut conn, persona, focus, "prov-a").await.unwrap();
            write(
                &mut conn,
                persona,
                focus,
                "prov-b",
                UserPreference::Preferred,
            )
            .await;
            let a = pref_of(&mut conn, persona, focus, "prov-a").await.unwrap();
            let b = pref_of(&mut conn, persona, focus, "prov-b").await.unwrap();
            assert_eq!(
                a.user_preference,
                UserPreference::Allowed,
                "{persona:?} {focus:?}"
            );
            assert_eq!(
                b.user_preference,
                UserPreference::Preferred,
                "{persona:?} {focus:?}"
            );
            // Only user_preference changes on the demoted row.
            assert_eq!(a.enabled_at, before.enabled_at);
            assert_eq!(a.plan_key.as_deref(), Some("plan-of-the-row"));
            assert_eq!(a.model_id.as_deref(), Some("model-of-the-row"));
            assert_eq!(a.login_available, before.login_available);
            let candidates = vec!["prov-a".to_owned(), "prov-b".to_owned()];
            assert_eq!(
                find_preferred_provider(&mut conn, "u1", persona, focus, &candidates)
                    .await
                    .unwrap(),
                Some("prov-b".to_owned())
            );
        }
    }

    #[tokio::test]
    async fn a_preferred_write_touches_no_other_scope_and_allowed_or_declined_demote_nothing() {
        let mut conn = setup_conn().await;
        write(&mut conn, None, None, "prov-a", UserPreference::Preferred).await;
        // Persona and Focus writes for another provider leave the account row.
        write(
            &mut conn,
            Some("p1"),
            None,
            "prov-b",
            UserPreference::Preferred,
        )
        .await;
        write(
            &mut conn,
            None,
            Some("f1"),
            "prov-b",
            UserPreference::Preferred,
        )
        .await;
        assert_eq!(
            pref_of(&mut conn, None, None, "prov-a")
                .await
                .unwrap()
                .user_preference,
            UserPreference::Preferred
        );
        // Allowed and Declined at the account scope demote nothing.
        write(&mut conn, None, None, "prov-c", UserPreference::Allowed).await;
        write(&mut conn, None, None, "prov-d", UserPreference::Declined).await;
        assert_eq!(
            pref_of(&mut conn, None, None, "prov-a")
                .await
                .unwrap()
                .user_preference,
            UserPreference::Preferred
        );
        // Writing Preferred again for the same provider demotes nothing.
        write(&mut conn, None, None, "prov-a", UserPreference::Preferred).await;
        assert_eq!(
            pref_of(&mut conn, None, None, "prov-a")
                .await
                .unwrap()
                .user_preference,
            UserPreference::Preferred
        );
    }

    #[tokio::test]
    async fn a_failed_preferred_write_leaves_the_demotion_undone() {
        let mut conn = setup_conn().await;
        write(&mut conn, None, None, "prov-a", UserPreference::Preferred).await;
        sqlx::query(
            "CREATE TEMP TRIGGER fail_b BEFORE INSERT ON user_provider_preference
             WHEN NEW.provider_id = 'prov-b'
             BEGIN SELECT RAISE(ABORT, 'simulated'); END",
        )
        .execute(&mut conn)
        .await
        .unwrap();
        let failed = upsert_preference(
            &mut conn,
            NewUserProviderPreference {
                user_id: "u1",
                persona_id: None,
                focus_id: None,
                provider_id: "prov-b",
                login_available: true,
                user_preference: UserPreference::Preferred,
                local_model_version: None,
                subscription_status: None,
                plan_key: None,
                model_id: None,
            },
        )
        .await;
        assert!(failed.is_err());
        assert_eq!(
            pref_of(&mut conn, None, None, "prov-a")
                .await
                .unwrap()
                .user_preference,
            UserPreference::Preferred,
            "the demotion is rolled back with the failed write"
        );
        // The connection is outside any transaction afterwards.
        sqlx::query("BEGIN").execute(&mut conn).await.unwrap();
        sqlx::query("ROLLBACK").execute(&mut conn).await.unwrap();
    }

    // -- items.id=756 C2: copies made by a model selection ---------------------

    async fn copied_from(
        conn: &mut SqliteConnection,
        persona: Option<&str>,
        focus: Option<&str>,
        provider: &str,
    ) -> Option<String> {
        let id = pref_of(conn, persona, focus, provider).await.unwrap().id;
        sqlx::query_scalar("SELECT copied_from_scope FROM user_provider_preference WHERE id = ?")
            .bind(id)
            .fetch_one(&mut *conn)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_copy_is_marked_and_a_later_account_choice_demotes_it() {
        let mut conn = setup_conn().await;
        write(&mut conn, None, None, "prov-a", UserPreference::Preferred).await;
        let persona = SelectionScope::Persona {
            persona_id: "p1".into(),
        };
        let focus = SelectionScope::Focus {
            focus_id: "f1".into(),
        };
        set_model_selection(&mut conn, "u1", &persona, None, "prov-a", Some("m-p"))
            .await
            .unwrap();
        set_model_selection(&mut conn, "u1", &focus, Some("p1"), "prov-a", Some("m-f"))
            .await
            .unwrap();
        assert_eq!(
            copied_from(&mut conn, Some("p1"), None, "prov-a")
                .await
                .as_deref(),
            Some("account")
        );
        assert_eq!(
            copied_from(&mut conn, None, Some("f1"), "prov-a")
                .await
                .as_deref(),
            Some("persona")
        );
        for (p, f) in [(Some("p1"), None), (None, Some("f1"))] {
            assert_eq!(
                pref_of(&mut conn, p, f, "prov-a")
                    .await
                    .unwrap()
                    .user_preference,
                UserPreference::Preferred
            );
        }

        // The account choice moves to prov-b: the copies of prov-a are demoted,
        // their models kept, and prov-b is the one Preferred everywhere.
        write(&mut conn, None, None, "prov-b", UserPreference::Preferred).await;
        let candidates = vec!["prov-a".to_owned(), "prov-b".to_owned()];
        for (p, f, model) in [(Some("p1"), None, "m-p"), (None, Some("f1"), "m-f")] {
            let row = pref_of(&mut conn, p, f, "prov-a").await.unwrap();
            assert_eq!(row.user_preference, UserPreference::Allowed, "{p:?} {f:?}");
            assert_eq!(row.model_id.as_deref(), Some(model));
            assert_eq!(
                find_preferred_provider(&mut conn, "u1", Some("p1"), f, &candidates)
                    .await
                    .unwrap(),
                Some("prov-b".to_owned())
            );
        }
    }

    #[tokio::test]
    async fn a_row_the_user_chose_is_never_demoted_by_an_account_choice() {
        let mut conn = setup_conn().await;
        write(&mut conn, None, None, "prov-a", UserPreference::Preferred).await;
        let persona = SelectionScope::Persona {
            persona_id: "p1".into(),
        };
        set_model_selection(&mut conn, "u1", &persona, None, "prov-a", Some("m"))
            .await
            .unwrap();
        // An explicit write at that scope makes it the user's choice.
        write(
            &mut conn,
            Some("p1"),
            None,
            "prov-a",
            UserPreference::Preferred,
        )
        .await;
        assert_eq!(
            copied_from(&mut conn, Some("p1"), None, "prov-a").await,
            None
        );
        write(&mut conn, None, None, "prov-b", UserPreference::Preferred).await;
        assert_eq!(
            pref_of(&mut conn, Some("p1"), None, "prov-a")
                .await
                .unwrap()
                .user_preference,
            UserPreference::Preferred
        );
        // A Persona-scope Preferred demotes no copy anywhere.
        write(
            &mut conn,
            Some("p2"),
            None,
            "prov-c",
            UserPreference::Preferred,
        )
        .await;
        assert_eq!(
            pref_of(&mut conn, None, None, "prov-b")
                .await
                .unwrap()
                .user_preference,
            UserPreference::Preferred
        );
    }

    #[tokio::test]
    async fn a_copy_is_preferred_only_when_no_other_provider_is_preferred_there() {
        let mut conn = setup_conn().await;
        write(&mut conn, None, None, "prov-a", UserPreference::Preferred).await;
        // The user's own choice at p1 is prov-b.
        write(
            &mut conn,
            Some("p1"),
            None,
            "prov-b",
            UserPreference::Preferred,
        )
        .await;
        let persona = SelectionScope::Persona {
            persona_id: "p1".into(),
        };
        set_model_selection(&mut conn, "u1", &persona, None, "prov-a", Some("m"))
            .await
            .unwrap();
        assert_eq!(
            pref_of(&mut conn, Some("p1"), None, "prov-a")
                .await
                .unwrap()
                .user_preference,
            UserPreference::Allowed,
            "storing a model never makes two Preferred at a scope"
        );
        let candidates = vec!["prov-a".to_owned(), "prov-b".to_owned()];
        assert_eq!(
            find_preferred_provider(&mut conn, "u1", Some("p1"), None, &candidates)
                .await
                .unwrap(),
            Some("prov-b".to_owned())
        );
    }

    #[tokio::test]
    async fn a_failed_copy_writes_neither_the_row_nor_its_mark() {
        let mut conn = setup_conn().await;
        write(&mut conn, None, None, "prov-a", UserPreference::Preferred).await;
        sqlx::query(
            "CREATE TEMP TRIGGER fail_mark BEFORE UPDATE OF copied_from_scope ON user_provider_preference
             WHEN NEW.copied_from_scope IS NOT NULL
             BEGIN SELECT RAISE(ABORT, 'simulated'); END",
        )
        .execute(&mut conn)
        .await
        .unwrap();
        let persona = SelectionScope::Persona {
            persona_id: "p1".into(),
        };
        assert!(
            set_model_selection(&mut conn, "u1", &persona, None, "prov-a", Some("m"))
                .await
                .is_err()
        );
        assert!(pref_of(&mut conn, Some("p1"), None, "prov-a")
            .await
            .is_none());
    }
}
