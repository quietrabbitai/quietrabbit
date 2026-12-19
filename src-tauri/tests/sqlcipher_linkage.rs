//! SQLCipher linkage verification.
//!
//! Proves that the build is linked against SQLCipher and not vanilla SQLite
//! by validating behavioral encryption constraints on disk. Plain SQLite
//! silently ignores PRAGMA key — these tests would pass the connect step
//! but allow unencrypted reads, which would fail the wrong-key/no-key assertions.

mod common;

use quietrabbit_lib::persistence::sqlcipher_guard::keyed;
use quietrabbit_lib::providers::utils::quiet_connect_options;
use sqlx::sqlite::SqliteConnectOptions;
use sqlx::{ConnectOptions, Connection};
use tempfile::NamedTempFile;

// items.id=566: every connection in this file is closed with `close().await`,
// never just dropped. A dropped sqlx-sqlite connection runs sqlite3_close
// later, on its worker thread, so once the last test returns, exit() can run
// SQLCipher's atexit shutdown (frees the crypto provider and private heap)
// while a worker is still inside sqlite3_close, and the process dies with
// SIGSEGV/SIGABRT after "test result: ok". close().await returns only once
// the worker has finished sqlite3_close.

const KEY_HEX: &str = "x'deadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef'";
const WRONG_KEY_HEX: &str = "x'0000000000000000000000000000000000000000000000000000000000000000'";

/// Open an encrypted connection using the options builder (avoids URI
/// character-escaping pitfalls). PRAGMA key fires before journal_mode in
/// the pragma batch that executes after sqlite3_open_v2.
///
/// `wal = false` sends no journal_mode pragma (sqlx sends none by default).
/// The wrong-key and no-key opens use it: `PRAGMA journal_mode = WAL` reads
/// page 1, so on a bad key sqlx's connect() fails *after* it has built the
/// connection and drops it without waiting for its worker to run
/// sqlite3_close, and the test can neither close nor await it. Without the
/// pragma connect() succeeds and the rejection shows at the first query, on a
/// connection the test can close (items.id=566).
async fn open_connection(
    path: &std::path::Path,
    key: Option<&str>,
    wal: bool,
) -> Result<sqlx::SqliteConnection, sqlx::Error> {
    // items.id=802: every test's first open goes through here.
    common::init_sqlcipher();

    let mut opts = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true);

    if let Some(k) = key {
        opts = opts.pragma("key", format!("\"{k}\""));
    }

    if wal {
        opts = opts.pragma("journal_mode", "WAL");
    }

    opts.connect().await
}

/// Assert that a DatabaseError is an authentic encryption rejection.
/// Prefers structured error code (more stable) over message text (fallback).
/// SQLITE_NOTADB = 26: "file is not a database" — SQLCipher's wrong/missing
/// key error, confirmed on SQLCipher 3.51.3.
fn assert_encryption_db_error(db_err: &dyn sqlx::error::DatabaseError) {
    if let Some(code) = db_err.code() {
        if code.as_ref() == "26" {
            return; // SQLITE_NOTADB — confirmed encryption rejection
        }
    }
    // Fallback for other SQLCipher versions that may use different codes.
    let msg = db_err.message().to_lowercase();
    assert!(
        msg.contains("not a database") || msg.contains("malformed") || msg.contains("encrypted"),
        "Expected encryption-related error, got code={:?} message='{}'",
        db_err.code(),
        db_err.message()
    );
}

/// Assert that a Result is an encryption-related failure, tolerating both
/// connect-time rejection (SQLCipher 3.51.3) and deferred query-time
/// rejection (other SQLCipher builds).
fn assert_encryption_error(err: sqlx::Error) {
    match err {
        sqlx::Error::Database(db_err) => assert_encryption_db_error(db_err.as_ref()),
        e => panic!(
            "Expected a Database error for encryption rejection, got: {:?}",
            e
        ),
    }
}

