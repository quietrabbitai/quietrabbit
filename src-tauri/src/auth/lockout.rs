//! The account lockout (items.id=632; decisions.id=856, 975).
//!
//! POLICY: 5 counted failures for one key within 15 minutes lock it for 5
//! minutes. Each further lock needs 5 NEW failures and doubles the duration, to
//! a 1-hour cap. A successful sign-in, or a successful restore or cancel by
//! recovery phrase, resets the count and the level. Only password-kind failures
//! count (the export check's rows included, a match too). No admin override.
//!
//! A KEY is the account's display name, or, for a typed name with no account, a
//! value derived from it (see `LockKey::unknown`), so nothing typed into the
//! name field is stored as typed. Both are counted and locked alike, so a
//! "locked" answer says nothing about whether the account exists.
//!
//! COUNTING AND DETECTION ARE SEPARATE: callers decide that a credential was
//! wrong; this module only counts what it is told.
//!
//! WRITTEN FIRST (items.id=1028): `begin_attempt` puts the attempt on file
//! before the password is checked, so an attempt that cannot be written is not
//! made. A right password takes its row back (`Attempt::discard`); a wrong one
//! is counted (`Attempt::count`). A lock that could not be written then is
//! applied by the next `begin_attempt`, from the rows on file.
//!
//! ONE ATTEMPT AT A TIME: a caller holds `attempt_gate` across the lock check,
//! the derivation and the record, so parallel attempts cannot all pass the
//! check before the first failure is written. Per process.
//!
//! CLOCK: times are wall clock. A clock moved back never stretches a lock beyond
//! its own duration and never hides new failures. A clock moved forward ends a
//! lock early.

use chrono::{DateTime, Duration, SecondsFormat, Utc};
use sqlx::SqliteConnection;
use thiserror::Error;
use tokio::sync::{Mutex, MutexGuard};

use crate::auth::kdf;

/// Counted failures within the window that make a lock.
const THRESHOLD: i64 = 5;
const WINDOW_MINUTES: i64 = 15;
const FIRST_LOCK_MINUTES: i64 = 5;
const MAX_LOCK_MINUTES: i64 = 60;
/// Failure rows, and lockout rows with no failures left, are pruned after this.
const RETENTION_DAYS: i64 = 30;

/// Prefix of the key of a name with no account.
const UNKNOWN_PREFIX: &str = "u:";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureKind {
    /// Counts toward a lock.
    Password,
    /// A wrong recovery phrase: kept as history, never counted.
    Phrase,
}

impl FailureKind {
    fn as_str(self) -> &'static str {
        match self {
            FailureKind::Password => "password",
            FailureKind::Phrase => "phrase",
        }
    }
}

/// What failures and locks are filed under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockKey(String);

impl LockKey {
    /// An existing account: its display name, which `users` already holds.
    pub fn account(display_name: &str) -> LockKey {
        LockKey(display_name.to_owned())
    }

