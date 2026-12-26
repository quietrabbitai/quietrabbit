// src-tauri/src/providers/utils.rs
//
// Shared database utilities — imported by all persistence stores.
// Full port of providers/utils.py.
//
// DATABASE ACCESS CONTRACTS (matches Python oracle exactly):
//
//   connect_options_unencrypted() — for shared.db only (instance-level, no key)
//     Sets journal_mode. No PRAGMA key.
//
//   connect_options_encrypted()   — for personal.db, outputs.db, integration_keys.db
//     PRAGMA key MUST be first (SQLCipher requirement).
//     journal_mode is set AFTER key via .pragma() call order.
//     Never use connect_options_unencrypted() for encrypted databases.
//
// PRAGMA format (corrected items.id=206, 2026-08-02 -- the prior version of
// this comment asserted the wrong form was correct; see the function doc
// comment below for the full explanation and the proof source):
//   .pragma("key", format!("\"x'{key_hex}'\""))  — outer double quotes required
//   .pragma("journal_mode", "WAL"|"DELETE")       — string value, not SqliteJournalMode enum
//
// Path construction: /users/{user_id}/personas/{persona_id}/
// (D6-224/D6-225: path_id -> focus_id; D6-298: lives -> personas)
//
// Auto-migration: not reproduced here. sqlx migrator handles schema init
// (commit 7b7ad89). Stores call sqlx::migrate!() directly on pool open.

use crate::persistence::sqlcipher_guard::{self, SqlcipherUnavailable};
use std::path::{Path, PathBuf};
use std::sync::RwLock;

use sqlx::sqlite::SqliteConnectOptions;
use sqlx::ConnectOptions;

// ---------------------------------------------------------------------------
// Timestamp
// ---------------------------------------------------------------------------

/// Return the current UTC time as an RFC3339 string.
/// Python oracle: datetime.now(timezone.utc).isoformat()
/// RFC3339-compatible; precision intentionally differs (Rust nanosecond
/// vs Python microsecond). Difference is inconsequential for TEXT storage.
pub fn now() -> String {
    chrono::Utc::now().to_rfc3339()
}

static PROCESS_STARTED_AT: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Note when this process started, in the clock and format of `now()`. main()
/// calls it early, before anything can write a run (items.id=1080).
pub fn record_process_start() {
    let _ = PROCESS_STARTED_AT.set(now());
}

/// None until `record_process_start` ran (a test binary).
pub fn process_started_at() -> Option<&'static str> {
    PROCESS_STARTED_AT.get().map(String::as_str)
}

// ---------------------------------------------------------------------------
// Data root
// ---------------------------------------------------------------------------

/// The data root, set once at startup (items.id=663). A process-wide static
/// rather than an environment variable: `std::env::set_var` after the runtime's
/// threads exist races concurrent environment reads. RwLock rather than
/// OnceLock so a test can set and clear it.
static DATA_ROOT: RwLock<Option<PathBuf>> = RwLock::new(None);

/// Records the data root every `get_data_root()` call resolves to. Called once,
/// by `main.rs` setup, before any persistence or sidecar call; a second call
/// replaces the value.
pub fn set_data_root(root: PathBuf) {
    *DATA_ROOT.write().unwrap_or_else(|e| e.into_inner()) = Some(root);
}

/// Returns the data root set by `set_data_root`.
///
/// The one resolver for the whole crate (`persistence::migrations::get_data_root`
/// delegates here). Under `cfg(test)` only, falls back to the `QR_DATA_ROOT`
/// environment variable, which the tests that take `test_support::ENV_MUTEX`
/// point at a tempdir. Otherwise panics: a missing root is a startup bug, and
/// a relative fallback would write user data under the current directory.
pub fn get_data_root() -> PathBuf {
    if let Some(root) = DATA_ROOT.read().unwrap_or_else(|e| e.into_inner()).clone() {
        return root;
    }
    #[cfg(test)]
    if let Ok(root) = std::env::var("QR_DATA_ROOT") {
        return PathBuf::from(root);
    }
    panic!(
        "data root not set: providers::utils::set_data_root() must run during \
         startup before any persistence call"
    );
}

/// The data root if one is set, `None` otherwise; never panics. Same sources
/// as `get_data_root` (the recorded value, and under `cfg(test)` the
/// `QR_DATA_ROOT` fallback). For callers that also run where no root is ever
/// set (integration tests and examples link the library without `cfg(test)`
/// and without running main.rs's setup), such as the Privacy Filter's model
/// path (items.id=678). Anything that writes user data uses `get_data_root`.
pub fn try_get_data_root() -> Option<PathBuf> {
    if let Some(root) = DATA_ROOT.read().unwrap_or_else(|e| e.into_inner()).clone() {
        return Some(root);
    }
    #[cfg(test)]
    if let Ok(root) = std::env::var("QR_DATA_ROOT") {
        return Some(PathBuf::from(root));
    }
    None
}