#[tokio::test]
async fn test_sqlcipher_write_and_read() {
    let temp_file = NamedTempFile::new().unwrap();
    let (file_handle, temp_path) = temp_file.into_parts();
    drop(file_handle);

    // Write encrypted data.
    {
        let mut conn = open_connection(&temp_path, Some(KEY_HEX), true)
            .await
            .expect("SQLCipher connection (write) failed");
        sqlx::query("CREATE TABLE t (v TEXT)")
            .execute(&mut conn)
            .await
            .expect("CREATE TABLE failed");
        sqlx::query("INSERT INTO t VALUES ('sentinel')")
            .execute(&mut conn)
            .await
            .expect("INSERT failed");
        conn.close().await.expect("write connection must close");
    }

    // Reopen with correct key — data must be readable.
    {
        let mut conn = open_connection(&temp_path, Some(KEY_HEX), true)
            .await
            .expect("SQLCipher connection (correct key) failed");
        let row: (String,) = sqlx::query_as("SELECT v FROM t")
            .fetch_one(&mut conn)
            .await
            .expect("SELECT failed with correct key");
        conn.close().await.expect("read connection must close");
        assert_eq!(row.0, "sentinel");
    }
}

#[tokio::test]
async fn test_sqlcipher_wrong_key_cannot_read() {
    let temp_file = NamedTempFile::new().unwrap();
    let (file_handle, temp_path) = temp_file.into_parts();
    drop(file_handle);

    {
        let mut conn = open_connection(&temp_path, Some(KEY_HEX), true)
            .await
            .expect("SQLCipher connection (write) failed");
        sqlx::query("CREATE TABLE t (v TEXT)")
            .execute(&mut conn)
            .await
            .expect("CREATE TABLE failed");
        sqlx::query("INSERT INTO t VALUES ('sentinel')")
            .execute(&mut conn)
            .await
            .expect("INSERT failed");
        conn.close().await.expect("write connection must close");
    }

    // Opened without the WAL pragma (see open_connection), so the bad key is
    // rejected at the first query. A connect-time rejection would also be a
    // valid encryption proof, so that arm is kept, but it leaves a dropped
    // connection the test cannot close.
    match open_connection(&temp_path, Some(WRONG_KEY_HEX), false).await {
        Err(sqlx::Error::Database(db_err)) => {
            assert_encryption_db_error(db_err.as_ref());
        }
        Ok(mut conn) => {
            let result: Result<(String,), _> =
                sqlx::query_as("SELECT v FROM t").fetch_one(&mut conn).await;
            conn.close().await.expect("wrong-key connection must close");
            assert!(
                result.is_err(),
                "Wrong key must not be able to read encrypted data"
            );
            assert_encryption_error(result.unwrap_err());
        }
        Err(e) => panic!("Unexpected non-database connection error: {:?}", e),
    }
}

#[tokio::test]
async fn test_sqlcipher_no_key_cannot_read() {
    let temp_file = NamedTempFile::new().unwrap();
    let (file_handle, temp_path) = temp_file.into_parts();
    drop(file_handle);

    {
        let mut conn = open_connection(&temp_path, Some(KEY_HEX), true)
            .await
            .expect("SQLCipher connection (write) failed");
        sqlx::query("CREATE TABLE t (v TEXT)")
            .execute(&mut conn)
            .await
            .expect("CREATE TABLE failed");
        sqlx::query("INSERT INTO t VALUES ('sentinel')")
            .execute(&mut conn)
            .await
            .expect("INSERT failed");
        conn.close().await.expect("write connection must close");
    }

    // No key supplied. Plain SQLite would read this without error —
    // SQLCipher must reject it, proving encryption is active.
    match open_connection(&temp_path, None, false).await {
        Err(sqlx::Error::Database(db_err)) => {
            assert_encryption_db_error(db_err.as_ref());
        }
        Ok(mut conn) => {
            let result: Result<(String,), _> =
                sqlx::query_as("SELECT v FROM t").fetch_one(&mut conn).await;
            conn.close().await.expect("unkeyed connection must close");
            assert!(
                result.is_err(),
                "Unkeyed access must not read encrypted data"
            );
            assert_encryption_error(result.unwrap_err());
        }
        Err(e) => panic!("Unexpected non-database connection error: {:?}", e),
    }
}