    /// A name with no account, from `Argon2id(name, name_salt)`. The caller
    /// derives, so the derivation is the one its path already pays for.
    pub fn unknown(derived: &[u8; kdf::MASTER_KEY_LEN]) -> LockKey {
        let hex: String = derived.iter().map(|b| format!("{b:02x}")).collect();
        LockKey(format!("{UNKNOWN_PREFIX}{hex}"))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// This install's salt for unknown names, created at random on first use.
pub async fn name_salt(pool: &sqlx::SqlitePool) -> Result<Vec<u8>, String> {
    let fresh = kdf::generate_salt().map_err(|e| e.to_string())?;
    sqlx::query("INSERT OR IGNORE INTO auth_name_salt (id, salt) VALUES (1, ?)")
        .bind(fresh.to_vec())
        .execute(pool)
        .await
        .map_err(|e| e.to_string())?;
    sqlx::query_scalar("SELECT salt FROM auth_name_salt WHERE id = 1")
        .fetch_one(pool)
        .await
        .map_err(|e| e.to_string())
}

static ATTEMPT_GATE: Mutex<()> = Mutex::const_new(());

/// Held while one password attempt is checked, derived and recorded. Released
/// on drop, so on every exit, a panic and a dropped future included.
pub struct AttemptGuard {
    _guard: MutexGuard<'static, ()>,
}

pub async fn attempt_gate() -> AttemptGuard {
    AttemptGuard {
        _guard: ATTEMPT_GATE.lock().await,
    }
}

/// Seconds left on `key`'s lock, rounded up, or None if it may be tried.
pub async fn remaining_secs(pool: &sqlx::SqlitePool, key: &LockKey) -> Result<Option<u32>, String> {
    remaining_secs_at(pool, key, Utc::now()).await
}

/// Record one failure and, for a counted kind, lock the key if it reached the
/// threshold. Insert, count and lock are one transaction.
pub async fn record_failure(
    pool: &sqlx::SqlitePool,
    key: &LockKey,
    kind: FailureKind,
) -> Result<(), String> {
    record_failure_at(pool, key, kind, Utc::now())
        .await
        .map_err(|e| e.to_string())
}

/// A password attempt on file, not yet known to be right or wrong. Dropping it
/// leaves it counted.
#[must_use]
pub struct Attempt {
    id: String,
    key: LockKey,
}

/// Why no password check may follow.
#[derive(Debug, Error)]
pub enum BeginError {
    #[error("locked for {0} more seconds")]
    Locked(u32),
    #[error("the attempt couldn't be written: {0}")]
    NotWritten(String),
    /// items.id=1047 R29-4: shared.db was busy (another connection held its
    /// write lock past the busy timeout, or the pool had no free connection).
    /// Nothing is wrong with the disk; trying again later can work.
    #[error("the attempt couldn't be written, the database was busy: {0}")]
    Busy(String),
}

/// Whether a database error means shared.db was busy rather than unwritable.
pub(crate) fn is_busy(e: &sqlx::Error) -> bool {
    match e {
        sqlx::Error::PoolTimedOut => true,
        sqlx::Error::Database(db) => db
            .code()
            .and_then(|code| code.parse::<i32>().ok())
            .is_some_and(sqlite_code_is_busy),
        _ => false,
    }
}

/// SQLite's busy and locked result codes, primary or extended.
/// SQLITE_BUSY is 5 and SQLITE_LOCKED 6; extended codes keep the primary code
/// in their low byte (SQLITE_BUSY_SNAPSHOT is 517, SQLITE_LOCKED_SHAREDCACHE 262).
pub(crate) fn sqlite_code_is_busy(code: i32) -> bool {
    matches!(code & 0xff, 5 | 6)
}

/// Put an attempt on `key` on file, before its password is checked. The caller
/// has checked `remaining_secs` and holds `attempt_gate`.
pub async fn begin_attempt(pool: &sqlx::SqlitePool, key: &LockKey) -> Result<Attempt, BeginError> {
    begin_attempt_at(pool, key, Utc::now()).await
}

impl Attempt {
    /// It was a wrong password (or a check that counts either way): lock the key
    /// if that reached the threshold. The row is already counted, so a failure
    /// here is only logged and the next `begin_attempt` applies the lock.
    pub async fn count(self, pool: &sqlx::SqlitePool) {
        if let Err(e) = lock_now_if_due(pool, &self.key, Utc::now()).await {
            log::warn!("lockout: couldn't apply a lock: {e}");
        }
    }

    /// It was not a wrong password: take the row back. A failure leaves one
    /// counted failure behind.
    pub async fn discard(self, pool: &sqlx::SqlitePool) {
        if let Err(e) = sqlx::query("DELETE FROM auth_failures WHERE id = ?")
            .bind(&self.id)
            .execute(pool)
            .await
        {
            log::warn!("lockout: couldn't take back an attempt: {e}");
        }
    }
}

async fn begin_attempt_at(
    pool: &sqlx::SqlitePool,
    key: &LockKey,
    now: DateTime<Utc>,
) -> Result<Attempt, BeginError> {
    let not_written = |e: sqlx::Error| {
        if is_busy(&e) {
            BeginError::Busy(e.to_string())
        } else {
            BeginError::NotWritten(e.to_string())
        }
    };
    let mut tx = pool.begin().await.map_err(not_written)?;
    // Written first, so the transaction holds the write lock before it reads.
    clamp_counted_from(&mut tx, key, now)
        .await
        .map_err(not_written)?;
    if !is_disabled(&mut tx).await.map_err(not_written)? {
        if let Some(level) = lock_if_due(&mut tx, key, now).await.map_err(not_written)? {
            tx.commit().await.map_err(not_written)?;
            let secs = lock_duration(level).num_seconds();
            return Err(BeginError::Locked(u32::try_from(secs).unwrap_or(u32::MAX)));
        }
    }
    let id = write_row(&mut tx, key, FailureKind::Password, now)
        .await
        .map_err(not_written)?;
    prune(&mut tx, now).await.map_err(not_written)?;
    tx.commit().await.map_err(not_written)?;
    Ok(Attempt {
        id,
        key: key.clone(),
    })
}

async fn lock_now_if_due(
    pool: &sqlx::SqlitePool,
    key: &LockKey,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    clamp_counted_from(&mut tx, key, now).await?;
    lock_if_due(&mut tx, key, now).await?;
    tx.commit().await
}

/// Only an explicit 'disabled' turns the lockout off (a development switch).
async fn is_disabled(conn: &mut SqliteConnection) -> Result<bool, sqlx::Error> {
    let flag: Option<String> =
        sqlx::query_scalar("SELECT value FROM instance_config WHERE key = 'auth_lockout_enabled'")
            .fetch_optional(conn)
            .await?;
    Ok(flag.as_deref() == Some("disabled"))
}

async fn write_row(
    conn: &mut SqliteConnection,
    key: &LockKey,
    kind: FailureKind,
    now: DateTime<Utc>,
) -> Result<String, sqlx::Error> {
    let id = uuid::Uuid::new_v4().to_string();
    sqlx::query(
        "INSERT INTO auth_failures (id, display_name, attempted_at, kind) VALUES (?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(key.as_str())
    .bind(stamp(now))
    .bind(kind.as_str())
    .execute(conn)
    .await?;
    Ok(id)
}

/// Clear the lock, the level and the count. Deletes no history.
pub async fn reset(pool: &sqlx::SqlitePool, key: &LockKey) -> Result<(), String> {
    reset_at(pool, key, Utc::now())
        .await
        .map_err(|e| e.to_string())
}

fn stamp(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Micros, false)
}

fn lock_duration(level: i64) -> Duration {
    let doublings = level.saturating_sub(1).clamp(0, 16);
    Duration::minutes((FIRST_LOCK_MINUTES << doublings).min(MAX_LOCK_MINUTES))
}

fn parse(value: &str) -> Result<DateTime<Utc>, String> {
    DateTime::parse_from_rfc3339(value)
        .map(|t| t.with_timezone(&Utc))
        .map_err(|e| format!("unreadable lockout time: {e}"))
}

/// A counting floor in the future (the clock went back) would hide every new
/// failure. Bring it to just before now, so a failure recorded now counts.
async fn clamp_counted_from(
    conn: &mut SqliteConnection,
    key: &LockKey,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE auth_lockouts SET counted_from = ?
         WHERE display_name = ? AND counted_from > ?",
    )
    .bind(stamp(now - Duration::microseconds(1)))
    .bind(key.as_str())
    .bind(stamp(now))
    .execute(conn)
    .await?;
    Ok(())
}

async fn remaining_secs_at(
    pool: &sqlx::SqlitePool,
    key: &LockKey,
    now: DateTime<Utc>,
) -> Result<Option<u32>, String> {
    let mut conn = pool.acquire().await.map_err(|e| e.to_string())?;
    if is_disabled(&mut conn).await.map_err(|e| e.to_string())? {
        return Ok(None);
    }
    clamp_counted_from(&mut conn, key, now)
        .await
        .map_err(|e| e.to_string())?;
    let row: Option<(String, String, i64)> = sqlx::query_as(
        "SELECT locked_at, locked_until, lock_level FROM auth_lockouts WHERE display_name = ?",
    )
    .bind(key.as_str())
    .fetch_optional(&mut *conn)
    .await
    .map_err(|e| e.to_string())?;
    let Some((locked_at, locked_until, level)) = row else {
        return Ok(None);
    };
    let locked_at = parse(&locked_at)?;
    let mut until = parse(&locked_until)?;
    // A reset row ends where it begins: no lock, whatever the clock says.
    if until <= locked_at {
        return Ok(None);
    }
    // The clock is before the moment the lock was made: count the lock's own
    // duration from now, not the size of the jump on top of it.
    if now < locked_at {
        until = now + (until - locked_at).min(lock_duration(level));
        sqlx::query(
            "UPDATE auth_lockouts SET locked_at = ?, locked_until = ? WHERE display_name = ?",
        )
        .bind(stamp(now))
        .bind(stamp(until))
        .bind(key.as_str())
        .execute(&mut *conn)
        .await
        .map_err(|e| e.to_string())?;
    }
    let left_ms = (until - now).num_milliseconds();
    if left_ms <= 0 {
        return Ok(None);
    }
    Ok(Some(
        u32::try_from((left_ms + 999) / 1000).unwrap_or(u32::MAX),
    ))
}

async fn record_failure_at(
    pool: &sqlx::SqlitePool,
    key: &LockKey,
    kind: FailureKind,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    // The first statement writes, so the transaction holds the write lock
    // before it reads anything it will act on.
    clamp_counted_from(&mut tx, key, now).await?;
    write_row(&mut tx, key, kind, now).await?;
    prune(&mut tx, now).await?;
    if kind == FailureKind::Password {
        lock_if_due(&mut tx, key, now).await?;
    }
    tx.commit().await
}

async fn lock_if_due(
    conn: &mut SqliteConnection,
    key: &LockKey,
    now: DateTime<Utc>,
) -> Result<Option<i64>, sqlx::Error> {
    let row: Option<(i64, Option<String>)> =
        sqlx::query_as("SELECT lock_level, counted_from FROM auth_lockouts WHERE display_name = ?")
            .bind(key.as_str())
            .fetch_optional(&mut *conn)
            .await?;
    let (level, counted_from) = row.unwrap_or((0, None));
    // Rows dated after now (written before the clock went back) are ignored.
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM auth_failures
         WHERE display_name = ? AND kind = 'password'
           AND attempted_at >= ? AND attempted_at <= ? AND attempted_at > ?",
    )
    .bind(key.as_str())
    .bind(stamp(now - Duration::minutes(WINDOW_MINUTES)))
    .bind(stamp(now))
    .bind(counted_from.unwrap_or_default())
    .fetch_one(&mut *conn)
    .await?;
    if count < THRESHOLD {
        return Ok(None);
    }
    let level = level.saturating_add(1);
    sqlx::query(
        "INSERT INTO auth_lockouts
             (display_name, locked_until, failure_count, locked_at, lock_level, counted_from)
         VALUES (?1, ?2, ?3, ?4, ?5, ?4)
         ON CONFLICT (display_name) DO UPDATE SET
             locked_until = ?2, failure_count = ?3, locked_at = ?4,
             lock_level = ?5, counted_from = ?4",
    )
    .bind(key.as_str())
    .bind(stamp(now + lock_duration(level)))
    .bind(count)
    .bind(stamp(now))
    .bind(level)
    .execute(&mut *conn)
    .await?;
    Ok(Some(level))
}