/// Test-only: forgets the value `set_data_root` recorded, so the environment
/// fallback applies again.
#[cfg(test)]
pub(crate) fn clear_data_root() {
    *DATA_ROOT.write().unwrap_or_else(|e| e.into_inner()) = None;
}

// ---------------------------------------------------------------------------
// Journal mode
// ---------------------------------------------------------------------------

/// Returns the journal mode pragma value for this environment.
/// QR_NETWORK_STORAGE=true -> "DELETE" (rollback journal, NAS-safe)
/// Otherwise -> "WAL" (default, local storage)
/// Only "true" (case-insensitive) is accepted — matches Python oracle:
///   os.environ.get("QR_NETWORK_STORAGE", "false").lower() == "true"
/// Python oracle: _apply_journal_mode()
pub fn journal_mode_value() -> &'static str {
    let network_storage = std::env::var("QR_NETWORK_STORAGE")
        .map(|v| v.to_lowercase() == "true")
        .unwrap_or(false);
    if network_storage {
        "DELETE"
    } else {
        "WAL"
    }
}

// ---------------------------------------------------------------------------
// Path construction
// ---------------------------------------------------------------------------

/// Path to instance/shared.db — unencrypted, readable before any user login.
/// Python oracle: get_data_root() / "instance" / "shared.db"
pub fn db_path_shared() -> PathBuf {
    get_data_root().join("instance").join("shared.db")
}

/// Path to a user's personal.db (encrypted).
/// Python oracle: get_data_root() / "users" / user_id / "personas" / persona_id / "personal.db"
pub fn db_path_personal(
    user_id: &str,
    persona_id: &str,
) -> Result<PathBuf, crate::persistence::path_segment::UnsafePathSegment> {
    Ok(crate::persistence::path_segment::persona_dir(user_id, persona_id)?.join("personal.db"))
}

/// Path to a user's outputs.db (encrypted).
/// Python oracle: get_data_root() / "users" / user_id / "personas" / persona_id / "outputs.db"
pub fn db_path_outputs(
    user_id: &str,
    persona_id: &str,
) -> Result<PathBuf, crate::persistence::path_segment::UnsafePathSegment> {
    Ok(crate::persistence::path_segment::persona_dir(user_id, persona_id)?.join("outputs.db"))
}

/// Path to a user's integration_keys.db (encrypted).
/// Python oracle: get_data_root() / "users" / user_id / "integration_keys.db"
pub fn db_path_integration_keys(
    user_id: &str,
) -> Result<PathBuf, crate::persistence::path_segment::UnsafePathSegment> {
    Ok(crate::persistence::path_segment::user_dir(user_id)?.join("integration_keys.db"))
}

/// Path to a user's cloud_chat_cookies.db (encrypted). Per-user, not
/// per-persona -- mirrors db_path_integration_keys's shape exactly
/// (items.id=224 resolution, decisions.id=711; see
/// tier3_cookies_001.sql's own header). Function name kept as-is (items.id=
/// 528 Phase 2) -- correlated with migrations.rs's "tier3_cookies" schema
/// prefix, deliberately left unrenamed there (internal-only, zero
/// externally-visible cost); only the on-disk filename this function
/// returns changed, via migrate_tier3_cookies_db's one-time atomic rename.
pub fn db_path_tier3_cookies(
    user_id: &str,
) -> Result<PathBuf, crate::persistence::path_segment::UnsafePathSegment> {
    Ok(crate::persistence::path_segment::user_dir(user_id)?.join("cloud_chat_cookies.db"))
}

// ---------------------------------------------------------------------------
// SqliteConnectOptions builders
// ---------------------------------------------------------------------------

/// SqliteConnectOptions with sqlx's per-statement logging switched off, for
/// every connection that sends a key. sqlx logs each statement it runs at
/// debug level (and slow ones at warn), and `PRAGMA key = "x'...'"` /
/// `PRAGMA rekey` are statements: left on, a debug-level log (RUST_LOG=debug)
/// carries the data key in plaintext (found by items.id=629's no-key-material
/// test). Statement logging is the only thing lost on these connections.
pub fn quiet_connect_options() -> SqliteConnectOptions {
    let options = SqliteConnectOptions::new()
        .log_statements(log::LevelFilter::Off)
        .log_slow_statements(log::LevelFilter::Off, std::time::Duration::from_secs(1));
    // items.id=1083: on macOS a plain fsync does not put the data on the disk
    // itself, so a power cut could damage a database. F_FULLFSYNC does.
    #[cfg(target_os = "macos")]
    let options = options
        .pragma("fullfsync", "ON")
        .pragma("checkpoint_fullfsync", "ON");
    options
}

