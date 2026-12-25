// src-tauri/src/auth/epoch_guard.rs
//
// Key-epoch check on store open (items.id=629, decisions.id=893, AUTH
// Section 4.0 "Crash safety and sessions"). The key epoch is a counter in
// shared.db (user_key_wrappers.key_epoch) that increases at every rotation
// (items.id=630). Another OS session of the same account may rotate while
// this process still holds the old data key, so every store open compares
// the epoch THIS session unlocked under against the stored one, and a
// mismatch is refused (and, via auth::idle_timeout, locks the session).
//
// WHERE THE RESIDENT EPOCH LIVES: the stores take a bare `(user_id,
// key_hex)` and never see the KeyRegistry, so the epoch this process holds
// is mirrored here as a process-global (user_id, epoch), set by
// commands::auth::finish_login -- the only production path that installs a
// key -- and cleared by KeyRegistry::clear(). With nothing registered (no
// real login in this process, as in unit tests that install a key through a
// test helper) the guard has nothing to compare and passes. A source-scan
// test (tests below) asserts every opener that applies a SQLCipher key
// either calls this guard or is on an explicit exempt list.
//
// COST: one query per store open, on an idle connection of the process's
// shared.db pool (registered by main.rs). Without a registered pool, or with
// none idle, it is a short read-only connection instead, so the check never
// waits on the pool: a caller may hold one of its connections. shared.db is
// never created here: an unreadable shared.db while a key is registered fails
// closed.

use std::path::PathBuf;
use std::sync::{Mutex, RwLock};

use sqlx::sqlite::SqliteConnectOptions;
use sqlx::ConnectOptions;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum KeyEpochError {
    /// The stored epoch differs from the one this session unlocked under:
    /// the account's key was rotated elsewhere.
    #[error("this account's key was changed in another session, unlock again")]
    Changed { held: u64, current: Option<u64> },
    #[error("could not check the account key epoch: {0}")]
    Unreadable(String),
    /// The account's data key is being rotated by this process
    /// (auth::key_rotation). Stores refuse to open until it finishes.
    #[error("the account's data key is being changed, try again in a moment")]
    Rotating,
}

static RESIDENT: Mutex<Option<(String, u64)>> = Mutex::new(None);

/// The user whose data key this process is rotating right now, if any
/// (items.id=630). While set, every store open for that user is refused and
/// the periodic sweeps stand down, so nothing touches a file the rotation is
/// re-keying and no scheduled work runs mid-rotation (decisions.id=847).
static ROTATING: Mutex<Option<String>> = Mutex::new(None);

fn rotating_lock() -> std::sync::MutexGuard<'static, Option<String>> {
    ROTATING.lock().unwrap_or_else(|p| p.into_inner())
}

/// Held for the duration of a rotation. Dropping it (including on a panic or
/// an early return) clears the flag.
#[must_use = "the rotating flag is cleared when this guard is dropped"]
#[derive(Debug)]
pub struct RotationGuard {
    user_id: String,
}

impl Drop for RotationGuard {
    fn drop(&mut self) {
        let mut flag = rotating_lock();
        if flag.as_deref() == Some(self.user_id.as_str()) {
            *flag = None;
        }
    }
}

/// Mark `user_id` as being rotated. Only one rotation runs per process: a
/// second call while one is active returns `Rotating`.
pub fn begin_rotation(user_id: &str) -> Result<RotationGuard, KeyEpochError> {
    let mut flag = rotating_lock();
    if flag.is_some() {
        return Err(KeyEpochError::Rotating);
    }
    *flag = Some(user_id.to_owned());
    Ok(RotationGuard {
        user_id: user_id.to_owned(),
    })
}

/// Whether this process is rotating any account's key right now. The
/// periodic sweeps check this and skip the tick.
pub fn is_rotating() -> bool {
    rotating_lock().is_some()
}

/// Whether this process is rotating THIS user's key right now.
pub fn is_rotating_for(user_id: &str) -> bool {
    rotating_lock().as_deref() == Some(user_id)
}

fn lock() -> std::sync::MutexGuard<'static, Option<(String, u64)>> {
    RESIDENT.lock().unwrap_or_else(|p| p.into_inner())
}

/// Record the (user, epoch) this process just unlocked under.
pub fn set_resident(user_id: &str, key_epoch: u64) {
    *lock() = Some((user_id.to_owned(), key_epoch));
}

/// Forget the registered epoch, but only if it belongs to `user_id` (so one
/// registry's clear can never wipe another account's registration).
pub fn clear_resident_for(user_id: &str) {
    let mut guard = lock();
    if guard.as_ref().is_some_and(|(u, _)| u == user_id) {
        *guard = None;
    }
}