#[tokio::test]
async fn test_sqlcipher_wal_mode_active() {
    let temp_file = NamedTempFile::new().unwrap();
    let (file_handle, temp_path) = temp_file.into_parts();
    drop(file_handle);

    let mut conn = open_connection(&temp_path, Some(KEY_HEX), true)
        .await
        .expect("SQLCipher connection failed");

    // Create a table first — some SQLite behaviors are deferred until
    // the database is initialized.
    sqlx::query("CREATE TABLE init_check (id INTEGER PRIMARY KEY)")
        .execute(&mut conn)
        .await
        .expect("Database initialization failed");

    // Verifies the connection is operating in WAL mode.
    let row: (String,) = sqlx::query_as("PRAGMA journal_mode")
        .fetch_one(&mut conn)
        .await
        .expect("PRAGMA journal_mode query failed");
    conn.close().await.expect("connection must close");
    assert_eq!(row.0, "wal");
}

// ---------------------------------------------------------------------------
// Databases written by older builds (items.id=885)
// ---------------------------------------------------------------------------

/// The public key of tests/fixtures/sqlcipher (see its README).
const FIXTURE_KEY: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

/// Opens a copy of a fixture the way the app opens a database.
async fn open_fixture(path: &std::path::Path) -> sqlx::SqliteConnection {
    common::init_sqlcipher();
    keyed(quiet_connect_options().filename(path), FIXTURE_KEY)
        .expect("SQLCipher is linked")
        .pragma("journal_mode", "WAL")
        .connect()
        .await
        .expect("an older database must open")
}

async fn note_ids(conn: &mut sqlx::SqliteConnection) -> Vec<i64> {
    sqlx::query_scalar("SELECT id FROM note ORDER BY id")
        .fetch_all(conn)
        .await
        .expect("an older database must be readable")
}

async fn match_ids(conn: &mut sqlx::SqliteConnection, word: &str) -> Vec<i64> {
    sqlx::query_scalar("SELECT rowid FROM note_fts WHERE note_fts MATCH ?")
        .bind(word)
        .fetch_all(conn)
        .await
        .expect("an older FTS5 index must be searchable")
}

async fn an_older_database_opens_unchanged(name: &str) {
    let fixtures =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/sqlcipher");
    let wal_name = format!("{name}-wal");

    // The committed -wal still holds row two: without it, only row one is there.
    let alone = tempfile::tempdir().unwrap();
    std::fs::copy(fixtures.join(name), alone.path().join(name)).unwrap();
    let mut conn = open_fixture(&alone.path().join(name)).await;
    let without_wal = note_ids(&mut conn).await;
    conn.close().await.expect("connection must close");
    assert_eq!(without_wal, [1], "{name}: the -wal was checkpointed");

    // Always a copy: opening a database with its -wal rewrites both.
    let copy = tempfile::tempdir().unwrap();
    for file in [name, wal_name.as_str()] {
        std::fs::copy(fixtures.join(file), copy.path().join(file)).unwrap();
    }
    let mut conn = open_fixture(&copy.path().join(name)).await;
    assert_eq!(note_ids(&mut conn).await, [1, 2], "{name}");

    let bad_pages: Vec<String> = sqlx::query_scalar("PRAGMA cipher_integrity_check")
        .fetch_all(&mut conn)
        .await
        .unwrap();
    assert!(bad_pages.is_empty(), "{name}: {bad_pages:?}");
    let integrity: Vec<String> = sqlx::query_scalar("PRAGMA integrity_check")
        .fetch_all(&mut conn)
        .await
        .unwrap();
    assert_eq!(integrity, ["ok"], "{name}");

    assert_eq!(match_ids(&mut conn, "marmalade").await, [1], "{name}");
    assert_eq!(match_ids(&mut conn, "gooseberry").await, [2], "{name}");

    for write in [
        "INSERT INTO note (id, body) VALUES (3, 'synthetic row three: quince')",
        "INSERT INTO note_fts (rowid, body) SELECT id, body FROM note WHERE id = 3",
        "INSERT INTO note_fts (note_fts) VALUES ('integrity-check')",
    ] {
        sqlx::query(write).execute(&mut conn).await.expect(write);
    }
    conn.close().await.expect("connection must close");

    let mut conn = open_fixture(&copy.path().join(name)).await;
    assert_eq!(note_ids(&mut conn).await, [1, 2, 3], "{name}");
    assert_eq!(match_ids(&mut conn, "quince").await, [3], "{name}");
    conn.close().await.expect("connection must close");
}