/// SqliteConnectOptions for UNENCRYPTED databases (shared.db only).
/// No PRAGMA key. Journal mode applied via .pragma().
/// Python oracle: open_db() / open_instance_db()
pub fn connect_options_unencrypted(path: &Path) -> SqliteConnectOptions {
    SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
        .pragma("journal_mode", journal_mode_value())
}

/// The options of the app's one shared.db pool (main.rs builds it, and tests of
/// the pool's behaviour build it the same way).
pub fn shared_pool_options() -> sqlx::sqlite::SqlitePoolOptions {
    sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(5)
        .after_release(|conn, _| Box::pin(async move { is_outside_a_transaction(conn).await }))
}

/// Whether a connection coming back to the pool is in no transaction, as SQLite
/// and as sqlx count it. False closes it (items.id=1028): a connection kept
/// inside a transaction holds shared.db's write lock, never commits what is
/// written through it, and answers reads from an old snapshot. It gets there
/// when SQLite ends a transaction itself (a full disk), after which sqlx's
/// ROLLBACK fails and its count stays one too high.
async fn is_outside_a_transaction(conn: &mut sqlx::SqliteConnection) -> Result<bool, sqlx::Error> {
    use sqlx::{Connection, TransactionManager};
    // A dropped transaction only queues its ROLLBACK. The ping runs after it.
    conn.ping().await?;
    let depth = <sqlx::Sqlite as sqlx::Database>::TransactionManager::get_transaction_depth(conn);
    let mut handle = conn.lock_handle().await?;
    // SAFETY: the handle is locked, so no other call is using the connection.
    let autocommit =
        unsafe { libsqlite3_sys::sqlite3_get_autocommit(handle.as_raw_handle().as_ptr()) };
    Ok(depth == 0 && autocommit != 0)
}

/// Folds shared.db's WAL back into the database and truncates it to zero
/// bytes (efficiency review item 6). main.rs runs it at a clean exit, so rows
/// deleted during the session (sign-in history, cleared wraps) do not stay
/// readable in the WAL file. QR leaves through _exit, so no connection is
/// closed and SQLite would otherwise leave the WAL as it is. secure_delete is
/// already on (the pinned SQLCipher build sets -DSQLITE_SECURE_DELETE), so
/// once the WAL is folded back the deleted content is overwritten in the
/// database file too. Key rotation scrubs the same way at its end
/// (auth::key_rotation::scrub_shared_db).
///
/// False when another connection kept the checkpoint from finishing: SQLite
/// reports that in the pragma's first column, not as an error, and the WAL
/// then still holds what it held.
pub async fn truncate_shared_db_wal(pool: &sqlx::SqlitePool) -> Result<bool, sqlx::Error> {
    let mut conn = pool.acquire().await?;
    let (busy, _, _): (i64, i64, i64) = sqlx::query_as("PRAGMA wal_checkpoint(TRUNCATE)")
        .fetch_one(&mut *conn)
        .await?;
    Ok(busy == 0)
}