/// The epoch registered for `user_id`, if this process unlocked it.
pub fn resident_epoch(user_id: &str) -> Option<u64> {
    lock()
        .as_ref()
        .filter(|(u, _)| u == user_id)
        .map(|(_, e)| *e)
}

/// The epoch a store opened by this process must derive and check under: the
/// resident epoch while a session is unlocked, else the epoch a live writer
/// lease started under (items.id=781). Work that outlives its session (a chat
/// reply or a Focus run after a sign-out or an idle lock) keeps its own data
/// key and, through its lease, its own epoch, so it saves under the key it
/// started with instead of failing. None when neither exists.
pub fn effective_epoch(user_id: &str) -> Option<u64> {
    resident_epoch(user_id).or_else(|| crate::auth::writer_gate::pinned_epoch(user_id))
}

fn compare(held: u64, current: Option<u64>) -> Result<(), KeyEpochError> {
    if current == Some(held) {
        Ok(())
    } else {
        Err(KeyEpochError::Changed { held, current })
    }
}

/// Check against shared.db via a pool the caller already has.
pub async fn ensure_current_with_pool(
    pool: &sqlx::SqlitePool,
    user_id: &str,
) -> Result<(), KeyEpochError> {
    if is_rotating_for(user_id) {
        return Err(KeyEpochError::Rotating);
    }
    let Some(held) = effective_epoch(user_id) else {
        return Ok(());
    };
    let current = crate::auth::user_store::get_key_epoch(pool, user_id)
        .await
        .map_err(|e| KeyEpochError::Unreadable(e.to_string()))?;
    compare(held, current)
}

/// The process's shared.db pool and the path it was registered for.
static SHARED_POOL: RwLock<Option<(PathBuf, sqlx::SqlitePool)>> = RwLock::new(None);

/// main.rs registers its shared.db pool here, once, so ensure_current does not
/// open a connection per store open.
pub fn register_shared_pool(pool: &sqlx::SqlitePool) {
    register_pool_at(crate::providers::utils::db_path_shared(), pool.clone());
}

fn register_pool_at(path: PathBuf, pool: sqlx::SqlitePool) {
    *SHARED_POOL.write().unwrap_or_else(|p| p.into_inner()) = Some((path, pool));
}

/// A connection of the registered pool, when that pool is the one for the
/// current data root and has a connection free now. Never waits: an idle one
/// may already be promised to a queued caller (items.id=1028).
fn free_shared_connection() -> Option<sqlx::pool::PoolConnection<sqlx::Sqlite>> {
    let registered = SHARED_POOL.read().unwrap_or_else(|p| p.into_inner());
    let (path, pool) = registered.as_ref()?;
    if *path != crate::providers::utils::db_path_shared() {
        return None;
    }
    pool.try_acquire()
}

