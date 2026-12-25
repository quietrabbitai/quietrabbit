// src-tauri/src/persistence/sqlcipher_guard_tests.rs
// Tests of persistence/sqlcipher_guard.rs (items.id=1001).

use super::testing::force_unavailable;
use super::*;

use std::path::{Path, PathBuf};

use sqlx::ConnectOptions;

use crate::auth::key_rotation_io::{self as rotation, OpenProbe, RekeyError};
use crate::persistence::migrations::{self, MigrationError};
use crate::test_support::ENV_MUTEX;

const KEY: &str = "deadbeef00112233445566778899aabbccddeeff00112233445566778899aabb";
const NEW_KEY: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn refused(answer: Result<Rows, String>) -> String {
    verdict(answer)
        .expect_err("this answer must be refused")
        .to_string()
}

// -- the check, through the real FFI path ------------------------------------

#[test]
fn the_linked_library_answers_with_a_version() {
    let rows = query_unkeyed(MEMORY, VERSION_QUERY).expect("the probe must run");
    assert!(
        rows.first()
            .and_then(|v| v.as_deref())
            .is_some_and(|v| !v.trim().is_empty()),
        "expected a version, got {rows:?}"
    );
    ensure_sqlcipher().expect("this build links SQLCipher");
}

#[test]
fn no_rows_is_refused() {
    // What plain SQLite does with a pragma it does not know, which is what
    // cipher_version is to it: no error and no row.
    let answer = query_unkeyed(MEMORY, c"PRAGMA qr_no_such_pragma");
    assert_eq!(answer, Ok(Vec::new()));
    assert!(refused(answer).contains("no rows"));
}

#[test]
fn an_empty_blank_or_null_value_is_refused() {
    for sql in [c"SELECT ''", c"SELECT '   '", c"SELECT NULL"] {
        let answer = query_unkeyed(MEMORY, sql);
        assert_eq!(answer.as_ref().map(Vec::len), Ok(1), "{sql:?}");
        assert!(refused(answer).contains("empty value"), "{sql:?}");
    }
}

#[test]
fn an_open_error_is_refused() {
    let answer = query_unkeyed(c"/qr-1001-no-such-dir/none.db", VERSION_QUERY);
    assert!(refused(answer).contains("open failed"));
}

#[test]
fn a_query_error_is_refused() {
    let answer = query_unkeyed(MEMORY, c"SELECT * FROM qr_no_such_table");
    assert!(refused(answer).contains("version query failed"));
}

/// items.id=1091 (L-4): an older SQLCipher than any QR is built or tested
/// with is refused, and so is an answer that names no version.
#[test]
fn only_the_floor_and_newer_pass() {
    let answer = |v: &str| verdict(Ok(vec![Some(v.to_owned())]));
    for good in [
        "4.18.0 community",
        "4.18.1 community",
        "4.19.0",
        "4.21.0 community",
        "5.0.0-beta community",
        "10.0.0",
    ] {
        answer(good).unwrap_or_else(|e| panic!("{good}: {e}"));
    }
    for old in ["3.4.1", "4.5.6 community", "4.14.0 community", "4.17.99"] {
        let message = answer(old).unwrap_err().to_string();
        assert!(message.contains("older than 4.18.0"), "{old}: {message}");
    }
    for unreadable in ["community", "4", "4.18", "v4.21.0", "4.x.0"] {
        let message = answer(unreadable).unwrap_err().to_string();
        assert!(message.contains("no version"), "{unreadable}: {message}");
    }
}

#[test]
fn the_gate_remembers_a_pass_and_never_a_failure() {
    let gate = Gate::new();
    let version = || Ok(vec![Some("4.18.0 community".to_owned())]);
    gate.ensure_with(|| Ok(Vec::new())).unwrap_err();
    gate.ensure_with(|| Err("open failed".to_owned()))
        .unwrap_err();
    // The failures did not stick, and neither did they open the gate.
    gate.ensure_with(|| Ok(vec![None])).unwrap_err();
    gate.ensure_with(version).expect("a good answer passes");
    gate.ensure_with(|| panic!("a pass is remembered: no second probe"))
        .expect("still passed");
}

// -- the choke point -----------------------------------------------------------

#[test]
fn the_helpers_build_the_proven_pragma_forms_in_order() {
    let [key, compatibility] = key_statements(KEY).unwrap();
    assert_eq!(key, format!("PRAGMA key = \"x'{KEY}'\""));
    assert_eq!(compatibility, "PRAGMA cipher_compatibility = 4");
    assert_eq!(
        rekey_statement(NEW_KEY).unwrap(),
        format!("PRAGMA rekey = \"x'{NEW_KEY}'\"")
    );
}

