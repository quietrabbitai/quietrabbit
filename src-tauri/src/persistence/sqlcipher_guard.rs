// src-tauri/src/persistence/sqlcipher_guard.rs
//
// items.id=1001, decisions.id=983 point 5. GATE-CRITICAL.
//
// A plain SQLite accepts `PRAGMA key` without an error and writes the database
// in plaintext (tested with SQLite 3.54.1; its `PRAGMA cipher_version` returns
// no rows). So no key goes to a library that has not said it is SQLCipher.
//
// THE GATE IS PER PROCESS, NOT PER CONNECTION: sqlx sends the pragma batch, key
// first, inside connect(), so no query can run on a connection before its key.
// The linked library does not change while the process runs.
//
// FAIL CLOSED TWICE. main.rs calls ensure_sqlcipher() before any database is
// opened and exits if it fails. The three helpers below are the only
// non-test code that builds a key or rekey pragma (a scan test in this file
// pins that), and each runs the same check first.
//
// WHAT IT PROVES: the library behind libsqlite3_sys, which is the one sqlx
// uses, reports a SQLCipher version no older than MINIMUM_VERSION. That the encryption works is proven by
// the wrong-key tests (tests/sqlcipher_linkage.rs), not here.

use std::ffi::CStr;
use std::os::raw::{c_char, c_int, c_void};
use std::sync::Mutex;

use libsqlite3_sys as ffi;
use sqlx::sqlite::SqliteConnectOptions;
use thiserror::Error;

/// SQLCipher did not answer, so no encrypted database may be opened. Carries
/// no key material: the check runs before there is any key.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("SQLCipher is not available, so no encrypted database can be opened ({reason})")]
pub struct SqlcipherUnavailable {
    reason: String,
}

fn unavailable(reason: impl Into<String>) -> SqlcipherUnavailable {
    SqlcipherUnavailable {
        reason: reason.into(),
    }
}

/// The oldest SQLCipher accepted (items.id=1091): the oldest QR is built and
/// tested with. CI, releases, Windows and macOS build the pinned 4.21.0
/// (scripts/release/build_sqlcipher.sh); the development machine runs 4.18.0.
const MINIMUM_VERSION: (u32, u32, u32) = (4, 18, 0);

/// `major.minor.patch` from the start of a `cipher_version` answer, such as
/// "4.21.0 community".
fn parse_version(answer: &str) -> Option<(u32, u32, u32)> {
    let mut parts = answer.split_whitespace().next()?.splitn(3, '.');
    let mut number = || {
        let part = parts.next()?;
        let end = part
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(part.len());
        part[..end].parse::<u32>().ok()
    };
    Some((number()?, number()?, number()?))
}

const VERSION_QUERY: &CStr = c"PRAGMA cipher_version";
const MEMORY: &CStr = c":memory:";

/// One row's first column; None for SQL NULL.
type Rows = Vec<Option<String>>;

unsafe extern "C" fn collect_row(
    rows: *mut c_void,
    columns: c_int,
    values: *mut *mut c_char,
    _names: *mut *mut c_char,
) -> c_int {
    // SAFETY: `rows` is the &mut Rows that query_unkeyed passes to
    // sqlite3_exec, which calls this only while that call runs; `values` holds
    // `columns` pointers, each NULL or a NUL-terminated string.
    unsafe {
        let rows = &mut *rows.cast::<Rows>();
        let first = if columns > 0 {
            *values
        } else {
            std::ptr::null_mut()
        };
        rows.push((!first.is_null()).then(|| CStr::from_ptr(first).to_string_lossy().into_owned()));
    }
    0
}

/// Runs `sql` on a new, unkeyed connection to `target` and returns the first
/// column of each row.
fn query_unkeyed(target: &CStr, sql: &CStr) -> Result<Rows, String> {
    let mut db: *mut ffi::sqlite3 = std::ptr::null_mut();
    // SAFETY: both strings are NUL-terminated; `db` is closed below on every
    // path (sqlite3_open_v2 can return a handle even when it fails, and
    // sqlite3_close accepts NULL); `rows` outlives the sqlite3_exec call.
    unsafe {
        let flags = ffi::SQLITE_OPEN_READWRITE | ffi::SQLITE_OPEN_CREATE;
        let opened = ffi::sqlite3_open_v2(target.as_ptr(), &mut db, flags, std::ptr::null());
        if opened != ffi::SQLITE_OK {
            ffi::sqlite3_close(db);
            return Err(format!("open failed with SQLite code {opened}"));
        }
        let mut rows: Rows = Vec::new();
        let ran = ffi::sqlite3_exec(
            db,
            sql.as_ptr(),
            Some(collect_row),
            (&mut rows as *mut Rows).cast(),
            std::ptr::null_mut(),
        );
        ffi::sqlite3_close(db);
        if ran != ffi::SQLITE_OK {
            return Err(format!("the version query failed with SQLite code {ran}"));
        }
        Ok(rows)
    }
}