/// Check against shared.db. Call first in every store opener that takes a
/// `user_id`.
pub async fn ensure_current(user_id: &str) -> Result<(), KeyEpochError> {
    if is_rotating_for(user_id) {
        return Err(KeyEpochError::Rotating);
    }
    let Some(held) = effective_epoch(user_id) else {
        return Ok(());
    };
    if let Some(mut pooled) = free_shared_connection() {
        let current = crate::auth::user_store::get_key_epoch_conn(&mut pooled, user_id)
            .await
            .map_err(|e| KeyEpochError::Unreadable(e.to_string()))?;
        return compare(held, current);
    }
    let mut conn = SqliteConnectOptions::new()
        .filename(crate::providers::utils::db_path_shared())
        .create_if_missing(false)
        .read_only(true)
        .connect()
        .await
        .map_err(|e| KeyEpochError::Unreadable(e.to_string()))?;
    let row: Option<(i64,)> =
        sqlx::query_as("SELECT key_epoch FROM user_key_wrappers WHERE user_id = ?")
            .bind(user_id)
            .fetch_optional(&mut conn)
            .await
            .map_err(|e| KeyEpochError::Unreadable(e.to_string()))?;
    let current = row.and_then(|(e,)| u64::try_from(e).ok());
    compare(held, current)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registration_is_per_user_and_clears_only_for_that_user() {
        // items.id=796: the resident slot is one process-wide value that the
        // ENV_MUTEX tests (login, key rotation, messages) also write.
        let _serial = crate::test_support::ENV_MUTEX.blocking_lock();
        set_resident("guard-user-a", 3);
        assert_eq!(resident_epoch("guard-user-a"), Some(3));
        assert_eq!(resident_epoch("guard-user-b"), None);
        clear_resident_for("guard-user-b");
        assert_eq!(resident_epoch("guard-user-a"), Some(3));
        clear_resident_for("guard-user-a");
        assert_eq!(resident_epoch("guard-user-a"), None);
    }

    async fn pool_with_epoch(user: &str, epoch: i64) -> sqlx::SqlitePool {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(":memory:"))
            .await
            .unwrap();
        sqlx::query(
            "CREATE TABLE user_key_wrappers (user_id TEXT PRIMARY KEY, key_epoch INTEGER NOT NULL)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO user_key_wrappers (user_id, key_epoch) VALUES (?, ?)")
            .bind(user)
            .bind(epoch)
            .execute(&pool)
            .await
            .unwrap();
        pool
    }

    // items.id=781: once the session has ended, work still running under a
    // writer lease is checked against shared.db with the epoch it started under.
    #[tokio::test]
    async fn a_pinned_epoch_is_checked_after_the_session_clears() {
        use crate::auth::writer_gate::{acquire, Kind};

        // items.id=796: the resident slot is one process-wide value that the
        // ENV_MUTEX tests (login, key rotation, messages) also write.
        let _serial = crate::test_support::ENV_MUTEX.lock().await;
        let user = "guard-pinned-ok";
        set_resident(user, 3);
        let lease = acquire(user, Kind::Reply).unwrap();
        clear_resident_for(user);
        assert_eq!(effective_epoch(user), Some(3));

        let same = pool_with_epoch(user, 3).await;
        assert!(ensure_current_with_pool(&same, user).await.is_ok());

        // Another session rotated the key meanwhile: refused, not written over.
        let rotated = pool_with_epoch(user, 4).await;
        assert!(matches!(
            ensure_current_with_pool(&rotated, user).await,
            Err(KeyEpochError::Changed {
                held: 3,
                current: Some(4)
            })
        ));

        drop(lease);
        assert_eq!(effective_epoch(user), None);
        assert!(ensure_current_with_pool(&rotated, user).await.is_ok());
    }

    // These two touch the process-global rotating flag, which the rotation
    // engine's tests also use: serialize them on the shared test mutex.
    #[tokio::test]
    async fn the_rotating_flag_is_per_process_exclusive_and_clears_on_drop() {
        let _serial = crate::test_support::ENV_MUTEX.lock().await;
        let guard = begin_rotation("rot-flag-a").unwrap();
        assert!(is_rotating() && is_rotating_for("rot-flag-a"));
        assert!(!is_rotating_for("rot-flag-b"));
        assert!(matches!(
            begin_rotation("rot-flag-b"),
            Err(KeyEpochError::Rotating)
        ));
        drop(guard);
        assert!(!is_rotating());
        // Free again.
        drop(begin_rotation("rot-flag-b").unwrap());
        assert!(!is_rotating());
    }

    #[tokio::test]
    async fn a_rotating_user_is_refused_before_anything_is_read() {
        let _serial = crate::test_support::ENV_MUTEX.lock().await;
        // No shared.db exists for these paths: the answer must not need one.
        let _guard = begin_rotation("rot-flag-refused").unwrap();
        assert!(matches!(
            ensure_current("rot-flag-refused").await,
            Err(KeyEpochError::Rotating)
        ));
        // Other users are unaffected.
        assert!(ensure_current("rot-flag-other").await.is_ok());
    }

    /// Efficiency 1 Fix A. The pool and the file on disk hold different epochs,
    /// so the answer shows which one was read.
    #[tokio::test]
    async fn ensure_current_reads_the_registered_pool_and_falls_back_to_the_file() {
        use sqlx::Connection;
        let _serial = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tmp = tempfile::tempdir().unwrap();
        std::env::set_var("QR_DATA_ROOT", tmp.path());
        let user = "guard-pool-user";
        let shared = crate::providers::utils::db_path_shared();
        std::fs::create_dir_all(shared.parent().unwrap()).unwrap();
        let mut file = SqliteConnectOptions::new()
            .filename(&shared)
            .create_if_missing(true)
            .connect()
            .await
            .unwrap();
        for sql in [
            "CREATE TABLE user_key_wrappers (user_id TEXT PRIMARY KEY, key_epoch INTEGER NOT NULL)",
            "INSERT INTO user_key_wrappers (user_id, key_epoch) VALUES ('guard-pool-user', 3)",
        ] {
            sqlx::query(sql).execute(&mut file).await.unwrap();
        }
        file.close().await.unwrap();
        set_resident(user, 3);

        // The pool says the key was rotated: the stale epoch is refused.
        let pool = pool_with_epoch(user, 4).await;
        register_pool_at(shared.clone(), pool.clone());
        // A returned connection reaches the pool through a spawned task.
        while pool.num_idle() == 0 {
            tokio::task::yield_now().await;
        }
        let through_pool = ensure_current(user).await;
        // No idle connection: the file answers, without waiting for one.
        let held = pool.acquire().await.unwrap();
        let busy = ensure_current(user).await;
        drop(held);
        while pool.num_idle() == 0 {
            tokio::task::yield_now().await;
        }
        // Another data root's pool is not this one's: the file answers.
        register_pool_at(tmp.path().join("elsewhere.db"), pool.clone());
        let other_root = ensure_current(user).await;

        *SHARED_POOL.write().unwrap() = None;
        let unregistered = ensure_current(user).await;
        clear_resident_for(user);
        match saved_root {
            Some(v) => std::env::set_var("QR_DATA_ROOT", v),
            None => std::env::remove_var("QR_DATA_ROOT"),
        }

        assert!(
            matches!(
                through_pool,
                Err(KeyEpochError::Changed {
                    held: 3,
                    current: Some(4)
                })
            ),
            "{through_pool:?}"
        );
        assert!(busy.is_ok(), "{busy:?}");
        assert!(other_root.is_ok(), "{other_root:?}");
        assert!(unregistered.is_ok(), "{unregistered:?}");
    }

    // items.id=1028 E2: an idle connection that is already promised to a waiter
    // is not one to wait behind.
    #[tokio::test]
    async fn a_connection_promised_to_someone_else_is_not_waited_for() {
        let _serial = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tmp = tempfile::tempdir().unwrap();
        std::env::set_var("QR_DATA_ROOT", tmp.path());
        let user = "guard-promised-user";
        let shared = crate::providers::utils::db_path_shared();
        std::fs::create_dir_all(shared.parent().unwrap()).unwrap();
        let mut file = SqliteConnectOptions::new()
            .filename(&shared)
            .create_if_missing(true)
            .connect()
            .await
            .unwrap();
        for sql in [
            "CREATE TABLE user_key_wrappers (user_id TEXT PRIMARY KEY, key_epoch INTEGER NOT NULL)",
            "INSERT INTO user_key_wrappers (user_id, key_epoch) VALUES ('guard-promised-user', 3)",
        ] {
            sqlx::query(sql).execute(&mut file).await.unwrap();
        }
        sqlx::Connection::close(file).await.unwrap();
        set_resident(user, 3);
        let pool = pool_with_epoch(user, 3).await;
        register_pool_at(shared, pool.clone());

        // Queue a waiter, then give the one connection back. The connection
        // goes idle, and it is the waiter's: it is never polled again here.
        let held = pool.acquire().await.unwrap();
        let mut waiter = Box::pin(pool.acquire());
        assert!(futures_util::poll!(waiter.as_mut()).is_pending());
        drop(held);
        while pool.num_idle() == 0 {
            tokio::task::yield_now().await;
        }

        let answered =
            tokio::time::timeout(std::time::Duration::from_secs(5), ensure_current(user)).await;
        drop(waiter);
        *SHARED_POOL.write().unwrap() = None;
        clear_resident_for(user);
        match saved_root {
            Some(v) => std::env::set_var("QR_DATA_ROOT", v),
            None => std::env::remove_var("QR_DATA_ROOT"),
        }
        assert!(matches!(answered, Ok(Ok(()))), "{answered:?}");
    }

    #[test]
    fn compare_passes_only_on_an_exact_match() {
        assert!(compare(2, Some(2)).is_ok());
        assert!(matches!(
            compare(2, Some(3)),
            Err(KeyEpochError::Changed {
                held: 2,
                current: Some(3)
            })
        ));
        assert!(matches!(
            compare(2, None),
            Err(KeyEpochError::Changed {
                held: 2,
                current: None
            })
        ));
    }

    /// Every source file that applies an account-scoped SQLCipher key must
    /// either call the guard or be on this list with its reason. Coarse
    /// (file-level) on purpose: its job is to catch a NEW opener file added
    /// without the guard.
    const EXEMPT: &[(&str, &str)] = &[
        (
            "providers/utils.rs",
            "defines connect_options_encrypted, opens nothing",
        ),
        (
            "auth/keys_salvage.rs",
            "items.id=1083: replaces a damaged keys file; sign-in gives it the live wrapper's key, \
             and the rotation engine both of its own",
        ),
        (
            "auth/keys_salvage_tests.rs",
            "items.id=1083 tests: temporary files under fixed keys, no account",
        ),
        (
            "commands/auth_damaged_file_tests.rs",
            "items.id=1083 tests: reads the files sign-in left, after the fact",
        ),
        (
            "group_sync/engine_657_tests.rs",
            "items.id=657 test: reads a sync file's stored journal mode with the group key, no account",
        ),
        (
            "persistence/path_segment_tests.rs",
            "items.id=636 test: shows the opener never creates an unsafe path, with a test key and no account",
        ),
        (
            "persistence/migrations.rs",
            "create/migrate helpers, run at account creation and unlock",
        ),
        (
            "persistence/group_store.rs",
            "group.db is keyed by the group key (items.id=658)",
        ),
        (
            "group_sync/engine.rs",
            "group.db is keyed by the group key (items.id=658)",
        ),
        (
            "conductor/executor.rs",
            "key applied only inside #[cfg(test)] code",
        ),
        (
            "commands/auth.rs",
            "key applied only inside #[cfg(test)] code",
        ),
        (
            "persistence/sqlcipher_guard.rs",
            "the key choke point itself, opens no account database",
        ),
        ("persistence/sqlcipher_guard_tests.rs", "tests only"),
        (
            "auth/key_rotation_io.rs",
            "rotation primitives: the engine owns the account and checks the epoch itself",
        ),
    ];

    fn rs_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                rs_files(&path, out);
            } else if path.extension().is_some_and(|e| e == "rs") {
                out.push(path);
            }
        }
    }

    #[test]
    fn every_account_keyed_opener_file_calls_the_epoch_guard() {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        rs_files(&src, &mut files);
        let mut missing = Vec::new();
        for path in files {
            let rel = path
                .strip_prefix(&src)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            let text = std::fs::read_to_string(&path).unwrap();
            // Every way to key a connection goes through one of these
            // (persistence/sqlcipher_guard.rs; its scan test pins that).
            let applies_key = [
                "connect_options_encrypted(",
                "sqlcipher_guard::keyed(",
                "sqlcipher_guard::key_statements",
            ]
            .iter()
            .any(|needle| text.contains(needle));
            if !applies_key || EXEMPT.iter().any(|(f, _)| *f == rel) {
                continue;
            }
            if !text.contains("epoch_guard::ensure_current(") {
                missing.push(rel);
            }
        }
        assert!(
            missing.is_empty(),
            "these files apply a SQLCipher key but never call epoch_guard::ensure_current \
             (add the guard to the opener, or list the file in EXEMPT with a reason): {missing:?}"
        );
    }

    #[tokio::test]
    async fn nothing_registered_means_nothing_to_compare() {
        // No shared.db exists for this path either: the guard must return
        // before touching it.
        assert!(ensure_current("guard-never-registered").await.is_ok());
    }

    /// items.id=1028 (E1): a connection given back inside a transaction would
    /// answer every later epoch read from that transaction's snapshot.
    #[tokio::test]
    async fn a_connection_given_back_in_a_transaction_answers_no_stale_epoch() {
        let _serial = crate::test_support::ENV_MUTEX.lock().await;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("shared.db");
        let options = crate::providers::utils::connect_options_unencrypted(&path);
        let pool = crate::providers::utils::shared_pool_options()
            .max_connections(1)
            .connect_with(options.clone())
            .await
            .unwrap();
        for sql in [
            "CREATE TABLE user_key_wrappers (user_id TEXT PRIMARY KEY, key_epoch INTEGER)",
            "INSERT INTO user_key_wrappers VALUES ('e1-user', 3)",
        ] {
            sqlx::query(sql).execute(&pool).await.unwrap();
        }
        {
            let mut conn = pool.acquire().await.unwrap();
            sqlx::query("BEGIN").execute(&mut *conn).await.unwrap();
            sqlx::query("SELECT key_epoch FROM user_key_wrappers")
                .fetch_all(&mut *conn)
                .await
                .unwrap();
        }
        let mut other = options.connect().await.unwrap();
        sqlx::query("UPDATE user_key_wrappers SET key_epoch = 4")
            .execute(&mut other)
            .await
            .unwrap();

        set_resident("e1-user", 3);
        let checked = ensure_current_with_pool(&pool, "e1-user").await;
        clear_resident_for("e1-user");
        assert!(
            matches!(checked, Err(KeyEpochError::Changed { .. })),
            "{checked:?}"
        );
    }
}