/// SqliteConnectOptions for ENCRYPTED databases (personal.db, outputs.db,
/// integration_keys.db).
///
/// SQLCipher contract: PRAGMA key MUST be the first operation after connection
/// open. .pragma() calls are applied in order — key is set before journal_mode.
///
/// PRAGMA format: "x'{key_hex}'" — the x'...' blob-literal form itself
/// wrapped in an outer pair of double quotes. SQLCipher's PRAGMA key
/// blob-literal syntax requires the outer quotes; omitting them produces
/// "syntax error near x'...'" on every SQLite/SQLCipher build tested
/// (items.id=206, 2026-08-02). This doc comment previously asserted the
/// opposite (no outer quotes) -- that was the bug. Proven correct against
/// commands/auth.rs::verify_integration_keys_db, which isolated the exact
/// failure via a standalone diagnostic test.
///
/// key_hex: hex-encoded key string from InMemoryKeyRegistry.
/// Python oracle: open_personal_db() / open_outputs_db() / open_integration_keys_db()
pub fn connect_options_encrypted(
    path: &Path,
    key_hex: &str,
) -> Result<SqliteConnectOptions, SqlcipherUnavailable> {
    // items.id=636: a path with a `..` part, a NUL or an unsafe id folder is
    // never created; opening it fails instead.
    let creatable = crate::persistence::path_segment::check_db_path(path).is_ok();
    let options = quiet_connect_options()
        .filename(path)
        .create_if_missing(creatable);
    // The SQLCipher check, then key and cipher_compatibility (items.id=1001).
    Ok(sqlcipher_guard::keyed(options, key_hex)?
        .pragma("journal_mode", journal_mode_value()) // AFTER key
        // Pinned explicitly rather than left to sqlx's default (items.id=
        // 185/305/352) -- zero behavior change today, removes the latent
        // risk of a future sqlx upgrade or an unpinned connection path
        // silently changing the default this codebase's FK-declared tables
        // (personal_002.sql, outputs_001.sql) rely on.
        .foreign_keys(true))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // Serialize all env-mutating tests — Rust test runner is multi-threaded.
    // ENV_MUTEX must be acquired before any set_var/remove_var call.
    // Shared across every test module that mutates QR_DATA_ROOT (items.id=
    // 205, 2026-08-01) -- see test_support.rs for why this must be one
    // true mutex, not a per-module copy.
    use crate::test_support::ENV_MUTEX;

    /// Efficiency review item 6: a row deleted from shared.db (the one
    /// plaintext database) must not stay readable in its WAL file after QR
    /// exits. QR leaves through _exit (main.rs, items.id=315), so no pool is
    /// closed and SQLite never folds the WAL back or removes it: the frame
    /// that wrote the row stays in shared.db-wal. Before the fix nothing
    /// truncated it at exit.
    #[tokio::test]
    async fn a_deleted_shared_db_row_is_gone_from_disk_after_a_clean_exit() {
        let _lock = ENV_MUTEX.lock().await;
        let saved = std::env::var("QR_NETWORK_STORAGE").ok();
        std::env::remove_var("QR_NETWORK_STORAGE");

        const MARKER: &str = "QR-DELETED-SIGN-IN-HISTORY-MARKER";
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("shared.db");
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(connect_options_unencrypted(&path))
            .await
            .unwrap();
        sqlx::query("CREATE TABLE history (v TEXT NOT NULL)")
            .execute(&pool)
            .await
            .unwrap();
        for i in 0..20 {
            sqlx::query("INSERT INTO history (v) VALUES (?)")
                .bind(format!("{MARKER}-{i}"))
                .execute(&pool)
                .await
                .unwrap();
        }
        sqlx::query("DELETE FROM history")
            .execute(&pool)
            .await
            .unwrap();

        // What main.rs's exit handler does, then an exit that closes nothing.
        assert!(truncate_shared_db_wal(&pool).await.unwrap());
        assert_eq!(
            std::fs::metadata(tmp.path().join("shared.db-wal"))
                .map(|m| m.len())
                .unwrap_or(0),
            0
        );
        let mut on_disk = std::fs::read(&path).unwrap();
        if let Ok(wal) = std::fs::read(tmp.path().join("shared.db-wal")) {
            on_disk.extend_from_slice(&wal);
        }
        let found = on_disk
            .windows(MARKER.len())
            .any(|w| w == MARKER.as_bytes());
        // As _exit would: the pool is never closed.
        std::mem::forget(pool);

        if let Some(v) = saved {
            std::env::set_var("QR_NETWORK_STORAGE", v);
        }
        assert!(!found, "deleted shared.db text is still readable on disk");
    }

    /// A reader on an older snapshot keeps the WAL from being truncated, and
    /// the call says so rather than reporting success.
    #[tokio::test]
    async fn a_busy_checkpoint_is_reported_not_called_a_truncate() {
        let _lock = ENV_MUTEX.lock().await;
        let saved = std::env::var("QR_NETWORK_STORAGE").ok();
        std::env::remove_var("QR_NETWORK_STORAGE");

        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("shared.db");
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                connect_options_unencrypted(&path)
                    .busy_timeout(std::time::Duration::from_millis(50)),
            )
            .await
            .unwrap();
        sqlx::query("CREATE TABLE history (v TEXT NOT NULL)")
            .execute(&pool)
            .await
            .unwrap();
        let mut reader = connect_options_unencrypted(&path).connect().await.unwrap();
        sqlx::query("BEGIN").execute(&mut reader).await.unwrap();
        sqlx::query("SELECT COUNT(*) FROM history")
            .fetch_one(&mut reader)
            .await
            .unwrap();
        sqlx::query("INSERT INTO history (v) VALUES ('x')")
            .execute(&pool)
            .await
            .unwrap();

        let truncated = truncate_shared_db_wal(&pool).await.unwrap();

        if let Some(v) = saved {
            std::env::set_var("QR_NETWORK_STORAGE", v);
        }
        assert!(!truncated);
        assert!(
            std::fs::metadata(tmp.path().join("shared.db-wal"))
                .unwrap()
                .len()
                > 0
        );
    }

    /// Pins what the efficiency review asked to set: secure_delete is on for
    /// shared.db connections. It is already on, from the pinned SQLCipher
    /// recipe's -DSQLITE_SECURE_DELETE (scripts/release/build_sqlcipher.sh), so
    /// this needed no code change; it catches a recipe change that drops it.
    #[tokio::test]
    async fn shared_db_connections_have_secure_delete_on() {
        let tmp = tempfile::tempdir().unwrap();
        let mut conn = connect_options_unencrypted(&tmp.path().join("shared.db"))
            .connect()
            .await
            .unwrap();
        let (on,): (i64,) = sqlx::query_as("PRAGMA secure_delete")
            .fetch_one(&mut conn)
            .await
            .unwrap();
        assert_eq!(on, 1);
    }

    #[test]
    fn now_is_nonempty_rfc3339() {
        let ts = now();
        assert!(!ts.is_empty());
        assert!(ts.contains('T'));
    }

    // items.id=663: leaves the set root cleared and QR_DATA_ROOT as it was,
    // even when the test body panics. Take ENV_MUTEX first.
    struct RootGuard(Option<String>);

    impl RootGuard {
        fn new() -> Self {
            let saved = std::env::var("QR_DATA_ROOT").ok();
            clear_data_root();
            Self(saved)
        }
    }

    impl Drop for RootGuard {
        fn drop(&mut self) {
            clear_data_root();
            match self.0.take() {
                Some(v) => std::env::set_var("QR_DATA_ROOT", v),
                None => std::env::remove_var("QR_DATA_ROOT"),
            }
        }
    }

    #[test]
    fn get_data_root_default() {
        let _lock = ENV_MUTEX.blocking_lock();
        let _guard = RootGuard::new();
        std::env::remove_var("QR_DATA_ROOT");

        // Nothing set and no environment variable: fails loudly, never a
        // relative path.
        let err = std::panic::catch_unwind(get_data_root).expect_err("must panic");
        let msg = err
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| err.downcast_ref::<&str>().copied())
            .unwrap_or_default();
        assert!(msg.contains("set_data_root"), "unexpected message: {msg}");
    }

    #[test]
    fn get_data_root_env_override() {
        let _lock = ENV_MUTEX.blocking_lock();
        let _guard = RootGuard::new();

        std::env::set_var("QR_DATA_ROOT", "/tmp/qr-test-root");
        let root = get_data_root();
        assert_eq!(root, PathBuf::from("/tmp/qr-test-root"));
    }

    #[test]
    fn set_data_root_takes_precedence_over_env() {
        let _lock = ENV_MUTEX.blocking_lock();
        let _guard = RootGuard::new();

        std::env::set_var("QR_DATA_ROOT", "/tmp/qr-env-root");
        set_data_root(PathBuf::from("/tmp/qr-set-root"));
        assert_eq!(get_data_root(), PathBuf::from("/tmp/qr-set-root"));

        // Clearing the set value hands resolution back to the environment.
        clear_data_root();
        assert_eq!(get_data_root(), PathBuf::from("/tmp/qr-env-root"));
    }

    #[test]
    fn try_get_data_root_is_none_instead_of_a_panic_and_otherwise_agrees() {
        let _lock = ENV_MUTEX.blocking_lock();
        let _guard = RootGuard::new();
        std::env::remove_var("QR_DATA_ROOT");
        assert_eq!(try_get_data_root(), None);

        std::env::set_var("QR_DATA_ROOT", "/tmp/qr-env-root");
        assert_eq!(try_get_data_root(), Some(PathBuf::from("/tmp/qr-env-root")));

        set_data_root(PathBuf::from("/tmp/qr-set-root"));
        assert_eq!(try_get_data_root(), Some(get_data_root()));
        assert_eq!(try_get_data_root(), Some(PathBuf::from("/tmp/qr-set-root")));
    }

    #[test]
    fn migrations_and_utils_resolve_the_same_root() {
        let _lock = ENV_MUTEX.blocking_lock();
        let _guard = RootGuard::new();

        set_data_root(PathBuf::from("/tmp/qr-set-root"));
        assert_eq!(
            crate::persistence::migrations::get_data_root(),
            get_data_root()
        );
        assert_eq!(get_data_root(), PathBuf::from("/tmp/qr-set-root"));

        clear_data_root();
        std::env::set_var("QR_DATA_ROOT", "/tmp/qr-env-root");
        assert_eq!(
            crate::persistence::migrations::get_data_root(),
            get_data_root()
        );
        assert_eq!(get_data_root(), PathBuf::from("/tmp/qr-env-root"));
    }

    #[test]
    fn db_path_shared_contains_instance() {
        let _lock = ENV_MUTEX.blocking_lock();
        let _guard = RootGuard::new();
        std::env::set_var("QR_DATA_ROOT", "/tmp/qr-test-root");
        let path = db_path_shared();
        let s = path.to_string_lossy();
        assert!(s.contains("instance"));
        assert!(s.ends_with("shared.db"));
    }

    #[test]
    fn db_path_personal_correct_structure() {
        let _lock = ENV_MUTEX.blocking_lock();
        let saved = std::env::var("QR_DATA_ROOT").ok();

        std::env::set_var("QR_DATA_ROOT", "/data");
        let path = db_path_personal("user-1", "persona-abc").unwrap();
        assert_eq!(
            path,
            PathBuf::from("/data/users/user-1/personas/persona-abc/personal.db")
        );

        std::env::remove_var("QR_DATA_ROOT");
        if let Some(v) = saved {
            std::env::set_var("QR_DATA_ROOT", v);
        }
    }

    #[test]
    fn db_path_outputs_correct_structure() {
        let _lock = ENV_MUTEX.blocking_lock();
        let saved = std::env::var("QR_DATA_ROOT").ok();

        std::env::set_var("QR_DATA_ROOT", "/data");
        let path = db_path_outputs("user-1", "persona-abc").unwrap();
        assert_eq!(
            path,
            PathBuf::from("/data/users/user-1/personas/persona-abc/outputs.db")
        );

        std::env::remove_var("QR_DATA_ROOT");
        if let Some(v) = saved {
            std::env::set_var("QR_DATA_ROOT", v);
        }
    }

    #[test]
    fn db_path_integration_keys_correct_structure() {
        let _lock = ENV_MUTEX.blocking_lock();
        let saved = std::env::var("QR_DATA_ROOT").ok();

        std::env::set_var("QR_DATA_ROOT", "/data");
        let path = db_path_integration_keys("user-1").unwrap();
        assert_eq!(
            path,
            PathBuf::from("/data/users/user-1/integration_keys.db")
        );

        std::env::remove_var("QR_DATA_ROOT");
        if let Some(v) = saved {
            std::env::set_var("QR_DATA_ROOT", v);
        }
    }

    #[test]
    fn connect_options_encrypted_constructs_without_panic() {
        let path = Path::new("/tmp/test.db");
        let _opts = connect_options_encrypted(path, "deadbeef1234");
    }

    /// Regression test for items.id=206: connect_options_encrypted's
    /// PRAGMA key blob-literal form was missing the outer double quotes
    /// SQLCipher requires. connect_options_encrypted_constructs_without_
    /// panic above never calls .connect(), so it could not have caught
    /// this -- it only proves the SqliteConnectOptions builder doesn't
    /// panic, not that the resulting PRAGMA is valid SQL. This test
    /// actually connects: it creates a real encrypted file via a
    /// bootstrap connect using the same corrected PRAGMA form, then
    /// reopens it through connect_options_encrypted itself, proving the
    /// fix round-trips against a real file. This also covers
    /// output_store.rs::open_outputs_db, topic_store.rs::open_outputs_db,
    /// and conductor/lifecycle.rs, all of which delegate to
    /// connect_options_encrypted rather than building their own
    /// SqliteConnectOptions.
    #[tokio::test]
    async fn connect_options_encrypted_opens_a_real_encrypted_file() {
        use sqlx::ConnectOptions;

        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        let db_path = tempdir.path().join("test.db");
        let key_hex = "deadbeef00112233445566778899aabbccddeeff00112233445566778899aabb";

        // Bootstrap: create the file under the key via
        // connect_options_encrypted itself (create_if_missing(true)),
        // establishing the key on first write.
        {
            let mut conn = connect_options_encrypted(&db_path, key_hex)
                .unwrap()
                .connect()
                .await
                .expect("bootstrap connect with corrected PRAGMA form must succeed");
            sqlx::query("CREATE TABLE t (id INTEGER)")
                .execute(&mut conn)
                .await
                .expect("must be able to write to a freshly-keyed encrypted db");
        }

        // Verification: connect_options_encrypted must be able to reopen
        // the same file under the same key.
        let reopened = connect_options_encrypted(&db_path, key_hex)
            .unwrap()
            .create_if_missing(false)
            .connect()
            .await;
        assert!(
            reopened.is_ok(),
            "connect_options_encrypted must reopen a real encrypted file with the corrected PRAGMA form: {reopened:?}"
        );
    }

    /// items.id=214: the encrypted open path on a corrupt file (random bytes where
    /// an encrypted database should be) and on a file keyed with another key: the
    /// first statement fails with an error (SQLITE_NOTADB), nothing panics, and the
    /// file on disk is left exactly as it was, so a damaged database is never
    /// overwritten by an open.
    #[tokio::test]
    async fn connect_options_encrypted_refuses_a_corrupt_or_wrongly_keyed_file() {
        use sqlx::{ConnectOptions, Connection};
        let tempdir = tempfile::tempdir().unwrap();
        let key = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

        let corrupt = tempdir.path().join("corrupt.db");
        let garbage: Vec<u8> = (0..8192u32)
            .map(|i| (i.wrapping_mul(2654435761) >> 7) as u8)
            .collect();
        std::fs::write(&corrupt, &garbage).unwrap();
        let opened = connect_options_encrypted(&corrupt, key)
            .unwrap()
            .create_if_missing(false)
            .connect()
            .await;
        let read = match opened {
            Err(e) => Err(e),
            Ok(mut conn) => sqlx::query("SELECT count(*) FROM sqlite_master")
                .fetch_one(&mut conn)
                .await
                .map(|_| ()),
        };
        assert!(read.is_err(), "a corrupt file must not open as a database");
        assert_eq!(std::fs::read(&corrupt).unwrap(), garbage, "left untouched");

        let keyed = tempdir.path().join("keyed.db");
        {
            let mut conn = connect_options_encrypted(&keyed, key)
                .unwrap()
                .connect()
                .await
                .unwrap();
            sqlx::query("CREATE TABLE t (v TEXT)")
                .execute(&mut conn)
                .await
                .unwrap();
            // Close it here: a dropped connection closes later on its own thread,
            // and that close checkpoints the WAL into the file after `before` is read.
            conn.close().await.unwrap();
        }
        let before = std::fs::read(&keyed).unwrap();
        let other = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";
        let opened = connect_options_encrypted(&keyed, other)
            .unwrap()
            .create_if_missing(false)
            .connect()
            .await;
        let read = match opened {
            Err(e) => Err(e),
            Ok(mut conn) => sqlx::query("SELECT count(*) FROM t")
                .fetch_one(&mut conn)
                .await
                .map(|_| ()),
        };
        assert!(read.is_err(), "another key must not read the file");
        assert_eq!(std::fs::read(&keyed).unwrap(), before, "left untouched");
    }

    /// items.id=1028 (B): when SQLite ends a transaction itself (a full disk;
    /// here RAISE(ROLLBACK)), sqlx's ROLLBACK then fails and it keeps counting
    /// the transaction as open. The next failed one leaves a real transaction
    /// open on a pooled connection, which holds shared.db's write lock and
    /// loses everything written through it.
    #[tokio::test]
    async fn a_pooled_connection_never_keeps_a_transaction_open() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("shared.db");
        let pool = shared_pool_options()
            .max_connections(1)
            .connect_with(connect_options_unencrypted(&path))
            .await
            .unwrap();
        for sql in [
            "CREATE TABLE kept (x INTEGER)",
            "CREATE TABLE ended (x INTEGER)",
            "CREATE TABLE refused (x INTEGER)",
            "CREATE TRIGGER end_tx BEFORE INSERT ON ended
             BEGIN SELECT RAISE(ROLLBACK, 'disk full'); END",
            "CREATE TRIGGER refuse BEFORE INSERT ON refused
             BEGIN SELECT RAISE(ABORT, 'disk full'); END",
        ] {
            sqlx::query(sql).execute(&pool).await.unwrap();
        }

        let mut tx = pool.begin().await.unwrap();
        sqlx::query("INSERT INTO ended VALUES (1)")
            .execute(&mut *tx)
            .await
            .unwrap_err();
        drop(tx);
        {
            use sqlx::TransactionManager;
            let conn = pool.acquire().await.unwrap();
            assert_eq!(
                <sqlx::Sqlite as sqlx::Database>::TransactionManager::get_transaction_depth(&conn),
                0,
                "the next caller gets a connection that counts no transaction"
            );
        }
        let mut tx = pool.begin().await.unwrap();
        sqlx::query("INSERT INTO kept VALUES (1)")
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query("INSERT INTO refused VALUES (1)")
            .execute(&mut *tx)
            .await
            .unwrap_err();
        drop(tx);

        let mut tx = pool.begin().await.unwrap();
        sqlx::query("INSERT INTO kept VALUES (2)")
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();

        let mut other = connect_options_unencrypted(&path)
            .busy_timeout(std::time::Duration::from_millis(200))
            .connect()
            .await
            .unwrap();
        let rows: Vec<i64> = sqlx::query_scalar("SELECT x FROM kept")
            .fetch_all(&mut other)
            .await
            .unwrap();
        assert_eq!(rows, vec![2], "a commit through the pool reaches the file");
        sqlx::query("BEGIN IMMEDIATE")
            .execute(&mut other)
            .await
            .expect("the pool holds no write lock");
    }

    #[test]
    fn connect_options_unencrypted_constructs_without_panic() {
        let path = Path::new("/tmp/shared.db");
        let _opts = connect_options_unencrypted(path);
    }

    #[test]
    fn journal_mode_value_default_is_wal() {
        let _lock = ENV_MUTEX.blocking_lock();
        let saved = std::env::var("QR_NETWORK_STORAGE").ok();
        std::env::remove_var("QR_NETWORK_STORAGE");

        assert_eq!(journal_mode_value(), "WAL");

        if let Some(v) = saved {
            std::env::set_var("QR_NETWORK_STORAGE", v);
        }
    }

    #[test]
    fn journal_mode_value_network_storage_true_is_delete() {
        let _lock = ENV_MUTEX.blocking_lock();
        let saved = std::env::var("QR_NETWORK_STORAGE").ok();

        std::env::set_var("QR_NETWORK_STORAGE", "true");
        assert_eq!(journal_mode_value(), "DELETE");

        std::env::remove_var("QR_NETWORK_STORAGE");
        if let Some(v) = saved {
            std::env::set_var("QR_NETWORK_STORAGE", v);
        }
    }

    /// R28-2 (items.id=1047), re-verified: after a crash, a kill or the
    /// forced exit (none of which truncates the WAL) the deleted rows are left
    /// in shared.db-wal only until the next start. Startup's first open of
    /// shared.db is migrate_shared_db, whose connection is the only one and is
    /// closed, so SQLite folds the WAL back and removes it before the pool
    /// that serves the session is opened. Played in that order here. A dead
    /// process holds no file open, so the next start runs on a copy of the
    /// files the crash left: connections leaked in this process would still
    /// count as open and stop SQLite folding the WAL back.
    #[tokio::test]
    async fn the_next_start_clears_rows_a_crash_left_in_the_shared_db_wal() {
        let _lock = ENV_MUTEX.lock().await;
        let saved = std::env::var("QR_NETWORK_STORAGE").ok();
        std::env::remove_var("QR_NETWORK_STORAGE");

        const MARKER: &str = "QR-1047-R28-2-DELETED-MARKER";
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("shared.db");
        let wal_has_marker = || {
            let wal = std::fs::read(tmp.path().join("shared.db-wal")).unwrap_or_default();
            wal.windows(MARKER.len()).any(|w| w == MARKER.as_bytes())
        };
        let pool = shared_pool_options()
            .connect_with(connect_options_unencrypted(&path))
            .await
            .unwrap();
        sqlx::query("CREATE TABLE history (v TEXT NOT NULL)")
            .execute(&pool)
            .await
            .unwrap();
        for i in 0..20 {
            sqlx::query("INSERT INTO history (v) VALUES (?)")
                .bind(format!("{MARKER}-{i}"))
                .execute(&pool)
                .await
                .unwrap();
        }
        sqlx::query("DELETE FROM history")
            .execute(&pool)
            .await
            .unwrap();
        // A crash: no truncate, nothing closed. Only the files are left.
        assert!(
            wal_has_marker(),
            "the crash left the deleted rows in the WAL"
        );
        let after = tempfile::tempdir().unwrap();
        for name in ["shared.db", "shared.db-wal"] {
            std::fs::copy(tmp.path().join(name), after.path().join(name)).unwrap();
        }
        std::mem::forget(pool);
        let tmp = after;
        let path = tmp.path().join("shared.db");
        let wal_has_marker = || {
            let wal = std::fs::read(tmp.path().join("shared.db-wal")).unwrap_or_default();
            wal.windows(MARKER.len()).any(|w| w == MARKER.as_bytes())
        };

        // The next start: migrate_shared_db, then the session's pool.
        crate::persistence::migrations::migrate_shared_db_at(&path)
            .await
            .expect("startup migration");
        let next = shared_pool_options()
            .connect_with(connect_options_unencrypted(&path))
            .await
            .unwrap();
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM history")
            .fetch_one(&next)
            .await
            .unwrap();
        let found = wal_has_marker();
        let in_db = std::fs::read(&path)
            .unwrap()
            .windows(MARKER.len())
            .any(|w| w == MARKER.as_bytes());
        std::mem::forget(next);

        if let Some(v) = saved {
            std::env::set_var("QR_NETWORK_STORAGE", v);
        }
        assert_eq!(rows, 0);
        assert!(
            !found,
            "the next start left the deleted rows in shared.db-wal"
        );
        assert!(
            !in_db,
            "secure_delete overwrote them when the WAL was folded back"
        );
    }
}