/// Passes only on a first row that names MINIMUM_VERSION or a newer one.
fn verdict(answer: Result<Rows, String>) -> Result<(), SqlcipherUnavailable> {
    let rows = answer.map_err(unavailable)?;
    match rows.first() {
        None => Err(unavailable(
            "PRAGMA cipher_version returned no rows, as plain SQLite does",
        )),
        Some(Some(version)) if !version.trim().is_empty() => match parse_version(version) {
            Some(found) if found >= MINIMUM_VERSION => Ok(()),
            Some((major, minor, patch)) => {
                let (a, b, c) = MINIMUM_VERSION;
                Err(unavailable(format!(
                    "SQLCipher {major}.{minor}.{patch} is older than {a}.{b}.{c}, the oldest \
                     accepted"
                )))
            }
            None => Err(unavailable(
                "PRAGMA cipher_version returned no version number",
            )),
        },
        Some(_) => Err(unavailable("PRAGMA cipher_version returned an empty value")),
    }
}

/// Remembers a pass, never a failure: a first connection that races SQLite's
/// one-time initialization can fail on a good library (test_harness.rs, hook
/// A), and that must not stick. The lock is held across the probe, so callers
/// of this gate never race each other through that initialization.
struct Gate {
    passed: Mutex<bool>,
}

impl Gate {
    const fn new() -> Self {
        Gate {
            passed: Mutex::new(false),
        }
    }

    fn ensure_with(
        &self,
        probe: impl FnOnce() -> Result<Rows, String>,
    ) -> Result<(), SqlcipherUnavailable> {
        let mut passed = self.passed.lock().unwrap_or_else(|e| e.into_inner());
        if !*passed {
            verdict(probe())?;
            *passed = true;
        }
        Ok(())
    }
}

static PROCESS_GATE: Gate = Gate::new();

/// Passes only if the linked library answers `PRAGMA cipher_version` with
/// MINIMUM_VERSION or newer on an unkeyed in-memory connection.
pub fn ensure_sqlcipher() -> Result<(), SqlcipherUnavailable> {
    #[cfg(test)]
    if testing::forced_unavailable() {
        return Err(unavailable("forced by a test"));
    }
    PROCESS_GATE.ensure_with(|| query_unkeyed(MEMORY, VERSION_QUERY))
}

// ---------------------------------------------------------------------------
// The key choke point
// ---------------------------------------------------------------------------

/// SQLCipher's blob-literal form needs the outer double quotes (items.id=206).
fn key_literal(key_hex: &str) -> String {
    format!("\"x'{key_hex}'\"")
}

/// Checks the library, then adds `key` and `cipher_compatibility`, in that
/// order. sqlx keeps fixed slots that send both before `journal_mode`; callers
/// still add journal_mode after this call. Use it only on options that have
/// statement logging off (providers::utils::quiet_connect_options).
///
/// key_hex: bare hex, no x'...' wrapper.
pub fn keyed(
    options: SqliteConnectOptions,
    key_hex: &str,
) -> Result<SqliteConnectOptions, SqlcipherUnavailable> {
    ensure_sqlcipher()?;
    Ok(options
        .pragma("key", key_literal(key_hex))
        // Pins the SQLCipher 4.x KDF, page and HMAC defaults.
        .pragma("cipher_compatibility", "4"))
}

/// The same two pragmas as statements, in the order to run them, for a
/// connection that is already open and has run nothing else.
pub fn key_statements(key_hex: &str) -> Result<[String; 2], SqlcipherUnavailable> {
    ensure_sqlcipher()?;
    Ok([
        format!("PRAGMA key = {}", key_literal(key_hex)),
        "PRAGMA cipher_compatibility = 4".to_owned(),
    ])
}

/// The statement that re-encrypts a database that is open under its old key.
pub fn rekey_statement(new_key_hex: &str) -> Result<String, SqlcipherUnavailable> {
    ensure_sqlcipher()?;
    Ok(format!("PRAGMA rekey = {}", key_literal(new_key_hex)))
}

/// Lets a test see what each caller does when the check fails. Per thread, so
/// it cannot affect a test running beside it; a #[tokio::test] runs on one
/// thread.
#[cfg(test)]
pub(crate) mod testing {
    use std::cell::Cell;

    thread_local! {
        static FORCED: Cell<bool> = const { Cell::new(false) };
    }

    pub(super) fn forced_unavailable() -> bool {
        FORCED.with(Cell::get)
    }

    pub(crate) struct Unavailable;

    /// Until the returned value is dropped, the check fails on this thread.
    pub(crate) fn force_unavailable() -> Unavailable {
        FORCED.with(|f| f.set(true));
        Unavailable
    }

    impl Drop for Unavailable {
        fn drop(&mut self) {
            FORCED.with(|f| f.set(false));
        }
    }
}

#[cfg(test)]
#[path = "sqlcipher_guard_tests.rs"]
mod tests;