/// Drop failures older than the retention, then lockout rows whose lock ended
/// that long ago and that have no failure left. The same for every key. An
/// active lock ends in the future, so it is never dropped.
async fn prune(conn: &mut SqliteConnection, now: DateTime<Utc>) -> Result<(), sqlx::Error> {
    let cutoff = stamp(now - Duration::days(RETENTION_DAYS));
    sqlx::query("DELETE FROM auth_failures WHERE attempted_at < ?")
        .bind(&cutoff)
        .execute(&mut *conn)
        .await?;
    sqlx::query(
        "DELETE FROM auth_lockouts
         WHERE locked_until < ?
           AND NOT EXISTS (SELECT 1 FROM auth_failures f
                           WHERE f.display_name = auth_lockouts.display_name)",
    )
    .bind(&cutoff)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

async fn reset_at(
    pool: &sqlx::SqlitePool,
    key: &LockKey,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO auth_lockouts
             (display_name, locked_until, failure_count, locked_at, lock_level, counted_from)
         VALUES (?1, ?2, 0, ?2, 0, ?2)
         ON CONFLICT (display_name) DO UPDATE SET
             locked_until = ?2, failure_count = 0, locked_at = ?2,
             lock_level = 0, counted_from = ?2",
    )
    .bind(key.as_str())
    .bind(stamp(now))
    .execute(pool)
    .await?;
    Ok(())
}

#[cfg(test)]
#[path = "lockout_tests.rs"]
mod tests;