#[tokio::test]
async fn a_database_written_by_4_14_0_opens_unchanged() {
    an_older_database_opens_unchanged("written_by_4_14_0.bin").await;
}

#[tokio::test]
async fn a_database_written_by_4_18_0_opens_unchanged() {
    an_older_database_opens_unchanged("written_by_4_18_0.bin").await;
}

// -- items.id=700: macOS runs the pinned SQLCipher, not the system's SQLite ----

/// The version string of the SQLite that macOS itself ships, from
/// /usr/lib/libsqlite3.dylib (which dyld serves from its shared cache; the file
/// need not be on disk). Opened RTLD_LOCAL and asked for one function by name,
/// so it is the system's own copy and never the one in this process.
#[cfg(target_os = "macos")]
fn system_sqlite_version() -> String {
    use std::ffi::{c_char, c_int, c_void, CStr};

    // SAFETY: dlopen and dlsym are called with NUL-terminated literals. The
    // function found is sqlite3_libversion, which takes no argument and returns
    // a pointer to a static, NUL-terminated string. The handle is closed after
    // the string is copied.
    unsafe {
        let handle: *mut c_void = libc::dlopen(
            c"/usr/lib/libsqlite3.dylib".as_ptr(),
            libc::RTLD_LAZY | libc::RTLD_LOCAL,
        );
        assert!(
            !handle.is_null(),
            "the system's libsqlite3.dylib cannot be opened"
        );
        let symbol = libc::dlsym(handle, c"sqlite3_libversion".as_ptr());
        assert!(
            !symbol.is_null(),
            "the system's libsqlite3 has no sqlite3_libversion"
        );
        let libversion: unsafe extern "C" fn() -> *const c_char = std::mem::transmute(symbol);
        let version = CStr::from_ptr(libversion()).to_string_lossy().into_owned();
        let _: c_int = libc::dlclose(handle);
        version
    }
}

/// decisions.id=995: every macOS build links the pinned SQLCipher statically.
/// WebKit loads the system's plain SQLite into the same process, so the two must
/// be told apart: SQLCipher answers `PRAGMA cipher_version` with the pin, and
/// the system's copy, opened by path, reports a different SQLite.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn macos_runs_the_pinned_sqlcipher_and_not_the_systems_sqlite() {
    let file = NamedTempFile::new().unwrap();
    let mut conn = open_connection(file.path(), Some(KEY_HEX), false)
        .await
        .unwrap();
    let cipher: String = sqlx::query_scalar("PRAGMA cipher_version")
        .fetch_one(&mut conn)
        .await
        .unwrap();
    let ours: String = sqlx::query_scalar("SELECT sqlite_version()")
        .fetch_one(&mut conn)
        .await
        .unwrap();
    conn.close().await.expect("connection must close");

    assert!(
        cipher.starts_with("4.21.0"),
        "cipher_version is '{cipher}', not the pinned 4.21.0"
    );
    let system = system_sqlite_version();
    // If Apple ever ships the very SQLite 4.21.0 is built on, this stops telling
    // the two apart and says so here.
    assert_ne!(
        system, ours,
        "the system's SQLite and the linked one report the same version {ours}"
    );
}