#[test]
fn every_helper_refuses_when_the_check_fails_and_says_no_key() {
    let _forced = force_unavailable();
    let plain = crate::providers::utils::quiet_connect_options();
    let errors = [
        keyed(plain, KEY).map(|_| ()).unwrap_err(),
        key_statements(KEY).map(|_| ()).unwrap_err(),
        rekey_statement(NEW_KEY).map(|_| ()).unwrap_err(),
        crate::providers::utils::connect_options_encrypted(Path::new("/nonexistent"), KEY)
            .map(|_| ())
            .unwrap_err(),
    ];
    for e in errors {
        let text = format!("{e} {e:?}");
        assert!(!text.contains(KEY) && !text.contains(NEW_KEY), "{text}");
    }
}

#[test]
fn the_forced_failure_ends_with_its_guard() {
    drop(force_unavailable());
    ensure_sqlcipher().expect("the check works again");
}

// -- what the callers do ------------------------------------------------------

/// A real encrypted database under KEY, with a schema_version table.
async fn encrypted_file(dir: &Path) -> PathBuf {
    let path = dir.join("store.db");
    let mut conn = crate::providers::utils::connect_options_encrypted(&path, KEY)
        .unwrap()
        .connect()
        .await
        .unwrap();
    sqlx::query("CREATE TABLE schema_version (version INTEGER)")
        .execute(&mut conn)
        .await
        .unwrap();
    sqlx::Connection::close(conn).await.unwrap();
    path
}

fn bytes_beside(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let mut files: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| {
            let e = e.unwrap();
            (
                e.file_name().to_string_lossy().into_owned(),
                std::fs::read(e.path()).unwrap(),
            )
        })
        .collect();
    files.sort();
    files
}

#[tokio::test]
async fn an_encrypted_migration_leaves_nothing_on_disk() {
    let _env = ENV_MUTEX.lock().await;
    let saved = std::env::var("QR_DATA_ROOT").ok();
    let root = tempfile::tempdir().unwrap();
    std::env::set_var("QR_DATA_ROOT", root.path());

    let forced = force_unavailable();
    let result = migrations::migrate_group_db("persona-1001", "group-1001", KEY).await;
    drop(forced);

    match saved {
        Some(v) => std::env::set_var("QR_DATA_ROOT", v),
        None => std::env::remove_var("QR_DATA_ROOT"),
    }
    assert!(
        matches!(result, Err(MigrationError::Sqlcipher(_))),
        "{result:?}"
    );
    assert_eq!(
        std::fs::read_dir(root.path()).unwrap().count(),
        0,
        "no directory and no database may be created"
    );
}

#[tokio::test]
async fn run_migrations_with_a_key_refuses_before_any_statement() {
    let mut conn = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(":memory:")
        .connect()
        .await
        .unwrap();
    let forced = force_unavailable();
    let result = migrations::run_migrations(&mut conn, "group", Some(KEY)).await;
    drop(forced);
    assert!(
        matches!(result, Err(MigrationError::Sqlcipher(_))),
        "{result:?}"
    );
    let tables: i64 = sqlx::query_scalar("SELECT count(*) FROM sqlite_master")
        .fetch_one(&mut conn)
        .await
        .unwrap();
    assert_eq!(tables, 0);
}

#[tokio::test]
async fn schema_version_exists_is_false_and_writes_nothing() {
    // The positive control gets its own directory: schema_version_exists drops
    // its connection, whose worker removes -wal and -shm at some later time,
    // so those files cannot be compared.
    let control = tempfile::tempdir().unwrap();
    let readable = encrypted_file(control.path()).await;
    assert!(migrations::schema_version_exists(&readable, Some(KEY)).await);

    let dir = tempfile::tempdir().unwrap();
    let path = encrypted_file(dir.path()).await;
    let before = bytes_beside(dir.path());

    let forced = force_unavailable();
    let seen = migrations::schema_version_exists(&path, Some(KEY)).await;
    let absent = dir.path().join("absent.db");
    let seen_absent = migrations::schema_version_exists(&absent, Some(KEY)).await;
    drop(forced);

    assert!(!seen && !seen_absent);
    assert!(!absent.exists());
    assert_eq!(bytes_beside(dir.path()), before);
}

#[tokio::test]
async fn rotation_reads_a_failed_check_as_unreadable_never_as_a_wrong_key() {
    let dir = tempfile::tempdir().unwrap();
    let path = encrypted_file(dir.path()).await;
    // A sidecar that settle_stale_sidecars would move for "not a database".
    let sidecar = dir.path().join("store.db-journal");
    std::fs::write(&sidecar, b"left over").unwrap();
    let before = bytes_beside(dir.path());

    let forced = force_unavailable();
    let probe = rotation::probe_open(&path, KEY).await;
    let opens = rotation::db_opens_under(&path, KEY).await;
    let state = rotation::db_key_state(&path, KEY, NEW_KEY).await;
    let settled = rotation::settle_stale_sidecars(&path, &[KEY]).await;
    let verified = rotation::verify_db_key(&path, KEY).await;
    let rekeyed = rotation::rekey_db_file(&path, KEY, NEW_KEY).await;
    drop(forced);

    assert!(matches!(probe, OpenProbe::Failed(_)), "{probe:?}");
    assert!(!opens);
    assert!(matches!(state, Err(RekeyError::Unreadable(_))), "{state:?}");
    assert!(
        matches!(settled, Err(RekeyError::Unreadable(_))),
        "{settled:?}"
    );
    assert!(
        matches!(verified, Err(RekeyError::Sqlcipher(_))),
        "{verified:?}"
    );
    assert!(
        matches!(rekeyed, Err(RekeyError::Sqlcipher(_))),
        "{rekeyed:?}"
    );
    assert_eq!(bytes_beside(dir.path()), before, "no file may change");
}

// -- the source scan ------------------------------------------------------------

/// Text that builds or sends a key: sqlx's pragma builder, a PRAGMA
/// statement (with or without a schema name), ATTACH ... KEY, and the C API.
const KEY_PATTERNS: &[&str] = &[
    r#"(?i)pragma\s*\(\s*"(?:hex|text)?(?:re)?key""#,
    r#"(?i)\bpragma\s+(?:\w+\.)?(?:hex|text)?(?:re)?key\b"#,
    r#"(?i)\battach\b[^;"]*\bkey\b"#,
    r"\bsqlite3_(?:re)?key(?:_v2)?\b",
    r"\bsqlcipher_export\b",
];

/// A source file without its comment lines and its inline test modules.
/// A test module is one that starts at column 0 and ends at the next `}` at
/// column 0, which is how rustfmt writes them.
fn production_only(text: &str) -> String {
    let start = regex::Regex::new(
        r"(?m)^#\[cfg\(test\)\]\n(?:#\[[^\n]*\]\n)*(?:pub(?:\(crate\))?\s+)?mod\s+\w+\s*\{",
    )
    .unwrap();
    let mut rest = text;
    let mut kept = String::new();
    while let Some(module) = start.find(rest) {
        kept.push_str(&rest[..module.start()]);
        let body = &rest[module.end()..];
        rest = body.find("\n}\n").map_or("", |end| &body[end + 3..]);
    }
    kept.push_str(rest);
    kept.lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn builds_a_key(text: &str) -> bool {
    let production = production_only(text);
    KEY_PATTERNS
        .iter()
        .any(|p| regex::Regex::new(p).unwrap().is_match(&production))
}

fn rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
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
fn only_this_module_builds_a_key_or_rekey_pragma() {
    let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    rs_files(&crate_dir.join("src"), &mut files);
    rs_files(&crate_dir.join("examples"), &mut files);
    let mut scanned = 0;
    let mut offenders = Vec::new();
    for path in files {
        let rel = crate::test_support::slashed(path.strip_prefix(crate_dir).unwrap());
        let test_file =
            rel.ends_with("tests.rs") || rel.contains("/tests/") || rel == "src/test_support.rs";
        if test_file || rel == "src/persistence/sqlcipher_guard.rs" {
            continue;
        }
        scanned += 1;
        if builds_a_key(&std::fs::read_to_string(&path).unwrap()) {
            offenders.push(rel);
        }
    }
    assert!(scanned > 200, "the scan read only {scanned} files");
    assert!(
        offenders.is_empty(),
        "these files build a key pragma outside persistence/sqlcipher_guard.rs, so the \
         SQLCipher check does not cover them: {offenders:?}"
    );
    // And the module itself is what the patterns are written against.
    let guard =
        std::fs::read_to_string(crate_dir.join("src/persistence/sqlcipher_guard.rs")).unwrap();
    assert!(builds_a_key(&guard), "the patterns match nothing real");
}

/// The scan must bite on each form, and on code after a test module.
#[test]
fn the_scan_bites_on_every_form() {
    for found in [
        r#"opts.pragma("key", value)"#,
        "opts\n    .pragma(\n        \"rekey\",\n        value,\n    )",
        r#"format!("PRAGMA key = \"x'{k}'\"")"#,
        r#"format!("PRAGMA  REKEY = \"x'{k}'\"")"#,
        r#""PRAGMA main.hexkey = 'aa'""#,
        r#"format!("ATTACH DATABASE ? AS other KEY ?")"#,
        "unsafe { ffi::sqlite3_key_v2(db, name, key, len) }",
        r#""SELECT sqlcipher_export('plain')""#,
        "#[cfg(test)]\nmod tests {\n    fn a() {}\n}\n\nfn b() { o.pragma(\"key\", k); }\n",
    ] {
        assert!(builds_a_key(found), "missed: {found}");
    }
    for allowed in [
        "// PRAGMA key fires before journal_mode",
        "/// opts.pragma(\"key\", value)",
        "#[cfg(test)]\nmod tests {\n    fn a() { o.pragma(\"key\", k); }\n}\n",
        r#"opts.pragma("cipher_compatibility", "4")"#,
        r#"sqlx::query("PRAGMA foreign_key_check")"#,
        "sqlcipher_guard::keyed(options, key_hex)?",
    ] {
        assert!(!builds_a_key(allowed), "false positive: {allowed}");
    }
}
