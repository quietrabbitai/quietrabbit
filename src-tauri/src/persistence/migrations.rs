// src-tauri/src/persistence/migrations.rs
//
// Database migration runner — faithful port of persistence/migrations.py.
//
// ATOMICITY: sqlx SqliteConnection operates in autocommit mode. SAVEPOINTs
// are used directly (no BEGIN/COMMIT wrappers) — SAVEPOINT outside a BEGIN
// acts as the outermost transaction; RELEASE commits it atomically. This
// matches the Python implementation which avoided executescript() for the
// same reason (implicit COMMIT breaks SAVEPOINT atomicity).
//
// SCHEMA EMBEDDING: SQL files are embedded at compile time via include_str!()
// from src-tauri/schema/. The crate owns its schema assets — no runtime path
// resolution required and no Tauri AppHandle dependency in the runner API.
//
// KEY FORMAT: callers pass bare hex bytes only (e.g. "deadbeef...64chars").
// The PRAGMA is constructed here as: PRAGMA key = "x'{key_hex}'"
// Callers must NOT wrap the value in x'...' themselves.
//
// SUBKEYS (items.id=630): the typed migrate_*_db helpers below take the DATA
// KEY (DEK) hex and derive the per-database subkey (auth::subkeys) before
// calling migrate_db_file, which receives the already-derived key. The group
// helper (migrate_group_db) is the exception: group.db is keyed by the group
// key itself. run_migrations / run_migrations_at / schema_version_exists
// below take whatever key they are handed, derived or not.
//
// SCHEMA AUTHORING RULE: no semicolons inside string literals in .sql files.
// parse_statements() is not a general-purpose SQL parser.
//
// LOCK IDENTITY: hostname:pid:uuid (uuid generated once per process startup
// via OnceLock). The UUID component eliminates PID-reuse false ownership.

use crate::persistence::savepoint::rollback_to_and_release;
use crate::persistence::sqlcipher_guard::{self, SqlcipherUnavailable};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, Weak};

#[cfg(test)]
use sqlx::sqlite::SqliteConnectOptions;
use sqlx::ConnectOptions;
use sqlx::Connection;
use sqlx::SqliteConnection;
use thiserror::Error;

use crate::auth::subkeys::{self, DbPurpose};

// ---------------------------------------------------------------------------
// Error type
// ---------------------------------------------------------------------------

#[derive(Debug, Error)]
pub enum MigrationError {
    /// User-facing migration failure. plain_language is shown to the user;
    /// diagnostic carries the underlying sqlx error string for internal use.
    #[error("{plain_language}")]
    Failed {
        db_path: String,
        plain_language: String,
        diagnostic: Option<String>,
    },
    #[error("Migration lock held by another process — try again in a moment")]
    Locked,
    #[error(transparent)]
    Sqlx(#[from] sqlx::Error),
    #[error(transparent)]
    Sqlcipher(#[from] SqlcipherUnavailable),
    /// items.id=636: an id that can't be a folder name; nothing was created.
    #[error(transparent)]
    UnsafePath(#[from] crate::persistence::path_segment::UnsafePathSegment),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// A database key could not be derived from the data key
    /// (auth::subkeys, items.id=630).
    #[error("{0}")]
    Subkey(#[from] crate::auth::subkeys::SubkeyError),
}

impl MigrationError {
    /// True when the failure is another connection holding the database's write
    /// lock (SQLITE_BUSY, "database is locked"): the migration lost a race for the
    /// write lock and nothing was applied, so running it again is safe. Anything
    /// else (a real schema fault, a bad key, an I/O error) is not contention.
    /// items.id=884: output_store::open_outputs_db retries on exactly this.
    pub fn is_lock_contention(&self) -> bool {
        const BUSY: &str = "database is locked";
        match self {
            MigrationError::Locked => true,
            MigrationError::Failed {
                diagnostic: Some(d),
                ..
            } => d.contains(BUSY),
            MigrationError::Sqlx(e) => e.to_string().contains(BUSY),
            _ => false,
        }
    }
}

// ---------------------------------------------------------------------------
// Embedded schema files
// ---------------------------------------------------------------------------
// KEY FORMAT INVARIANT: callers pass hex bytes only. This file constructs the
// full PRAGMA key = "x'...'" syntax. Do not change without updating all callers.
//
// Manifest ordering rule: versions MUST be strictly increasing within each
// prefix. Enforced at runtime by validate_manifest() on every run_migrations call.

struct SchemaFile {
    prefix: &'static str,
    version: u32,
    sql: &'static str,
}

static SCHEMA_FILES: &[SchemaFile] = &[
    SchemaFile {
        prefix: "domain_context",
        version: 1,
        sql: include_str!("../../schema/domain_context_001.sql"),
    },
    SchemaFile {
        prefix: "group",
        version: 1,
        sql: include_str!("../../schema/group_001.sql"),
    },
    SchemaFile {
        prefix: "group",
        version: 2,
        sql: include_str!("../../schema/group_002.sql"),
    },
    SchemaFile {
        prefix: "group",
        version: 3,
        sql: include_str!("../../schema/group_003.sql"),
    },
    SchemaFile {
        prefix: "group",
        version: 4,
        sql: include_str!("../../schema/group_004.sql"),
    },
    SchemaFile {
        prefix: "keys",
        version: 1,
        sql: include_str!("../../schema/keys_001.sql"),
    },
    SchemaFile {
        prefix: "keys",
        version: 2,
        sql: include_str!("../../schema/keys_002.sql"),
    },
    SchemaFile {
        prefix: "keys",
        version: 3,
        sql: include_str!("../../schema/keys_003.sql"),
    },
    SchemaFile {
        prefix: "keys",
        version: 4,
        sql: include_str!("../../schema/keys_004.sql"),
    },
    SchemaFile {
        prefix: "keys",
        version: 5,
        sql: include_str!("../../schema/keys_005.sql"),
    },
    SchemaFile {
        prefix: "keys",
        version: 6,
        sql: include_str!("../../schema/keys_006.sql"),
    },
    SchemaFile {
        prefix: "keys",
        version: 7,
        sql: include_str!("../../schema/keys_007.sql"),
    },
    SchemaFile {
        prefix: "keys",
        version: 8,
        sql: include_str!("../../schema/keys_008.sql"),
    },
    SchemaFile {
        prefix: "keys",
        version: 9,
        sql: include_str!("../../schema/keys_009.sql"),
    },
    SchemaFile {
        prefix: "keys",
        version: 10,
        sql: include_str!("../../schema/keys_010.sql"),
    },
    SchemaFile {
        prefix: "keys",
        version: 11,
        sql: include_str!("../../schema/keys_011.sql"),
    },
    SchemaFile {
        prefix: "keys",
        version: 12,
        sql: include_str!("../../schema/keys_012.sql"),
    },
    SchemaFile {
        prefix: "keys",
        version: 13,
        sql: include_str!("../../schema/keys_013.sql"),
    },
    SchemaFile {
        prefix: "keys",
        version: 14,
        sql: include_str!("../../schema/keys_014.sql"),
    },
    SchemaFile {
        prefix: "messages",
        version: 1,
        sql: include_str!("../../schema/messages_001.sql"),
    },
    SchemaFile {
        prefix: "messages",
        version: 2,
        sql: include_str!("../../schema/messages_002.sql"),
    },
    SchemaFile {
        prefix: "messages",
        version: 3,
        sql: include_str!("../../schema/messages_003.sql"),
    },
    SchemaFile {
        prefix: "messages",
        version: 4,
        sql: include_str!("../../schema/messages_004.sql"),
    },
    SchemaFile {
        prefix: "messages",
        version: 5,
        sql: include_str!("../../schema/messages_005.sql"),
    },
    SchemaFile {
        prefix: "messages",
        version: 6,
        sql: include_str!("../../schema/messages_006.sql"),
    },
    SchemaFile {
        prefix: "messages",
        version: 7,
        sql: include_str!("../../schema/messages_007.sql"),
    },
    SchemaFile {
        prefix: "messages",
        version: 9,
        sql: include_str!("../../schema/messages_009.sql"),
    },
    SchemaFile {
        prefix: "messages",
        version: 10,
        sql: include_str!("../../schema/messages_010.sql"),
    },
    SchemaFile {
        prefix: "messages",
        version: 11,
        sql: include_str!("../../schema/messages_011.sql"),
    },
    SchemaFile {
        prefix: "messages",
        version: 12,
        sql: include_str!("../../schema/messages_012.sql"),
    },
    SchemaFile {
        prefix: "messages",
        version: 13,
        sql: include_str!("../../schema/messages_013.sql"),
    },
    SchemaFile {
        prefix: "outputs",
        version: 1,
        sql: include_str!("../../schema/outputs_001.sql"),
    },
    SchemaFile {
        prefix: "outputs",
        version: 2,
        sql: include_str!("../../schema/outputs_002.sql"),
    },
    SchemaFile {
        prefix: "outputs",
        version: 3,
        sql: include_str!("../../schema/outputs_003.sql"),
    },
    SchemaFile {
        prefix: "outputs",
        version: 4,
        sql: include_str!("../../schema/outputs_004.sql"),
    },
    SchemaFile {
        prefix: "outputs",
        version: 5,
        sql: include_str!("../../schema/outputs_005.sql"),
    },
    SchemaFile {
        prefix: "outputs",
        version: 6,
        sql: include_str!("../../schema/outputs_006.sql"),
    },
    SchemaFile {
        prefix: "outputs",
        version: 7,
        sql: include_str!("../../schema/outputs_007.sql"),
    },
    SchemaFile {
        prefix: "outputs",
        version: 8,
        sql: include_str!("../../schema/outputs_008.sql"),
    },
    SchemaFile {
        prefix: "outputs",
        version: 9,
        sql: include_str!("../../schema/outputs_009.sql"),
    },
    SchemaFile {
        prefix: "outputs",
        version: 10,
        sql: include_str!("../../schema/outputs_010.sql"),
    },
    SchemaFile {
        prefix: "outputs",
        version: 11,
        sql: include_str!("../../schema/outputs_011.sql"),
    },
    SchemaFile {
        prefix: "outputs",
        version: 12,
        sql: include_str!("../../schema/outputs_012.sql"),
    },
    SchemaFile {
        prefix: "outputs",
        version: 13,
        sql: include_str!("../../schema/outputs_013.sql"),
    },
    SchemaFile {
        prefix: "outputs",
        version: 14,
        sql: include_str!("../../schema/outputs_014.sql"),
    },
    SchemaFile {
        prefix: "outputs",
        version: 15,
        sql: include_str!("../../schema/outputs_015.sql"),
    },
    SchemaFile {
        prefix: "outputs",
        version: 16,
        sql: include_str!("../../schema/outputs_016.sql"),
    },
    SchemaFile {
        prefix: "outputs",
        version: 17,
        sql: include_str!("../../schema/outputs_017.sql"),
    },
    SchemaFile {
        prefix: "outputs",
        version: 18,
        sql: include_str!("../../schema/outputs_018.sql"),
    },
    SchemaFile {
        prefix: "outputs",
        version: 19,
        sql: include_str!("../../schema/outputs_019.sql"),
    },
    SchemaFile {
        prefix: "outputs",
        version: 20,
        sql: include_str!("../../schema/outputs_020.sql"),
    },
    SchemaFile {
        prefix: "outputs",
        version: 21,
        sql: include_str!("../../schema/outputs_021.sql"),
    },
    SchemaFile {
        prefix: "outputs",
        version: 22,
        sql: include_str!("../../schema/outputs_022.sql"),
    },
    SchemaFile {
        prefix: "outputs",
        version: 23,
        sql: include_str!("../../schema/outputs_023.sql"),
    },
    SchemaFile {
        prefix: "outputs",
        version: 24,
        sql: include_str!("../../schema/outputs_024.sql"),
    },
    SchemaFile {
        prefix: "personal",
        version: 1,
        sql: include_str!("../../schema/personal_001.sql"),
    },
    SchemaFile {
        prefix: "personal",
        version: 2,
        sql: include_str!("../../schema/personal_002.sql"),
    },
    SchemaFile {
        prefix: "personal",
        version: 3,
        sql: include_str!("../../schema/personal_003.sql"),
    },
    SchemaFile {
        prefix: "personal",
        version: 4,
        sql: include_str!("../../schema/personal_004.sql"),
    },
    SchemaFile {
        prefix: "personal",
        version: 5,
        sql: include_str!("../../schema/personal_005.sql"),
    },
    SchemaFile {
        prefix: "personal",
        version: 6,
        sql: include_str!("../../schema/personal_006.sql"),
    },
    SchemaFile {
        prefix: "personal",
        version: 7,
        sql: include_str!("../../schema/personal_007.sql"),
    },
    SchemaFile {
        prefix: "personal",
        version: 8,
        sql: include_str!("../../schema/personal_008.sql"),
    },
    SchemaFile {
        prefix: "personal",
        version: 9,
        sql: include_str!("../../schema/personal_009.sql"),
    },
    SchemaFile {
        prefix: "personal",
        version: 10,
        sql: include_str!("../../schema/personal_010.sql"),
    },
    SchemaFile {
        prefix: "personal",
        version: 11,
        sql: include_str!("../../schema/personal_011.sql"),
    },
    SchemaFile {
        prefix: "personal",
        version: 12,
        sql: include_str!("../../schema/personal_012.sql"),
    },
    SchemaFile {
        prefix: "personal",
        version: 13,
        sql: include_str!("../../schema/personal_013.sql"),
    },
    SchemaFile {
        prefix: "personal",
        version: 14,
        sql: include_str!("../../schema/personal_014.sql"),
    },
    SchemaFile {
        prefix: "personal",
        version: 15,
        sql: include_str!("../../schema/personal_015.sql"),
    },
    SchemaFile {
        prefix: "personal",
        version: 16,
        sql: include_str!("../../schema/personal_016.sql"),
    },
    SchemaFile {
        prefix: "personal",
        version: 17,
        sql: include_str!("../../schema/personal_017.sql"),
    },
    SchemaFile {
        prefix: "personal",
        version: 18,
        sql: include_str!("../../schema/personal_018.sql"),
    },
    SchemaFile {
        prefix: "personal",
        version: 19,
        sql: include_str!("../../schema/personal_019.sql"),
    },
    SchemaFile {
        prefix: "personal",
        version: 20,
        sql: include_str!("../../schema/personal_020.sql"),
    },
    SchemaFile {
        prefix: "personal",
        version: 21,
        sql: include_str!("../../schema/personal_021.sql"),
    },
    SchemaFile {
        prefix: "plan_state",
        version: 1,
        sql: include_str!("../../schema/plan_state_001.sql"),
    },
    SchemaFile {
        prefix: "scores",
        version: 1,
        sql: include_str!("../../schema/scores_001.sql"),
    },
    SchemaFile {
        prefix: "shared",
        version: 1,
        sql: include_str!("../../schema/shared_001.sql"),
    },
    SchemaFile {
        prefix: "shared",
        version: 2,
        sql: include_str!("../../schema/shared_002.sql"),
    },
    SchemaFile {
        prefix: "shared",
        version: 3,
        sql: include_str!("../../schema/shared_003.sql"),
    },
    SchemaFile {
        prefix: "shared",
        version: 4,
        sql: include_str!("../../schema/shared_004.sql"),
    },
    SchemaFile {
        prefix: "shared",
        version: 5,
        sql: include_str!("../../schema/shared_005.sql"),
    },
    SchemaFile {
        prefix: "shared",
        version: 6,
        sql: include_str!("../../schema/shared_006.sql"),
    },
    SchemaFile {
        prefix: "shared",
        version: 7,
        sql: include_str!("../../schema/shared_007.sql"),
    },
    SchemaFile {
        prefix: "shared",
        version: 8,
        sql: include_str!("../../schema/shared_008.sql"),
    },
    SchemaFile {
        prefix: "shared",
        version: 9,
        sql: include_str!("../../schema/shared_009.sql"),
    },
    SchemaFile {
        prefix: "shared",
        version: 10,
        sql: include_str!("../../schema/shared_010.sql"),
    },
    SchemaFile {
        prefix: "shared",
        version: 11,
        sql: include_str!("../../schema/shared_011.sql"),
    },
    SchemaFile {
        prefix: "shared",
        version: 12,
        sql: include_str!("../../schema/shared_012.sql"),
    },
    SchemaFile {
        prefix: "shared",
        version: 13,
        sql: include_str!("../../schema/shared_013.sql"),
    },
    SchemaFile {
        prefix: "shared",
        version: 14,
        sql: include_str!("../../schema/shared_014.sql"),
    },
    SchemaFile {
        prefix: "shared",
        version: 15,
        sql: include_str!("../../schema/shared_015.sql"),
    },
    SchemaFile {
        prefix: "shared",
        version: 16,
        sql: include_str!("../../schema/shared_016.sql"),
    },
    SchemaFile {
        prefix: "shared",
        version: 17,
        sql: include_str!("../../schema/shared_017.sql"),
    },
    SchemaFile {
        prefix: "shared",
        version: 18,
        sql: include_str!("../../schema/shared_018.sql"),
    },
    SchemaFile {
        prefix: "shared",
        version: 19,
        sql: include_str!("../../schema/shared_019.sql"),
    },
    SchemaFile {
        prefix: "shared",
        version: 20,
        sql: include_str!("../../schema/shared_020.sql"),
    },
    SchemaFile {
        prefix: "shared",
        version: 21,
        sql: include_str!("../../schema/shared_021.sql"),
    },
    SchemaFile {
        prefix: "shared",
        version: 22,
        sql: include_str!("../../schema/shared_022.sql"),
    },
    SchemaFile {
        prefix: "shared",
        version: 23,
        sql: include_str!("../../schema/shared_023.sql"),
    },
    SchemaFile {
        prefix: "shared",
        version: 24,
        sql: include_str!("../../schema/shared_024.sql"),
    },
    SchemaFile {
        prefix: "shared",
        version: 25,
        sql: include_str!("../../schema/shared_025.sql"),
    },
    SchemaFile {
        prefix: "shared",
        version: 26,
        sql: include_str!("../../schema/shared_026.sql"),
    },
    SchemaFile {
        prefix: "shared",
        version: 27,
        sql: include_str!("../../schema/shared_027.sql"),
    },
    SchemaFile {
        prefix: "shared",
        version: 28,
        sql: include_str!("../../schema/shared_028.sql"),
    },
    SchemaFile {
        prefix: "shared",
        version: 29,
        sql: include_str!("../../schema/shared_029.sql"),
    },
    SchemaFile {
        prefix: "shared",
        version: 30,
        sql: include_str!("../../schema/shared_030.sql"),
    },
    SchemaFile {
        prefix: "shared",
        version: 31,
        sql: include_str!("../../schema/shared_031.sql"),
    },
    SchemaFile {
        prefix: "shared",
        version: 32,
        sql: include_str!("../../schema/shared_032.sql"),
    },
    SchemaFile {
        prefix: "shared",
        version: 33,
        sql: include_str!("../../schema/shared_033.sql"),
    },
    SchemaFile {
        prefix: "shared",
        version: 34,
        sql: include_str!("../../schema/shared_034.sql"),
    },
    SchemaFile {
        prefix: "shared",
        version: 35,
        sql: include_str!("../../schema/shared_035.sql"),
    },
    SchemaFile {
        prefix: "shared",
        version: 36,
        sql: include_str!("../../schema/shared_036.sql"),
    },
    SchemaFile {
        prefix: "shared",
        version: 37,
        sql: include_str!("../../schema/shared_037.sql"),
    },
    SchemaFile {
        prefix: "shared",
        version: 38,
        sql: include_str!("../../schema/shared_038.sql"),
    },
    SchemaFile {
        prefix: "shared",
        version: 39,
        sql: include_str!("../../schema/shared_039.sql"),
    },
    SchemaFile {
        prefix: "shared",
        version: 40,
        sql: include_str!("../../schema/shared_040.sql"),
    },
    SchemaFile {
        prefix: "shared",
        version: 41,
        sql: include_str!("../../schema/shared_041.sql"),
    },
    SchemaFile {
        prefix: "shared",
        version: 42,
        sql: include_str!("../../schema/shared_042.sql"),
    },
    SchemaFile {
        prefix: "shared",
        version: 43,
        sql: include_str!("../../schema/shared_043.sql"),
    },
    SchemaFile {
        prefix: "shared",
        version: 44,
        sql: include_str!("../../schema/shared_044.sql"),
    },
    SchemaFile {
        prefix: "shared",
        version: 45,
        sql: include_str!("../../schema/shared_045.sql"),
    },
    SchemaFile {
        prefix: "shared",
        version: 46,
        sql: include_str!("../../schema/shared_046.sql"),
    },
    SchemaFile {
        prefix: "shared",
        version: 47,
        sql: include_str!("../../schema/shared_047.sql"),
    },
    SchemaFile {
        prefix: "shared",
        version: 48,
        sql: include_str!("../../schema/shared_048.sql"),
    },
    SchemaFile {
        prefix: "shared",
        version: 49,
        sql: include_str!("../../schema/shared_049.sql"),
    },
    SchemaFile {
        prefix: "shared",
        version: 50,
        sql: include_str!("../../schema/shared_050.sql"),
    },
    SchemaFile {
        prefix: "shared",
        version: 51,
        sql: include_str!("../../schema/shared_051.sql"),
    },
    SchemaFile {
        prefix: "shared",
        version: 52,
        sql: include_str!("../../schema/shared_052.sql"),
    },
    SchemaFile {
        prefix: "shared",
        version: 53,
        sql: include_str!("../../schema/shared_053.sql"),
    },
    SchemaFile {
        prefix: "shared",
        version: 54,
        sql: include_str!("../../schema/shared_054.sql"),
    },
    SchemaFile {
        prefix: "shared",
        version: 55,
        sql: include_str!("../../schema/shared_055.sql"),
    },
    SchemaFile {
        prefix: "shared",
        version: 56,
        sql: include_str!("../../schema/shared_056.sql"),
    },
    SchemaFile {
        prefix: "shared",
        version: 57,
        sql: include_str!("../../schema/shared_057.sql"),
    },
    SchemaFile {
        prefix: "shared",
        version: 58,
        sql: include_str!("../../schema/shared_058.sql"),
    },
    SchemaFile {
        prefix: "shared",
        version: 60,
        sql: include_str!("../../schema/shared_060.sql"),
    },
    SchemaFile {
        prefix: "shared",
        version: 61,
        sql: include_str!("../../schema/shared_061.sql"),
    },
    SchemaFile {
        prefix: "shared",
        version: 62,
        sql: include_str!("../../schema/shared_062.sql"),
    },
    SchemaFile {
        prefix: "shared",
        version: 63,
        sql: include_str!("../../schema/shared_063.sql"),
    },
    SchemaFile {
        prefix: "shared",
        version: 64,
        sql: include_str!("../../schema/shared_064.sql"),
    },
    SchemaFile {
        prefix: "tier3_cookies",
        version: 1,
        sql: include_str!("../../schema/tier3_cookies_001.sql"),
    },
    SchemaFile {
        prefix: "tier3_cookies",
        version: 2,
        sql: include_str!("../../schema/tier3_cookies_002.sql"),
    },
    SchemaFile {
        prefix: "view_cache",
        version: 1,
        sql: include_str!("../../schema/view_cache_001.sql"),
    },
];

/// Validate manifest ordering on every run_migrations call.
/// O(19) — negligible cost. Manifest corruption is a build problem, not a
/// perf concern, so this runs unconditionally (not debug-only).
/// Walks SCHEMA_FILES in declaration order and tracks per-prefix max version
/// via HashMap — catches both non-contiguous interleaving and out-of-order
/// versions within a prefix block.
fn validate_manifest() {
    let mut max_versions: std::collections::HashMap<&str, u32> = std::collections::HashMap::new();
    for f in SCHEMA_FILES {
        if let Some(&prev) = max_versions.get(f.prefix) {
            assert!(
                f.version > prev,
                "SCHEMA_FILES: prefix '{}' version {} not strictly \
                 greater than previous version {}",
                f.prefix,
                f.version,
                prev
            );
        }
        max_versions.insert(f.prefix, f.version);
    }
    for m in FK_OFF_MIGRATIONS {
        assert!(
            SCHEMA_FILES
                .iter()
                .any(|f| f.prefix == m.prefix && f.version == m.version),
            "FK_OFF_MIGRATIONS: no schema file for {} v{}",
            m.prefix,
            m.version
        );
    }
}

/// v1 schema files are always re-run (see run_pending) to pick up in-place
/// amendments, so they must consist solely of idempotent statements. Scans
/// parsed statements (not raw source) so that explanatory comments in v2+
/// files mentioning "ALTER TABLE" can't false-positive a v1 file that merely
/// quotes them.
fn validate_v1_rerun_safety() {
    for f in SCHEMA_FILES.iter().filter(|f| f.version == 1) {
        validate_v1_file_rerun_safety(f.prefix, f.sql);
    }
}

/// Returns true if `upper` is a CREATE TABLE/VIRTUAL TABLE/INDEX/UNIQUE
/// INDEX/TRIGGER statement missing its required IF NOT EXISTS guard.
/// `upper` must already be the uppercased, trimmed-start statement text.
fn create_stmt_missing_if_not_exists(upper: &str) -> bool {
    const GUARDED: &[&str] = &[
        "CREATE TABLE IF NOT EXISTS",
        "CREATE VIRTUAL TABLE IF NOT EXISTS",
        "CREATE INDEX IF NOT EXISTS",
        "CREATE UNIQUE INDEX IF NOT EXISTS",
        "CREATE TRIGGER IF NOT EXISTS",
    ];
    if GUARDED.iter().any(|g| upper.starts_with(g)) {
        return false;
    }
    const UNGUARDED_KINDS: &[&str] = &[
        "CREATE TABLE ",
        "CREATE VIRTUAL TABLE ",
        "CREATE INDEX ",
        "CREATE UNIQUE INDEX ",
        "CREATE TRIGGER ",
    ];
    UNGUARDED_KINDS.iter().any(|k| upper.starts_with(k))
}

/// Statement-level checks behind validate_v1_rerun_safety(), factored out so
/// tests can feed it arbitrary SQL without adding fake entries to the real
/// SCHEMA_FILES manifest.
fn validate_v1_file_rerun_safety(prefix: &str, sql: &str) {
    for stmt in parse_statements(sql) {
        let upper = stmt.trim_start().to_uppercase();

        assert!(
            !upper.starts_with("ALTER TABLE") && !upper.starts_with("DROP "),
            "{prefix}_001.sql (v1, always re-run every startup) contains a non-\
             idempotent statement: {stmt:?} — use a new versioned migration \
             file (v2+) instead of amending a v1 file in place for this change",
        );

        assert!(
            !create_stmt_missing_if_not_exists(&upper),
            "{prefix}_001.sql (v1, always re-run every startup) contains a \
             CREATE TABLE/INDEX/TRIGGER statement missing its IF NOT EXISTS \
             guard: {stmt:?} — every v1 CREATE must be idempotent on rerun",
        );

        // parse_statements folds an entire CREATE TRIGGER...END block into
        // one statement, so a trigger's upper here is the whole body, not
        // just its header. Statements inside that body only execute when a
        // real row change fires the trigger, never on migration replay
        // itself, so they're exempt from the bare-DML check below --
        // skip past this statement without inspecting its body's INSERTs.
        let is_trigger_def =
            upper.starts_with("CREATE TRIGGER") || upper.starts_with("CREATE OR REPLACE TRIGGER");
        if is_trigger_def {
            continue;
        }

        let is_safe_insert =
            upper.starts_with("INSERT OR IGNORE") || upper.starts_with("INSERT OR REPLACE");
        let is_bare_dml = (upper.starts_with("INSERT ") && !is_safe_insert)
            || upper.starts_with("UPDATE ")
            || upper.starts_with("DELETE ");
        assert!(
            !is_bare_dml,
            "{prefix}_001.sql (v1, always re-run every startup) contains a \
             bare top-level INSERT/UPDATE/DELETE outside a trigger body: \
             {stmt:?} — use INSERT OR IGNORE / INSERT OR REPLACE for \
             idempotent seeding, or move non-idempotent DML into a new \
             versioned migration file (v2+)",
        );
    }
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

/// Versioned migrations that rebuild a table other tables reference
/// (CREATE `_new`, copy, DROP, RENAME) and therefore must run with foreign-
/// key enforcement OFF. With enforcement ON, `DROP TABLE` performs an
/// implicit `DELETE FROM`: a NO ACTION child row makes the drop fail with
/// "FOREIGN KEY constraint failed", and an `ON DELETE CASCADE` child row is
/// silently deleted (items.id=585, "the migration-failure task").
///
/// `PRAGMA foreign_keys` is a no-op inside a transaction or SAVEPOINT, so
/// this cannot be done from the SQL file -- `run_pending` switches it off
/// outside the per-version SAVEPOINT, follows SQLite's documented rebuild
/// procedure (`foreign_key_check` before commit), and switches it back on.
/// `PRAGMA defer_foreign_keys` is NOT a substitute: it delays constraint
/// checks but the cascade still fires on the DROP. A runner-level list
/// (rather than editing the SQL) because outputs_011 and personal_002 have
/// already been applied on other databases -- the "never edit an applied
/// v2+ file" rule.
///
/// Adding a rebuild migration? `every_drop_table_is_fk_off_or_audited`
/// forces you to list it here or justify it in `AUDITED_NO_FK_REFERENCES`.
struct FkOffMigration {
    prefix: &'static str,
    version: u32,
}

static FK_OFF_MIGRATIONS: &[FkOffMigration] = &[
    // focus_runs is referenced by 9 tables (6 NO ACTION, 3 ON DELETE CASCADE).
    FkOffMigration {
        prefix: "outputs",
        version: 11,
    },
    // entities is referenced by entity_facts and entity_relationships (both
    // ON DELETE CASCADE) and by its own parent_entity_id (SET NULL).
    FkOffMigration {
        prefix: "personal",
        version: 2,
    },
];

fn fk_off_required(prefix: &str, version: u32) -> bool {
    FK_OFF_MIGRATIONS
        .iter()
        .any(|m| m.prefix == prefix && m.version == version)
}

/// One versioned migration step as `run_pending` executes it.
struct Step {
    version: u32,
    sql: &'static str,
    /// Run with foreign-key enforcement off -- see `FK_OFF_MIGRATIONS`.
    fk_off: bool,
}

fn get_migration_steps(prefix: &str) -> Vec<Step> {
    get_migration_files(prefix)
        .into_iter()
        .map(|(version, sql)| Step {
            version,
            sql,
            fk_off: fk_off_required(prefix, version),
        })
        .collect()
}

/// Return (version, sql) pairs for the given prefix, in version order.
fn get_migration_files(prefix: &str) -> Vec<(u32, &'static str)> {
    let mut files: Vec<(u32, &'static str)> = SCHEMA_FILES
        .iter()
        .filter(|f| f.prefix == prefix)
        .map(|f| (f.version, f.sql))
        .collect();
    files.sort_by_key(|(v, _)| *v);
    files
}

/// Return the highest migration version applied to this database.
/// Returns 0 on any error (including missing schema_version table).
async fn get_applied_version(conn: &mut SqliteConnection) -> u32 {
    let result: Result<Option<(Option<i64>,)>, _> =
        sqlx::query_as("SELECT MAX(version) FROM schema_version")
            .fetch_optional(conn)
            .await;
    match result {
        Ok(Some((Some(v),))) if v > 0 => v as u32,
        _ => 0,
    }
}

/// Split a SQL file into individual statements for execution.
/// Strips -- comment lines. Handles CREATE TRIGGER...END blocks atomically.
/// Faithful port of Python _parse_statements(sql).
/// Constraint: no semicolons inside string literals (see module header).
pub fn parse_statements(sql: &str) -> Vec<String> {
    let stripped: Vec<&str> = sql
        .lines()
        .filter(|l| {
            let t = l.trim();
            !t.is_empty() && !t.starts_with("--")
        })
        .collect();
    let stripped_sql = stripped.join("\n");

    let mut statements: Vec<String> = Vec::new();
    let mut current: Vec<&str> = Vec::new();
    let mut in_trigger = false;

    for line in stripped_sql.lines() {
        let upper = line.trim().to_uppercase();

        if upper.starts_with("CREATE TRIGGER") || upper.starts_with("CREATE OR REPLACE TRIGGER") {
            in_trigger = true;
        }

        current.push(line);

        if in_trigger {
            if upper == "END" || upper == "END;" {
                let stmt = current.join("\n").trim().to_owned();
                if !stmt.is_empty() {
                    statements.push(stmt);
                }
                current.clear();
                in_trigger = false;
            }
        } else if line.trim_end().ends_with(';') {
            let stmt = current
                .join("\n")
                .trim_end()
                .trim_end_matches(';')
                .trim()
                .to_owned();
            if !stmt.is_empty() {
                statements.push(stmt);
            }
            current.clear();
        }
    }

    let remainder = current.join("\n").trim().to_owned();
    if !remainder.is_empty() {
        statements.push(remainder);
    }

    statements
}

/// RFC3339 timestamp for migration_lock.locked_at.
fn now() -> String {
    chrono::Utc::now().to_rfc3339()
}

/// Lock rows older than this are treated as abandoned (holder crashed before
/// reaching release_lock()) and become reclaimable by a new acquisition
/// attempt. items.id=473.
///
/// Sized from a real measurement, not a guess: test_shared_migration_
/// applies_cleanly (below) runs the entire "shared" chain — 17 migration
/// versions, including this app's largest single schema file (shared_001.sql,
/// ~35KB) — end to end against an in-memory connection in ~20ms. Real
/// deployments add SQLCipher's PRAGMA key KDF cost and disk I/O, and
/// QR_NETWORK_STORAGE=true forces single-writer journal_mode=DELETE, but
/// none of that plausibly closes a 4-5 order-of-magnitude gap to this
/// threshold. 300s (5 minutes) is therefore chosen to be effectively
/// unreachable by any genuinely still-running migration against this app's
/// current or near-future schemas -- so it should never fire concurrently
/// with a real one -- while still bounding a crash-recovery wait to
/// something a person can sit through on a retry, instead of a permanent
/// lockout that needs manual DB surgery to clear.
const STALE_LOCK_THRESHOLD_SECS: i64 = 300;

/// "hostname:pid:uuid" lock identity string, built once per process: a host
/// renamed while the app runs must not make its own lock look like another
/// host's (items.id=1028). The UUID eliminates PID-reuse false ownership.
fn process_id() -> String {
    static IDENTITY: OnceLock<String> = OnceLock::new();
    lock_identity(&IDENTITY, || {
        gethostname::gethostname().to_string_lossy().into_owned()
    })
}

fn lock_identity(cell: &OnceLock<String>, host: impl FnOnce() -> String) -> String {
    cell.get_or_init(|| format!("{}:{}:{}", host(), std::process::id(), uuid::Uuid::new_v4()))
        .clone()
}

/// Open a raw SqliteConnection without key or journal configuration.
/// Callers apply key and journal_mode via run_migrations().
async fn open_raw(path: &Path) -> Result<SqliteConnection, MigrationError> {
    // Statement logging off: this connection sends PRAGMA key, which sqlx
    // would otherwise log with the key in it (providers::utils::
    // quiet_connect_options, items.id=629).
    let opts = crate::providers::utils::quiet_connect_options()
        .filename(path)
        .create_if_missing(true)
        // Pinned explicitly rather than left to sqlx's default (items.id=
        // 185/305/352) -- zero behavior change today, removes the latent
        // risk of a future sqlx upgrade or an unpinned connection path
        // silently changing the default this codebase's FK-declared tables
        // (personal_002.sql, outputs_001.sql) rely on.
        .foreign_keys(true);
    Ok(opts.connect().await?)
}

/// Create migration_lock table and seed row atomically under a SAVEPOINT.
/// Safe to call on already-migrated databases — IF NOT EXISTS and
/// INSERT OR IGNORE are no-ops.
/// No COMMIT needed after RELEASE — SAVEPOINT outside a BEGIN is the
/// outermost transaction; RELEASE commits atomically in autocommit mode.
///
/// DB1-3: on a database that already has the table and its row (every open
/// after the first) nothing is written: the check is one autocommit read.
/// The SAVEPOINT below opens a deferred transaction, and one that reads
/// first and then writes gets SQLITE_BUSY at once while another connection
/// holds the write lock (busy_timeout does not apply to that upgrade).
async fn bootstrap_lock_table(conn: &mut SqliteConnection) -> Result<(), MigrationError> {
    let present: Result<Option<(i64,)>, sqlx::Error> =
        sqlx::query_as("SELECT id FROM migration_lock WHERE id = 1")
            .fetch_optional(&mut *conn)
            .await;
    if matches!(present, Ok(Some(_))) {
        return Ok(());
    }

    sqlx::query("SAVEPOINT bootstrap_lock")
        .execute(&mut *conn)
        .await?;

    let result = async {
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS migration_lock (
                id INTEGER PRIMARY KEY CHECK (id = 1),
                locked_at TEXT,
                locked_by TEXT
            )",
        )
        .execute(&mut *conn)
        .await?;
        sqlx::query("INSERT OR IGNORE INTO migration_lock (id) VALUES (1)")
            .execute(&mut *conn)
            .await?;
        Ok::<_, sqlx::Error>(())
    }
    .await;

    match result {
        Ok(()) => {
            sqlx::query("RELEASE bootstrap_lock")
                .execute(&mut *conn)
                .await?;
        }
        Err(e) => {
            rollback_to_and_release(&mut *conn, "bootstrap_lock").await;
            return Err(MigrationError::Sqlx(e));
        }
    }

    Ok(())
}

/// Acquire migration_lock. Returns true if acquired, false if already locked.
/// Uses rows_affected from the UPDATE — atomically confirms this invocation
/// changed the lock state rather than checking ownership after the fact.
/// Predicate guards both columns: protects against a future bug that might
/// leave locked_at=NULL with stale locked_by metadata.
/// No COMMIT needed — autocommit fires immediately after each statement.
///
/// If the row is already held, falls through to try_reclaim_stale_lock() to
/// recover from a holder that crashed before ever calling release_lock().
///
/// `own_file_lock_held` says the caller holds this file's path_lock
/// (migrate_db_file): no other migration of this file can be running in this
/// process, so a row this process's own identity holds was leaked (DB1-1).
async fn acquire_lock_as(
    conn: &mut SqliteConnection,
    own_file_lock_held: bool,
) -> Result<bool, MigrationError> {
    let pid = process_id();
    let result = sqlx::query(
        "UPDATE migration_lock SET locked_at = ?, locked_by = ? \
         WHERE id = 1 AND locked_at IS NULL AND locked_by IS NULL",
    )
    .bind(now())
    .bind(&pid)
    .execute(&mut *conn)
    .await?;

    if result.rows_affected() == 1 {
        return Ok(true);
    }

    try_reclaim_stale_lock(conn, &pid, own_file_lock_held).await
}

#[cfg(test)]
async fn acquire_lock(conn: &mut SqliteConnection) -> Result<bool, MigrationError> {
    acquire_lock_as(conn, false).await
}

/// Whether the holder named by a lock row's `locked_by` ("hostname:pid:uuid")
/// is known not to be migrating now (DB1-1), so its lock can be reclaimed at
/// once instead of after STALE_LOCK_THRESHOLD_SECS:
/// - this process's own identity, when the caller holds the file's path_lock
///   (a dropped open future or a cancelled task leaked it: no live holder);
/// - this host and this pid with another uuid: an earlier process that had
///   our pid, which is gone since we have it now;
/// - this host and a pid that no longer runs.
///
/// Anything else (another host, a pid that still runs, a row that does not
/// parse) is not known to be gone and keeps the age rule.
fn lock_holder_is_gone(locked_by: &str, own_file_lock_held: bool) -> bool {
    if locked_by == process_id() {
        return own_file_lock_held;
    }
    let mut parts = locked_by.rsplitn(3, ':');
    let (Some(_uuid), Some(pid), Some(host)) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    let Ok(pid) = pid.parse::<u32>() else {
        return false;
    };
    if host != gethostname::gethostname().to_string_lossy() {
        return false;
    }
    if pid == std::process::id() {
        return true;
    }
    !pid_is_running(pid)
}

/// Whether a process with this pid exists on this host (a zombie counts as
/// gone). A pid that cannot be looked up counts as running.
fn pid_is_running(pid: u32) -> bool {
    use sysinfo::{Pid, ProcessRefreshKind, ProcessStatus, ProcessesToUpdate, System};
    if pid == 0 {
        return true;
    }
    let target = Pid::from_u32(pid);
    let mut sys = System::new();
    sys.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[target]),
        true,
        ProcessRefreshKind::nothing(),
    );
    sys.process(target)
        .is_some_and(|p| p.status() != ProcessStatus::Zombie)
}

/// If migration_lock is held but locked_at is older than
/// STALE_LOCK_THRESHOLD_SECS, reclaim it -- the holder almost certainly
/// crashed mid-migration without reaching release_lock(). Returns true if
/// this call reclaimed the lock.
///
/// The reclaim UPDATE's WHERE clause pins locked_at to the exact value just
/// read (a compare-and-swap), not to an inequality against a cutoff
/// timestamp string: two lock rows' RFC3339 strings are only safe to compare
/// with `<` when both have the same fractional-second digit count, which
/// chrono's to_rfc3339() (SecondsFormat::AutoSi) does not guarantee. Pinning
/// to the exact previously-read string sidesteps that entirely and still
/// gives the same atomicity guarantee as acquire_lock's own UPDATE: if a
/// second process races this one to reclaim the same stale row, only the
/// first UPDATE to land will affect a row -- the loser's locked_at no longer
/// matches and it simply gets rows_affected() == 0.
async fn try_reclaim_stale_lock(
    conn: &mut SqliteConnection,
    pid: &str,
    own_file_lock_held: bool,
) -> Result<bool, MigrationError> {
    let row: Option<(Option<String>, Option<String>)> =
        sqlx::query_as("SELECT locked_at, locked_by FROM migration_lock WHERE id = 1")
            .fetch_optional(&mut *conn)
            .await?;

    let Some((Some(locked_at), locked_by)) = row else {
        return Ok(false);
    };

    // DB1-1: a holder known to be gone is reclaimed at once, whatever the
    // lock's age. Compare-and-swap on both columns, as below.
    if let Some(holder) = locked_by
        .as_deref()
        .filter(|h| lock_holder_is_gone(h, own_file_lock_held))
    {
        let result = sqlx::query(
            "UPDATE migration_lock SET locked_at = ?, locked_by = ? \
             WHERE id = 1 AND locked_at = ? AND locked_by = ?",
        )
        .bind(now())
        .bind(pid)
        .bind(&locked_at)
        .bind(holder)
        .execute(&mut *conn)
        .await?;
        let reclaimed = result.rows_affected() == 1;
        if reclaimed {
            log::warn!(
                "migration_lock reclaimed at once: its holder ({}) is no longer running \
                 or was this process's own leaked lock. Proceeding as {}.",
                if holder == pid {
                    "this process"
                } else {
                    "an earlier process"
                },
                pid
            );
        }
        return Ok(reclaimed);
    }

    let held_since = match chrono::DateTime::parse_from_rfc3339(&locked_at) {
        Ok(ts) => ts.with_timezone(&chrono::Utc),
        Err(_) => return Ok(false),
    };

    let stale =
        chrono::Utc::now() - held_since > chrono::Duration::seconds(STALE_LOCK_THRESHOLD_SECS);
    if !stale {
        return Ok(false);
    }

    let result = sqlx::query(
        "UPDATE migration_lock SET locked_at = ?, locked_by = ? \
         WHERE id = 1 AND locked_at = ?",
    )
    .bind(now())
    .bind(pid)
    .bind(&locked_at)
    .execute(&mut *conn)
    .await?;

    let reclaimed = result.rows_affected() == 1;
    if reclaimed {
        log::warn!(
            "migration_lock reclaimed: prior holder's lock was acquired at {} \
             (more than {}s ago) and never released -- it likely crashed \
             mid-migration. Proceeding as {}.",
            locked_at,
            STALE_LOCK_THRESHOLD_SECS,
            pid
        );
    }
    Ok(reclaimed)
}

/// Acquire migration_lock, retrying with a short bounded backoff if it's
/// currently held. items.id=391: React 18 StrictMode (frontend/src/main.tsx)
/// double-invokes mount effects in dev builds -- ChatPane's own
/// `listMessages` effect is one of them, and since items.id=384/389 made
/// every DB open call migrate_messages_db/migrate_personal_db
/// unconditionally (previously gated on the file not yet existing), two
/// concurrent opens of the SAME db file now reliably race on this lock:
/// confirmed live, 2026-09-01/02 verification passes ("database is
/// locked" on message loading, "Migration lock held by another process"
/// on the Tier3 dev-force-escalation path -- both are the same race
/// hitting different callers of open_messages_db). Before 384/389 this
/// never mattered: the loser's migration path was skipped entirely once
/// the file already existed, so nothing ever contended for this lock in
/// the same millisecond.
///
/// acquire_lock's own UPDATE is a single atomic statement -- it never
/// blocks, it just reports whether THIS call won. The lock is only ever
/// held for the duration of an in-process migration run (sub-millisecond
/// once a database is already at its latest version, since every
/// already-applied migration is a cheap version-number skip -- see
/// run_pending), so a short bounded retry resolves both this in-process
/// race and genuine cross-process contention (the lock's own
/// "hostname:pid:uuid" identity, this file's header comment, already
/// anticipates the latter) without masking a real stuck lock: exhausting
/// every retry still returns false, same as before, and run_migrations
/// still surfaces MigrationError::Locked's existing "try again in a
/// moment" message in that case.
async fn acquire_lock_with_retry(
    conn: &mut SqliteConnection,
    own_file_lock_held: bool,
) -> Result<bool, MigrationError> {
    const MAX_ATTEMPTS: u32 = 8;
    const INITIAL_DELAY_MS: u64 = 50;
    const MAX_DELAY_MS: u64 = 500;

    let mut delay_ms = INITIAL_DELAY_MS;
    for attempt in 0..MAX_ATTEMPTS {
        if acquire_lock_as(conn, own_file_lock_held).await? {
            return Ok(true);
        }
        if attempt + 1 == MAX_ATTEMPTS {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
        delay_ms = (delay_ms * 2).min(MAX_DELAY_MS);
    }
    Ok(false)
}

/// Release migration_lock unconditionally. A failure is logged at warn, not
/// propagated: the migration result is what the caller needs, and a lock
/// that stays held is reclaimed after STALE_LOCK_THRESHOLD_SECS. (Silently
/// swallowing it hid a real leak -- items.id=585.)
async fn release_lock(conn: &mut SqliteConnection) {
    if let Err(e) =
        sqlx::query("UPDATE migration_lock SET locked_at = NULL, locked_by = NULL WHERE id = 1")
            .execute(&mut *conn)
            .await
    {
        log::warn!("migrations: could not release migration_lock: {e}");
    }
}

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Return true if schema_version table exists in the database at db_path.
/// Opens and closes its own short-lived connection.
/// Returns false if the file does not exist (fast path, no connection opened).
/// Returns false on any error (treated as uninitialised) — mirrors Python behavior.
///
/// key_hex: bare hex bytes only (no x'...' wrapper) — or None for unencrypted.
pub async fn schema_version_exists(db_path: &Path, key_hex: Option<&str>) -> bool {
    if !db_path.exists() {
        return false;
    }
    // The SQLCipher check (items.id=1001) comes before the file is opened.
    let key_pragmas = match key_hex.map(sqlcipher_guard::key_statements).transpose() {
        Ok(p) => p,
        Err(_) => return false,
    };
    let mut conn = match open_raw(db_path).await {
        Ok(c) => c,
        Err(_) => return false,
    };
    // PRAGMA key MUST be the first statement on an encrypted connection.
    for pragma in key_pragmas.iter().flatten() {
        if sqlx::query(pragma).execute(&mut conn).await.is_err() {
            return false;
        }
    }
    let result: Result<Option<(String,)>, _> = sqlx::query_as(
        "SELECT name FROM sqlite_master WHERE type='table' AND name='schema_version'",
    )
    .fetch_optional(&mut conn)
    .await;
    matches!(result, Ok(Some(_)))
}

/// Per-process, in-memory-only "already checked this run" gate for the
/// trailing PRAGMA integrity_check/quick_check in run_pending (items.id=484,
/// Option D approved via items.id=475's Plan Mode investigation,
/// chat_session_handoffs.id=333). Never persisted — resets on every process
/// launch — so a fresh app start (including recovery from a crash or
/// unclean shutdown, exactly when real corruption is most likely) still
/// always checks every file at least once. What this gate removes is the
/// redundant re-scan on every subsequent open of a file THIS process has
/// already opened and verified, which is what made integrity_check fire
/// hundreds of times per session before this change.
///
/// An entry is for the file that passed, not for its path: a file renamed or
/// moved into its place (restored from a backup, say) is a new file and is
/// checked again (items.id=1028). A file overwritten IN PLACE (cp onto it,
/// a write through the same file) keeps its file_identity (device and inode, or
/// volume and file ID, and creation time),
/// so it is not checked again until the next start (items.id=1047, R29-1);
/// overwriting a database the running app holds open is unsafe anyway, and
/// the app's own restore clears these entries (forget_migrated_files_of_user).
static CHECKED_FILES: OnceLock<std::sync::Mutex<HashMap<PathBuf, FileIdentity>>> = OnceLock::new();

fn checked_files() -> &'static std::sync::Mutex<HashMap<PathBuf, FileIdentity>> {
    CHECKED_FILES.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

/// Files whose trailing check FAILED in this process run (DB1-2). A file in
/// this set gets the full integrity_check on every open, so a damaged file
/// keeps failing its opens instead of being skipped on the next one; a file
/// that later passes moves to CHECKED_FILES.
static FAILED_FILES: OnceLock<std::sync::Mutex<HashSet<PathBuf>>> = OnceLock::new();

fn failed_files_set() -> &'static std::sync::Mutex<HashSet<PathBuf>> {
    FAILED_FILES.get_or_init(|| std::sync::Mutex::new(HashSet::new()))
}

/// Whether the file now at `path` passed its check earlier in this process run.
/// A file that cannot be identified never has.
fn already_checked_this_run(path: &Path) -> bool {
    let Some(now) = file_identity(path) else {
        return false;
    };
    checked_files()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(path)
        == Some(&now)
}

/// Whether `path` failed its check earlier in this process run.
fn failed_this_run(path: &Path) -> bool {
    failed_files_set()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .contains(path)
}

/// Record the outcome of `path`'s trailing check (DB1-2). Only a check that
/// returned `ok` marks the file checked; a failed one marks it failed, so
/// later opens run the full check again rather than skipping it. A check
/// that errored before it returned records nothing and runs again next time.
/// The path lock in migrate_db_file serializes the opens of one file, so
/// recording after the check cannot race another open's decision.
fn record_integrity_result(path: &Path, ok: bool) {
    let mut checked = checked_files()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut failed = failed_files_set()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    checked.remove(path);
    if !ok {
        failed.insert(path.to_path_buf());
        return;
    }
    failed.remove(path);
    if let Some(identity) = file_identity(path) {
        checked.insert(path.to_path_buf(), identity);
    }
}

/// Efficiency 1 Fix A: files this process has already migrated, with the identity
/// of the file and the key it was migrated under. migrate_db_file skips a file whose
/// entry still matches: same path, same file on disk (file_identity), same prefix
/// and same key. Never persisted, so a
/// new process migrates (and checks) every file once. A file whose identity cannot be
/// read is never recorded, so it is always migrated.
///
/// Cleared for a user by forget_migrated_files_of_user, which key rotation (and so a
/// restore, which runs as a rotation) calls when it starts and when it ends; a changed
/// key alone already misses, because the key is part of the entry. Moving Day import
/// is not built: when it is, it must call the same function after it replaces files.
static MIGRATED_FILES: OnceLock<std::sync::Mutex<HashMap<PathBuf, MigratedFile>>> = OnceLock::new();

#[derive(Debug, Clone, PartialEq, Eq)]
struct MigratedFile {
    identity: FileIdentity,
    prefix: String,
    /// SHA-256 of the key hex (never the key), or None for an unencrypted file.
    key_digest: Option<[u8; 32]>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileIdentity {
    /// Device and inode on unix; volume serial number and file ID on Windows.
    id: (u64, u128),
    created: Option<std::time::SystemTime>,
}

fn migrated_files() -> &'static std::sync::Mutex<HashMap<PathBuf, MigratedFile>> {
    MIGRATED_FILES.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

/// The identity of the file at `path`, or None when it cannot be read: such a file
/// is never skipped. The creation time alone is not enough (items.id=700): NTFS can
/// give a file renamed into a deleted one's name that file's creation time.
fn file_identity(path: &Path) -> Option<FileIdentity> {
    let meta = std::fs::metadata(path).ok()?;
    Some(FileIdentity {
        id: file_id(path, &meta)?,
        created: meta.created().ok(),
    })
}

#[cfg(unix)]
fn file_id(_path: &Path, meta: &std::fs::Metadata) -> Option<(u64, u128)> {
    use std::os::unix::fs::MetadataExt;
    Some((meta.dev(), meta.ino().into()))
}

/// None where the file system has no file ID to give.
#[cfg(windows)]
fn file_id(path: &Path, _meta: &std::fs::Metadata) -> Option<(u64, u128)> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FileIdInfo, GetFileInformationByHandleEx, FILE_ID_INFO,
    };

    // No access right is asked for: reading the identity needs none, so it cannot
    // collide with how another handle shares the file.
    let file = std::fs::OpenOptions::new().access_mode(0).open(path).ok()?;
    // SAFETY: FILE_ID_INFO is integers only, so all zeroes is a valid value.
    let mut info: FILE_ID_INFO = unsafe { std::mem::zeroed() };
    // SAFETY: the handle is open for the whole call, and the buffer is the one
    // FILE_ID_INFO the information class FileIdInfo writes, with its size.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileIdInfo,
            std::ptr::from_mut(&mut info).cast(),
            std::mem::size_of::<FILE_ID_INFO>() as u32,
        )
    };
    (ok != 0).then(|| {
        (
            info.VolumeSerialNumber,
            u128::from_le_bytes(info.FileId.Identifier),
        )
    })
}

fn migrated_entry(path: &Path, prefix: &str, key_hex: Option<&str>) -> Option<MigratedFile> {
    use sha2::{Digest, Sha256};
    Some(MigratedFile {
        identity: file_identity(path)?,
        prefix: prefix.to_owned(),
        key_digest: key_hex.map(|k| Sha256::digest(k.as_bytes()).into()),
    })
}

/// Whether `path` was migrated earlier in this process and is still the same file
/// under the same key. A file that failed its integrity check is never skipped.
fn already_migrated_this_run(path: &Path, prefix: &str, key_hex: Option<&str>) -> bool {
    if failed_this_run(path) {
        return false;
    }
    let Some(now) = migrated_entry(path, prefix, key_hex) else {
        return false;
    };
    migrated_files()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(path)
        == Some(&now)
}

fn record_migrated(path: &Path, prefix: &str, key_hex: Option<&str>) {
    let mut map = migrated_files()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    match migrated_entry(path, prefix, key_hex) {
        Some(entry) => {
            map.insert(path.to_path_buf(), entry);
        }
        None => {
            map.remove(path);
        }
    }
}

/// Whether an open of `path` succeeded in this process since the user's files
/// were last forgotten.
#[cfg(test)]
pub(crate) fn migrated_this_run_for_test(path: &Path) -> bool {
    migrated_files()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .contains_key(path)
}

/// Efficiency 1 Fix A: forget every file under this user's tree (users/{user_id}/),
/// so the next open of each migrates it again. Key rotation calls it when it starts
/// and when it ends, whatever the outcome.
pub fn forget_migrated_files_of_user(user_id: &str) {
    // items.id=636: an unsafe id has no files here to forget.
    let Ok(root) = crate::persistence::path_segment::user_dir(user_id) else {
        return;
    };
    migrated_files()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .retain(|path, _| !path.starts_with(&root));
}

/// Forgets on creation and again on drop: held for the length of a rotation.
pub struct ForgetMigratedFiles(String);

impl ForgetMigratedFiles {
    pub fn for_user(user_id: &str) -> Self {
        forget_migrated_files_of_user(user_id);
        Self(user_id.to_owned())
    }
}

impl Drop for ForgetMigratedFiles {
    fn drop(&mut self) {
        forget_migrated_files_of_user(&self.0);
    }
}

#[cfg(test)]
pub(crate) fn forget_migrated_for_test(path: &Path) {
    migrated_files()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(path);
}

#[cfg(test)]
fn is_marked_checked_for_test(path: &Path) -> bool {
    already_checked_this_run(path)
}

/// Pure decision for run_pending's trailing consistency check — factored
/// out of the actual PRAGMA execution so the branching itself is directly
/// unit-testable without spinning up a real connection. `Some(true)` means
/// run the full PRAGMA integrity_check; `Some(false)` means run the cheaper
/// PRAGMA quick_check; `None` means skip the check entirely.
///
/// db_path is None for every caller with no real file identity to gate
/// against (this module's and provider_store.rs's :memory:-backed tests,
/// which call the public run_migrations() directly) — those keep the
/// unconditional full check this module always ran before items.id=484.
///
/// DELIBERATELY does not gate on version-parity alone (migrations_applied
/// == 0): that was explicitly rejected during items.id=475's investigation
/// as a real corruption-detection regression, since it would stop catching
/// disk errors, unclean shutdowns, or hardware faults unrelated to schema
/// version — self-hosted software with no ops team watching for silent
/// corruption can't afford that gap. The first-touch-no-migration case
/// still gets quick_check, never a silent skip.
fn integrity_check_decision(
    db_path: Option<&Path>,
    migrations_applied_this_call: u32,
) -> Option<bool> {
    match db_path {
        None => Some(true),
        Some(path) => {
            if failed_this_run(path) {
                // DB1-2: a file that failed its check keeps being checked
                // in full, so it keeps failing until it is sound again.
                Some(true)
            } else if already_checked_this_run(path) {
                None
            } else {
                Some(migrations_applied_this_call > 0)
            }
        }
    }
}

/// items.id=1067 (items.id=261 D1 ruling B): whether run_pending checks the
/// file BEFORE it applies a new version, so a damaged file is reported and
/// keeps its old version instead of being migrated first. Pure, like
/// integrity_check_decision. Asked only when a NEW version is pending (version
/// 1 counts only on a version-0 file), so an ordinary open pays nothing. Runs
/// with no path; on a file that failed a check in this process run; and on a
/// file not yet checked in this run. Skipped only for a file that passed a
/// check earlier in this run (items.id=484's per-process gate).
fn pre_check_decision(db_path: Option<&Path>) -> bool {
    match db_path {
        None => true,
        Some(path) => failed_this_run(path) || !already_checked_this_run(path),
    }
}

/// Apply all pending migrations for the given prefix to conn.
/// PRAGMA key (if provided) is applied before any other operation.
/// Returns number of migrations applied.
///
/// key_hex: bare hex bytes only (no x'...' wrapper) — or None for unencrypted.
pub async fn run_migrations(
    conn: &mut SqliteConnection,
    prefix: &str,
    key_hex: Option<&str>,
) -> Result<u32, MigrationError> {
    run_migrations_at(conn, prefix, key_hex, None).await
}

/// Same as run_migrations, but threads a real db file path through to
/// run_pending's trailing consistency check for the items.id=484 per-
/// process-per-file integrity_check gate (Option D). Only migrate_db_file
/// (below) has genuine file identity to gate against — every other caller
/// goes through the public run_migrations() above with db_path=None, which
/// always runs the full check exactly as this module did before
/// items.id=484.
async fn run_migrations_at(
    conn: &mut SqliteConnection,
    prefix: &str,
    key_hex: Option<&str>,
    db_path: Option<&Path>,
) -> Result<u32, MigrationError> {
    // Always validate manifest — O(19), negligible cost, catches hand-edit errors.
    validate_manifest();
    validate_v1_rerun_safety();

    run_migrations_with_steps(conn, prefix, key_hex, db_path, &get_migration_steps(prefix)).await
}

/// Everything `run_migrations_at` does after manifest validation, over an
/// explicit step list so tests can drive the real key/journal/lock/release
/// wiring with a deliberately failing step.
async fn run_migrations_with_steps(
    conn: &mut SqliteConnection,
    prefix: &str,
    key_hex: Option<&str>,
    db_path: Option<&Path>,
    steps: &[Step],
) -> Result<u32, MigrationError> {
    // PRAGMA key MUST precede journal_mode — non-negotiable (CLAUDE.md).
    if let Some(key) = key_hex {
        for pragma in sqlcipher_guard::key_statements(key)? {
            sqlx::query(&pragma).execute(&mut *conn).await?;
        }
    }

    // items.id=1083 (180-F1): these are the first reads of the file, so a file
    // damaged badly enough fails here, before run_pending's check.
    let locked = open_steps(conn, db_path.is_some())
        .await
        .map_err(|e| damaged_if_corrupt(e, prefix, db_path))?;
    if !locked {
        return Err(MigrationError::Locked);
    }

    let result = run_pending(conn, prefix, db_path, steps).await;
    release_lock(conn).await;
    result
}

/// The journal mode, the busy timeout, the lock table and the lock. False when
/// the lock is held by another process.
async fn open_steps(
    conn: &mut SqliteConnection,
    path_locked: bool,
) -> Result<bool, MigrationError> {
    let network_storage = std::env::var("QR_NETWORK_STORAGE")
        .map(|v| v.to_lowercase() == "true")
        .unwrap_or(false);

    if network_storage {
        sqlx::query("PRAGMA journal_mode=DELETE")
            .execute(&mut *conn)
            .await?;
    } else {
        sqlx::query("PRAGMA journal_mode=WAL")
            .execute(&mut *conn)
            .await?;
    }

    sqlx::query("PRAGMA busy_timeout=5000")
        .execute(&mut *conn)
        .await?;

    bootstrap_lock_table(conn).await?;

    // path_locked: only migrate_db_file passes a path, and it holds the
    // file's path_lock for the whole call.
    acquire_lock_with_retry(conn, path_locked).await
}

/// SQLite's primary result code of `e`, if it is a database error.
fn sqlite_primary_code(e: &MigrationError) -> Option<i32> {
    let MigrationError::Sqlx(sqlx::Error::Database(db)) = e else {
        return None;
    };
    db.code()?.parse::<i32>().ok().map(|code| code & 0xff)
}

/// items.id=1083 (180-F1): SQLITE_CORRUPT (11) raised while the file is first
/// read is the damaged-file answer, recorded as a failed check like the one
/// run_pending gives, and its text goes to the log only. Code 11 only, never
/// SQLITE_NOTADB (26): a wrong key gives 26 on the first read too, and a wrong
/// key must never look like damage (account_files::diagnose tells them apart).
fn damaged_if_corrupt(e: MigrationError, prefix: &str, db_path: Option<&Path>) -> MigrationError {
    if sqlite_primary_code(&e) != Some(11) {
        return e;
    }
    log::warn!("migrations: {prefix} is damaged, found before any version: {e}");
    if let Some(path) = db_path {
        record_integrity_result(path, false);
    }
    damaged_file(prefix)
}

/// A table this codebase has retired but which a v1 schema file still
/// unconditionally (re-)creates on every startup (see the module header's
/// "v1 files always re-run" rule). A single `DROP TABLE IF EXISTS` in a
/// later versioned migration is NOT sufficient to retire such a table: the
/// very next startup's v1 re-run recreates it again via its own
/// `CREATE TABLE IF NOT EXISTS` (and any seed `INSERT OR IGNORE`). This list
/// is swept unconditionally at the end of every `run_pending()` call
/// instead, specifically to counteract that recreation -- not gated on
/// "already applied this version," since the whole point is undoing
/// something v1 may have just redone moments earlier in this exact call.
///
/// items.id=528 Phase 2: discovered via `tier3_providers` (created by
/// shared_001.sql, correctly `DROP`ped once by shared_013.sql, but
/// recreated on every subsequent startup by shared_001.sql's own
/// unconditional v1 re-run -- confirmed the real Garuda shared.db has both
/// `providers` and a resurrected `tier3_providers` with 4 rows) and
/// `context_groups`/`context_group_members` (same pattern, dropped once by
/// shared_017.sql, no reader anywhere). Do NOT "fix" this by editing
/// shared_001.sql/shared_012.sql/shared_013.sql/shared_017.sql directly --
/// 012 `ALTER TABLE`s tier3_providers and 013 copies its rows into
/// providers; both are load-bearing history for real installs, not dead
/// code, and per the "never edit an applied v2+ file" rule are exactly what
/// this mechanism exists to route around rather than touch.
struct RetiredObject {
    prefix: &'static str,
    retired_at_version: u32,
    name: &'static str,
}

/// Order matters within a prefix: a child/member table must be dropped
/// before its parent -- context_group_members has a real
/// `REFERENCES context_groups` foreign key.
static RETIRED_OBJECTS: &[RetiredObject] = &[
    RetiredObject {
        prefix: "shared",
        retired_at_version: 13,
        name: "tier3_providers",
    },
    RetiredObject {
        prefix: "shared",
        retired_at_version: 17,
        name: "context_group_members",
    },
    RetiredObject {
        prefix: "shared",
        retired_at_version: 17,
        name: "context_groups",
    },
];

/// Drops every RETIRED_OBJECTS entry for `prefix` whose retired_at_version
/// has been reached, unconditionally -- see RETIRED_OBJECTS's own doc
/// comment for why this must run every call, not just once. Queries the
/// applied version fresh (not the `current_version` captured before
/// run_pending's own per-version loop ran) so a database catching up from a
/// stale version to the latest in this same call is evaluated against its
/// post-catch-up version, not its pre-call version.
async fn sweep_retired_objects(
    conn: &mut SqliteConnection,
    prefix: &str,
) -> Result<(), sqlx::Error> {
    let applied_version = get_applied_version(conn).await;
    for obj in RETIRED_OBJECTS {
        if obj.prefix == prefix && obj.retired_at_version <= applied_version {
            sqlx::query(&format!("DROP TABLE IF EXISTS {}", obj.name))
                .execute(&mut *conn)
                .await?;
        }
    }
    Ok(())
}

/// The user-facing failure returned for any migration problem. The
/// diagnostic is the underlying error string, for internal use only.
fn migration_failed(prefix: &str, diagnostic: String) -> MigrationError {
    MigrationError::Failed {
        db_path: prefix.to_owned(),
        plain_language: "Quiet Rabbit couldn't finish setting up. \
            Your data is safe."
            .to_owned(),
        diagnostic: Some(diagnostic),
    }
}

/// Set `PRAGMA foreign_keys` and read it back. The pragma is a silent no-op
/// inside a transaction, so a mismatch means the connection was not in
/// autocommit and the step must not proceed as if enforcement were off.
async fn set_foreign_keys(conn: &mut SqliteConnection, on: bool) -> Result<(), sqlx::Error> {
    let pragma = if on {
        "PRAGMA foreign_keys=ON"
    } else {
        "PRAGMA foreign_keys=OFF"
    };
    sqlx::query(pragma).execute(&mut *conn).await?;
    let (current,): (i64,) = sqlx::query_as("PRAGMA foreign_keys")
        .fetch_one(&mut *conn)
        .await?;
    if (current == 1) != on {
        return Err(sqlx::Error::Protocol(format!(
            "PRAGMA foreign_keys did not take effect (wanted {}, got {current})",
            if on { 1 } else { 0 }
        )));
    }
    Ok(())
}

/// Current `PRAGMA foreign_key_check` violations, counted per
/// (child table, parent table, fk id). Counts rather than rowids: a rebuilt
/// table gets new rowids, so a pre-existing violation must not look new.
async fn foreign_key_violation_counts(
    conn: &mut SqliteConnection,
) -> Result<HashMap<(String, String, i64), u32>, sqlx::Error> {
    let rows: Vec<(String, Option<i64>, String, i64)> = sqlx::query_as("PRAGMA foreign_key_check")
        .fetch_all(&mut *conn)
        .await?;
    let mut counts = HashMap::new();
    for (table, _rowid, parent, fkid) in rows {
        *counts.entry((table, parent, fkid)).or_insert(0) += 1;
    }
    Ok(counts)
}

/// Child tables whose violation count grew relative to `baseline`, sorted.
/// Names tables only -- never row values.
async fn new_fk_violation_tables(
    baseline: &HashMap<(String, String, i64), u32>,
    conn: &mut SqliteConnection,
) -> Result<Vec<String>, sqlx::Error> {
    let after = foreign_key_violation_counts(conn).await?;
    let mut tables: Vec<String> = after
        .iter()
        .filter(|(key, n)| **n > baseline.get(*key).copied().unwrap_or(0))
        .map(|((table, _, _), _)| table.clone())
        .collect();
    tables.sort();
    tables.dedup();
    Ok(tables)
}

/// Inner migration loop — runs after lock is acquired.
async fn run_pending(
    conn: &mut SqliteConnection,
    prefix: &str,
    db_path: Option<&Path>,
    steps: &[Step],
) -> Result<u32, MigrationError> {
    let current_version = get_applied_version(conn).await;
    let mut applied: u32 = 0;

    // items.id=1067 (items.id=261 D1 ruling B; D2: here, under the migration
    // lock, before the first SAVEPOINT): a damaged file is reported BEFORE a
    // new version is applied, and keeps its old version. Only when a NEW version
    // is pending (version 1 is new only on a version-0 file), so an open with
    // nothing new pays nothing. A passed pre-check records nothing: the trailing
    // check below still runs as before (D1) and checks what this call wrote.
    let new_version_pending = steps.iter().any(|s| s.version > current_version);
    if new_version_pending
        && pre_check_decision(db_path)
        && !consistency_check(conn, false, prefix).await
    {
        if let Some(path) = db_path {
            record_integrity_result(path, false);
        }
        log::warn!(
            "migrations: {prefix} at v{current_version} failed its check before a new version; \
             nothing was applied"
        );
        return Err(damaged_file(prefix));
    }

    for step in steps {
        let (version, sql) = (step.version, step.sql);
        let already_applied = version <= current_version;
        // v1 schema files are this project's amend-in-place surface (see
        // CLAUDE.md Schema Authoring convention + shared_001.sql's
        // tier3_providers precedent, items.id=228). They are required to
        // consist solely of idempotent statements (enforced by
        // validate_v1_rerun_safety() below), so re-running them on every
        // call is always safe and is how a v1 file amended after a database
        // already recorded version 1 gets picked up without deleting the
        // database. Versions 2+ are real incremental migrations (may
        // contain ALTER TABLE) and must still run exactly once.
        if already_applied && version != 1 {
            continue;
        }

        let savepoint = format!("migration_v{version}");
        let statements = parse_statements(sql);
        // 1-based index of the statement being executed; 0 while outside
        // the statement loop (SAVEPOINT / version bookkeeping / RELEASE).
        // Logged on failure so the log names the failing step.
        let mut statement_index: usize = 0;

        let step_result: Result<(), sqlx::Error> = async {
            // FK-off rebuild migrations (see FK_OFF_MIGRATIONS): enforcement
            // must be off BEFORE the SAVEPOINT opens (it is a no-op inside
            // one), and pre-existing violations are snapshotted so only
            // violations this step introduces can fail it.
            let fk_baseline = if step.fk_off {
                set_foreign_keys(conn, false).await?;
                Some(foreign_key_violation_counts(conn).await?)
            } else {
                None
            };

            sqlx::query(&format!("SAVEPOINT {savepoint}"))
                .execute(&mut *conn)
                .await?;
            // DB1-3: take the write lock with the transaction's FIRST
            // statement. A deferred transaction that reads first (v1's
            // CREATE TABLE IF NOT EXISTS on an existing table only reads)
            // and then writes gets SQLITE_BUSY at once while another
            // connection writes: busy_timeout applies only to a lock taken
            // with no transaction open. This no-op UPDATE is a write, so it
            // waits for the other writer instead. run_migrations_with_steps
            // bootstraps migration_lock and holds its row before any step.
            sqlx::query("UPDATE migration_lock SET locked_by = locked_by WHERE id = 1")
                .execute(&mut *conn)
                .await?;

            for (i, stmt) in statements.iter().enumerate() {
                statement_index = i + 1;
                sqlx::query(stmt).execute(&mut *conn).await?;
            }
            statement_index = 0;

            // Record the applied version inside the SAVEPOINT so that schema
            // content and tracking record commit or rollback atomically.
            // Every current schema file's own trailing INSERT (see SCHEMA
            // AUTHORING convention) already seeds this row with a real
            // applied_at/description as one of the `statements` executed
            // just above -- so this existence check is expected to find a
            // row and skip every time today. It exists as a fallback for
            // the rare file that omits its own seed row: checking first
            // (rather than INSERT OR IGNORE unconditionally) avoids a
            // redundant second INSERT attempt against the same row on
            // every well-formed migration, while still catching the file
            // that forgot to seed itself.
            let already_recorded: Option<(i64,)> =
                sqlx::query_as("SELECT 1 FROM schema_version WHERE version = ?")
                    .bind(version as i64)
                    .fetch_optional(&mut *conn)
                    .await?;

            if already_recorded.is_none() {
                sqlx::query(
                    "INSERT INTO schema_version (version, applied_at, description) \
                     VALUES (?, ?, ?)",
                )
                .bind(version as i64)
                .bind(now())
                .bind(format!("{prefix} v{version}"))
                .execute(&mut *conn)
                .await?;
            }

            // SQLite's documented rebuild procedure: verify before commit.
            if let Some(baseline) = &fk_baseline {
                let tables = new_fk_violation_tables(baseline, conn).await?;
                if !tables.is_empty() {
                    return Err(sqlx::Error::Protocol(format!(
                        "foreign_key_check: migration introduced new violations in: {}",
                        tables.join(", ")
                    )));
                }
            }

            sqlx::query(&format!("RELEASE {savepoint}"))
                .execute(&mut *conn)
                .await?;

            Ok(())
        }
        .await;

        if let Err(e) = &step_result {
            // Prefix, version and statement position only -- never the SQL
            // text or a file path. SQLite constraint errors name the table/
            // constraint, not row values, so `e` carries no user content.
            log::warn!(
                "migrations: {prefix} v{version} failed (statement {statement_index} of {}): {e}",
                statements.len()
            );
            // The rollback undoes the work but leaves the SAVEPOINT (the
            // outermost transaction) open. The helper's RELEASE closes it
            // so the connection is back in autocommit; without it
            // release_lock's UPDATE would be discarded when the connection
            // drops and the lock would leak (items.id=585 D2). Either
            // statement can legitimately fail if the SAVEPOINT statement
            // itself never ran; the helper logs that and carries on.
            rollback_to_and_release(conn, &savepoint).await;
        }

        // Restore enforcement whatever happened above, and only after the
        // SAVEPOINT is closed (the pragma is a no-op inside one).
        if step.fk_off {
            if let Err(re) = set_foreign_keys(conn, true).await {
                log::warn!(
                    "migrations: {prefix} v{version}: could not restore foreign_keys=ON: {re}"
                );
                return Err(migration_failed(prefix, re.to_string()));
            }
        }

        if let Err(e) = step_result {
            return Err(migration_failed(prefix, e.to_string()));
        }

        if !already_applied {
            // items.id=586 rider: a successful migration was previously
            // invisible -- "no error appeared" was the only signal a real
            // apply had happened. `already_applied` already distinguishes
            // a genuinely new application (any version) from v1's own
            // every-startup idempotent re-run, so this doesn't spam the
            // log on every launch.
            log::info!("migrations: {prefix} v{version} applied");
            applied += 1;
        }
    }

    // items.id=528 Phase 2: unconditional every-call sweep, after the
    // per-version loop (which may have just re-created a retired table via
    // a v1 re-run moments ago) and before the trailing consistency check --
    // see RETIRED_OBJECTS's own doc comment.
    if let Err(e) = sweep_retired_objects(conn, prefix).await {
        return Err(migration_failed(prefix, e.to_string()));
    }

    // items.id=484 (Option D): gate the trailing consistency check so a
    // file this process already opened and verified isn't rescanned on
    // every subsequent open — see integrity_check_decision's own doc
    // comment for why this doesn't weaken corruption detection.
    if let Some(full_check) = integrity_check_decision(db_path, applied) {
        let ok = consistency_check(conn, full_check, prefix).await;
        if let Some(path) = db_path {
            record_integrity_result(path, ok);
        }
        if !ok {
            return Err(damaged_file(prefix));
        }
    }

    Ok(applied)
}

/// items.id=1067: the one home of the consistency check, for the trailing check
/// above and the pre-check before a new version (run_pending). `full` runs
/// PRAGMA integrity_check, otherwise PRAGMA quick_check. True only when the
/// pragma answers `ok`.
///
/// D3 (Jason, 2026-12-19): an error the pragma RAISES (SQLITE_CORRUPT or
/// SQLITE_NOTADB on a badly damaged file) counts as a failed check, like one
/// that reports rows. Before this it left through `?` as MigrationError::Sqlx,
/// so the user saw SQLite's own text and the file was not recorded as failed.
/// The raised text goes to the log only.
async fn consistency_check(conn: &mut SqliteConnection, full: bool, prefix: &str) -> bool {
    let pragma = if full {
        "PRAGMA integrity_check"
    } else {
        "PRAGMA quick_check"
    };
    match sqlx::query_as::<_, (String,)>(pragma)
        .fetch_optional(&mut *conn)
        .await
    {
        Ok(Some((answer,))) => answer == "ok",
        Ok(None) => false,
        Err(e) => {
            log::warn!("migrations: {prefix}: {pragma} raised an error: {e}");
            false
        }
    }
}

/// What a failed consistency check returns, the pre-check's and the trailing
/// check's alike, so callers handle both one way.
fn damaged_file(prefix: &str) -> MigrationError {
    MigrationError::Failed {
        db_path: prefix.to_owned(),
        plain_language: "Quiet Rabbit found a problem with its database. \
            Your data may need attention."
            .to_owned(),
        diagnostic: None,
    }
}

// ---------------------------------------------------------------------------
// Data root helper
// ---------------------------------------------------------------------------

/// Returns the QR data root path. Delegates to
/// `providers::utils::get_data_root`, the one resolver (items.id=663): panics
/// if the root was never set.
pub fn get_data_root() -> PathBuf {
    crate::providers::utils::get_data_root()
}

// ---------------------------------------------------------------------------
// Per-file migration serialization
// ---------------------------------------------------------------------------

/// Per-db-file async mutex, created on first use and reused thereafter.
///
/// items.id=391: the real fix for the StrictMode double-mount race
/// (React 18's dev-mode double-invoked mount effects -- see
/// ChatPane.tsx's `listMessages` effect -- calling e.g. migrate_messages_db
/// twice within the same file nearly simultaneously, reliably since
/// items.id=384/389 made every DB open call it unconditionally). This
/// session's first attempt (acquire_lock_with_retry, above) only wrapped
/// the app-level `migration_lock` row check and turned out NOT to be
/// enough: confirmed live (Jason, 2026-09-02) still hitting
/// `(code: 5) database is locked` -- a raw SQLite SQLITE_BUSY, not this
/// module's own `MigrationError::Locked`, meaning the actual contention
/// is happening somewhere earlier/elsewhere in the sequence:
/// bootstrap_lock_table's own CREATE TABLE/SAVEPOINT, or run_pending's
/// per-migration SAVEPOINT (v1 files are ALWAYS re-run in full, even on
/// an already-migrated database -- see run_pending's own comment), or the
/// unconditional trailing `PRAGMA integrity_check` -- none of which
/// acquire_lock_with_retry's loop ever touches. This matters more than it
/// would under WAL: `QR_NETWORK_STORAGE=true` in this dev environment
/// forces `journal_mode=DELETE` for every migration connection regardless
/// of whether that particular file is actually on network storage (the
/// choice is a single global env var, not per-path), and DELETE mode
/// allows only one writer at a time file-wide.
///
/// Retrying around a specific query assumes we know where contention can
/// occur; serializing in-process callers up front doesn't need that
/// assumption and closes the gap for every current and future statement
/// in the sequence at once. This does NOT replace acquire_lock_with_retry
/// -- that still matters for genuine cross-process contention (a second
/// QR process instance, which the lock table's own "hostname:pid:uuid"
/// identity already anticipates and this in-process mutex can't see at
/// all) -- the two are complementary, not redundant.
///
/// A std::sync::Mutex guards the HashMap itself (held only for the brief
/// entry lookup/insert, never across an await); each entry is a
/// tokio::sync::Mutex so a waiting caller yields instead of blocking a
/// worker thread.
///
/// items.id=470: the map stores Weak, not Arc, so it never keeps a path's
/// mutex alive on its own. The only strong reference is the local `lock`
/// binding in migrate_db_file, held for exactly the duration of that one
/// migration (it outlives the `.lock().await` guard, which borrows from
/// it). Once migrate_db_file returns, that Arc drops; if it was the last
/// strong reference, the Mutex<()> is freed immediately -- no sweep, no
/// size threshold, nothing to schedule. The next call for that path finds
/// a dead Weak (upgrade() -> None) and allocates a fresh entry.
///
/// This is race-free for the exact hazard path_lock exists to prevent:
/// the get-or-create-or-replace decision (upgrade attempt, and the insert
/// if it fails) all happens while holding `guard`, a single std::sync::
/// Mutex over the whole map, synchronously with no await in between. A
/// second caller can't observe or act on the map mid-decision -- it either
/// sees the old live entry (and upgrades it, extending the same Arc a
/// migration is currently holding) or sees the just-inserted fresh one.
/// Nothing removes an entry out from under a strong holder: a Weak can
/// only fail to upgrade once every Arc referencing it (including any
/// migration's `lock` local) has already been dropped.
fn path_lock(path: &Path) -> Arc<tokio::sync::Mutex<()>> {
    static PATH_LOCKS: OnceLock<std::sync::Mutex<HashMap<PathBuf, Weak<tokio::sync::Mutex<()>>>>> =
        OnceLock::new();
    let map = PATH_LOCKS.get_or_init(|| std::sync::Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(existing) = guard.get(path).and_then(Weak::upgrade) {
        return existing;
    }
    let fresh = Arc::new(tokio::sync::Mutex::new(()));
    guard.insert(path.to_path_buf(), Arc::downgrade(&fresh));
    fresh
}

/// Shared body for every typed migrate_*_db helper below: ensures the
/// parent directory exists, serializes concurrent in-process callers
/// against this exact file (see path_lock's own doc comment), opens a
/// fresh connection, and runs the migration chain. One place for this
/// sequence rather than each typed helper repeating it (which is also
/// how items.id=391's fix reaches every one of them at once).
async fn migrate_db_file(
    db_path: &Path,
    prefix: &str,
    key_hex: Option<&str>,
) -> Result<u32, MigrationError> {
    // open_raw() below creates the file, so an encrypted database is checked
    // here first: a failed check leaves nothing on disk (items.id=1001).
    if key_hex.is_some() {
        sqlcipher_guard::ensure_sqlcipher()?;
    }
    // items.id=636: the second check, for any path that did not come
    // through a path_segment builder.
    crate::persistence::path_segment::check_db_path(db_path)?;
    std::fs::create_dir_all(db_path.parent().unwrap())?;
    let lock = path_lock(db_path);
    let _guard = lock.lock().await;
    // Efficiency 1 Fix A: a file this process already migrated (same file, same key)
    // is not opened, locked or replayed again. Checked under the path lock, so it
    // never skips a migration that is still running.
    if already_migrated_this_run(db_path, prefix, key_hex) {
        return Ok(0);
    }
    let mut conn = open_raw(db_path).await?;
    let applied = run_migrations_at(&mut conn, prefix, key_hex, Some(db_path)).await;
    // close(), not drop: a dropped connection closes later on its own thread,
    // and Windows refuses to rename a file that is still open (review DB1-8).
    // Closed after a failed migration too.
    if let Err(e) = conn.close().await {
        log::warn!("migrations: closing {} failed: {e}", db_path.display());
    }
    let applied = applied?;
    record_migrated(db_path, prefix, key_hex);
    Ok(applied)
}

// ---------------------------------------------------------------------------
// Typed migration helpers
// ---------------------------------------------------------------------------

/// Migrate instance/shared.db (unencrypted).
pub async fn migrate_shared_db() -> Result<u32, MigrationError> {
    let db_path = get_data_root().join("instance").join("shared.db");
    migrate_db_file(&db_path, "shared", None).await
}

/// Migrate a shared.db at an explicit path (items.id=898: the focus_dev tool migrates a
/// scratch copy and a marked development root without touching the process data root).
#[cfg(any(test, debug_assertions))]
pub(crate) async fn migrate_shared_db_at(db_path: &Path) -> Result<u32, MigrationError> {
    migrate_db_file(db_path, "shared", None).await
}

/// The version of every registered shared schema file (items.id=898: emit-migration picks
/// the next free number and cross-checks it against the schema directory).
#[cfg(any(test, debug_assertions))]
pub(crate) fn shared_schema_versions() -> Vec<u32> {
    SCHEMA_FILES
        .iter()
        .filter(|f| f.prefix == "shared")
        .map(|f| f.version)
        .collect()
}

/// Migrate a user's personal.db (encrypted). key_hex: bare hex bytes only.
pub async fn migrate_personal_db(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
) -> Result<u32, MigrationError> {
    let db_path =
        crate::persistence::path_segment::persona_dir(user_id, persona_id)?.join("personal.db");
    let key = subkeys::db_key_hex(user_id, key_hex, DbPurpose::Personal, persona_id)?;
    migrate_db_file(&db_path, "personal", Some(&key)).await
}

/// Migrate a group's group.db (encrypted). key_hex: bare hex bytes only.
///
/// PATH, deliberately NOT users/{user_id}/personas/{persona_id}/...: per
/// GROUP_DB_DESIGN_20260802.md Section 2.1, group.db is "not part of any
/// individual member's account tree" -- it lives under its own top-level
/// root instead, scoped by (persona_id, group_id) matching
/// GroupKeyRegistry's own key order (auth::registry). No user_id
/// parameter/path segment: group membership is per-Persona, not
/// per-account, and this function's own signature (persona_id, group_id,
/// key_hex) has no user_id to construct one from.
pub async fn migrate_group_db(
    persona_id: &str,
    group_id: &str,
    key_hex: &str,
) -> Result<u32, MigrationError> {
    let db_path =
        crate::persistence::path_segment::group_dir(persona_id, group_id)?.join("group.db");
    migrate_db_file(&db_path, "group", Some(key_hex)).await
}

/// Migrate a user's outputs.db (encrypted). key_hex: bare hex bytes only.
pub async fn migrate_outputs_db(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
) -> Result<u32, MigrationError> {
    let db_path =
        crate::persistence::path_segment::persona_dir(user_id, persona_id)?.join("outputs.db");
    let key = subkeys::db_key_hex(user_id, key_hex, DbPurpose::Outputs, persona_id)?;
    migrate_db_file(&db_path, "outputs", Some(&key)).await
}

/// Migrate a user's messages.db (encrypted). key_hex: bare hex bytes only.
pub async fn migrate_messages_db(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
) -> Result<u32, MigrationError> {
    let db_path =
        crate::persistence::path_segment::persona_dir(user_id, persona_id)?.join("messages.db");
    let key = subkeys::db_key_hex(user_id, key_hex, DbPurpose::Messages, persona_id)?;
    migrate_db_file(&db_path, "messages", Some(&key)).await
}

/// Migrate a VIEW-ONLY persona share's recipient-side read-only cache
/// (encrypted). key_hex: bare hex bytes only.
///
/// PATH shape combines two existing precedents: migrate_keys_db /
/// migrate_tier3_cookies_db already key a per-account (not per-persona) file
/// directly with the account's own master-key hex at
/// users/{user_id}/{name}.db; migrate_group_db already adds a second
/// identifier as an extra path segment. items.id=304 (decisions.id=723): a
/// VIEW-ONLY share never materializes a Persona, so this cannot live under
/// personas/{persona_id}/ the way personal.db does -- it is scoped to
/// (user_id, share_id) instead, encrypted with the same account master key
/// personal.db already uses (no new key derivation, no new KeyRegistry
/// plumbing).
pub async fn migrate_view_cache_db(
    user_id: &str,
    share_id: &str,
    key_hex: &str,
) -> Result<u32, MigrationError> {
    let db_path =
        crate::persistence::path_segment::view_share_dir(user_id, share_id)?.join("view_cache.db");
    let key = subkeys::db_key_hex(user_id, key_hex, DbPurpose::ViewCache, share_id)?;
    migrate_db_file(&db_path, "view_cache", Some(&key)).await
}

/// Migrate a user's integration_keys.db (encrypted). key_hex: bare hex bytes only.
pub async fn migrate_keys_db(user_id: &str, key_hex: &str) -> Result<u32, MigrationError> {
    let db_path = crate::persistence::path_segment::user_dir(user_id)?.join("integration_keys.db");
    let key = subkeys::db_key_hex(
        user_id,
        key_hex,
        DbPurpose::IntegrationKeys,
        subkeys::ACCOUNT_SCOPE,
    )?;
    migrate_db_file(&db_path, "keys", Some(&key)).await
}

/// migrate_keys_db for a caller that already holds the database's own key,
/// derived for an epoch it states (persistence::recovery_confirmation_store).
pub async fn migrate_keys_db_with_key(db_path: &Path, db_key: &str) -> Result<u32, MigrationError> {
    migrate_db_file(db_path, "keys", Some(db_key)).await
}

/// Guards a one-time atomic same-directory rename of a legacy on-disk file
/// against both data loss and accidental overwrite. items.id=528 Phase 2:
/// tier3_cookies.db -> cloud_chat_cookies.db. The same guard shape (new-name
/// -exists check, never-overwrite) is reused in main.rs for the CEF cache
/// directory rename; the `-wal`/`-shm` sidecar check below is specific to
/// SQLite database files and has no cache-directory equivalent.
///
/// - If `new_path` already exists: does nothing (never overwrites -- covers
///   a prior partial/failed rename attempt, or any other reason the
///   destination is already occupied).
/// - If `old_path` doesn't exist: does nothing (fresh install, or an
///   already-completed rename from an earlier call).
/// - If a `-wal`/`-shm` sidecar exists for `old_path` (WAL is the live
///   runtime journal mode unless QR_NETWORK_STORAGE=true forces DELETE
///   mode): skips this call -- uncommitted WAL data hasn't been
///   checkpointed into the main file yet, and a raw rename of just the main
///   file would orphan the sidecars. Logged; every call to
///   migrate_tier3_cookies_db retries this, so a later startup (after a
///   clean shutdown checkpoints the WAL) picks it up automatically.
fn rename_legacy_db_file_if_safe(old_path: &Path, new_path: &Path) {
    if new_path.exists() || !old_path.exists() {
        return;
    }
    for suffix in ["-wal", "-shm"] {
        let mut sidecar = old_path.as_os_str().to_owned();
        sidecar.push(suffix);
        if Path::new(&sidecar).exists() {
            log::warn!(
                "migrations: {old_path:?} has a {suffix} sidecar present -- \
                 skipping rename to {new_path:?} this run (uncommitted WAL \
                 data not yet checkpointed); will retry on a later startup"
            );
            return;
        }
    }
    match std::fs::rename(old_path, new_path) {
        Ok(()) => log::info!("migrations: renamed {old_path:?} -> {new_path:?}"),
        Err(e) => log::warn!("migrations: failed to rename {old_path:?} -> {new_path:?}: {e}"),
    }
}

/// Migrate a user's cloud_chat_cookies.db (encrypted). key_hex: bare hex
/// bytes only. Per-user, not per-persona -- mirrors migrate_keys_db's path
/// shape exactly (items.id=224 resolution, decisions.id=711: cookie
/// identity is keyed by (user, provider), matching KeyRegistry's own
/// user_id-only scoping -- see tier3_cookies_001.sql's own header).
///
/// items.id=528 Phase 2: renamed from tier3_cookies.db. Attempts the
/// one-time atomic rename on every call (see rename_legacy_db_file_if_safe)
/// -- cheap and idempotent once the rename has actually happened (old_path
/// no longer exists, so the guard short-circuits immediately).
pub async fn migrate_tier3_cookies_db(user_id: &str, key_hex: &str) -> Result<u32, MigrationError> {
    let dir = crate::persistence::path_segment::user_dir(user_id)?;
    let old_path = dir.join("tier3_cookies.db");
    let db_path = dir.join("cloud_chat_cookies.db");
    rename_legacy_db_file_if_safe(&old_path, &db_path);
    let key = subkeys::db_key_hex(
        user_id,
        key_hex,
        DbPurpose::CloudCookies,
        subkeys::ACCOUNT_SCOPE,
    )?;
    migrate_db_file(&db_path, "tier3_cookies", Some(&key)).await
}

/// Migrate models/scores.db (unencrypted).
pub async fn migrate_scores_db() -> Result<u32, MigrationError> {
    let db_path = get_data_root().join("models").join("scores.db");
    migrate_db_file(&db_path, "scores", None).await
}

/// Migrate a focus's domain_context.db (encrypted). key_hex: bare hex bytes only.
/// Path is the canonical domain_context_store::get_domain_context_path
/// (items.id=222, items.id=466).
pub async fn migrate_domain_context_db(
    user_id: &str,
    persona_id: &str,
    focus_id: &str,
    key_hex: &str,
) -> Result<u32, MigrationError> {
    let db_path = crate::persistence::domain_context_store::get_domain_context_path(
        user_id, persona_id, focus_id,
    )?;
    let key = subkeys::db_key_hex(
        user_id,
        key_hex,
        DbPurpose::DomainContext,
        &subkeys::scope(&[persona_id, focus_id])?,
    )?;
    migrate_db_file(&db_path, "domain_context", Some(&key)).await
}

/// Migrate a topic's plan_state.db (encrypted). key_hex: bare hex bytes only.
/// Path is the canonical topic_store::get_plan_state_path (items.id=94, items.id=222).
pub async fn migrate_plan_state_db(
    user_id: &str,
    persona_id: &str,
    focus_id: &str,
    topic_id: &str,
    key_hex: &str,
) -> Result<u32, MigrationError> {
    let db_path = crate::persistence::topic_store::get_plan_state_path(
        user_id, persona_id, focus_id, topic_id,
    )?;
    let key = subkeys::db_key_hex(
        user_id,
        key_hex,
        DbPurpose::PlanState,
        &subkeys::scope(&[persona_id, focus_id, topic_id])?,
    )?;
    migrate_db_file(&db_path, "plan_state", Some(&key)).await
}

/// Migrate both focus-level databases in one call.
/// Returns (domain_context_applied, plan_state_applied).
pub async fn migrate_focus_storage(
    user_id: &str,
    persona_id: &str,
    focus_id: &str,
    topic_id: &str,
    key_hex: &str,
) -> Result<(u32, u32), MigrationError> {
    let dc = migrate_domain_context_db(user_id, persona_id, focus_id, key_hex).await?;
    let ps = migrate_plan_state_db(user_id, persona_id, focus_id, topic_id, key_hex).await?;
    Ok((dc, ps))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// items.id=798 (review DB1-8): the migrator's connection is closed, not
    /// left to close later, when migrate_db_file returns.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_migrated_database_is_no_longer_open() {
        let tmp = tempfile::tempdir().unwrap();
        for n in 0..20 {
            let path = tmp.path().join(format!("closed-{n}.db"));
            migrate_db_file(&path, "shared", None).await.unwrap();
            let held = std::fs::read_dir("/proc/self/fd")
                .unwrap()
                .filter_map(|fd| std::fs::read_link(fd.ok()?.path()).ok())
                .any(|target| target.starts_with(tmp.path()));
            assert!(!held, "{} is still open", path.display());
        }
    }

    // -- parse_statements parity tests --------------------------------------

    #[test]
    fn test_parse_simple_statements() {
        let sql = "CREATE TABLE a (id INTEGER);\nCREATE TABLE b (id INTEGER);";
        let stmts = parse_statements(sql);
        assert_eq!(stmts.len(), 2);
        assert_eq!(stmts[0], "CREATE TABLE a (id INTEGER)");
        assert_eq!(stmts[1], "CREATE TABLE b (id INTEGER)");
    }

    #[test]
    fn test_parse_strips_comment_lines() {
        let sql =
            "-- comment\nCREATE TABLE a (id INTEGER);\n-- another\nCREATE TABLE b (id INTEGER);";
        let stmts = parse_statements(sql);
        assert_eq!(stmts.len(), 2);
        assert!(stmts[0].contains("CREATE TABLE a"));
        assert!(stmts[1].contains("CREATE TABLE b"));
    }

    #[test]
    fn test_parse_trigger_block() {
        let sql = "CREATE TRIGGER trg AFTER INSERT ON foo\nBEGIN\n  UPDATE bar SET x = 1;\nEND;";
        let stmts = parse_statements(sql);
        assert_eq!(
            stmts.len(),
            1,
            "trigger must be one statement, got: {:?}",
            stmts
        );
        assert!(stmts[0].contains("CREATE TRIGGER"));
        assert!(stmts[0].contains("END;"));
    }

    #[test]
    fn test_parse_trigger_followed_by_statement() {
        let sql = "CREATE TRIGGER trg AFTER INSERT ON foo\nBEGIN\n  UPDATE bar SET x = 1;\nEND;\nCREATE INDEX idx ON foo(id);";
        let stmts = parse_statements(sql);
        assert_eq!(stmts.len(), 2);
        assert!(stmts[0].contains("CREATE TRIGGER"));
        assert!(stmts[1].contains("CREATE INDEX"));
    }

    #[test]
    fn test_parse_skips_empty_lines() {
        let sql = "\n\nCREATE TABLE a (id INTEGER);\n\n\nCREATE TABLE b (id INTEGER);\n";
        let stmts = parse_statements(sql);
        assert_eq!(stmts.len(), 2);
    }

    #[test]
    fn test_parse_remainder_without_semicolon() {
        let sql = "CREATE TABLE a (id INTEGER);\nCREATE TABLE b (id INTEGER)";
        let stmts = parse_statements(sql);
        assert_eq!(stmts.len(), 2);
        assert_eq!(stmts[1], "CREATE TABLE b (id INTEGER)");
    }

    #[test]
    fn test_parse_empty_input() {
        assert!(parse_statements("").is_empty());
        assert!(parse_statements("-- only a comment").is_empty());
        assert!(parse_statements("\n\n--comment\n").is_empty());
    }

    #[test]
    fn test_parse_all_schema_files_non_empty() {
        // Smoke test: every embedded SQL file must parse to at least one statement.
        // Full Python/Rust golden-vector diff is a follow-up item (Chat-PM log).
        for f in SCHEMA_FILES {
            let stmts = parse_statements(f.sql);
            assert!(
                !stmts.is_empty(),
                "parse_statements produced no statements for {}_{}",
                f.prefix,
                f.version
            );
        }
    }

    // -- validate_manifest --------------------------------------------------

    #[test]
    fn test_manifest_is_valid() {
        validate_manifest();
    }

    #[test]
    fn test_v1_schema_files_are_rerun_safe() {
        validate_v1_rerun_safety();
    }

    #[test]
    #[should_panic(expected = "missing its IF NOT EXISTS guard")]
    fn test_v1_rejects_create_table_missing_if_not_exists() {
        validate_v1_file_rerun_safety("fake", "CREATE TABLE foo (id INTEGER);");
    }

    #[test]
    #[should_panic(expected = "missing its IF NOT EXISTS guard")]
    fn test_v1_rejects_create_index_missing_if_not_exists() {
        validate_v1_file_rerun_safety(
            "fake",
            "CREATE TABLE IF NOT EXISTS foo (id INTEGER);\n\
             CREATE INDEX idx_foo ON foo(id);",
        );
    }

    #[test]
    #[should_panic(expected = "missing its IF NOT EXISTS guard")]
    fn test_v1_rejects_create_trigger_missing_if_not_exists() {
        validate_v1_file_rerun_safety(
            "fake",
            "CREATE TABLE IF NOT EXISTS foo (id INTEGER);\n\
             CREATE TRIGGER trg AFTER INSERT ON foo\nBEGIN\n  \
             INSERT INTO bar(id) VALUES (1);\nEND;",
        );
    }

    #[test]
    #[should_panic(expected = "bare top-level INSERT/UPDATE/DELETE")]
    fn test_v1_rejects_bare_top_level_insert() {
        validate_v1_file_rerun_safety(
            "fake",
            "CREATE TABLE IF NOT EXISTS foo (id INTEGER);\n\
             INSERT INTO foo (id) VALUES (1);",
        );
    }

    #[test]
    #[should_panic(expected = "bare top-level INSERT/UPDATE/DELETE")]
    fn test_v1_rejects_bare_top_level_update() {
        validate_v1_file_rerun_safety(
            "fake",
            "CREATE TABLE IF NOT EXISTS foo (id INTEGER);\n\
             UPDATE foo SET id = 1;",
        );
    }

    #[test]
    #[should_panic(expected = "bare top-level INSERT/UPDATE/DELETE")]
    fn test_v1_rejects_bare_top_level_delete() {
        validate_v1_file_rerun_safety(
            "fake",
            "CREATE TABLE IF NOT EXISTS foo (id INTEGER);\n\
             DELETE FROM foo;",
        );
    }

    #[test]
    fn test_v1_allows_insert_or_ignore_and_trigger_body_dml() {
        // Both real-world patterns already present in the current v1 files
        // (schema_version/instance_config seed rows, and outputs_001.sql's
        // outputs_fts triggers) must keep passing.
        validate_v1_file_rerun_safety(
            "fake",
            "CREATE TABLE IF NOT EXISTS foo (id INTEGER);\n\
             INSERT OR IGNORE INTO foo (id) VALUES (1);\n\
             CREATE TRIGGER IF NOT EXISTS trg AFTER INSERT ON foo\nBEGIN\n  \
             UPDATE foo SET id = 1;\n  DELETE FROM foo WHERE id = 0;\nEND;",
        );
    }

    // -- migration runner integration tests ---------------------------------

    async fn make_test_conn() -> SqliteConnection {
        SqliteConnectOptions::new()
            .filename(":memory:")
            .connect()
            .await
            .expect("in-memory connection failed")
    }

    /// items.id=920: forget shared_044.sql on a fully migrated test database, so
    /// a test that rewinds to an older version can apply it again. The version
    /// row is deleted by the caller's own DELETE.
    async fn drop_shared_044(conn: &mut SqliteConnection) {
        for stmt in [
            "ALTER TABLE focus_settings DROP COLUMN collection_consent",
            "ALTER TABLE focus_settings DROP COLUMN collection_consent_version",
            "ALTER TABLE focuses DROP COLUMN collection_posture",
        ] {
            sqlx::query(stmt).execute(&mut *conn).await.unwrap();
        }
    }

    #[tokio::test]
    async fn sqlite_build_supports_fts5() {
        // Standalone capability probe, independent of ENV_MUTEX/setup(): if the
        // linked SQLite/SQLCipher build lacks SQLITE_ENABLE_FTS5, this fails by
        // itself with a direct error instead of surfacing as a poisoned-mutex
        // cascade through unrelated tests (see outputs_001.sql's outputs_fts table).
        let mut conn = make_test_conn().await;
        sqlx::query("CREATE VIRTUAL TABLE fts5_probe USING fts5(x)")
            .execute(&mut conn)
            .await
            .expect("linked SQLite/SQLCipher build must support FTS5 (SQLITE_ENABLE_FTS5)");
    }

    #[tokio::test]
    async fn test_get_applied_version_empty_db() {
        let mut conn = make_test_conn().await;
        assert_eq!(get_applied_version(&mut conn).await, 0);
    }

    #[tokio::test]
    async fn test_bootstrap_lock_table_idempotent() {
        let mut conn = make_test_conn().await;
        bootstrap_lock_table(&mut conn)
            .await
            .expect("first bootstrap failed");
        bootstrap_lock_table(&mut conn)
            .await
            .expect("second bootstrap must be idempotent");
        let row: Option<(i64,)> = sqlx::query_as("SELECT id FROM migration_lock WHERE id = 1")
            .fetch_optional(&mut conn)
            .await
            .unwrap();
        assert!(row.is_some(), "seed row must exist after bootstrap");
    }

    #[tokio::test]
    async fn test_acquire_and_release_lock() {
        let mut conn = make_test_conn().await;
        bootstrap_lock_table(&mut conn).await.unwrap();
        assert!(
            acquire_lock(&mut conn).await.unwrap(),
            "should acquire free lock"
        );
        assert!(
            !acquire_lock(&mut conn).await.unwrap(),
            "should not acquire already-held lock"
        );
        release_lock(&mut conn).await;
        assert!(
            acquire_lock(&mut conn).await.unwrap(),
            "should acquire after release"
        );
    }

    #[tokio::test]
    async fn test_acquire_lock_reclaims_abandoned_lock_past_staleness_threshold() {
        // items.id=473: simulates a process that acquired the lock and then
        // crashed before ever reaching release_lock() -- the row is left
        // permanently held (locked_at/locked_by both set, no live process
        // behind them). Hand-writes that row shape directly rather than
        // going through acquire_lock(), since the whole point is that no
        // release ever happened.
        let mut conn = make_test_conn().await;
        bootstrap_lock_table(&mut conn).await.unwrap();

        let abandoned_at = (chrono::Utc::now()
            - chrono::Duration::seconds(STALE_LOCK_THRESHOLD_SECS + 60))
        .to_rfc3339();
        sqlx::query("UPDATE migration_lock SET locked_at = ?, locked_by = ? WHERE id = 1")
            .bind(&abandoned_at)
            .bind("dead-host:12345:stale-uuid")
            .execute(&mut conn)
            .await
            .unwrap();

        assert!(
            acquire_lock(&mut conn).await.unwrap(),
            "acquire_lock must reclaim a lock whose locked_at is past the \
             staleness threshold, since no release_lock() call is ever \
             coming for an abandoned row"
        );

        let row: (Option<String>, Option<String>) =
            sqlx::query_as("SELECT locked_at, locked_by FROM migration_lock WHERE id = 1")
                .fetch_one(&mut conn)
                .await
                .unwrap();
        let (locked_at, locked_by) = row;
        assert_ne!(
            locked_at.as_deref(),
            Some(abandoned_at.as_str()),
            "reclaim must stamp a fresh locked_at, not keep the abandoned one"
        );
        assert_eq!(
            locked_by.as_deref(),
            Some(process_id().as_str()),
            "reclaim must record this process as the new holder"
        );

        // Second acquire attempt must now fail -- this process holds the
        // lock it just reclaimed, same as any other successful acquire.
        assert!(
            !acquire_lock(&mut conn).await.unwrap(),
            "lock must be held by this process after reclaiming it"
        );
    }

    #[tokio::test]
    async fn test_acquire_lock_does_not_reclaim_lock_under_staleness_threshold() {
        // Companion regression test for the hazard this feature must not
        // introduce: a lock held by a genuinely still-running migration
        // (locked_at recent, well under the threshold) must NOT be
        // reclaimable, or two processes could migrate the same database
        // concurrently -- exactly what migration_lock exists to prevent.
        let mut conn = make_test_conn().await;
        bootstrap_lock_table(&mut conn).await.unwrap();

        let recently_locked_at = (chrono::Utc::now() - chrono::Duration::seconds(5)).to_rfc3339();
        sqlx::query("UPDATE migration_lock SET locked_at = ?, locked_by = ? WHERE id = 1")
            .bind(&recently_locked_at)
            .bind("live-host:99999:live-uuid")
            .execute(&mut conn)
            .await
            .unwrap();

        assert!(
            !acquire_lock(&mut conn).await.unwrap(),
            "a lock held well under the staleness threshold must not be reclaimed"
        );
    }

    #[tokio::test]
    async fn test_acquire_lock_with_retry_succeeds_after_contender_releases() {
        // items.id=391: regression test for the StrictMode double-mount-
        // effect race (this function's own doc comment) -- two real
        // connections to the SAME on-disk file (a :memory: connection
        // can't model this: each :memory: connection is its own isolated
        // database), one holding the lock while the other retries.
        // Confirms acquire_lock_with_retry actually waits out a transient
        // holder instead of failing on first contact the way plain
        // acquire_lock (test_acquire_and_release_lock above) does.
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        let db_path = tempdir.path().join("lock_retry_test.db");

        let mut conn1 = open_raw(&db_path).await.expect("conn1 open failed");
        bootstrap_lock_table(&mut conn1).await.unwrap();
        assert!(
            acquire_lock(&mut conn1).await.unwrap(),
            "conn1 must win the initial acquire"
        );

        let mut conn2 = open_raw(&db_path).await.expect("conn2 open failed");
        bootstrap_lock_table(&mut conn2).await.unwrap();

        let retry_handle =
            tokio::spawn(async move { acquire_lock_with_retry(&mut conn2, false).await });

        // Give the retry loop a couple of failed attempts before releasing
        // conn1's hold, so this test actually exercises the retry path
        // rather than winning on a lucky first attempt.
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        release_lock(&mut conn1).await;

        let acquired = retry_handle
            .await
            .expect("retry task panicked")
            .expect("acquire_lock_with_retry must not error");
        assert!(
            acquired,
            "conn2 must eventually acquire the lock after conn1 releases"
        );
    }

    #[tokio::test]
    async fn test_concurrent_migrate_calls_to_the_same_file_do_not_race() {
        // items.id=391: reproduces the actual StrictMode double-mount
        // scenario -- two truly concurrent calls into the SAME typed
        // helper (migrate_personal_db, chosen since it already exercises
        // three real migration versions) against the SAME on-disk file,
        // fired via tokio::join! rather than sequenced. Before path_lock
        // (this module's migrate_db_file), this occasionally raced --
        // confirmed live (Jason, 2026-09-02) as a raw SQLITE_BUSY
        // ("(code: 5) database is locked"), not MigrationError::Locked,
        // meaning acquire_lock_with_retry's own fix (which only wraps the
        // app-level lock row -- see test above) doesn't cover it on its
        // own. Forces journal_mode=DELETE via QR_NETWORK_STORAGE=true,
        // matching this dev environment's real config -- WAL's
        // readers-don't-block-writers behavior would mask the bug this
        // test exists to catch.
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let saved_network = std::env::var("QR_NETWORK_STORAGE").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());
        std::env::set_var("QR_NETWORK_STORAGE", "true");

        let user_id = "concurrent-test-user";
        let persona_id = "concurrent-test-persona";

        // Prime the file once so both concurrent calls below hit the
        // "already migrated, v1 always re-runs + trailing integrity_check"
        // path -- the actual steady-state shape of every real ChatPane
        // mount, not a fresh-file race that would resolve differently.
        let primed = migrate_personal_db(user_id, persona_id, TEST_KEY_HEX).await;

        let (r1, r2) = tokio::join!(
            migrate_personal_db(user_id, persona_id, TEST_KEY_HEX),
            migrate_personal_db(user_id, persona_id, TEST_KEY_HEX),
        );

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }
        if let Some(v) = saved_network {
            std::env::set_var("QR_NETWORK_STORAGE", v);
        } else {
            std::env::remove_var("QR_NETWORK_STORAGE");
        }

        primed.expect("priming migration must succeed");
        r1.expect("first concurrent call must not hit a database-locked race");
        r2.expect("second concurrent call must not hit a database-locked race");
    }

    #[test]
    fn test_path_lock_entry_is_reclaimed_once_unused() {
        // items.id=470: path_lock stores Weak, not Arc, specifically so an
        // entry with no active migration doesn't pin its Mutex<()> forever.
        // Drop the only strong reference and confirm the next lookup can't
        // upgrade it -- i.e. the memory is actually freed, not just eligible
        // for some future sweep to find.
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        let db_path = tempdir.path().join("reclaim_test.db");

        let first = path_lock(&db_path);
        let weak = Arc::downgrade(&first);
        drop(first);

        assert!(
            weak.upgrade().is_none(),
            "dropping the only strong ref must free the Mutex<()> immediately, \
             not leave it pinned by the map"
        );
    }

    #[tokio::test]
    async fn test_path_lock_still_serializes_after_a_reclaim_cycle() {
        // items.id=470: the fix must not reopen items.id=391's race. Run one
        // migration to completion (so its Arc drops and the map's Weak goes
        // dead -- a reclaim cycle), THEN start two concurrent migrations
        // against that same path. If the post-cleanup path_lock() ever
        // handed out two different mutexes for the same file, these two
        // calls would race exactly like the pre-items.id=391 bug.
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let saved_network = std::env::var("QR_NETWORK_STORAGE").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());
        std::env::set_var("QR_NETWORK_STORAGE", "true");

        let user_id = "reclaim-cycle-test-user";
        let persona_id = "reclaim-cycle-test-persona";

        // First migration runs and completes, dropping its Arc and leaving
        // a dead Weak behind in PATH_LOCKS for this path.
        let primed = migrate_personal_db(user_id, persona_id, TEST_KEY_HEX).await;

        // Now race two more against the same (already-migrated) file. Each
        // must observe the dead Weak, allocate a fresh Arc, and still
        // serialize against each other via that fresh mutex.
        let (r1, r2) = tokio::join!(
            migrate_personal_db(user_id, persona_id, TEST_KEY_HEX),
            migrate_personal_db(user_id, persona_id, TEST_KEY_HEX),
        );

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }
        if let Some(v) = saved_network {
            std::env::set_var("QR_NETWORK_STORAGE", v);
        } else {
            std::env::remove_var("QR_NETWORK_STORAGE");
        }

        primed.expect("priming migration must succeed");
        r1.expect("first post-reclaim call must not hit a database-locked race");
        r2.expect("second post-reclaim call must not hit a database-locked race");
    }

    // -- items.id=205: auth foundation migration tests ---------------------
    //
    // shared_001.sql was edited directly to its final auth-foundation shape
    // (users/user_salts/user_capabilities) rather than layered on via a
    // separate shared_003.sql rebuild migration (Jason's direction,
    // 2026-08-01, mirroring shared_001.sql's own 2026-07-24 consolidation
    // precedent) -- these tests exercise the resulting schema via
    // run_migrations() itself, not just parse_statements() in isolation.

    #[tokio::test]
    async fn test_shared_migration_applies_cleanly() {
        let mut conn = make_test_conn().await;
        let applied = run_migrations(&mut conn, "shared", None)
            .await
            .expect("shared migration chain must apply cleanly on a fresh db");
        assert_eq!(
            applied, 63,
            "expected all sixty-three shared schema versions to apply"
        );

        let version: (i64,) = sqlx::query_as("SELECT MAX(version) FROM schema_version")
            .fetch_one(&mut conn)
            .await
            .unwrap();
        assert_eq!(version.0, 64);
    }

    /// items.id=708 / items.id=703 / items.id=724: shared_026.sql and
    /// shared_028.sql populate the seeded hosted rows as data. Field-based on
    /// purpose -- names no provider or model (decisions.id=872), so it keeps
    /// holding as rows are added.
    #[tokio::test]
    async fn test_shared_026_hosted_rows_are_complete_data() {
        let mut conn = make_test_conn().await;
        run_migrations(&mut conn, "shared", None).await.unwrap();

        type HostedRow = (String, Option<String>, Option<String>, Option<String>);
        let hosted: Vec<HostedRow> = sqlx::query_as(
            "SELECT id, base_url_template, auth_scheme, models_path \
                 FROM providers WHERE api_dialect IS NOT NULL",
        )
        .fetch_all(&mut conn)
        .await
        .unwrap();
        assert!(
            !hosted.is_empty(),
            "shared_026 must populate seeded hosted rows"
        );

        for (id, base_url, auth, models_path) in hosted {
            assert!(base_url.is_some(), "{id}: base_url_template");
            assert!(auth.is_some(), "{id}: auth_scheme");
            // models_path is NULL where the provider docs show no list
            // endpoint (items.id=724). A path that is set is validated by
            // CallContext::build in test_every_seeded_hosted_route_builds.
            let _ = models_path;

            let defaults: Vec<(String, Option<String>, Option<String>)> = sqlx::query_as(
                "SELECT model_id, pricing, context_window_as_of FROM provider_models \
                 WHERE provider_id = ? AND is_default = 1",
            )
            .bind(&id)
            .fetch_all(&mut conn)
            .await
            .unwrap();
            assert_eq!(defaults.len(), 1, "{id}: exactly one default model");
            let (model_id, pricing, as_of) = &defaults[0];
            assert!(
                !model_id.ends_with("-latest"),
                "{id}: default model must be pinned, not a moving alias"
            );
            assert!(as_of.is_some(), "{id}: context_window_as_of");
            let pricing: serde_json::Value =
                serde_json::from_str(pricing.as_deref().expect("pricing present"))
                    .expect("pricing is valid JSON");
            for key in [
                "input_per_mtok",
                "output_per_mtok",
                "as_of",
                "source_url",
                "source",
            ] {
                assert!(!pricing[key].is_null(), "{id}: pricing.{key}");
            }
        }

        let unprovenanced: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM provider_models WHERE context_window_source IS NULL",
        )
        .fetch_one(&mut conn)
        .await
        .unwrap();
        assert_eq!(
            unprovenanced.0, 0,
            "every remaining model row carries context-window provenance"
        );
    }

    /// items.id=709 (shared_027.sql): the generic hosted client fails closed
    /// without an output token limit, so EVERY seeded hosted model row must
    /// carry one in request_options (items.id=710's cost cap needs a worst-case
    /// output size). Field-based: names no provider or model. Applies to the
    /// rows items.id=724 adds later as well.
    #[tokio::test]
    async fn test_every_seeded_hosted_model_row_carries_a_token_limit() {
        let mut conn = make_test_conn().await;
        run_migrations(&mut conn, "shared", None).await.unwrap();

        let rows: Vec<(String, Option<String>)> = sqlx::query_as(
            "SELECT m.id, m.request_options FROM provider_models m
             JOIN providers p ON p.id = m.provider_id
             WHERE p.api_dialect IS NOT NULL",
        )
        .fetch_all(&mut conn)
        .await
        .unwrap();
        assert!(!rows.is_empty(), "seeded hosted model rows must exist");

        for (id, options) in rows {
            let options: serde_json::Value =
                serde_json::from_str(options.as_deref().unwrap_or("{}"))
                    .unwrap_or_else(|_| panic!("{id}: request_options must be JSON"));
            let limits: Vec<u64> = ["max_completion_tokens", "max_tokens"]
                .iter()
                .filter_map(|k| options.get(*k))
                .filter_map(|v| v.as_u64())
                .collect();
            assert_eq!(
                limits.len(),
                1,
                "{id}: exactly one positive output token limit key is required"
            );
            assert!(limits[0] > 0, "{id}: the token limit must be positive");
        }
    }

    /// items.id=714 (shared_031.sql): the Ollama Cloud row is connected by a
    /// pasted key, keeps its keys page, and nothing else in its acquisition
    /// block moved. Data only: the other rows keep their method.
    #[tokio::test]
    async fn test_ollama_cloud_row_is_guided_paste_after_shared_031() {
        let mut conn = make_test_conn().await;
        run_migrations(&mut conn, "shared", None).await.unwrap();
        let (method, keys_page, auth_url, key_pattern): (
            String,
            String,
            Option<String>,
            Option<String>,
        ) = sqlx::query_as(
            "SELECT json_extract(credential_acquisition, '$.method'), \
                        json_extract(credential_acquisition, '$.keys_page_url'), \
                        json_extract(credential_acquisition, '$.auth_url'), \
                        json_extract(credential_acquisition, '$.key_pattern') \
                 FROM providers WHERE id = 'ollama_cloud'",
        )
        .fetch_one(&mut conn)
        .await
        .unwrap();
        assert_eq!(method, "guided_paste");
        assert_eq!(keys_page, "https://ollama.com/settings/keys");
        assert_eq!((auth_url, key_pattern), (None, None));

        let others: Vec<(String,)> = sqlx::query_as(
            "SELECT json_extract(credential_acquisition, '$.method') FROM providers \
             WHERE id != 'ollama_cloud' AND credential_acquisition IS NOT NULL \
             ORDER BY id",
        )
        .fetch_all(&mut conn)
        .await
        .unwrap();
        assert!(!others.is_empty());
        assert!(
            others.iter().all(|(m,)| m != "local_signin"),
            "no row names the sidecar sign-in any more"
        );
    }

    /// items.id=734 (shared_032.sql): the OpenRouter row gains the exchange URL
    /// and the key-check path; nothing else in its acquisition block moved and
    /// no other row has either field. Field-based apart from the one row the
    /// migration targets by its method.
    #[tokio::test]
    async fn test_oauth_row_gains_exchange_url_and_key_check_path_after_shared_032() {
        let mut conn = make_test_conn().await;
        run_migrations(&mut conn, "shared", None).await.unwrap();
        type Row = (
            String,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
        );
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT id, json_extract(credential_acquisition, '$.method'), \
                        json_extract(credential_acquisition, '$.auth_url'), \
                        json_extract(credential_acquisition, '$.keys_page_url'), \
                        json_extract(credential_acquisition, '$.exchange_url'), \
                        json_extract(credential_acquisition, '$.key_check_path') \
                 FROM providers WHERE credential_acquisition IS NOT NULL ORDER BY id",
        )
        .fetch_all(&mut conn)
        .await
        .unwrap();
        let oauth: Vec<_> = rows
            .iter()
            .filter(|r| r.1.as_deref() == Some("oauth_pkce"))
            .collect();
        assert!(!oauth.is_empty(), "an oauth_pkce row exists");
        let host = |u: &str| {
            reqwest::Url::parse(u)
                .ok()
                .and_then(|u| u.domain().map(str::to_owned))
        };
        for (id, _, auth, keys, exchange, check) in oauth {
            let (auth, keys, exchange) = (
                auth.as_deref().expect("auth_url"),
                keys.as_deref().expect("keys_page_url"),
                exchange
                    .as_deref()
                    .unwrap_or_else(|| panic!("{id}: exchange_url")),
            );
            assert!(exchange.starts_with("https://"), "{id}");
            assert_eq!(host(auth), host(keys), "{id}: auth host = keys host");
            assert_eq!(
                host(exchange),
                host(keys),
                "{id}: exchange host = keys host"
            );
            assert!(check.as_deref().is_some_and(|p| p.starts_with('/')), "{id}");
        }
        for (id, method, _, _, exchange, check) in &rows {
            if method.as_deref() != Some("oauth_pkce") {
                assert_eq!((exchange, check), (&None, &None), "{id}: untouched");
            }
        }
    }

    /// items.id=724: every seeded hosted (provider, model) pair must build a
    /// valid call context -- https base, every `{placeholder}` declared in
    /// user_variables, a models_path (when set) that is a plain path, and
    /// request_options that are a valid object. Field-based, no network.
    #[tokio::test]
    async fn test_every_seeded_hosted_route_builds() {
        use crate::persistence::provider_store::ModelStatus;
        use crate::providers::hosted_call::{CallContext, HostedRoute};

        let mut conn = make_test_conn().await;
        run_migrations(&mut conn, "shared", None).await.unwrap();

        type Row = (
            String,
            String,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
            String,
            Option<String>,
            Option<String>,
        );
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT p.id, p.display_name, p.api_dialect, p.base_url_template, \
                    p.auth_scheme, p.extra_headers, p.models_path, p.user_variables, \
                    m.model_id, m.request_options, p.required_request_options \
             FROM providers p JOIN provider_models m ON m.provider_id = p.id \
             WHERE p.api_dialect IS NOT NULL",
        )
        .fetch_all(&mut conn)
        .await
        .unwrap();
        assert!(
            !rows.is_empty(),
            "seeded hosted (provider, model) pairs must exist"
        );

        let parse = |raw: &Option<String>| {
            raw.as_deref()
                .map(|r| serde_json::from_str::<serde_json::Value>(r).expect("valid JSON"))
        };
        for (
            id,
            name,
            dialect,
            base,
            auth,
            headers,
            models_path,
            vars,
            model_id,
            options,
            required,
        ) in rows
        {
            let user_variables = parse(&vars);
            let mut metadata = serde_json::Map::new();
            if let Some(serde_json::Value::Array(names)) = &user_variables {
                for n in names.iter().filter_map(|n| n.as_str()) {
                    metadata.insert(n.to_owned(), serde_json::json!("fixture-value-1"));
                }
            }
            let route = HostedRoute {
                provider_id: id.clone(),
                display_name: name,
                api_dialect: dialect,
                base_url_template: base,
                auth_scheme: auth,
                extra_headers: parse(&headers),
                models_path,
                user_variables,
                model_id,
                model_status: ModelStatus::Active,
                request_options: parse(&options),
                required_request_options: parse(&required),
            };
            let ctx =
                CallContext::build(&route, "fixture-key", &serde_json::Value::Object(metadata));
            assert!(
                ctx.is_ok(),
                "{id}: seeded route must build: {:?}",
                ctx.err()
            );
        }
    }

    /// items.id=1035 (audit M-5): the addresses CallContext::build expects
    /// (providers::seeded_address, read in memory) are exactly what a shared.db
    /// migrated on disk holds, so no seeded provider is refused.
    #[tokio::test]
    async fn every_seeded_provider_is_anchored() {
        use crate::providers::seeded_address::seeded_service_address;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shared.db");
        migrate_shared_db_at(&path).await.unwrap();
        let mut conn = open_raw(&path).await.unwrap();
        let rows: Vec<(String, Option<String>)> =
            sqlx::query_as("SELECT id, base_url_template FROM providers ORDER BY id")
                .fetch_all(&mut conn)
                .await
                .unwrap();
        assert!(rows.iter().any(|(_, address)| address.is_some()));
        for (id, address) in &rows {
            assert_eq!(
                seeded_service_address(id).unwrap(),
                address.as_deref(),
                "{id}"
            );
        }
        assert_eq!(seeded_service_address("hand_added").unwrap(), None);
    }

    /// items.id=724 / items.id=711: a provider whose documentation_gate
    /// declares required_request_options (a privacy option that must ride on
    /// every request) has the same object in providers.required_request_options
    /// (shared_029.sql, the column the request builder merges), and EVERY one
    /// of its curated model rows agrees with it. Field-based, names no
    /// provider.
    #[tokio::test]
    async fn test_required_request_options_ride_on_every_model_row() {
        fn contains(have: &serde_json::Value, want: &serde_json::Value) -> bool {
            match (have, want) {
                (serde_json::Value::Object(h), serde_json::Value::Object(w)) => w
                    .iter()
                    .all(|(k, v)| h.get(k).is_some_and(|hv| contains(hv, v))),
                _ => have == want,
            }
        }
        let mut conn = make_test_conn().await;
        run_migrations(&mut conn, "shared", None).await.unwrap();

        let providers: Vec<(String, String, Option<String>)> = sqlx::query_as(
            "SELECT id, documentation_gate, required_request_options FROM providers \
             WHERE api_dialect IS NOT NULL",
        )
        .fetch_all(&mut conn)
        .await
        .unwrap();
        let mut checked = 0;
        for (id, gate, column) in providers {
            let gate: serde_json::Value = serde_json::from_str(&gate).expect("gate is JSON");
            let in_gate = gate.get("required_request_options");
            let in_column: Option<serde_json::Value> = column
                .as_deref()
                .map(|c| serde_json::from_str(c).expect("column is JSON"));
            assert_eq!(
                in_gate,
                in_column.as_ref(),
                "{id}: providers.required_request_options must equal the gate's value"
            );
            let Some(required) = in_column else {
                continue;
            };
            let models: Vec<(String, Option<String>)> = sqlx::query_as(
                "SELECT id, request_options FROM provider_models WHERE provider_id = ?",
            )
            .bind(&id)
            .fetch_all(&mut conn)
            .await
            .unwrap();
            assert!(
                !models.is_empty(),
                "{id}: a provider with required options needs a model row"
            );
            for (model, options) in models {
                let options: serde_json::Value =
                    serde_json::from_str(options.as_deref().unwrap_or("{}")).unwrap();
                assert!(
                    contains(&options, &required),
                    "{model}: request_options must carry the provider required options"
                );
                checked += 1;
            }
        }
        assert!(
            checked > 0,
            "at least one provider declares required options"
        );
    }

    /// items.id=711 (decisions.id=875 point 6, spec 8f): every price and every
    /// context window carries provenance and an as-of date. A seeded hosted
    /// model row must say where its context window and its price came from
    /// and when they were read, so the staleness note and the provenance the
    /// model list shows are never empty for curated data. Field-based, names
    /// no provider.
    #[tokio::test]
    async fn test_seeded_hosted_models_carry_price_and_context_provenance() {
        let mut conn = make_test_conn().await;
        run_migrations(&mut conn, "shared", None).await.unwrap();

        type Row = (String, Option<String>, Option<String>, Option<String>);
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT m.id, m.context_window_source, m.context_window_as_of, m.pricing \
             FROM provider_models m JOIN providers p ON p.id = m.provider_id \
             WHERE p.api_dialect IS NOT NULL",
        )
        .fetch_all(&mut conn)
        .await
        .unwrap();
        assert!(!rows.is_empty(), "seeded hosted model rows must exist");
        let date = |s: &str| chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").is_ok();
        for (id, source, as_of, pricing) in rows {
            assert!(
                matches!(source.as_deref(), Some("provider_api" | "curated" | "user")),
                "{id}: context_window_source must be set"
            );
            assert!(
                as_of.as_deref().is_some_and(date),
                "{id}: context_window_as_of must be a date"
            );
            let pricing = pricing.unwrap_or_else(|| panic!("{id}: a curated price is required"));
            let doc: serde_json::Value = serde_json::from_str(&pricing).expect("pricing is JSON");
            assert!(
                matches!(
                    doc["source"].as_str(),
                    Some("provider_api" | "curated" | "user")
                ),
                "{id}: pricing.source must be set"
            );
            assert!(
                doc["as_of"].as_str().is_some_and(date),
                "{id}: pricing.as_of must be a date"
            );
        }
    }

    /// items.id=724 (decisions.id=872 point 4, decisions.id=878): the
    /// provider-level recommendation is for a clean verified posture only,
    /// and the 878 rank order is a strict order. Field-based, names no
    /// provider.
    #[tokio::test]
    async fn test_seeded_hosted_rows_postures_and_ranks() {
        let mut conn = make_test_conn().await;
        run_migrations(&mut conn, "shared", None).await.unwrap();

        type Row = (
            String,
            i64,
            i64,
            i64,
            i64,
            i64,
            i64,
            i64,
            String,
            Option<i64>,
        );
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT id, is_local, is_anonymous, login_required, qr_internal_eligible, \
                    qr_recommended, trains_on_data_by_default, risk_rating, \
                    verification_status, qr_recommendation_rank \
             FROM providers WHERE api_dialect IS NOT NULL",
        )
        .fetch_all(&mut conn)
        .await
        .unwrap();
        assert!(!rows.is_empty());

        let mut ranks = Vec::new();
        for (id, local, anon, login, internal, rec, trains, risk, verification, rank) in rows {
            assert_eq!(local, 0, "{id}: hosted rows are not local");
            assert_eq!(anon, 0, "{id}: hosted rows are not anonymous");
            assert_eq!(login, 1, "{id}: hosted rows require login");
            assert_eq!(
                internal, 0,
                "{id}: hosted rows are not QR-internal eligible"
            );
            if rec == 1 {
                assert_eq!(
                    trains, 0,
                    "{id}: a recommended row must not train by default"
                );
                assert_eq!(
                    risk, 1,
                    "{id}: a recommended row must have the lowest risk rating"
                );
                assert_eq!(
                    verification, "verified",
                    "{id}: a recommended row must be verified"
                );
            }
            ranks.push(rank.unwrap_or_else(|| panic!("{id}: hosted rows carry a rank")));
        }
        let mut sorted = ranks.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), ranks.len(), "hosted ranks must be distinct");
    }

    /// items.id=708: shared_026.sql CHECK constraints reject out-of-range values.
    #[tokio::test]
    async fn test_shared_026_checks_reject_bad_values() {
        let mut conn = make_test_conn().await;
        run_migrations(&mut conn, "shared", None).await.unwrap();

        for stmt in [
            "UPDATE providers SET verification_status = 'bogus'",
            "UPDATE providers SET free_tier = 'not json'",
            "UPDATE provider_models SET output_overhead = 0.5",
            "UPDATE provider_models SET status = 'bogus'",
            "UPDATE provider_models SET context_window_source = 'bogus'",
        ] {
            assert!(
                sqlx::query(stmt).execute(&mut conn).await.is_err(),
                "{stmt} must be rejected by a CHECK"
            );
        }
    }

    #[tokio::test]
    async fn test_shared_migration_creates_pending_group_invitations() {
        // items.id=283: shared_003.sql must load cleanly via a real
        // migration run, not just parse as syntactically valid SQL.
        let mut conn = make_test_conn().await;
        run_migrations(&mut conn, "shared", None).await.unwrap();

        let exists: Option<(String,)> = sqlx::query_as(
            "SELECT name FROM sqlite_master WHERE type='table' AND name='pending_group_invitations'",
        )
        .fetch_optional(&mut conn)
        .await
        .unwrap();
        assert!(
            exists.is_some(),
            "pending_group_invitations table must exist after migration"
        );
    }

    #[tokio::test]
    async fn test_shared_migration_creates_user_sharing_keys() {
        // items.id=289: shared_004.sql must load cleanly via a real
        // migration run, not just parse as syntactically valid SQL.
        let mut conn = make_test_conn().await;
        run_migrations(&mut conn, "shared", None).await.unwrap();

        let exists: Option<(String,)> = sqlx::query_as(
            "SELECT name FROM sqlite_master WHERE type='table' AND name='user_sharing_keys'",
        )
        .fetch_optional(&mut conn)
        .await
        .unwrap();
        assert!(
            exists.is_some(),
            "user_sharing_keys table must exist after migration"
        );
    }

    #[tokio::test]
    async fn run_pending_heals_content_drift_in_stale_v1_database() {
        // Simulates items.id=228: a database that recorded schema_version=1
        // before tier3_providers was added in place to shared_001.sql.
        // Hand-builds the stale shape (schema_version row present,
        // tier3_providers absent) since SCHEMA_FILES is a compile-time
        // static and can't be swapped to an old shared_001.sql revision at
        // test time.
        let mut conn = make_test_conn().await;
        sqlx::query(
            "CREATE TABLE schema_version (
                version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL, description TEXT NOT NULL
            )",
        )
        .execute(&mut conn)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO schema_version (version, applied_at, description) \
             VALUES (1, '2026-01-01T00:00:00Z', 'stale pre-tier3_providers shared v1')",
        )
        .execute(&mut conn)
        .await
        .unwrap();

        let applied = run_migrations(&mut conn, "shared", None)
            .await
            .expect("drift-healing run must succeed");

        assert_eq!(
            applied, 62,
            "shared v2 through v64 should count as newly applied from a stale v1 database"
        );

        // items.id=427: shared_013.sql drops tier3_providers (generalized
        // into providers) -- a stale v1 database heals straight through to
        // the current providers shape, never stopping at the retired table.
        let old_table: Option<(String,)> = sqlx::query_as(
            "SELECT name FROM sqlite_master WHERE type='table' AND name='tier3_providers'",
        )
        .fetch_optional(&mut conn)
        .await
        .unwrap();
        assert!(
            old_table.is_none(),
            "tier3_providers must not survive healing past shared_013.sql -- it's generalized \
             into providers, not left dangling as a second source of truth"
        );

        let exists: Option<(String,)> = sqlx::query_as(
            "SELECT name FROM sqlite_master WHERE type='table' AND name='providers'",
        )
        .fetch_optional(&mut conn)
        .await
        .unwrap();
        assert!(
            exists.is_some(),
            "providers must be healed into a database stale at schema_version=1, \
             without requiring the database to be deleted and recreated"
        );

        let seeded: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM providers")
            .fetch_one(&mut conn)
            .await
            .unwrap();
        assert!(
            seeded.0 > 0,
            "shared_001.sql's seeded provider rows, migrated into providers by shared_013.sql, \
             must also be healed in"
        );
    }

    // -- RETIRED_OBJECTS: tier3_providers/context_groups/context_group_members
    //    must not resurrect (items.id=528 Phase 2) ---------------------------
    //
    // The bug this guards against: v1 schema files re-run on every startup,
    // so a single DROP TABLE IF EXISTS in a later versioned migration is not
    // enough to retire a table a v1 file still unconditionally (re-)creates
    // -- the very next startup's v1 re-run recreates it again. The existing
    // run_pending_heals_content_drift_in_stale_v1_database test above only
    // asserts post-SINGLE-run state, which is exactly what let this bug
    // class go undetected before (tier3_providers correctly absent after
    // one run, then silently back after the next). These tests run the
    // chain TWICE, asserting absence after each run.

    async fn assert_retired_objects_absent(conn: &mut SqliteConnection, context: &str) {
        for table in ["tier3_providers", "context_group_members", "context_groups"] {
            assert!(
                !table_exists(conn, table).await,
                "{table} must not exist ({context})"
            );
        }
    }

    #[tokio::test]
    async fn retired_objects_stay_absent_after_two_runs_on_fresh_db() {
        let mut conn = make_test_conn().await;

        run_migrations(&mut conn, "shared", None)
            .await
            .expect("first run must succeed");
        assert_retired_objects_absent(&mut conn, "after first run on a fresh DB").await;

        let applied_second_run = run_migrations(&mut conn, "shared", None)
            .await
            .expect("second run (simulating the next app startup) must succeed");
        assert_retired_objects_absent(&mut conn, "after second run on a fresh DB").await;
        assert_eq!(
            applied_second_run, 0,
            "nothing should count as newly applied on a second run against an \
             already-fully-migrated database"
        );
    }

    #[tokio::test]
    async fn retired_objects_stay_absent_after_two_runs_on_stale_v1_db() {
        // Same hand-built stale shape as run_pending_heals_content_drift_in_
        // stale_v1_database above: schema_version=1 recorded, none of the
        // real v1 tables actually created (SCHEMA_FILES is a compile-time
        // static and can't be swapped to an old shared_001.sql revision at
        // test time) -- run_pending must heal this all the way through on
        // its own, exactly as a real stale install would experience it.
        let mut conn = make_test_conn().await;
        sqlx::query(
            "CREATE TABLE schema_version (
                version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL, description TEXT NOT NULL
            )",
        )
        .execute(&mut conn)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO schema_version (version, applied_at, description) \
             VALUES (1, '2026-01-01T00:00:00Z', 'stale pre-retirement shared v1')",
        )
        .execute(&mut conn)
        .await
        .unwrap();

        run_migrations(&mut conn, "shared", None)
            .await
            .expect("first healing run must succeed");
        assert_retired_objects_absent(&mut conn, "after first run on a stale-v1 DB").await;

        let applied_second_run = run_migrations(&mut conn, "shared", None)
            .await
            .expect("second run (simulating the next app startup) must succeed");
        assert_retired_objects_absent(&mut conn, "after second run on a stale-v1 DB").await;
        assert_eq!(
            applied_second_run, 0,
            "nothing should count as newly applied on a second run against an \
             already-healed database"
        );

        // Confirm the sweep didn't collaterally damage the tables that
        // replaced the retired ones.
        assert!(table_exists(&mut conn, "providers").await);
    }

    // -- rename_legacy_db_file_if_safe (items.id=528 Phase 2) ----------------

    #[test]
    fn rename_legacy_db_file_renames_when_safe() {
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        let old_path = tempdir.path().join("tier3_cookies.db");
        let new_path = tempdir.path().join("cloud_chat_cookies.db");
        std::fs::write(&old_path, b"fake sqlite content").unwrap();

        rename_legacy_db_file_if_safe(&old_path, &new_path);

        assert!(
            !old_path.exists(),
            "old-named file must be gone after a safe rename"
        );
        assert!(
            new_path.exists(),
            "new-named file must exist after a safe rename"
        );
        assert_eq!(std::fs::read(&new_path).unwrap(), b"fake sqlite content");
    }

    #[test]
    fn rename_legacy_db_file_noop_when_old_absent() {
        // Fresh install, or an already-completed rename from an earlier call.
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        let old_path = tempdir.path().join("tier3_cookies.db");
        let new_path = tempdir.path().join("cloud_chat_cookies.db");

        rename_legacy_db_file_if_safe(&old_path, &new_path);

        assert!(
            !new_path.exists(),
            "nothing to rename -- new path must not appear"
        );
    }

    #[test]
    fn rename_legacy_db_file_never_overwrites_existing_new_path() {
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        let old_path = tempdir.path().join("tier3_cookies.db");
        let new_path = tempdir.path().join("cloud_chat_cookies.db");
        std::fs::write(&old_path, b"old content").unwrap();
        std::fs::write(&new_path, b"already-migrated content").unwrap();

        rename_legacy_db_file_if_safe(&old_path, &new_path);

        assert!(
            old_path.exists(),
            "old-named file must be left alone when the new name is already occupied"
        );
        assert_eq!(
            std::fs::read(&new_path).unwrap(),
            b"already-migrated content",
            "existing new-named file must never be overwritten"
        );
    }

    #[test]
    fn rename_legacy_db_file_skips_when_wal_sidecar_present() {
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        let old_path = tempdir.path().join("tier3_cookies.db");
        let new_path = tempdir.path().join("cloud_chat_cookies.db");
        std::fs::write(&old_path, b"main file content").unwrap();
        std::fs::write(
            tempdir.path().join("tier3_cookies.db-wal"),
            b"uncommitted WAL data",
        )
        .unwrap();

        rename_legacy_db_file_if_safe(&old_path, &new_path);

        assert!(
            old_path.exists(),
            "a -wal sidecar present means uncommitted data -- the rename must be \
             skipped this run rather than orphaning it"
        );
        assert!(
            !new_path.exists(),
            "new-named file must not appear while the rename is skipped"
        );
    }

    #[test]
    fn rename_legacy_db_file_skips_when_shm_sidecar_present() {
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        let old_path = tempdir.path().join("tier3_cookies.db");
        let new_path = tempdir.path().join("cloud_chat_cookies.db");
        std::fs::write(&old_path, b"main file content").unwrap();
        std::fs::write(
            tempdir.path().join("tier3_cookies.db-shm"),
            b"shared memory index",
        )
        .unwrap();

        rename_legacy_db_file_if_safe(&old_path, &new_path);

        assert!(
            old_path.exists(),
            "a -shm sidecar present must also skip the rename"
        );
        assert!(!new_path.exists());
    }

    // -- tier3_provider_cookies -> cloud_chat_provider_cookies rename
    //    (items.id=528 Phase 2) --------------------------------------------

    async fn index_exists(conn: &mut SqliteConnection, index: &str) -> bool {
        let row: Option<(String,)> =
            sqlx::query_as("SELECT name FROM sqlite_master WHERE type='index' AND name = ?")
                .bind(index)
                .fetch_optional(conn)
                .await
                .unwrap();
        row.is_some()
    }

    #[tokio::test]
    async fn tier3_cookies_migration_fresh_db_ends_with_new_table_only() {
        let mut conn = make_test_conn().await;
        run_migrations(&mut conn, "tier3_cookies", None)
            .await
            .expect("migration must apply cleanly to a fresh database");

        assert!(
            table_exists(&mut conn, "cloud_chat_provider_cookies").await,
            "fresh DB must end up with the new-named table"
        );
        assert!(
            !table_exists(&mut conn, "tier3_provider_cookies").await,
            "fresh DB must never have the old-named table at all -- v1 only \
             creates the new name now, and v2's shim (created only if \
             absent) must be dropped again by the same migration pass"
        );
        assert!(
            index_exists(&mut conn, "idx_cloud_chat_provider_cookies_lookup").await,
            "fresh DB's new table must have its lookup index"
        );
    }

    /// Hand-builds the pre-rename shape (schema_version=1, real data under
    /// the old table name) since SCHEMA_FILES is a compile-time static and
    /// can't be swapped to the old tier3_cookies_001.sql revision at test
    /// time -- same technique as run_pending_heals_content_drift_in_stale_
    /// v1_database above.
    async fn seed_stale_tier3_cookies_v1_with_real_data(conn: &mut SqliteConnection) {
        sqlx::query(
            "CREATE TABLE schema_version (
                version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL, description TEXT NOT NULL
            )",
        )
        .execute(&mut *conn)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO schema_version (version, applied_at, description) \
             VALUES (1, '2026-01-01T00:00:00Z', 'stale pre-rename tier3_cookies v1')",
        )
        .execute(&mut *conn)
        .await
        .unwrap();
        sqlx::query(
            "CREATE TABLE tier3_provider_cookies (
                id              TEXT PRIMARY KEY,
                provider_id     TEXT NOT NULL,
                name            TEXT NOT NULL,
                value           TEXT NOT NULL,
                domain          TEXT NOT NULL,
                path            TEXT NOT NULL,
                secure          INTEGER NOT NULL DEFAULT 0,
                httponly        INTEGER NOT NULL DEFAULT 0,
                same_site       INTEGER NOT NULL DEFAULT 0,
                priority        INTEGER NOT NULL DEFAULT 0,
                has_expires     INTEGER NOT NULL DEFAULT 0,
                expires         INTEGER,
                creation        INTEGER NOT NULL,
                last_access     INTEGER NOT NULL,
                updated_at      TEXT NOT NULL,
                UNIQUE (provider_id, domain, path, name)
            )",
        )
        .execute(&mut *conn)
        .await
        .unwrap();
        sqlx::query(
            "CREATE INDEX idx_tier3_provider_cookies_lookup
                ON tier3_provider_cookies (provider_id)",
        )
        .execute(&mut *conn)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO tier3_provider_cookies
                (id, provider_id, name, value, domain, path, secure, httponly,
                 same_site, priority, has_expires, expires, creation,
                 last_access, updated_at)
             VALUES ('cookie-1', 'claude', 'session', 'real-session-value',
                      'claude.ai', '/', 1, 1, 1, 1, 1, 1700000000, 1600000000,
                      1600000000, '2026-01-01T00:00:00Z')",
        )
        .execute(&mut *conn)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn tier3_cookies_migration_heals_stale_v1_with_real_old_named_data() {
        let mut conn = make_test_conn().await;
        seed_stale_tier3_cookies_v1_with_real_data(&mut conn).await;

        run_migrations(&mut conn, "tier3_cookies", None)
            .await
            .expect("healing run must succeed");

        assert!(
            !table_exists(&mut conn, "tier3_provider_cookies").await,
            "old-named table must be dropped once its data is copied across"
        );
        assert!(
            table_exists(&mut conn, "cloud_chat_provider_cookies").await,
            "new-named table must exist after healing a stale v1 database"
        );
        assert!(
            index_exists(&mut conn, "idx_cloud_chat_provider_cookies_lookup").await,
            "new table must have its lookup index after healing"
        );

        let row: (String, String, String) = sqlx::query_as(
            "SELECT id, name, value FROM cloud_chat_provider_cookies WHERE provider_id = 'claude'",
        )
        .fetch_one(&mut conn)
        .await
        .expect("the real cookie row must have been copied across, not dropped");
        assert_eq!(
            row,
            (
                "cookie-1".to_owned(),
                "session".to_owned(),
                "real-session-value".to_owned()
            )
        );
    }

    #[tokio::test]
    async fn tier3_cookies_migration_apply_twice_stays_clean() {
        // items.id=528 Phase 2 regression guard: v1 files re-run on every
        // startup, which is exactly what let tier3_providers/context_groups
        // resurrect on shared.db (see Group 4b/RETIRED_OBJECTS). This proves
        // the tier3_cookies rename does NOT have the same bug -- unlike that
        // case, v1 here was itself amended to the new shape, so its rerun is
        // consistent with the desired end state rather than fighting it.
        let mut conn = make_test_conn().await;
        seed_stale_tier3_cookies_v1_with_real_data(&mut conn).await;

        run_migrations(&mut conn, "tier3_cookies", None)
            .await
            .expect("first run must succeed");
        let applied_second_run = run_migrations(&mut conn, "tier3_cookies", None)
            .await
            .expect("second run (simulating the next app startup) must succeed");

        assert_eq!(
            applied_second_run, 0,
            "nothing should count as newly applied on a second run -- v1 is a \
             no-op re-create (table already exists), v2 already recorded"
        );
        assert!(
            !table_exists(&mut conn, "tier3_provider_cookies").await,
            "old-named table must not be resurrected by v1's second re-run"
        );
        let count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM cloud_chat_provider_cookies")
            .fetch_one(&mut conn)
            .await
            .unwrap();
        assert_eq!(
            count.0, 1,
            "the migrated row must not be duplicated by re-running the chain"
        );
    }

    #[tokio::test]
    async fn test_shared_migration_users_final_shape() {
        // No pre-edit 'builder'-role fixture to migrate from -- shared_001.sql
        // was edited directly (items.id=205), so this asserts the final
        // shape a fresh install actually gets, not a translation step.
        let mut conn = make_test_conn().await;
        run_migrations(&mut conn, "shared", None).await.unwrap();

        sqlx::query(
            "INSERT INTO users (id, display_name, role, is_primary, auth_enabled, created_at) \
             VALUES ('u-test-1', 'Test User', 'user', 1, 1, '2026-01-01T00:00:00Z')",
        )
        .execute(&mut conn)
        .await
        .expect("a 'user'-role row must insert cleanly under the final role CHECK");

        let row: (String, String, i64) = sqlx::query_as(
            "SELECT id, role, idle_timeout_minutes FROM users WHERE id = 'u-test-1'",
        )
        .fetch_one(&mut conn)
        .await
        .unwrap();
        assert_eq!(row.0, "u-test-1");
        assert_eq!(row.1, "user");
        assert_eq!(row.2, 15, "idle_timeout_minutes must default to 15");

        sqlx::query(
            "INSERT INTO user_salts (user_id, salt_hex, created_at) \
             VALUES ('u-test-1', 'deadbeef', '2026-01-01T00:00:00Z')",
        )
        .execute(&mut conn)
        .await
        .unwrap();
        let salt_row: (String, i64, i64, i64) = sqlx::query_as(
            "SELECT kdf_algorithm, kdf_memory_kib, kdf_iterations, kdf_parallelism \
             FROM user_salts WHERE user_id = 'u-test-1'",
        )
        .fetch_one(&mut conn)
        .await
        .unwrap();
        assert_eq!(salt_row.0, "argon2id");
        assert_eq!(salt_row.1, 65536);
        assert_eq!(salt_row.2, 3);
        assert_eq!(salt_row.3, 4);
    }

    #[tokio::test]
    async fn test_shared_migration_creates_user_capabilities() {
        let mut conn = make_test_conn().await;
        run_migrations(&mut conn, "shared", None).await.unwrap();

        let exists: Option<(String,)> = sqlx::query_as(
            "SELECT name FROM sqlite_master WHERE type='table' AND name='user_capabilities'",
        )
        .fetch_optional(&mut conn)
        .await
        .unwrap();
        assert!(
            exists.is_some(),
            "user_capabilities table must exist after migration"
        );
    }

    #[tokio::test]
    async fn test_user_capabilities_rejects_duplicate_account_wide_rows() {
        // Regression test for the NULL-PK gap found and closed this session
        // (items.id=205): SQLite's composite PRIMARY KEY treats each NULL as
        // distinct, so (user_id, persona_id, capability) alone does not
        // prevent two account-wide (persona_id IS NULL) rows for the same
        // (user_id, capability) -- confirms the partial unique index added
        // alongside the table actually closes that gap.
        let mut conn = make_test_conn().await;
        run_migrations(&mut conn, "shared", None).await.unwrap();
        sqlx::query(
            "INSERT INTO users (id, display_name, role, created_at) \
             VALUES ('u-cap-1', 'Cap Test', 'user', '2026-01-01T00:00:00Z')",
        )
        .execute(&mut conn)
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO user_capabilities (user_id, persona_id, capability, allowed, created_at) \
             VALUES ('u-cap-1', NULL, 'create_persona', 0, '2026-01-01T00:00:00Z')",
        )
        .execute(&mut conn)
        .await
        .expect("first account-wide capability row must insert cleanly");

        let dup = sqlx::query(
            "INSERT INTO user_capabilities (user_id, persona_id, capability, allowed, created_at) \
             VALUES ('u-cap-1', NULL, 'create_persona', 1, '2026-01-01T00:00:00Z')",
        )
        .execute(&mut conn)
        .await;
        assert!(
            dup.is_err(),
            "a second account-wide row for the same (user_id, capability) must be rejected \
             by idx_user_capabilities_account_wide -- without it, the composite PK alone \
             would silently allow both rows to coexist"
        );
    }

    #[tokio::test]
    async fn test_shared_migration_users_role_check_rejects_old_values() {
        let mut conn = make_test_conn().await;
        run_migrations(&mut conn, "shared", None).await.unwrap();

        let result = sqlx::query(
            "INSERT INTO users (id, display_name, role, created_at) \
             VALUES ('u-bad', 'Bad Role', 'builder', '2026-01-01T00:00:00Z')",
        )
        .execute(&mut conn)
        .await;
        assert!(
            result.is_err(),
            "old 'builder' role value must be rejected by the new CHECK"
        );
    }

    // -- real on-disk SQLCipher migration tests -----------------------------
    //
    // The tests above all exercise run_migrations() with key_hex=None
    // against :memory:. None of them exercise the encrypted branch, and
    // none of the typed migrate_*_db path-construction helpers are called
    // by any test anywhere in the codebase. These tests close that gap by
    // running the real typed helpers against a real on-disk file under a
    // tempdir-backed QR_DATA_ROOT, following the pattern established in
    // plan_state_store.rs's tests (real migration call, not a hand-
    // bootstrapped dummy table).

    const TEST_KEY_HEX: &str = "deadbeef00112233445566778899aabbccddeeff00112233445566778899aabb";
    const WRONG_KEY_HEX: &str = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";

    /// The subkey the typed migrate_*_db helpers apply for TEST_KEY_HEX.
    fn dk(user_id: &str, purpose: DbPurpose, scope: &str) -> String {
        subkeys::test_key_hex(user_id, TEST_KEY_HEX, purpose, scope)
    }

    /// Opens a verification connection to an already-migrated real file,
    /// applying the key with the same builder shape run_migrations itself
    /// requires (key first, nothing else configured here).
    async fn open_verify_conn(db_path: &Path, key_hex: Option<&str>) -> SqliteConnection {
        let mut opts = SqliteConnectOptions::new()
            .filename(db_path)
            .create_if_missing(false);
        if let Some(key) = key_hex {
            opts = opts.pragma("key", format!("\"x'{key}'\""));
        }
        opts.connect()
            .await
            .expect("verification connection to a real migrated file must open")
    }

    async fn table_exists(conn: &mut SqliteConnection, table: &str) -> bool {
        let row: Option<(String,)> =
            sqlx::query_as("SELECT name FROM sqlite_master WHERE type='table' AND name = ?")
                .bind(table)
                .fetch_optional(conn)
                .await
                .unwrap();
        row.is_some()
    }

    #[tokio::test]
    async fn schema_version_exists_returns_false_for_nonexistent_path() {
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        let db_path = tempdir.path().join("does-not-exist.db");
        assert!(
            !schema_version_exists(&db_path, None).await,
            "a path that doesn't exist must report false without opening a connection"
        );
    }

    #[tokio::test]
    async fn migrate_personal_db_applies_all_three_versions_to_real_encrypted_file() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let user_id = "test-user";
        let persona_id = "test-persona";
        let db_path = tempdir
            .path()
            .join("users")
            .join(user_id)
            .join("personas")
            .join(persona_id)
            .join("personal.db");

        let result = migrate_personal_db(user_id, persona_id, TEST_KEY_HEX).await;

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }

        assert_eq!(
            result.expect("migration must apply cleanly to a real encrypted file"),
            21,
            "personal_001 through personal_021 must all apply in one pass"
        );

        let mut conn = open_verify_conn(
            &db_path,
            Some(&dk(user_id, DbPurpose::Personal, persona_id)),
        )
        .await;
        for table in [
            "entities",
            "entity_facts",
            "voice_profiles",
            "disclosure_log",
            "source_registry",
            "dedup_candidates",
            "document_forks",
            "group_keys",
            "group_fact_sources",
            "persona_floor_consent",
            "document_type_adjustments",
            "custom_document_types",
        ] {
            assert!(
                table_exists(&mut conn, table).await,
                "table {table} must exist after migration to a real encrypted file"
            );
        }

        let columns: Vec<(i64, String, String, i64, Option<String>, i64)> =
            sqlx::query_as("PRAGMA table_info(entities)")
                .fetch_all(&mut conn)
                .await
                .unwrap();
        let column_names: Vec<&str> = columns.iter().map(|c| c.1.as_str()).collect();
        assert!(
            column_names.contains(&"redact_identification"),
            "personal_003's ALTER TABLE must have applied to the real file"
        );
        assert!(
            column_names.contains(&"hide_from_shared_surfaces"),
            "personal_003's ALTER TABLE must have applied to the real file"
        );

        let voice_profile_columns: Vec<(i64, String, String, i64, Option<String>, i64)> =
            sqlx::query_as("PRAGMA table_info(voice_profiles)")
                .fetch_all(&mut conn)
                .await
                .unwrap();
        assert!(
            voice_profile_columns
                .iter()
                .any(|c| c.1 == "modification_state"),
            "personal_007's ALTER TABLE must have applied to the real file"
        );
    }

    #[tokio::test]
    async fn migrate_personal_db_is_idempotent_on_real_file() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let user_id = "test-user";
        let persona_id = "test-persona";

        let first = migrate_personal_db(user_id, persona_id, TEST_KEY_HEX).await;
        let second = migrate_personal_db(user_id, persona_id, TEST_KEY_HEX).await;

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }

        assert_eq!(first.expect("first migration must succeed"), 21);
        assert_eq!(
            second.expect("second migration on an already-migrated real file must not error"),
            0,
            "re-running the migration on an already-migrated real file must be a no-op"
        );
    }

    #[tokio::test]
    async fn migrate_personal_db_rejects_wrong_key_on_real_file() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let user_id = "test-user";
        let persona_id = "test-persona";

        migrate_personal_db(user_id, persona_id, TEST_KEY_HEX)
            .await
            .expect("initial migration with the correct key must succeed");

        let result = migrate_personal_db(user_id, persona_id, WRONG_KEY_HEX).await;

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }

        let err =
            result.expect_err("reopening a real encrypted file with the wrong key must error");
        let msg = err.to_string();
        assert!(
            msg.contains("not a database"),
            "wrong-key error must be classifiable the same way this codebase already \
             classifies it elsewhere (commands/auth.rs, personal_store.rs): {msg}"
        );
    }

    // -- items.id=283: migrate_group_db real on-disk tests --------------------

    #[tokio::test]
    async fn migrate_group_db_applies_to_real_encrypted_file() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let persona_id = "test-persona";
        let group_id = "test-group";
        let db_path = tempdir
            .path()
            .join("groups")
            .join(persona_id)
            .join(group_id)
            .join("group.db");

        let result = migrate_group_db(persona_id, group_id, TEST_KEY_HEX).await;

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }

        assert_eq!(
            result.expect("migration must apply cleanly to a real encrypted file"),
            4,
            "group_001 through group_004 must all apply in one pass"
        );

        let mut conn = open_verify_conn(&db_path, Some(TEST_KEY_HEX)).await;
        for table in [
            "documents",
            "document_permissions",
            "group_facts",
            "group_members",
            "group_roster_state",
            "group_key_successors",
        ] {
            assert!(
                table_exists(&mut conn, table).await,
                "table {table} must exist after migration to a real encrypted file"
            );
        }
    }

    #[tokio::test]
    async fn migrate_group_db_is_idempotent_on_real_file() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let persona_id = "test-persona";
        let group_id = "test-group";

        let first = migrate_group_db(persona_id, group_id, TEST_KEY_HEX).await;
        let second = migrate_group_db(persona_id, group_id, TEST_KEY_HEX).await;

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }

        assert_eq!(first.expect("first migration must succeed"), 4);
        assert_eq!(
            second.expect("second migration on an already-migrated real file must not error"),
            0,
            "re-running the migration on an already-migrated real file must be a no-op"
        );
    }

    #[tokio::test]
    async fn schema_version_exists_true_for_real_encrypted_file_with_correct_key() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let user_id = "test-user";
        let persona_id = "test-persona";
        let db_path = tempdir
            .path()
            .join("users")
            .join(user_id)
            .join("personas")
            .join(persona_id)
            .join("personal.db");

        migrate_personal_db(user_id, persona_id, TEST_KEY_HEX)
            .await
            .expect("migration must succeed");

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }

        assert!(
            schema_version_exists(
                &db_path,
                Some(&dk(user_id, DbPurpose::Personal, persona_id))
            )
            .await
        );
    }

    #[tokio::test]
    async fn schema_version_exists_false_for_real_encrypted_file_with_wrong_key() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let user_id = "test-user";
        let persona_id = "test-persona";
        let db_path = tempdir
            .path()
            .join("users")
            .join(user_id)
            .join("personas")
            .join(persona_id)
            .join("personal.db");

        migrate_personal_db(user_id, persona_id, TEST_KEY_HEX)
            .await
            .expect("migration must succeed");

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }

        assert!(
            !schema_version_exists(&db_path, Some(WRONG_KEY_HEX)).await,
            "the wrong key against a real encrypted file must be swallowed to false, not panic"
        );
    }

    #[tokio::test]
    async fn migrate_outputs_db_applies_to_real_encrypted_file() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let user_id = "test-user";
        let persona_id = "test-persona";
        let db_path = tempdir
            .path()
            .join("users")
            .join(user_id)
            .join("personas")
            .join(persona_id)
            .join("outputs.db");

        let result = migrate_outputs_db(user_id, persona_id, TEST_KEY_HEX).await;

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }

        assert_eq!(
            result.expect("migration must apply cleanly"),
            24,
            "outputs_001 + outputs_002 + outputs_003 + outputs_004 + outputs_005 + \
             outputs_006 + outputs_007 + outputs_008 + outputs_009 + outputs_010 + \
             outputs_011 + outputs_012 + outputs_013 + outputs_014 + outputs_015 + \
             outputs_016 + outputs_017 + outputs_018 + outputs_019 + outputs_020 + outputs_021 + outputs_022 + outputs_023 + outputs_024 \
             must all apply in one pass"
        );

        let mut conn =
            open_verify_conn(&db_path, Some(&dk(user_id, DbPurpose::Outputs, persona_id))).await;
        for table in [
            "outputs",
            "focus_runs",
            "outputs_fts",
            "topics",
            "run_history",
            "focus_run_steps",
        ] {
            assert!(
                table_exists(&mut conn, table).await,
                "table {table} must exist after migration to a real encrypted file"
            );
        }

        let columns: Vec<(i64, String, String, i64, Option<String>, i64)> =
            sqlx::query_as("PRAGMA table_info(extract_confirm_candidates)")
                .fetch_all(&mut conn)
                .await
                .unwrap();
        assert!(
            columns.iter().any(|c| c.1 == "source"),
            "outputs_002's ALTER TABLE must have applied to the real file"
        );

        let focus_run_columns: Vec<(i64, String, String, i64, Option<String>, i64)> =
            sqlx::query_as("PRAGMA table_info(focus_runs)")
                .fetch_all(&mut conn)
                .await
                .unwrap();
        assert!(
            focus_run_columns.iter().any(|c| c.1 == "user_input"),
            "outputs_010's ALTER TABLE must have applied to the real file"
        );

        // Prove the FTS5 trigger fires for real, not just that outputs_fts
        // was created as an empty virtual table.
        sqlx::query(
            "INSERT INTO focus_runs (id, focus_id, started_at) \
             VALUES ('fr-1', 'focus-1', '2026-01-01T00:00:00Z')",
        )
        .execute(&mut conn)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO outputs (id, focus_run_id, output_type, content, created_at, updated_at) \
             VALUES ('out-1', 'fr-1', 'quick_ask', 'hello world', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
        )
        .execute(&mut conn)
        .await
        .unwrap();

        let matched: (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM outputs_fts WHERE outputs_fts MATCH 'hello'")
                .fetch_one(&mut conn)
                .await
                .unwrap();
        assert_eq!(
            matched.0, 1,
            "outputs_fts_insert trigger must index the row on insert into a real encrypted file"
        );
    }

    #[tokio::test]
    async fn migrate_keys_db_applies_to_real_encrypted_file() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let user_id = "test-user";
        let db_path = tempdir
            .path()
            .join("users")
            .join(user_id)
            .join("integration_keys.db");

        let result = migrate_keys_db(user_id, TEST_KEY_HEX).await;

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }

        // items.id=528 Phase 2: keys_002.sql added a second real version
        // (key_type 'tier2' -> 'qr_hosted' rename). items.id=708: keys_003.sql
        // added a third (hosted-provider consent/limits/ledger tables).
        // items.id=710: keys_004.sql added a fourth (unattended-approval flag,
        // ledger settlement columns, rate-limit snapshot table).
        // items.id=711: keys_005.sql added a fifth (per-user live model list
        // tables and the calibration output sample count).
        // items.id=661: keys_006.sql added a sixth (persona registry, provider
        // preference and folder-sync settings moved out of plaintext shared.db).
        // items.id=966: keys_007.sql added a seventh (export events and Persona
        // import aliases).
        // items.id=1061: keys_008.sql added an eighth (user-added library models
        // and model speed). items.id=637: keys_009.sql added a ninth (confirmed
        // recovery phrases). items.id=1038: keys_010.sql added a tenth (sharing
        // identity, checked codes, share keys). items.id=731: keys_011.sql an
        // eleventh (consent per model). items.id=756: keys_012.sql a twelfth and
        // keys_013.sql a thirteenth. items.id=1085: keys_014.sql a fourteenth
        // (the answers to a newer model version).
        assert_eq!(result.expect("migration must apply cleanly"), 14);

        let mut conn = open_verify_conn(
            &db_path,
            Some(&dk(
                user_id,
                DbPurpose::IntegrationKeys,
                subkeys::ACCOUNT_SCOPE,
            )),
        )
        .await;
        assert!(table_exists(&mut conn, "integration_keys").await);
        for table in [
            "provider_consent",
            "provider_limits",
            "provider_usage_ledger",
            "price_overrides",
            "calibration",
            "provider_rate_snapshot",
            "provider_live_models",
            "provider_model_refresh",
            "persona_registry",
            "user_provider_preference",
            "group_sync_settings",
            "persona_share_sync_settings",
            "persona_view_share_settings",
            "user_local_models",
            "model_speed",
            "recovery_confirmations",
            "model_update_choice",
        ] {
            assert!(table_exists(&mut conn, table).await, "{table} must exist");
        }

        let invalid = sqlx::query(
            "INSERT INTO integration_keys \
                (id, provider, key_type, credential_label, credential, auth_type, created_at) \
             VALUES ('k-bad', 'fixture-host', 'qr_hosted', 'fixture-host', 'secret', 'bogus_type', '2026-01-01T00:00:00Z')",
        )
        .execute(&mut conn)
        .await;
        assert!(
            invalid.is_err(),
            "auth_type CHECK must be enforced against a real encrypted file"
        );

        let valid = sqlx::query(
            "INSERT INTO integration_keys \
                (id, provider, key_type, credential_label, credential, auth_type, created_at) \
             VALUES ('k-good', 'fixture-host', 'qr_hosted', 'fixture-host', 'secret', 'api_key', '2026-01-01T00:00:00Z')",
        )
        .execute(&mut conn)
        .await;
        assert!(valid.is_ok(), "a valid auth_type must insert cleanly");
    }

    // items.id=878: shared_039.sql adds three nullable guard columns to
    // focus_block_compositions. SCHEMA_FILES is a compile-time static, so a
    // database that stopped at 038 is hand-built: apply everything, remove what
    // 039 added, and forget its version.
    #[tokio::test]
    async fn shared_039_adds_guard_columns_on_a_fresh_database() {
        let mut conn = make_test_conn().await;
        run_shared_before_wa_rebuild(&mut conn).await;
        let cols: Vec<(String,)> = sqlx::query_as(
            "SELECT name FROM pragma_table_info('focus_block_compositions') \
             WHERE name LIKE 'guard_%' ORDER BY name",
        )
        .fetch_all(&mut conn)
        .await
        .unwrap();
        let cols: Vec<&str> = cols.iter().map(|c| c.0.as_str()).collect();
        assert_eq!(
            cols,
            ["guard_clauses", "guard_op", "guard_value", "guard_var"]
        );
        // Existing seeded rows (Writing Assistant) are unguarded.
        let guarded: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM focus_block_compositions \
             WHERE guard_var IS NOT NULL OR guard_op IS NOT NULL OR guard_value IS NOT NULL",
        )
        .fetch_one(&mut conn)
        .await
        .unwrap();
        assert_eq!(guarded.0, 0);
    }

    #[tokio::test]
    async fn shared_039_applies_to_a_database_already_at_038_and_keeps_its_rows() {
        let mut conn = make_test_conn().await;
        run_shared_before_wa_rebuild(&mut conn).await;
        for col in ["guard_var", "guard_op", "guard_value"] {
            sqlx::query(&format!(
                "ALTER TABLE focus_block_compositions DROP COLUMN {col}"
            ))
            .execute(&mut conn)
            .await
            .unwrap();
        }
        // A database at 038 has none of 039 through 045 (the runner applies
        // what is above its highest recorded version), so forget all seven, and
        // drop the columns 041, 042 and 044 added (045 is a table that its own
        // file re-creates safely).
        for col in ["store_op", "store_target", "store_args", "guard_clauses"] {
            sqlx::query(&format!(
                "ALTER TABLE focus_block_compositions DROP COLUMN {col}"
            ))
            .execute(&mut conn)
            .await
            .unwrap();
        }
        sqlx::query(
            "DELETE FROM schema_version WHERE version IN (39, 40, 41, 42, 43, 44, 45, 46, 47)",
        )
        .execute(&mut conn)
        .await
        .unwrap();
        drop_shared_044(&mut conn).await;
        let before: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM focus_block_compositions")
            .fetch_one(&mut conn)
            .await
            .unwrap();
        assert!(before.0 > 0, "the 038 seed rows are there");

        assert_eq!(run_shared_before_wa_rebuild(&mut conn).await, 9);

        let after: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM focus_block_compositions")
            .fetch_one(&mut conn)
            .await
            .unwrap();
        assert_eq!(after.0, before.0, "existing rows survive");
        let cols: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM pragma_table_info('focus_block_compositions') \
             WHERE name LIKE 'guard_%'",
        )
        .fetch_one(&mut conn)
        .await
        .unwrap();
        assert_eq!(cols.0, 4);
        let v: (i64,) = sqlx::query_as("SELECT MAX(version) FROM schema_version")
            .fetch_one(&mut conn)
            .await
            .unwrap();
        assert_eq!(v.0, 47);
    }

    // items.id=879: shared_040.sql repairs the applied Writing Assistant
    // draft_writing seed row with a declared_inputs key and nothing else.
    async fn wa_draft_customization(conn: &mut sqlx::SqliteConnection) -> serde_json::Value {
        let raw: String = sqlx::query_scalar(
            "SELECT customization FROM focus_block_customization \
             WHERE id = 'writing-assistant:draft_writing:default'",
        )
        .fetch_one(conn)
        .await
        .unwrap();
        serde_json::from_str(&raw).unwrap()
    }

    #[tokio::test]
    async fn shared_040_declares_the_draft_writing_inputs_on_a_fresh_database() {
        let mut conn = make_test_conn().await;
        run_shared_before_wa_rebuild(&mut conn).await;
        let c = wa_draft_customization(&mut conn).await;
        assert_eq!(
            c["declared_inputs"],
            serde_json::json!(["user_input", "voice_analysis_output", "voice_profile"])
        );
        // Data only: no other draft_writing key moved, and no other row gained one.
        assert_eq!(c["routing_tier"], 2);
        assert_eq!(c["output_var"], "draft_output");
        assert!(c["prompt_template"]
            .as_str()
            .unwrap()
            .contains("{user_input}"));
        let others: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM focus_block_customization \
             WHERE customization LIKE '%declared_inputs%' \
               AND id <> 'writing-assistant:draft_writing:default'",
        )
        .fetch_one(&mut conn)
        .await
        .unwrap();
        assert_eq!(others.0, 0);
    }

    #[tokio::test]
    async fn shared_040_applies_to_a_database_already_at_039_and_changes_one_row() {
        let mut conn = make_test_conn().await;
        run_shared_before_wa_rebuild(&mut conn).await;
        // Hand-build the 039 state: the seeded row as shared_038 wrote it.
        let fixed = wa_draft_customization(&mut conn).await;
        sqlx::query(
            "UPDATE focus_block_customization \
             SET customization = json_remove(customization, '$.declared_inputs') \
             WHERE id = 'writing-assistant:draft_writing:default'",
        )
        .execute(&mut conn)
        .await
        .unwrap();
        // A database at 039 has none of 040, 041 and 042: forget them and drop
        // the columns 041 and 042 added.
        for col in ["store_op", "store_target", "store_args", "guard_clauses"] {
            sqlx::query(&format!(
                "ALTER TABLE focus_block_compositions DROP COLUMN {col}"
            ))
            .execute(&mut conn)
            .await
            .unwrap();
        }
        sqlx::query("DELETE FROM schema_version WHERE version IN (40, 41, 42, 43, 44, 45, 46, 47)")
            .execute(&mut conn)
            .await
            .unwrap();
        drop_shared_044(&mut conn).await;
        let before = wa_draft_customization(&mut conn).await;
        assert!(before.get("declared_inputs").is_none());
        let rows_before: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM focus_block_customization")
            .fetch_one(&mut conn)
            .await
            .unwrap();

        assert_eq!(run_shared_before_wa_rebuild(&mut conn).await, 8);

        assert_eq!(wa_draft_customization(&mut conn).await, fixed);
        let rows_after: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM focus_block_customization")
            .fetch_one(&mut conn)
            .await
            .unwrap();
        assert_eq!(rows_after.0, rows_before.0, "no row added or removed");
        let v: (i64,) = sqlx::query_as("SELECT MAX(version) FROM schema_version")
            .fetch_one(&mut conn)
            .await
            .unwrap();
        assert_eq!(v.0, 47);
    }

    // items.id=887: shared_041.sql adds three nullable store-writer columns to
    // focus_block_compositions. Same hand-built older database as the 039 test.
    #[tokio::test]
    async fn shared_041_adds_store_op_columns_on_a_fresh_database_all_null() {
        let mut conn = make_test_conn().await;
        run_shared_before_wa_rebuild(&mut conn).await;
        let cols: Vec<(String, i64)> = sqlx::query_as(
            "SELECT name, \"notnull\" FROM pragma_table_info('focus_block_compositions') \
             WHERE name LIKE 'store_%' ORDER BY name",
        )
        .fetch_all(&mut conn)
        .await
        .unwrap();
        assert_eq!(
            cols,
            [
                ("store_args".to_owned(), 0),
                ("store_op".to_owned(), 0),
                ("store_target".to_owned(), 0)
            ]
        );
        // Every seeded row (Writing Assistant) is not a store writer, and there is
        // no CHECK on store_op: the LOAD validator is the gate.
        let writers: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM focus_block_compositions \
             WHERE store_op IS NOT NULL OR store_target IS NOT NULL OR store_args IS NOT NULL",
        )
        .fetch_one(&mut conn)
        .await
        .unwrap();
        assert_eq!(writers.0, 0);
        let v: (i64,) = sqlx::query_as("SELECT MAX(version) FROM schema_version")
            .fetch_one(&mut conn)
            .await
            .unwrap();
        assert_eq!(v.0, 47);
    }

    #[tokio::test]
    async fn shared_041_applies_to_a_database_already_at_040_and_keeps_its_rows() {
        let mut conn = make_test_conn().await;
        run_shared_before_wa_rebuild(&mut conn).await;
        // A database at 040 has neither 041 nor 042.
        for col in ["store_op", "store_target", "store_args", "guard_clauses"] {
            sqlx::query(&format!(
                "ALTER TABLE focus_block_compositions DROP COLUMN {col}"
            ))
            .execute(&mut conn)
            .await
            .unwrap();
        }
        sqlx::query("DELETE FROM schema_version WHERE version IN (41, 42, 43, 44, 45, 46, 47)")
            .execute(&mut conn)
            .await
            .unwrap();
        drop_shared_044(&mut conn).await;
        let before: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM focus_block_compositions")
            .fetch_one(&mut conn)
            .await
            .unwrap();
        assert!(before.0 > 0, "the seed rows are there");

        assert_eq!(run_shared_before_wa_rebuild(&mut conn).await, 7);

        let after: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM focus_block_compositions")
            .fetch_one(&mut conn)
            .await
            .unwrap();
        assert_eq!(after.0, before.0, "existing rows survive");
        let cols: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM pragma_table_info('focus_block_compositions') \
             WHERE name LIKE 'store_%'",
        )
        .fetch_one(&mut conn)
        .await
        .unwrap();
        assert_eq!(cols.0, 3);
        let v: (i64,) = sqlx::query_as("SELECT MAX(version) FROM schema_version")
            .fetch_one(&mut conn)
            .await
            .unwrap();
        assert_eq!(v.0, 47);
    }

    // items.id=889: shared_042.sql adds one nullable clause-list column to
    // focus_block_compositions. The single guard columns of 039 are untouched.
    #[tokio::test]
    async fn shared_042_adds_guard_clauses_on_a_fresh_database_all_null() {
        let mut conn = make_test_conn().await;
        run_shared_before_wa_rebuild(&mut conn).await;
        let cols: Vec<(String, i64)> = sqlx::query_as(
            "SELECT name, \"notnull\" FROM pragma_table_info('focus_block_compositions') \
             WHERE name LIKE 'guard_%' ORDER BY name",
        )
        .fetch_all(&mut conn)
        .await
        .unwrap();
        assert_eq!(
            cols,
            [
                ("guard_clauses".to_owned(), 0),
                ("guard_op".to_owned(), 0),
                ("guard_value".to_owned(), 0),
                ("guard_var".to_owned(), 0)
            ]
        );
        // No seeded row carries a clause list, and there is no CHECK: the LOAD
        // validator is the gate.
        let with: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM focus_block_compositions WHERE guard_clauses IS NOT NULL",
        )
        .fetch_one(&mut conn)
        .await
        .unwrap();
        assert_eq!(with.0, 0);
    }

    #[tokio::test]
    async fn shared_042_applies_to_a_database_already_at_041_and_keeps_its_rows() {
        let mut conn = make_test_conn().await;
        run_shared_before_wa_rebuild(&mut conn).await;
        sqlx::query("ALTER TABLE focus_block_compositions DROP COLUMN guard_clauses")
            .execute(&mut conn)
            .await
            .unwrap();
        sqlx::query("DELETE FROM schema_version WHERE version IN (42, 43, 44, 45, 46, 47)")
            .execute(&mut conn)
            .await
            .unwrap();
        drop_shared_044(&mut conn).await;
        let before: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM focus_block_compositions")
            .fetch_one(&mut conn)
            .await
            .unwrap();
        assert!(before.0 > 0, "the seed rows are there");

        assert_eq!(run_shared_before_wa_rebuild(&mut conn).await, 6);

        let after: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM focus_block_compositions")
            .fetch_one(&mut conn)
            .await
            .unwrap();
        assert_eq!(after.0, before.0, "existing rows survive");
        let cols: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM pragma_table_info('focus_block_compositions') \
             WHERE name = 'guard_clauses'",
        )
        .fetch_one(&mut conn)
        .await
        .unwrap();
        assert_eq!(cols.0, 1);
        let v: (i64,) = sqlx::query_as("SELECT MAX(version) FROM schema_version")
            .fetch_one(&mut conn)
            .await
            .unwrap();
        assert_eq!(v.0, 47);
    }

    // items.id=661: keys_006.sql and personal_009.sql are additive, so they
    // must reach a database that was created before they existed. SCHEMA_FILES
    // is a compile-time static, so the older database is hand-built: apply
    // everything, then remove what the new file added and forget its version.
    /// items.id=661: shared_008.sql no longer adds a column, but versions must
    /// stay contiguous. Every version 1..=47 must have its row, 8 included,
    /// recorded by the file's own INSERT.
    #[tokio::test]
    async fn every_shared_version_is_recorded_including_the_no_column_shared_008() {
        let mut conn = make_test_conn().await;
        run_migrations(&mut conn, "shared", None).await.unwrap();
        let versions: Vec<(i64,)> =
            sqlx::query_as("SELECT version FROM schema_version ORDER BY version")
                .fetch_all(&mut conn)
                .await
                .unwrap();
        let versions: Vec<i64> = versions.into_iter().map(|v| v.0).collect();
        assert_eq!(
            versions,
            (1..=58).chain([60, 61, 62, 63, 64]).collect::<Vec<i64>>()
        );
        let description: String =
            sqlx::query_scalar("SELECT description FROM schema_version WHERE version = 8")
                .fetch_one(&mut conn)
                .await
                .unwrap();
        assert!(
            description.starts_with("items.id=302"),
            "version 8 is recorded by shared_008.sql's own row, not the runner fallback: \
             {description}"
        );
    }

    #[tokio::test]
    async fn keys_006_applies_on_top_of_a_keys_005_database() {
        let mut conn = make_test_conn().await;
        let _ = run_migrations(&mut conn, "keys", None).await.unwrap();

        // Back to the shape of version 5: everything above it undone.
        exec_all(
            &mut conn,
            &[
                "ALTER TABLE provider_consent DROP COLUMN consented_document",
                "ALTER TABLE provider_consent DROP COLUMN model_id",
                "DROP TABLE model_baseline",
                "DROP TABLE model_followed",
            ],
        )
        .await;
        for table in [
            "user_local_models",
            "model_speed",
            "export_event_personas",
            "export_events",
            "persona_import_aliases",
            "persona_registry",
            "user_provider_preference",
            "group_sync_settings",
            "persona_share_sync_settings",
            "persona_view_share_settings",
        ] {
            sqlx::query(&format!("DROP TABLE {table}"))
                .execute(&mut conn)
                .await
                .unwrap();
        }
        sqlx::query("DELETE FROM schema_version WHERE version >= 6")
            .execute(&mut conn)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO integration_keys \
                (id, provider, key_type, credential_label, credential, auth_type, created_at) \
             VALUES ('k-1', 'fixture-host', 'qr_hosted', 'fixture-host', 'secret', 'api_key', '2026-01-01T00:00:00Z')",
        )
        .execute(&mut conn)
        .await
        .unwrap();

        // Counted from the manifest, so a gap in the numbers does not matter.
        let above_five = get_migration_steps("keys")
            .iter()
            .filter(|step| step.version > 5)
            .count();
        assert_eq!(
            run_migrations(&mut conn, "keys", None).await.unwrap(),
            above_five as u32
        );
        for table in [
            "persona_registry",
            "user_provider_preference",
            "group_sync_settings",
            "persona_share_sync_settings",
            "persona_view_share_settings",
            "recovery_confirmations",
        ] {
            assert!(table_exists(&mut conn, table).await, "{table} must exist");
        }
        let kept: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM integration_keys WHERE id = 'k-1'")
            .fetch_one(&mut conn)
            .await
            .unwrap();
        assert_eq!(kept.0, 1, "existing rows must survive the upgrade");
    }

    #[tokio::test]
    async fn keys_006_preference_scopes_are_unique_and_checks_hold() {
        let mut conn = make_test_conn().await;
        run_migrations(&mut conn, "keys", None).await.unwrap();

        let insert = |id: &'static str,
                      persona: Option<&'static str>,
                      focus: Option<&'static str>,
                      pref: &'static str| {
            sqlx::query(
                "INSERT INTO user_provider_preference \
                    (id, user_id, persona_id, focus_id, provider_id, user_preference, created_at) \
                 VALUES (?, 'u1', ?, ?, 'prov-a', ?, '2026-01-01T00:00:00Z')",
            )
            .bind(id)
            .bind(persona)
            .bind(focus)
            .bind(pref)
        };

        insert("a1", None, None, "preferred")
            .execute(&mut conn)
            .await
            .unwrap();
        insert("a2", None, None, "allowed")
            .execute(&mut conn)
            .await
            .expect_err("a second account-wide row for the same provider must be rejected");
        insert("p1", Some("persona-1"), None, "preferred")
            .execute(&mut conn)
            .await
            .unwrap();
        insert("p2", Some("persona-1"), None, "allowed")
            .execute(&mut conn)
            .await
            .expect_err("a second persona-wide row must be rejected");
        insert("f1", None, Some("focus-1"), "preferred")
            .execute(&mut conn)
            .await
            .unwrap();
        insert("f2", None, Some("focus-1"), "allowed")
            .execute(&mut conn)
            .await
            .expect_err("a second focus row must be rejected");
        insert("bad", None, Some("focus-2"), "bogus")
            .execute(&mut conn)
            .await
            .expect_err("user_preference CHECK must hold");

        sqlx::query(
            "UPDATE user_provider_preference SET plan_key = 'plan', model_id = 'm' WHERE id = 'a1'",
        )
        .execute(&mut conn)
        .await
        .expect("plan_key and model_id are ordinary columns");
    }

    #[tokio::test]
    async fn personal_009_applies_on_top_of_a_personal_008_database() {
        let mut conn = make_test_conn().await;
        assert_eq!(
            run_migrations(&mut conn, "personal", None).await.unwrap(),
            21
        );

        sqlx::query("DROP TABLE persona_floor_consent")
            .execute(&mut conn)
            .await
            .unwrap();
        sqlx::query("ALTER TABLE group_keys DROP COLUMN group_display_name")
            .execute(&mut conn)
            .await
            .unwrap();
        // A database at 008 has neither 009, 010 nor 011 (the runner applies
        // what is above its highest recorded version), so forget all three.
        sqlx::query("DROP TABLE consent_audit_records")
            .execute(&mut conn)
            .await
            .unwrap();
        drop_personal_019(&mut conn).await;
        drop_personal_018(&mut conn).await;
        drop_personal_017(&mut conn).await;
        drop_personal_016(&mut conn).await;
        drop_personal_015(&mut conn).await;
        drop_personal_014(&mut conn).await;
        drop_personal_013(&mut conn).await;
        drop_personal_012(&mut conn).await;
        drop_personal_011(&mut conn).await;
        sqlx::query(
            "DELETE FROM schema_version WHERE version IN (9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21)",
        )
        .execute(&mut conn)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO group_keys (group_id, group_key_hex, created_at) \
             VALUES ('g-1', 'aa', '2026-01-01T00:00:00Z')",
        )
        .execute(&mut conn)
        .await
        .unwrap();

        assert_eq!(
            run_migrations(&mut conn, "personal", None).await.unwrap(),
            13
        );
        let name: (String,) =
            sqlx::query_as("SELECT group_display_name FROM group_keys WHERE group_id = 'g-1'")
                .fetch_one(&mut conn)
                .await
                .unwrap();
        assert_eq!(
            name.0, "",
            "a row written before the migration defaults to ''"
        );

        sqlx::query(
            "INSERT INTO persona_floor_consent (id, mode, abstraction_tier, consent_timestamp, consent_version) \
             VALUES (1, 'modified', 2, '2026-01-01T00:00:00Z', '1')",
        )
        .execute(&mut conn)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO persona_floor_consent (id, mode, abstraction_tier, consent_timestamp, consent_version) \
             VALUES (2, 'local', NULL, '2026-01-01T00:00:00Z', '1')",
        )
        .execute(&mut conn)
        .await
        .expect_err("persona_floor_consent holds exactly one row");
    }

    /// items.id=659: group_003.sql is additive, so it reaches a group.db made
    /// by group_002, keeps its rows, and re-running it is a no-op.
    #[tokio::test]
    async fn group_003_applies_on_top_of_a_group_002_database() {
        let mut conn = make_test_conn().await;
        apply_versions_up_to(&mut conn, "group", 2).await;
        exec_all(
            &mut conn,
            &["INSERT INTO group_facts
               (id, owner_persona_id, field_name, field_value, sensitivity, created_at, updated_at)
               VALUES ('f1', 'p1', 'name', x'01', 'general', 't', 't')"],
        )
        .await;
        assert!(!table_exists(&mut conn, "group_members").await);
        assert_eq!(run_migrations(&mut conn, "group", None).await.unwrap(), 2);
        for table in [
            "group_members",
            "group_roster_state",
            "group_key_successors",
        ] {
            assert!(table_exists(&mut conn, table).await, "{table}");
        }
        assert_eq!(row_count(&mut conn, "group_facts").await, 1);
        assert_eq!(row_count(&mut conn, "group_members").await, 0);
        assert_eq!(
            run_migrations(&mut conn, "group", None).await.unwrap(),
            0,
            "a second run is a no-op"
        );
    }

    /// items.id=660: group_004.sql is additive. A document written before it
    /// keeps its row at version 1, and re-running it is a no-op.
    #[tokio::test]
    async fn group_004_applies_on_top_of_a_group_003_database() {
        let mut conn = make_test_conn().await;
        apply_versions_up_to(&mut conn, "group", 3).await;
        exec_all(
            &mut conn,
            &["INSERT INTO documents (id, title, content_ref, owner_persona_id, created_at, updated_at)
               VALUES ('d1', 'T', 'c', 'p1', 't', 't')"],
        )
        .await;
        assert_eq!(run_migrations(&mut conn, "group", None).await.unwrap(), 1);
        let (v, pv): (i64, i64) =
            sqlx::query_as("SELECT version, permissions_version FROM documents WHERE id = 'd1'")
                .fetch_one(&mut conn)
                .await
                .unwrap();
        assert_eq!((v, pv), (1, 1), "an existing document is version 1");
        sqlx::query("SELECT removed_at FROM group_members")
            .fetch_all(&mut conn)
            .await
            .unwrap();
        assert_eq!(run_migrations(&mut conn, "group", None).await.unwrap(), 0);
    }

    /// items.id=920: personal_010.sql is additive, so it reaches a database
    /// created before it existed, and re-running it is a no-op.
    #[tokio::test]
    async fn personal_010_applies_on_top_of_a_personal_009_database() {
        let mut conn = make_test_conn().await;
        assert_eq!(
            run_migrations(&mut conn, "personal", None).await.unwrap(),
            21
        );
        sqlx::query("DROP TABLE consent_audit_records")
            .execute(&mut conn)
            .await
            .unwrap();
        drop_personal_019(&mut conn).await;
        drop_personal_018(&mut conn).await;
        drop_personal_017(&mut conn).await;
        drop_personal_016(&mut conn).await;
        drop_personal_015(&mut conn).await;
        drop_personal_014(&mut conn).await;
        drop_personal_013(&mut conn).await;
        drop_personal_012(&mut conn).await;
        drop_personal_011(&mut conn).await;
        sqlx::query(
            "DELETE FROM schema_version WHERE version IN (10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21)",
        )
        .execute(&mut conn)
        .await
        .unwrap();
        assert_eq!(
            run_migrations(&mut conn, "personal", None).await.unwrap(),
            12
        );
        // The table is there, takes a row, and has the index.
        sqlx::query(
            "INSERT INTO consent_audit_records
             (id, event_type, focus_slug, content_summary, created_at)
             VALUES ('e1', 'collection_consent_granted', 'tech-support', 'x', 't')",
        )
        .execute(&mut conn)
        .await
        .unwrap();
        let idx: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index'
             AND name = 'idx_consent_audit_records_focus'",
        )
        .fetch_one(&mut conn)
        .await
        .unwrap();
        assert_eq!(idx, 1);
        assert_eq!(
            run_migrations(&mut conn, "personal", None).await.unwrap(),
            0,
            "a second run is a no-op"
        );
    }

    /// items.id=930 stage 3: personal_012.sql is additive and data-free, so it
    /// reaches a database at 011 with an empty policy table (every field then
    /// resolves to the catalogue default). A second run is a no-op.
    #[tokio::test]
    async fn personal_012_applies_on_top_of_a_personal_011_database_with_no_policies() {
        let mut conn = make_test_conn().await;
        assert_eq!(
            run_migrations(&mut conn, "personal", None).await.unwrap(),
            21
        );
        drop_personal_019(&mut conn).await;
        drop_personal_018(&mut conn).await;
        drop_personal_017(&mut conn).await;
        drop_personal_016(&mut conn).await;
        drop_personal_015(&mut conn).await;
        drop_personal_014(&mut conn).await;
        drop_personal_013(&mut conn).await;
        drop_personal_012(&mut conn).await;
        sqlx::query(
            "DELETE FROM schema_version WHERE version IN (12, 13, 14, 15, 16, 17, 18, 19, 20, 21)",
        )
        .execute(&mut conn)
        .await
        .unwrap();
        assert_eq!(
            run_migrations(&mut conn, "personal", None).await.unwrap(),
            10
        );
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM fact_disclosure_policy")
            .fetch_one(&mut conn)
            .await
            .unwrap();
        assert_eq!(rows, 0);
        sqlx::query(
            "INSERT INTO fact_disclosure_policy (field_name, tier2, set_at, set_by)
             VALUES ('job_title', 'omit', 't', 'user')",
        )
        .execute(&mut conn)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO fact_disclosure_policy (field_name, set_at, set_by)
             VALUES ('job_title', 't', 'user')",
        )
        .execute(&mut conn)
        .await
        .expect_err("field_name is the primary key");
        assert_eq!(
            run_migrations(&mut conn, "personal", None).await.unwrap(),
            0,
            "a second run is a no-op"
        );
    }

    /// items.id=635: personal_013.sql is additive, so it reaches a database at
    /// 012 and every existing group key comes out with no pending key. A
    /// second run is a no-op.
    #[tokio::test]
    async fn personal_013_applies_on_top_of_a_personal_012_database_with_no_pending_keys() {
        let mut conn = make_test_conn().await;
        assert_eq!(
            run_migrations(&mut conn, "personal", None).await.unwrap(),
            21
        );
        drop_personal_019(&mut conn).await;
        drop_personal_018(&mut conn).await;
        drop_personal_017(&mut conn).await;
        drop_personal_016(&mut conn).await;
        drop_personal_015(&mut conn).await;
        drop_personal_014(&mut conn).await;
        drop_personal_013(&mut conn).await;
        sqlx::query(
            "DELETE FROM schema_version WHERE version IN (13, 14, 15, 16, 17, 18, 19, 20, 21)",
        )
        .execute(&mut conn)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO group_keys (group_id, group_key_hex, created_at) \
             VALUES ('g-1', 'aa', '2026-01-01T00:00:00Z')",
        )
        .execute(&mut conn)
        .await
        .unwrap();
        assert_eq!(
            run_migrations(&mut conn, "personal", None).await.unwrap(),
            9
        );
        let pending: Option<String> = sqlx::query_scalar(
            "SELECT pending_group_key_hex FROM group_keys WHERE group_id = 'g-1'",
        )
        .fetch_one(&mut conn)
        .await
        .unwrap();
        assert_eq!(pending, None);
        assert_eq!(
            run_migrations(&mut conn, "personal", None).await.unwrap(),
            0,
            "a second run is a no-op"
        );
    }

    /// Undo personal_018.sql's column.
    async fn drop_personal_018(conn: &mut SqliteConnection) {
        sqlx::query("ALTER TABLE disclosure_log DROP COLUMN exported_file_name")
            .execute(conn)
            .await
            .unwrap();
    }

    /// Undo personal_019.sql.
    async fn drop_personal_019(conn: &mut SqliteConnection) {
        for stmt in [
            "DROP TRIGGER trg_entity_facts_mark_stays",
            "DROP TRIGGER trg_entity_facts_mark_inherited",
            "DROP TRIGGER trg_entity_facts_mark_new_value",
            "ALTER TABLE entity_facts DROP COLUMN restricted",
        ] {
            sqlx::query(stmt).execute(&mut *conn).await.unwrap();
        }
    }

    /// Undo personal_017.sql, so a test can rebuild a database as it stood at 016.
    async fn drop_personal_017(conn: &mut SqliteConnection) {
        let from_008 = include_str!("../../schema/personal_008.sql");
        let old_table = parse_statements(from_008)
            .into_iter()
            .find(|s| s.contains("CREATE TABLE IF NOT EXISTS pf_standing_preferences"))
            .expect("personal_008 creates the old table");
        sqlx::query("DROP TABLE pf_remembered_answers")
            .execute(&mut *conn)
            .await
            .unwrap();
        sqlx::query(&old_table).execute(&mut *conn).await.unwrap();
    }

    // items.id=1089: only keep_private carries over, as everywhere. A release named
    // no provider and is asked once more.
    #[tokio::test]
    async fn personal_017_keeps_only_keep_private_and_drops_the_old_table() {
        let mut conn = make_test_conn().await;
        run_migrations(&mut conn, "personal", None).await.unwrap();
        drop_personal_019(&mut conn).await;
        drop_personal_018(&mut conn).await;
        drop_personal_017(&mut conn).await;
        sqlx::query("DELETE FROM schema_version WHERE version IN (17, 18, 19, 20, 21)")
            .execute(&mut conn)
            .await
            .unwrap();
        for (id, decision) in [
            ("k", "keep_private"),
            ("g", "generalize"),
            ("r", "release_original"),
        ] {
            sqlx::query(
                "INSERT INTO pf_standing_preferences
                     (id, persona_id, fact_key, category, decision, created_at)
                 VALUES (?1, 'p', ?1, 'private_email', ?2, '2026-01-01T00:00:00Z')",
            )
            .bind(id)
            .bind(decision)
            .execute(&mut conn)
            .await
            .unwrap();
        }

        assert_eq!(
            run_migrations(&mut conn, "personal", None).await.unwrap(),
            5
        );

        let rows: Vec<(String, String, String, String, Option<String>)> = sqlx::query_as(
            "SELECT fact_key, scope, provider_id, decision, detail_text
               FROM pf_remembered_answers",
        )
        .fetch_all(&mut conn)
        .await
        .unwrap();
        assert_eq!(
            rows,
            [(
                "k".into(),
                "everywhere".into(),
                String::new(),
                "keep_private".into(),
                None
            )]
        );
        let old_tables: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE name = 'pf_standing_preferences'",
        )
        .fetch_one(&mut conn)
        .await
        .unwrap();
        assert_eq!(old_tables, 0, "the old table is gone");
        // The two CHECKs: only keep_private is everywhere, only provider names one.
        for (scope, provider, decision) in [
            ("everywhere", "", "generalize"),
            ("online", "", "keep_private"),
            ("provider", "", "generalize"),
            ("online", "p1", "generalize"),
        ] {
            sqlx::query(
                "INSERT INTO pf_remembered_answers
                     (id, persona_id, fact_key, category, scope, provider_id, decision, created_at)
                 VALUES ('x', 'p', 'x', 'c', ?, ?, ?, 't')",
            )
            .bind(scope)
            .bind(provider)
            .bind(decision)
            .execute(&mut conn)
            .await
            .expect_err(scope);
        }
    }

    /// Undo personal_016.sql's column and table, so a test can rebuild a database
    /// as it stood at 015.
    async fn drop_personal_016(conn: &mut SqliteConnection) {
        for stmt in [
            "ALTER TABLE voice_profiles DROP COLUMN document_type",
            "DROP TABLE document_type_preferences",
        ] {
            sqlx::query(stmt).execute(&mut *conn).await.unwrap();
        }
    }

    /// Every row of every table a personal.db held before personal_016, as quoted
    /// text over the columns that existed then.
    async fn personal_rows(
        conn: &mut SqliteConnection,
        columns: &[(String, String)],
    ) -> Vec<String> {
        let mut out = Vec::new();
        for (table, list) in columns {
            let sql = format!("SELECT {list} FROM {table} ORDER BY rowid");
            let rows: Vec<String> = sqlx::query_scalar(&sql)
                .fetch_all(&mut *conn)
                .await
                .unwrap();
            out.extend(rows.into_iter().map(|r| format!("{table}|{r}")));
        }
        out
    }

    /// items.id=905: personal_021.sql reaches an empty file and a version-20 one
    /// with rows, keeps the rows, and its CHECKs hold.
    #[tokio::test]
    async fn personal_021_applies_to_an_empty_and_a_020_database_keeping_rows() {
        let mut empty = make_test_conn().await;
        assert_eq!(
            run_migrations(&mut empty, "personal", None).await.unwrap(),
            21
        );

        let mut conn = make_test_conn().await;
        apply_versions_up_to(&mut conn, "personal", 20).await;
        sqlx::query(
            "INSERT OR IGNORE INTO schema_version (version, applied_at, description)
             VALUES (20, 't', 'test')",
        )
        .execute(&mut conn)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO persona_label (persona_id, display_name, persona_type, color, created_at)
             VALUES ('p1', 'Home', 'standard', NULL, 't')",
        )
        .execute(&mut conn)
        .await
        .unwrap();
        assert_eq!(
            run_migrations(&mut conn, "personal", None).await.unwrap(),
            1
        );
        let kept: (String,) =
            sqlx::query_as("SELECT display_name FROM persona_label WHERE persona_id = 'p1'")
                .fetch_one(&mut conn)
                .await
                .unwrap();
        assert_eq!(kept.0, "Home");
        for (sql, ok) in [
            ("INSERT INTO document_type_adjustments VALUES ('rma_letter', '{}', 't')", true),
            ("INSERT INTO document_type_adjustments VALUES ('', '{}', 't')", false),
            (
                "INSERT INTO custom_document_types VALUES ('c_abcdefghijkl', 'rma_letter', 'Mine', '{}', 't', 't')",
                true,
            ),
            (
                "INSERT INTO custom_document_types VALUES ('rma_letter_x', 'rma_letter', 'Other', '{}', 't', 't')",
                false,
            ),
            (
                "INSERT INTO custom_document_types VALUES ('c_mnopqrstuvwx', 'rma_letter', 'Mine', '{}', 't', 't')",
                false,
            ),
        ] {
            assert_eq!(sqlx::query(sql).execute(&mut conn).await.is_ok(), ok, "{sql}");
        }
    }

    /// items.id=1059: personal_016.sql reaches an empty file, a version-13 one, a
    /// version-14 one and a version-15 one (items.id=939's). Rows written before it
    /// keep every value and come out with no document type, and the preference
    /// table starts empty.
    #[tokio::test]
    async fn personal_016_applies_to_an_empty_a_013_a_014_and_a_015_database_keeping_rows() {
        for (from, applied) in [(0u32, 21u32), (13, 8), (14, 7), (15, 6)] {
            let mut conn = make_test_conn().await;
            let mut columns: Vec<(String, String)> = Vec::new();
            let mut before = Vec::new();
            if from > 0 {
                apply_versions_up_to(&mut conn, "personal", from).await;
                // personal_013.sql leaves its version row to the runner.
                sqlx::query(
                    "INSERT OR IGNORE INTO schema_version (version, applied_at, description)
                     VALUES (?, 't', 'test')",
                )
                .bind(from)
                .execute(&mut conn)
                .await
                .unwrap();
                exec_all(
                    &mut conn,
                    &[
                        "INSERT INTO voice_profiles
                           (id, persona_id, source_id, precedence, attribute, value,
                            created_at, updated_at, extra_metadata, modification_state)
                         VALUES ('v1', 'p1', NULL, 4, 'tone', 'warm', 't1', 't2', '{}', 'pristine')",
                        "INSERT INTO voice_profiles
                           (id, persona_id, source_id, precedence, attribute, value,
                            created_at, updated_at)
                         VALUES ('v2', NULL, 's1', 3, 'formality', 'casual', 't3', 't4')",
                        "INSERT INTO group_keys (group_id, group_key_hex, created_at)
                         VALUES ('g-1', 'aa', 't5')",
                        "INSERT INTO disclosure_log
                           (id, user_id, persona_id, focus_run_id, action_id,
                            routing_tier, created_at)
                         VALUES ('d-1', 'u1', 'p1', 'r1', 'a1', 2, 't6')",
                    ],
                )
                .await;
                if from >= 15 {
                    exec_all(
                        &mut conn,
                        &["UPDATE disclosure_log SET search_query = 'weather leeds'"],
                    )
                    .await;
                }
                let tables: Vec<String> = sqlx::query_scalar(
                    "SELECT name FROM sqlite_master WHERE type = 'table'
                     AND name NOT IN ('schema_version', 'migration_lock',
                                      'pf_standing_preferences') ORDER BY name",
                )
                .fetch_all(&mut conn)
                .await
                .unwrap();
                for table in tables {
                    let names: Vec<String> =
                        sqlx::query_scalar("SELECT name FROM pragma_table_info(?)")
                            .bind(&table)
                            .fetch_all(&mut conn)
                            .await
                            .unwrap();
                    let list: Vec<String> = names.iter().map(|n| format!("quote({n})")).collect();
                    columns.push((table, list.join(" || ',' || ")));
                }
                before = personal_rows(&mut conn, &columns).await;
                assert!(before.len() >= 4, "the seeded rows are read back");
            }

            assert_eq!(
                run_migrations(&mut conn, "personal", None).await.unwrap(),
                applied,
                "from {from}"
            );

            assert_eq!(
                personal_rows(&mut conn, &columns).await,
                before,
                "from {from}"
            );
            let typed: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM voice_profiles WHERE document_type IS NOT NULL",
            )
            .fetch_one(&mut conn)
            .await
            .unwrap();
            assert_eq!(typed, 0, "from {from}");
            for (table, column) in [
                ("disclosure_log", "search_query"),
                ("voice_profiles", "document_type"),
            ] {
                let found: i64 =
                    sqlx::query_scalar("SELECT COUNT(*) FROM pragma_table_info(?) WHERE name = ?")
                        .bind(table)
                        .bind(column)
                        .fetch_one(&mut conn)
                        .await
                        .unwrap();
                assert_eq!(found, 1, "from {from}: {table}.{column}");
            }
            assert_eq!(row_count(&mut conn, "document_type_preferences").await, 0);
            assert_eq!(
                run_migrations(&mut conn, "personal", None).await.unwrap(),
                0
            );
        }
    }

    /// items.id=1059: what the new column and table refuse.
    #[tokio::test]
    async fn personal_016_constraints_refuse_empty_and_unknown_values() {
        let mut conn = make_test_conn().await;
        run_migrations(&mut conn, "personal", None).await.unwrap();
        exec_all(
            &mut conn,
            &["INSERT INTO document_type_preferences
                 (focus_id, document_type, strategy, origin, created_at, updated_at)
               VALUES ('f', 'cover_letter', 'local', 'user_set', 't', 't')"],
        )
        .await;
        for bad in [
            "INSERT INTO voice_profiles
               (id, precedence, attribute, value, created_at, updated_at, document_type)
             VALUES ('v', 4, 'tone', 'x', 't', 't', '')",
            "INSERT INTO document_type_preferences
               (focus_id, document_type, strategy, origin, created_at, updated_at)
             VALUES ('f', 'cover_letter', 'local', 'user_set', 't', 't')",
            "INSERT INTO document_type_preferences
               (focus_id, document_type, strategy, origin, created_at, updated_at)
             VALUES ('f', 'essay_section', 'cloud', 'user_set', 't', 't')",
            "INSERT INTO document_type_preferences
               (focus_id, document_type, origin, created_at, updated_at)
             VALUES ('f', 'essay_section', 'user_set', 't', 't')",
            "INSERT INTO document_type_preferences
               (focus_id, document_type, strategy, origin, created_at, updated_at)
             VALUES ('f', 'essay_section', 'local', 'guessed', 't', 't')",
            "INSERT INTO document_type_preferences
               (focus_id, document_type, strategy, origin, created_at, updated_at)
             VALUES ('f', '', 'local', 'user_set', 't', 't')",
        ] {
            assert!(sqlx::query(bad).execute(&mut conn).await.is_err(), "{bad}");
        }
    }

    /// Undo personal_015.sql's column, so a test can rebuild a database as it
    /// stood at 014.
    async fn drop_personal_015(conn: &mut SqliteConnection) {
        sqlx::query("ALTER TABLE disclosure_log DROP COLUMN search_query")
            .execute(&mut *conn)
            .await
            .unwrap();
    }

    /// Undo personal_014.sql's two columns, so a test can rebuild a database as
    /// it stood at 013.
    async fn drop_personal_014(conn: &mut SqliteConnection) {
        for column in ["key_generation", "pending_key_generation"] {
            sqlx::query(&format!("ALTER TABLE group_keys DROP COLUMN {column}"))
                .execute(&mut *conn)
                .await
                .unwrap();
        }
    }

    /// Undo personal_013.sql's column, so a test can rebuild a database as it
    /// stood at 012.
    async fn drop_personal_013(conn: &mut SqliteConnection) {
        sqlx::query("ALTER TABLE group_keys DROP COLUMN pending_group_key_hex")
            .execute(&mut *conn)
            .await
            .unwrap();
    }

    /// Undo personal_012.sql's table, so a test can rebuild a database as it
    /// stood at 011.
    async fn drop_personal_012(conn: &mut SqliteConnection) {
        sqlx::query("DROP TABLE fact_disclosure_policy")
            .execute(&mut *conn)
            .await
            .unwrap();
    }

    /// Undo personal_011.sql's two objects, so a test can rebuild a database as
    /// it stood at 010.
    async fn drop_personal_011(conn: &mut SqliteConnection) {
        sqlx::query("DROP INDEX idx_entities_owner_focus")
            .execute(&mut *conn)
            .await
            .unwrap();
        sqlx::query("ALTER TABLE entities DROP COLUMN owner_focus")
            .execute(&mut *conn)
            .await
            .unwrap();
    }

    /// items.id=891 stage 1: personal_011.sql is additive, so it reaches a
    /// database at 010 and every existing entity comes out UNOWNED (NULL), which
    /// is what keeps it in persona share and sync. A second run is a no-op.
    #[tokio::test]
    async fn personal_011_applies_on_top_of_a_personal_010_database_leaving_entities_unowned() {
        let mut conn = make_test_conn().await;
        assert_eq!(
            run_migrations(&mut conn, "personal", None).await.unwrap(),
            21
        );
        drop_personal_019(&mut conn).await;
        drop_personal_018(&mut conn).await;
        drop_personal_017(&mut conn).await;
        drop_personal_016(&mut conn).await;
        drop_personal_015(&mut conn).await;
        drop_personal_014(&mut conn).await;
        drop_personal_013(&mut conn).await;
        drop_personal_012(&mut conn).await;
        drop_personal_011(&mut conn).await;
        sqlx::query(
            "DELETE FROM schema_version WHERE version IN (11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21)",
        )
        .execute(&mut conn)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO entities (id, entity_type, display_name, created_at)
             VALUES ('e-old', 'recipe', 'Old', 't')",
        )
        .execute(&mut conn)
        .await
        .unwrap();

        assert_eq!(
            run_migrations(&mut conn, "personal", None).await.unwrap(),
            11
        );
        let owner: Option<String> =
            sqlx::query_scalar("SELECT owner_focus FROM entities WHERE id = 'e-old'")
                .fetch_one(&mut conn)
                .await
                .unwrap();
        assert_eq!(
            owner, None,
            "an entity written before the column is unowned"
        );
        sqlx::query("UPDATE entities SET owner_focus = 'tech-support' WHERE id = 'e-old'")
            .execute(&mut conn)
            .await
            .unwrap();
        let idx: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index'
             AND name = 'idx_entities_owner_focus'",
        )
        .fetch_one(&mut conn)
        .await
        .unwrap();
        assert_eq!(idx, 1);
        assert_eq!(
            run_migrations(&mut conn, "personal", None).await.unwrap(),
            0,
            "a second run is a no-op"
        );
    }

    /// items.id=920: shared_044.sql reaches a database at 043, existing rows get
    /// the closed defaults (never a grant, never "not required"), and the CHECKs
    /// refuse anything else.
    #[tokio::test]
    async fn shared_044_applies_to_a_database_at_043_with_closed_defaults() {
        let mut conn = make_test_conn().await;
        run_shared_before_wa_rebuild(&mut conn).await;
        drop_shared_044(&mut conn).await;
        // The runner applies what is above the highest recorded version, so a
        // database at 043 has neither 044 nor 045.
        sqlx::query("DELETE FROM schema_version WHERE version IN (44, 45, 46, 47)")
            .execute(&mut conn)
            .await
            .unwrap();
        sqlx::query("PRAGMA foreign_keys = OFF")
            .execute(&mut conn)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO focus_settings (persona_id, focus_id, created_at, updated_at)
             VALUES ('p1', 'f1', 't', 't')",
        )
        .execute(&mut conn)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO focuses (focus_id, display_name, max_routing_tier, status,
                                  created_at, updated_at)
             VALUES ('f1', 'F', 'local_only', 'shipped', 't', 't')",
        )
        .execute(&mut conn)
        .await
        .unwrap();

        assert_eq!(run_shared_before_wa_rebuild(&mut conn).await, 4);

        let row: (String, i64) = sqlx::query_as(
            "SELECT collection_consent, collection_consent_version FROM focus_settings",
        )
        .fetch_one(&mut conn)
        .await
        .unwrap();
        assert_eq!(row, ("not_asked".to_owned(), 0));
        let posture: String = sqlx::query_scalar("SELECT collection_posture FROM focuses")
            .fetch_one(&mut conn)
            .await
            .unwrap();
        assert_eq!(posture, "per_field");

        sqlx::query("UPDATE focus_settings SET collection_consent = 'maybe'")
            .execute(&mut conn)
            .await
            .expect_err("the CHECK refuses an unknown consent state");
        sqlx::query("UPDATE focuses SET collection_posture = 'not_required'")
            .execute(&mut conn)
            .await
            .expect_err("the CHECK refuses an unknown posture");
        assert_eq!(
            run_shared_before_wa_rebuild(&mut conn).await,
            0,
            "a second run is a no-op"
        );
    }

    /// items.id=896: shared_045.sql adds model_capabilities and seeds Jason's
    /// first read. It reaches a database at 044, the CHECKs refuse an unknown bar
    /// and a subject and provider that disagree, a second run changes nothing, and
    /// a row a catalog later improved is not reset by running the file again.
    /// items.id=1105: the writing model's row takes the new name and keeps its
    /// id, its install flag and the user's choice. No other row changes.
    #[tokio::test]
    async fn shared_063_renames_the_writing_model_and_keeps_the_rest_of_its_row() {
        async fn rows(conn: &mut SqliteConnection) -> Vec<(String, String, i64, i64)> {
            sqlx::query_as(
                "SELECT id, local_model_tag, installed, qr_disabled_by_user FROM providers \
                 WHERE provider_type = 'local_model' ORDER BY id",
            )
            .fetch_all(conn)
            .await
            .unwrap()
        }
        let mut conn = make_test_conn().await;
        bootstrap_lock_table(&mut conn).await.unwrap();
        apply_versions_up_to(&mut conn, "shared", 62).await;
        sqlx::query(
            "UPDATE providers SET installed = 1, qr_disabled_by_user = 1, \
             local_model_digest = 'd' WHERE id = 'ollama:gemma4:12b'",
        )
        .execute(&mut conn)
        .await
        .unwrap();
        let mut want = rows(&mut conn).await;
        let writing = want
            .iter_mut()
            .find(|r| r.0 == "ollama:gemma4:12b")
            .expect("the row of shared_061");
        assert_eq!(writing.1, "gemma4:12b");
        writing.1 = "gemma4:12b-it-q4_K_M".to_owned();

        // Counted from the manifest: later versions run with it.
        let above = get_migration_files("shared")
            .into_iter()
            .filter(|(v, _)| *v > 62);
        let applied = run_migrations(&mut conn, "shared", None).await.unwrap();
        assert_eq!(applied as usize, above.count());
        assert_eq!(rows(&mut conn).await, want);
        assert_eq!(run_migrations(&mut conn, "shared", None).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn shared_045_applies_to_a_database_at_044_and_is_safe_to_run_again() {
        let mut conn = make_test_conn().await;
        run_shared_before_wa_rebuild(&mut conn).await;
        sqlx::query("DROP TABLE model_capabilities")
            .execute(&mut conn)
            .await
            .unwrap();
        sqlx::query("DELETE FROM schema_version WHERE version IN (45, 46, 47)")
            .execute(&mut conn)
            .await
            .unwrap();

        assert_eq!(run_shared_before_wa_rebuild(&mut conn).await, 3);

        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM model_capabilities")
            .fetch_one(&mut conn)
            .await
            .unwrap();
        assert_eq!(
            rows, 21,
            "the seed is the items.id=899 calibration read: 18 writing cells and 3 voice cells"
        );
        let rated: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM model_capabilities
              WHERE model_id = 'qwen2.5:7b'
                AND ((task_type = 'creative_writing'
                      AND profile IN ('rma_letter', 'complaint_email', 'cover_letter',
                                      'creative_story'))
                  OR (task_type = 'quick_response' AND profile = ''))",
        )
        .fetch_one(&mut conn)
        .await
        .unwrap();
        assert_eq!(
            rated, 5,
            "qwen2.5:7b is rated on the types it was unrated on"
        );

        sqlx::query("UPDATE model_capabilities SET attained_bar = 'excellent'")
            .execute(&mut conn)
            .await
            .expect_err("the CHECK refuses an unknown bar");
        sqlx::query(
            "INSERT INTO model_capabilities
               (subject_kind, provider_id, model_id, task_type, profile, attained_bar,
                model_class, sample_count, measured_at, provenance)
             VALUES ('local', 'some-provider', 'm', 'creative_writing', '', 'basic',
                     'small', 1, '2026-11-13', 'jason_read')",
        )
        .execute(&mut conn)
        .await
        .expect_err("a local row carries no provider");
        sqlx::query(
            "INSERT INTO model_capabilities
               (subject_kind, provider_id, model_id, task_type, profile, attained_bar,
                model_class, sample_count, measured_at, provenance)
             VALUES ('hosted', '', 'm', 'creative_writing', '', 'basic',
                     'small', 1, '2026-11-13', 'jason_read')",
        )
        .execute(&mut conn)
        .await
        .expect_err("a hosted row names its provider");

        // A catalog later raised one cell: running the file again keeps it.
        sqlx::query(
            "UPDATE model_capabilities SET attained_bar = 'standard'
              WHERE model_id = 'llama3.1:8b' AND profile = 'rma_letter'",
        )
        .execute(&mut conn)
        .await
        .unwrap();
        sqlx::query("DELETE FROM schema_version WHERE version IN (45, 46, 47)")
            .execute(&mut conn)
            .await
            .unwrap();
        assert_eq!(run_shared_before_wa_rebuild(&mut conn).await, 3);
        let kept: String = sqlx::query_scalar(
            "SELECT attained_bar FROM model_capabilities
              WHERE model_id = 'llama3.1:8b' AND profile = 'rma_letter'",
        )
        .fetch_one(&mut conn)
        .await
        .unwrap();
        assert_eq!(kept, "standard");
        assert_eq!(
            run_shared_before_wa_rebuild(&mut conn).await,
            0,
            "a second run is a no-op"
        );
    }

    #[tokio::test]
    async fn migrate_scores_db_creates_real_unencrypted_file_on_disk() {
        // scores.db is intentionally unencrypted (key_hex=None) -- no
        // SQLCipher key is involved here by design. This test still uses a
        // real tempdir-backed file (not :memory:) to exercise the real
        // path-construction/file-creation code, which no existing test does.
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let db_path = tempdir.path().join("models").join("scores.db");

        let result = migrate_scores_db().await;

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }

        assert_eq!(result.expect("migration must apply cleanly"), 1);
        assert!(
            db_path.exists(),
            "scores.db must exist as a real file on disk"
        );

        let mut conn = open_verify_conn(&db_path, None).await;
        assert!(table_exists(&mut conn, "model_hardware_scores").await);
    }

    #[tokio::test]
    async fn migrate_domain_context_db_applies_to_real_encrypted_file() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let user_id = "test-user";
        let persona_id = "test-persona";
        let focus_id = "test-focus";
        let db_path = tempdir
            .path()
            .join("users")
            .join(user_id)
            .join("personas")
            .join(persona_id)
            .join("focuses")
            .join(focus_id)
            .join("domain_context.db");

        let result = migrate_domain_context_db(user_id, persona_id, focus_id, TEST_KEY_HEX).await;

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }

        assert_eq!(result.expect("migration must apply cleanly"), 1);

        let mut conn = open_verify_conn(
            &db_path,
            Some(&dk(
                user_id,
                DbPurpose::DomainContext,
                &subkeys::scope(&[persona_id, focus_id]).unwrap(),
            )),
        )
        .await;
        for table in [
            "domain_context_blocks",
            "standing_summary",
            "pending_extractions",
            "provenance_log",
        ] {
            assert!(
                table_exists(&mut conn, table).await,
                "table {table} must exist after migration to a real encrypted file"
            );
        }

        let seeded: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM standing_summary")
            .fetch_one(&mut conn)
            .await
            .unwrap();
        assert_eq!(
            seeded.0, 1,
            "domain_context_001.sql's seeded standing_summary row must land in the real file"
        );
    }

    #[tokio::test]
    async fn migrate_focus_storage_migrates_both_real_encrypted_files() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let user_id = "test-user";
        let persona_id = "test-persona";
        let focus_id = "test-focus";
        let topic_id = "test-topic";
        let focus_dir = tempdir
            .path()
            .join("users")
            .join(user_id)
            .join("personas")
            .join(persona_id)
            .join("focuses")
            .join(focus_id);
        let dc_path = focus_dir.join("domain_context.db");
        let ps_path = focus_dir
            .join("topics")
            .join(topic_id)
            .join("plan_state.db");

        let result =
            migrate_focus_storage(user_id, persona_id, focus_id, topic_id, TEST_KEY_HEX).await;

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }

        assert_eq!(result.expect("migration must apply cleanly"), (1, 1));
        assert!(
            dc_path.exists(),
            "domain_context.db must exist as its own real file"
        );
        assert!(
            ps_path.exists(),
            "plan_state.db must exist as its own real file"
        );

        let mut dc_conn = open_verify_conn(
            &dc_path,
            Some(&dk(
                user_id,
                DbPurpose::DomainContext,
                &subkeys::scope(&[persona_id, focus_id]).unwrap(),
            )),
        )
        .await;
        assert!(table_exists(&mut dc_conn, "domain_context_blocks").await);

        let mut ps_conn = open_verify_conn(
            &ps_path,
            Some(&dk(
                user_id,
                DbPurpose::PlanState,
                &subkeys::scope(&[persona_id, focus_id, topic_id]).unwrap(),
            )),
        )
        .await;
        assert!(table_exists(&mut ps_conn, "topic_header").await);
        assert!(table_exists(&mut ps_conn, "handoff_tokens").await);
    }

    // -- items.id=484: integrity_check gate (Option D) tests ---------------
    //
    // integrity_check_decision is tested directly as pure branching logic
    // first (fast, deterministic, no real connection needed), then the real
    // migrate_personal_db path is exercised end-to-end to confirm the gate
    // is actually wired up. Each pure-logic test uses its own UUID-suffixed
    // fake path -- CHECKED_FILES is one process-wide static shared by every
    // test in this binary, so a fixed literal path would let unrelated
    // tests interfere with each other depending on run order.

    #[test]
    fn integrity_check_decision_without_a_path_always_runs_full_check() {
        // Direct run_migrations() callers with no file-path identity (every
        // :memory:-backed test in this module, plus provider_store.rs's own
        // direct run_migrations() calls) have nothing to gate against --
        // they must keep getting the unconditional full check this module
        // always ran before items.id=484, on every single call.
        assert_eq!(integrity_check_decision(None, 0), Some(true));
        assert_eq!(integrity_check_decision(None, 5), Some(true));
    }

    #[test]
    fn integrity_check_decision_runs_full_check_on_first_open_with_a_migration_applied() {
        let fake_path = PathBuf::from(format!("/fake/gate-test-{}.db", uuid::Uuid::new_v4()));
        assert_eq!(
            integrity_check_decision(Some(&fake_path), 8),
            Some(true),
            "first open of a file that applied a real migration must run the full \
             integrity_check -- this is exactly the crash/unclean-shutdown detection \
             Option D must not weaken"
        );
    }

    #[test]
    fn integrity_check_decision_runs_quick_check_on_first_open_with_nothing_pending() {
        let fake_path = PathBuf::from(format!("/fake/gate-test-{}.db", uuid::Uuid::new_v4()));
        assert_eq!(
            integrity_check_decision(Some(&fake_path), 0),
            Some(false),
            "first-touch-no-migration must still run the cheaper quick_check, not skip \
             entirely -- every file must be checked at least once per process launch, \
             not gated on version-parity alone"
        );
    }

    #[test]
    fn integrity_check_decision_skips_a_same_run_reopen_of_an_already_checked_file() {
        // A real file: an entry is for the file, not only its path.
        let dir = tempfile::tempdir().unwrap();
        let fake_path = dir.path().join("gate-test.db");
        std::fs::write(&fake_path, b"x").unwrap();
        // The first open runs the full check; its passing result records
        // this path as checked (DB1-2: only a check that passed does).
        assert_eq!(integrity_check_decision(Some(&fake_path), 3), Some(true));
        record_integrity_result(&fake_path, true);
        // Any subsequent open of the SAME path in this process run must
        // skip entirely -- even one that itself has further migrations to
        // apply, per items.id=484's own "on every subsequent open... skip
        // the check entirely" spec (no carve-out for a later migration).
        assert_eq!(integrity_check_decision(Some(&fake_path), 0), None);
        assert_eq!(integrity_check_decision(Some(&fake_path), 2), None);
    }

    #[test]
    fn integrity_check_decision_keeps_running_the_full_check_on_a_file_that_failed_it() {
        // DB1-2: a file whose check failed must not be skipped on later opens.
        // A real file: an entry is for the file, not only its path.
        let dir = tempfile::tempdir().unwrap();
        let fake_path = dir.path().join("gate-test.db");
        std::fs::write(&fake_path, b"x").unwrap();
        assert_eq!(integrity_check_decision(Some(&fake_path), 0), Some(false));
        record_integrity_result(&fake_path, false);
        assert_eq!(integrity_check_decision(Some(&fake_path), 0), Some(true));
        assert_eq!(integrity_check_decision(Some(&fake_path), 0), Some(true));
        // Once it passes, it is skipped like any other checked file.
        record_integrity_result(&fake_path, true);
        assert_eq!(integrity_check_decision(Some(&fake_path), 0), None);
    }

    #[test]
    fn a_file_identity_tells_two_files_apart_and_outlives_a_write() {
        let dir = tempfile::tempdir().unwrap();
        let (one, two) = (dir.path().join("one.db"), dir.path().join("two.db"));
        std::fs::write(&one, b"first").unwrap();
        std::fs::write(&two, b"second").unwrap();
        let before = file_identity(&one).unwrap();
        // By the ID alone, whatever the creation times are.
        assert_ne!(before.id, file_identity(&two).unwrap().id);
        std::fs::write(&one, b"rewritten in place").unwrap();
        assert_eq!(file_identity(&one).unwrap(), before);
    }

    #[test]
    fn a_file_replaced_at_a_checked_path_is_checked_again() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("checked.db");
        std::fs::write(&db, b"first").unwrap();
        record_integrity_result(&db, true);
        assert_eq!(integrity_check_decision(Some(&db), 0), None);

        let other = dir.path().join("other.db");
        std::fs::write(&other, b"second").unwrap();
        std::fs::rename(&other, &db).unwrap();
        assert_eq!(integrity_check_decision(Some(&db), 0), Some(false));

        // A file that cannot be identified is never skipped.
        let gone = dir.path().join("gone.db");
        record_integrity_result(&gone, true);
        assert_eq!(integrity_check_decision(Some(&gone), 0), Some(false));
    }

    /// items.id=1047, R29-1: the documented boundary, pending Jason's decision.
    /// The identity is (device, inode, creation time), so a copy over the old
    /// file in place (cp, a backup tool, std::fs::write) keeps all three and
    /// is not checked again in this run; only a rename-replace is. If the
    /// decision is to catch it, this test is the one to invert.
    #[test]
    fn a_file_overwritten_in_place_is_not_checked_again_in_the_same_run() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("restored.db");
        std::fs::write(&db, b"the file that passed its check").unwrap();
        record_integrity_result(&db, true);
        assert_eq!(integrity_check_decision(Some(&db), 0), None);

        // A backup copied over it in place: different bytes, same inode.
        std::fs::write(&db, b"different content from a backup").unwrap();
        assert_eq!(
            integrity_check_decision(Some(&db), 0),
            None,
            "an in-place overwrite is not caught until the next start (R29-1)"
        );
    }

    #[test]
    fn the_migration_lock_identity_does_not_change_when_the_host_is_renamed() {
        let cell = OnceLock::new();
        let first = lock_identity(&cell, || "before".to_owned());
        assert_eq!(lock_identity(&cell, || "after".to_owned()), first);
        assert!(first.starts_with("before:"));
    }

    #[tokio::test]
    async fn migrate_personal_db_forces_full_check_on_first_open_then_skips_same_run_reopen() {
        // End-to-end proof that migrate_personal_db's real call path
        // actually reaches the Option D gate. A brand-new file's first
        // migration always applies all 8 real personal_*.sql versions --
        // nothing needs to be hand-seeded to force that -- which is exactly
        // the "applied a real migration" case the gate must run the full
        // integrity_check for on this, its first open.
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let user_id = "gate-test-user";
        let persona_id = "gate-test-persona";
        let db_path = tempdir
            .path()
            .join("users")
            .join(user_id)
            .join("personas")
            .join(persona_id)
            .join("personal.db");

        assert!(
            !is_marked_checked_for_test(&db_path),
            "a path never opened by this process must not already be in the gate"
        );

        let first = migrate_personal_db(user_id, persona_id, TEST_KEY_HEX).await;
        let marked_after_first = is_marked_checked_for_test(&db_path);
        let second = migrate_personal_db(user_id, persona_id, TEST_KEY_HEX).await;

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }

        assert_eq!(
            first.expect("first migration, which applies every real version, must succeed"),
            21,
            "a brand-new personal.db must apply every real migration version on first open"
        );
        assert!(
            marked_after_first,
            "the first open, having applied a real migration and run the full \
             integrity_check, must record this path as checked so a same-run reopen \
             can skip it"
        );
        assert_eq!(
            second.expect("a same-run reopen of an already-checked file must not error"),
            0,
            "no migrations are pending on the second open of an already-migrated file"
        );
    }

    // -- schema shape drift detection (items.id=477) -------------------------
    //
    // validate_manifest()/validate_v1_rerun_safety() above only look at
    // statement *kind* and ordering -- neither catches a plain typo or
    // accidental column rename inside a CREATE TABLE/ALTER TABLE statement,
    // which would otherwise only surface as a runtime "no such column" error
    // against a real user's encrypted DB, long after the schema file was
    // written. This test runs every prefix's full migration chain against a
    // fresh in-memory connection, introspects the resulting schema via
    // sqlite_master/PRAGMA table_info, and diffs the result against a
    // checked-in golden snapshot (tests/golden/schema_shape.txt) -- any
    // accidental drift in table/column shape fails cargo test immediately.
    //
    // Prefixes are read directly from SCHEMA_FILES rather than a separate
    // hand-maintained list, so a newly added prefix is picked up
    // automatically instead of silently going unchecked.
    //
    // An intentional schema change updates the snapshot the same way an
    // intentional Gate1-4 golden-vector fixture update does (see
    // tests/golden_vectors.rs's own header): re-run with
    // UPDATE_SCHEMA_SNAPSHOT=1 set, then review and commit the diff.

    fn all_schema_prefixes() -> Vec<&'static str> {
        let mut prefixes: Vec<&'static str> = SCHEMA_FILES.iter().map(|f| f.prefix).collect();
        prefixes.sort_unstable();
        prefixes.dedup();
        prefixes
    }

    /// Deterministic textual description of every user table's columns in
    /// the connection's current schema. Table order is sorted; column order
    /// is left as PRAGMA table_info returns it (declaration order) -- a
    /// genuine column reorder is exactly the kind of drift this should catch.
    async fn describe_schema_shape(conn: &mut SqliteConnection) -> String {
        let tables: Vec<(String,)> = sqlx::query_as(
            "SELECT name FROM sqlite_master \
             WHERE type = 'table' AND name NOT LIKE 'sqlite_%' \
             ORDER BY name",
        )
        .fetch_all(&mut *conn)
        .await
        .expect("sqlite_master query must succeed against a freshly migrated in-memory db");

        let mut out = String::new();
        for (table,) in tables {
            out.push_str(&format!("TABLE {table}\n"));
            // PRAGMA table_info's table-name argument isn't a normal bindable
            // query parameter in SQLite -- safe to interpolate directly since
            // `table` came from sqlite_master itself, never external input.
            let columns: Vec<(i64, String, String, i64, Option<String>, i64)> =
                sqlx::query_as(&format!("PRAGMA table_info({table})"))
                    .fetch_all(&mut *conn)
                    .await
                    .unwrap_or_else(|e| panic!("PRAGMA table_info({table}) failed: {e}"));
            for (_cid, name, col_type, notnull, dflt, pk) in columns {
                out.push_str(&format!(
                    "  {name} {col_type} notnull={notnull} pk={pk} default={dflt:?}\n"
                ));
            }
        }
        out
    }

    fn schema_shape_golden_path() -> std::path::PathBuf {
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("golden")
            .join("schema_shape.txt")
    }

    #[tokio::test]
    async fn test_schema_shape_matches_golden_snapshot() {
        let mut actual = String::new();
        for prefix in all_schema_prefixes() {
            let mut conn = make_test_conn().await;
            run_migrations(&mut conn, prefix, None)
                .await
                .unwrap_or_else(|e| panic!("migrating prefix '{prefix}' failed: {e}"));
            actual.push_str(&format!("=== {prefix} ===\n"));
            actual.push_str(&describe_schema_shape(&mut conn).await);
        }

        let golden_path = schema_shape_golden_path();

        if std::env::var("UPDATE_SCHEMA_SNAPSHOT").is_ok() {
            std::fs::write(&golden_path, &actual)
                .unwrap_or_else(|e| panic!("failed to write {golden_path:?}: {e}"));
            return;
        }

        let expected = std::fs::read_to_string(&golden_path).unwrap_or_else(|e| {
            panic!(
                "could not read {golden_path:?}: {e} -- if this is a brand-new schema \
                 file/prefix, generate the snapshot by re-running this test with \
                 UPDATE_SCHEMA_SNAPSHOT=1 set, then review and commit the diff"
            )
        });

        assert_eq!(
            actual,
            expected,
            "schema shape drift detected against {}: if this change is intentional, \
             regenerate the snapshot by re-running this test with \
             UPDATE_SCHEMA_SNAPSHOT=1 set, then review and commit the diff",
            golden_path.display()
        );
    }

    // -- items.id=585: FK-safe rebuild migrations ---------------------------
    //
    // Scratch, SQLCipher-keyed files under a tempdir -- the same engine
    // production uses. Nothing here touches a real data root.

    /// Every non-comment `DROP TABLE` in a schema file that is not an
    /// FK-off migration must be justified here: which tables (if any)
    /// reference the dropped table at the version it is dropped. A new
    /// rebuild migration then cannot silently repeat items.id=585's D1 --
    /// the author has to either list it in FK_OFF_MIGRATIONS or write down
    /// why the drop cannot cascade or fail.
    const AUDITED_NO_FK_REFERENCES: &[(&str, u32, &str, &str)] = &[
        (
            "outputs",
            7,
            "outputs",
            "the only `REFERENCES outputs(` clauses at v7 are self-references inside \
             outputs_new (parent_output_id, superseded_by, both ON DELETE SET NULL) on \
             columns new at v7, copied as NULL, so the DROP nulls nothing. \
             focus_run_steps.output_id (outputs_009) references outputs but is created \
             after v7",
        ),
        (
            "personal",
            17,
            "pf_standing_preferences",
            "no schema file declares a foreign key to pf_standing_preferences, so the \
             DROP cascades nowhere. Its keep_private rows are copied first",
        ),
        (
            "shared",
            11,
            "focus_settings_friction_decisions",
            "no table references it",
        ),
        (
            "shared",
            13,
            "tier3_providers",
            "no table references it (rows were copied into providers first)",
        ),
        (
            "shared",
            17,
            "context_group_members",
            "child table, nothing references it, dropped before its parent",
        ),
        (
            "shared",
            17,
            "context_groups",
            "its only child, context_group_members, is dropped first in the same file",
        ),
        ("shared", 20, "focus_settings", "no table references it"),
        (
            "shared",
            20,
            "focus_settings_friction_decisions",
            "no table references it",
        ),
        (
            "tier3_cookies",
            2,
            "tier3_provider_cookies",
            "no table references it (rows were copied to cloud_chat_provider_cookies first)",
        ),
    ];

    #[test]
    fn every_drop_table_is_fk_off_or_audited() {
        let mut seen: Vec<(String, u32, String)> = Vec::new();
        for f in SCHEMA_FILES {
            for stmt in parse_statements(f.sql) {
                let upper = stmt.trim_start().to_uppercase();
                let Some(rest) = upper.strip_prefix("DROP TABLE") else {
                    continue;
                };
                let rest = rest.trim_start();
                let table = rest
                    .strip_prefix("IF EXISTS")
                    .unwrap_or(rest)
                    .trim()
                    .to_lowercase();
                seen.push((f.prefix.to_owned(), f.version, table.clone()));
                let audited = AUDITED_NO_FK_REFERENCES
                    .iter()
                    .any(|(p, v, t, _)| *p == f.prefix && *v == f.version && *t == table);
                assert!(
                    fk_off_required(f.prefix, f.version) || audited,
                    "{} v{} drops table `{table}`: add it to FK_OFF_MIGRATIONS (if other \
                     tables reference it) or to AUDITED_NO_FK_REFERENCES with the reason \
                     the drop cannot cascade or fail",
                    f.prefix,
                    f.version
                );
            }
        }
        for (p, v, t, _) in AUDITED_NO_FK_REFERENCES {
            assert!(
                seen.iter()
                    .any(|(sp, sv, st)| sp == p && sv == v && st == t),
                "stale AUDITED_NO_FK_REFERENCES entry: {p} v{v} no longer drops `{t}`"
            );
        }
    }

    async fn open_keyed_scratch(path: &Path) -> SqliteConnection {
        SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .foreign_keys(true)
            .pragma("key", format!("\"x'{TEST_KEY_HEX}'\""))
            .connect()
            .await
            .expect("scratch db must open")
    }

    /// Builds a "before" database: applies every `prefix` schema file with
    /// version <= `max_version`, statement by statement, leaving the
    /// connection's foreign-key enforcement on.
    /// items.id=903: shared_048 re-seeds the Writing Assistant (DELETE then INSERT of its
    /// rows), so the tests of 039 to 045, which inspect the shared_038 seed rows on a
    /// fresh or hand-built older database, run the chain up to shared_047 only.
    const BEFORE_WA_REBUILD: u32 = 47;

    async fn run_shared_before_wa_rebuild(conn: &mut SqliteConnection) -> u32 {
        let steps: Vec<Step> = get_migration_steps("shared")
            .into_iter()
            .filter(|s| s.version <= BEFORE_WA_REBUILD)
            .collect();
        run_migrations_with_steps(conn, "shared", None, None, &steps)
            .await
            .unwrap()
    }

    async fn apply_versions_up_to(conn: &mut SqliteConnection, prefix: &str, max_version: u32) {
        for (version, sql) in get_migration_files(prefix) {
            if version > max_version {
                break;
            }
            for stmt in parse_statements(sql) {
                sqlx::query(&stmt)
                    .execute(&mut *conn)
                    .await
                    .unwrap_or_else(|e| panic!("{prefix} v{version} setup failed: {e}"));
            }
        }
    }

    async fn exec_all(conn: &mut SqliteConnection, statements: &[&str]) {
        for stmt in statements {
            sqlx::query(stmt)
                .execute(&mut *conn)
                .await
                .unwrap_or_else(|e| panic!("seed failed: {e}\n{stmt}"));
        }
    }

    async fn row_count(conn: &mut SqliteConnection, table: &str) -> i64 {
        sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {table}"))
            .fetch_one(&mut *conn)
            .await
            .unwrap_or_else(|e| panic!("count {table}: {e}"))
    }

    async fn fk_violations(conn: &mut SqliteConnection) -> Vec<(String, Option<i64>, String, i64)> {
        sqlx::query_as("PRAGMA foreign_key_check")
            .fetch_all(&mut *conn)
            .await
            .expect("foreign_key_check")
    }

    async fn foreign_keys_pragma(conn: &mut SqliteConnection) -> i64 {
        sqlx::query_scalar("PRAGMA foreign_keys")
            .fetch_one(&mut *conn)
            .await
            .expect("PRAGMA foreign_keys")
    }

    /// The 9 tables that reference focus_runs (6 NO ACTION, 3 ON DELETE
    /// CASCADE) plus focus_runs itself.
    const FOCUS_RUN_TABLES: &[&str] = &[
        "focus_runs",
        "focus_run_snapshots",
        "extract_confirm_candidates",
        "focus_run_steps",
        "model_quality_scores",
        "drift_observations",
        "run_history",
        "consent_decisions",
        "pf_fact_mentions",
        "outputs",
    ];

    #[tokio::test]
    async fn outputs_v10_to_v11_preserves_every_focus_run_child_row() {
        let tmp = tempfile::tempdir().unwrap();
        let mut conn = open_keyed_scratch(&tmp.path().join("outputs.db")).await;
        apply_versions_up_to(&mut conn, "outputs", 10).await;
        exec_all(
            &mut conn,
            &[
                "INSERT INTO focus_runs (id, focus_id, started_at) \
                 VALUES ('run1', 'f', '2026-01-01T00:00:00Z')",
                // ON DELETE CASCADE children
                "INSERT INTO focus_run_snapshots \
                 (id, focus_run_id, action_id, phase, checkpoint_hash, created_at) \
                 VALUES ('s1', 'run1', 'st', 1, 'h', '2026-01-01T00:00:00Z')",
                "INSERT INTO extract_confirm_candidates \
                 (focus_run_id, field_name, extracted_value, sensitivity, confidence) \
                 VALUES ('run1', 'n', 'v', 'personal', 0.5)",
                "INSERT INTO focus_run_steps \
                 (id, focus_run_id, action_id, sequence_index, created_at, updated_at) \
                 VALUES ('fs1', 'run1', 'st', 0, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                // NO ACTION children
                "INSERT INTO model_quality_scores \
                 (id, model_id, task_type, quality_score, signal_validity, focus_run_id, \
                  recorded_at) \
                 VALUES ('q1', 'm', 't', 0.9, 'valid', 'run1', '2026-01-01T00:00:00Z')",
                "INSERT INTO drift_observations \
                 (id, model_id, task_type, focus_run_id, observed_at) \
                 VALUES ('d1', 'm', 't', 'run1', '2026-01-01T00:00:00Z')",
                "INSERT INTO run_history \
                 (id, focus_run_id, focus_id, persona_id, created_at) \
                 VALUES ('h1', 'run1', 'f', 'p', '2026-01-01T00:00:00Z')",
                "INSERT INTO consent_decisions \
                 (id, focus_run_id, decision_type, decision, created_at) \
                 VALUES ('c1', 'run1', 'gate3', 'approved', '2026-01-01T00:00:00Z')",
                "INSERT INTO pf_fact_mentions \
                 (id, focus_run_id, category, fact_key, original_text, created_at) \
                 VALUES ('m1', 'run1', 'c', 'k', 't', '2026-01-01T00:00:00Z')",
                "INSERT INTO outputs (id, focus_run_id, output_type, created_at, updated_at) \
                 VALUES ('o1', 'run1', 'doc', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            ],
        )
        .await;

        let mut before = Vec::new();
        for table in FOCUS_RUN_TABLES {
            let n = row_count(&mut conn, table).await;
            assert_eq!(n, 1, "fixture must seed exactly one row in {table}");
            before.push(n);
        }

        let applied = run_migrations(&mut conn, "outputs", Some(TEST_KEY_HEX))
            .await
            .expect("v11 must apply to a populated outputs.db");
        assert_eq!(
            applied, 14,
            "outputs_011, outputs_012, outputs_013, outputs_014, outputs_015, outputs_016, \
             outputs_017, outputs_018, outputs_019, outputs_020, outputs_021, outputs_022, outputs_023 and outputs_024 were pending"
        );

        for (table, expected) in FOCUS_RUN_TABLES.iter().zip(before) {
            assert_eq!(
                row_count(&mut conn, table).await,
                expected,
                "{table} row count changed across the focus_runs rebuild"
            );
        }
        assert!(
            fk_violations(&mut conn).await.is_empty(),
            "foreign_key_check must be clean after the rebuild"
        );
        assert_eq!(
            foreign_keys_pragma(&mut conn).await,
            1,
            "enforcement must be restored"
        );
        // The point of v11: the widened CHECK accepts the new status.
        exec_all(
            &mut conn,
            &["INSERT INTO focus_runs (id, focus_id, status, started_at) \
               VALUES ('run2', 'f', 'awaiting_schedule', '2026-01-01T00:00:00Z')"],
        )
        .await;
    }

    /// items.id=809: outputs_012 adds pg_scan_pf_error. A populated v11
    /// database keeps its rows and every existing row reads back 0.
    #[tokio::test]
    async fn outputs_v11_to_v12_adds_pf_error_column_and_preserves_rows() {
        let tmp = tempfile::tempdir().unwrap();
        let mut conn = open_keyed_scratch(&tmp.path().join("outputs.db")).await;
        apply_versions_up_to(&mut conn, "outputs", 11).await;
        exec_all(
            &mut conn,
            &[
                "INSERT INTO focus_runs (id, focus_id, started_at) \
                 VALUES ('run1', 'f', '2026-01-01T00:00:00Z')",
                "INSERT INTO outputs \
                 (id, focus_run_id, output_type, created_at, updated_at, \
                  pg_scan_blocked, pg_scan_timed_out, pg_scan_completed_at) \
                 VALUES ('o1', 'run1', 'doc', '2026-01-01T00:00:00Z', \
                         '2026-01-01T00:00:00Z', 1, 1, '2026-01-01T00:00:00Z')",
            ],
        )
        .await;

        let applied = run_migrations(&mut conn, "outputs", Some(TEST_KEY_HEX))
            .await
            .expect("v12 must apply to a populated outputs.db");
        assert_eq!(
            applied, 13,
            "outputs_012, outputs_013, outputs_014, outputs_015, outputs_016, outputs_017, outputs_018, outputs_019, \
             outputs_020, outputs_021, outputs_022, outputs_023 and outputs_024 were pending"
        );

        let row: (i64, i64, i64) = sqlx::query_as(
            "SELECT pg_scan_blocked, pg_scan_timed_out, pg_scan_pf_error \
             FROM outputs WHERE id = 'o1'",
        )
        .fetch_one(&mut conn)
        .await
        .expect("the pre-existing row must survive with the new column readable");
        assert_eq!(
            row,
            (1, 1, 0),
            "existing rows keep their flags, pf_error defaults to 0"
        );
        assert_eq!(row_count(&mut conn, "outputs").await, 1);

        let rejected = sqlx::query("UPDATE outputs SET pg_scan_pf_error = 2 WHERE id = 'o1'")
            .execute(&mut conn)
            .await;
        assert!(
            rejected.is_err(),
            "the CHECK must reject values other than 0 and 1"
        );
    }

    /// items.id=881: outputs_013 adds the session and case stores. A populated
    /// v12 database keeps its rows, gains the six tables, and the new tables
    /// declare no foreign key to focus_runs or focus_run_snapshots (items.id=633
    /// rebuilds both) and no trigger (decisions.id=939).
    #[tokio::test]
    async fn outputs_v12_to_v13_adds_session_and_case_stores_without_run_foreign_keys() {
        const NEW_TABLES: [&str; 6] = [
            "session_variables",
            "case_records",
            "case_entities",
            "case_strategies",
            "config_deltas",
            "config_delta_entities",
        ];
        let tmp = tempfile::tempdir().unwrap();
        let mut conn = open_keyed_scratch(&tmp.path().join("outputs.db")).await;
        apply_versions_up_to(&mut conn, "outputs", 12).await;
        exec_all(
            &mut conn,
            &[
                "INSERT INTO focus_runs (id, focus_id, started_at) \
                 VALUES ('run1', 'f', '2026-01-01T00:00:00Z')",
                "INSERT INTO outputs (id, focus_run_id, output_type, created_at, updated_at) \
                 VALUES ('o1', 'run1', 'doc', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            ],
        )
        .await;

        let applied = run_migrations(&mut conn, "outputs", Some(TEST_KEY_HEX))
            .await
            .expect("v13 must apply to a populated outputs.db");
        assert_eq!(
            applied, 12,
            "outputs_013, outputs_014, outputs_015, outputs_016, outputs_017, outputs_018, outputs_019, outputs_020, outputs_021, outputs_022, outputs_023 and outputs_024 were pending"
        );
        assert_eq!(row_count(&mut conn, "outputs").await, 1);
        assert_eq!(row_count(&mut conn, "focus_runs").await, 1);

        for table in NEW_TABLES {
            assert_eq!(row_count(&mut conn, table).await, 0, "{table} starts empty");
            let fks: Vec<(String,)> = sqlx::query_as(&format!(
                "SELECT \"table\" FROM pragma_foreign_key_list('{table}')"
            ))
            .fetch_all(&mut conn)
            .await
            .unwrap();
            for (parent,) in fks {
                assert!(
                    NEW_TABLES.contains(&parent.as_str()),
                    "{table} must only reference tables of this file, found {parent}"
                );
            }
        }
        let triggers: Vec<(String,)> = sqlx::query_as(
            "SELECT name FROM sqlite_master WHERE type = 'trigger' AND tbl_name IN \
             ('session_variables','case_records','case_entities','case_strategies', \
              'config_deltas','config_delta_entities')",
        )
        .fetch_all(&mut conn)
        .await
        .unwrap();
        assert!(
            triggers.is_empty(),
            "no triggers on the new tables: {triggers:?}"
        );
        assert!(
            fk_violations(&mut conn).await.is_empty(),
            "foreign_key_check must be clean"
        );
    }

    /// items.id=881 follow-up: outputs_014 adds case_records.focus_id. A
    /// POPULATED v13 database keeps its case, its entity link and its strategy,
    /// the old row reads back an empty focus_id (listed for no Focus), the
    /// per-Focus partial index exists, and no foreign key or trigger appears.
    #[tokio::test]
    async fn outputs_v13_to_v14_adds_case_focus_id_and_preserves_a_populated_database() {
        let tmp = tempfile::tempdir().unwrap();
        let mut conn = open_keyed_scratch(&tmp.path().join("outputs.db")).await;
        apply_versions_up_to(&mut conn, "outputs", 13).await;
        exec_all(
            &mut conn,
            &[
                "INSERT INTO case_records \
                 (case_id, opened_by_run, opened_at, updated_at) \
                 VALUES ('case-old', 'run1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                "INSERT INTO case_entities (case_id, entity_id, role, linked_at) \
                 VALUES ('case-old', 'ent-1', 'primary', '2026-01-01T00:00:00Z')",
                "INSERT INTO case_strategies \
                 (case_id, source_run_id, source_action_id, source_attempt, strategy, \
                  outcome, recorded_at) \
                 VALUES ('case-old', 'run1', 'a', 0, 's', 'o', '2026-01-01T00:00:00Z')",
                "INSERT INTO session_variables \
                 (context_key, focus_id, name, value, written_by_run, created_at, updated_at) \
                 VALUES ('c', 'f', 'locked_intent', 'x', 'run1', \
                         '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                "INSERT INTO config_deltas \
                 (delta_id, session_reference, description, changed_at, recorded_by_run, \
                  created_at) \
                 VALUES ('delta-old', 's', 'd', '2026-01-01T00:00:00Z', 'run1', \
                         '2026-01-01T00:00:00Z')",
                "INSERT INTO config_delta_entities (delta_id, entity_id, status_changed_at) \
                 VALUES ('delta-old', 'ent-1', '2026-01-01T00:00:00Z')",
            ],
        )
        .await;

        let applied = run_migrations(&mut conn, "outputs", Some(TEST_KEY_HEX))
            .await
            .expect("v14 must apply to a populated outputs.db");
        assert_eq!(
            applied, 11,
            "outputs_014, outputs_015, outputs_016, outputs_017, outputs_018, outputs_019, outputs_020, outputs_021, outputs_022, outputs_023 and outputs_024 were pending"
        );

        for table in [
            "case_records",
            "case_entities",
            "case_strategies",
            "config_deltas",
            "config_delta_entities",
        ] {
            assert_eq!(row_count(&mut conn, table).await, 1, "{table} kept its row");
        }
        // The other three new columns: an old delta belongs to no Focus and no
        // case, an old strategy names no rung.
        let delta: (String, Option<String>) = sqlx::query_as(
            "SELECT focus_id, source_case_id FROM config_deltas WHERE delta_id = 'delta-old'",
        )
        .fetch_one(&mut conn)
        .await
        .unwrap();
        assert_eq!(delta, (String::new(), None));
        let rung: (Option<i64>,) =
            sqlx::query_as("SELECT rung_at FROM case_strategies WHERE case_id = 'case-old'")
                .fetch_one(&mut conn)
                .await
                .unwrap();
        assert_eq!(rung.0, None);
        let rung_check = sqlx::query(
            "INSERT INTO case_strategies \
             (case_id, source_run_id, source_action_id, source_attempt, strategy, \
              outcome, rung_at, recorded_at) \
             VALUES ('case-old', 'run1', 'b', 0, 's', 'o', 6, '2026-01-01T00:00:00Z')",
        )
        .execute(&mut conn)
        .await;
        assert!(
            rung_check.is_err(),
            "rung_at is held to 1..=5 by the schema"
        );
        let fk: Vec<(String, String)> = sqlx::query_as(
            "SELECT \"table\", on_delete FROM pragma_foreign_key_list('config_deltas')",
        )
        .fetch_all(&mut conn)
        .await
        .unwrap();
        assert_eq!(
            fk,
            [("case_records".to_owned(), "SET NULL".to_owned())],
            "source_case_id is the only foreign key and it clears on delete"
        );
        for idx in ["idx_config_deltas_focus", "idx_config_deltas_source_case"] {
            let n: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = ?",
            )
            .bind(idx)
            .fetch_one(&mut conn)
            .await
            .unwrap();
            assert_eq!(n, 1, "{idx} exists");
        }
        assert_eq!(row_count(&mut conn, "session_variables").await, 1);
        let old: (String,) =
            sqlx::query_as("SELECT focus_id FROM case_records WHERE case_id = 'case-old'")
                .fetch_one(&mut conn)
                .await
                .unwrap();
        assert_eq!(old.0, "", "a pre-existing case belongs to no Focus");

        // The column is NOT NULL and a new row can carry a real Focus id.
        let null_insert = sqlx::query(
            "INSERT INTO case_records (case_id, focus_id, opened_by_run, opened_at, updated_at) \
             VALUES ('case-null', NULL, 'run1', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z')",
        )
        .execute(&mut conn)
        .await;
        assert!(null_insert.is_err(), "focus_id is NOT NULL");
        exec_all(
            &mut conn,
            &["INSERT INTO case_records \
               (case_id, focus_id, opened_by_run, opened_at, updated_at) \
               VALUES ('case-new', 'tech-support', 'run1', \
                       '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z')"],
        )
        .await;

        let index: (String,) = sqlx::query_as(
            "SELECT sql FROM sqlite_master WHERE type = 'index' \
             AND name = 'idx_case_records_open_by_focus'",
        )
        .fetch_one(&mut conn)
        .await
        .expect("the per-Focus open index exists");
        assert!(
            index.0.contains("focus_id, updated_at DESC") && index.0.contains("closed_at IS NULL"),
            "{}",
            index.0
        );
        let fks: Vec<(String,)> =
            sqlx::query_as("SELECT \"table\" FROM pragma_foreign_key_list('case_records')")
                .fetch_all(&mut conn)
                .await
                .unwrap();
        assert!(fks.is_empty(), "case_records references nothing: {fks:?}");
        assert!(
            fk_violations(&mut conn).await.is_empty(),
            "foreign_key_check must be clean"
        );
    }

    /// items.id=895: outputs_015 adds pass_artifacts. A populated v14 database
    /// keeps its rows and the session store, and gains one empty table with no
    /// foreign key (items.id=633 rebuilds focus_runs), no trigger and the size
    /// and scope constraints.
    #[tokio::test]
    async fn outputs_v14_to_v15_adds_pass_artifacts_and_preserves_a_populated_database() {
        let tmp = tempfile::tempdir().unwrap();
        let mut conn = open_keyed_scratch(&tmp.path().join("outputs.db")).await;
        apply_versions_up_to(&mut conn, "outputs", 14).await;
        exec_all(
            &mut conn,
            &[
                "INSERT INTO focus_runs (id, focus_id, started_at) \
                 VALUES ('run1', 'f', '2026-01-01T00:00:00Z')",
                "INSERT INTO session_variables \
                 (context_key, focus_id, name, value, written_by_run, created_at, updated_at) \
                 VALUES ('c', 'f', 'locked_intent', 'x', 'run1', \
                         '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                "INSERT INTO case_records \
                 (case_id, focus_id, opened_by_run, opened_at, updated_at) \
                 VALUES ('case-1', 'tech-support', 'run1', \
                         '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            ],
        )
        .await;

        let applied = run_migrations(&mut conn, "outputs", Some(TEST_KEY_HEX))
            .await
            .expect("v15 must apply to a populated outputs.db");
        assert_eq!(
            applied, 10,
            "outputs_015, outputs_016, outputs_017, outputs_018, outputs_019, outputs_020, outputs_021, outputs_022, outputs_023 and outputs_024 were pending"
        );

        assert_eq!(row_count(&mut conn, "focus_runs").await, 1);
        assert_eq!(row_count(&mut conn, "session_variables").await, 1);
        assert_eq!(row_count(&mut conn, "case_records").await, 1);
        assert_eq!(row_count(&mut conn, "pass_artifacts").await, 0);

        let fks: Vec<(String,)> =
            sqlx::query_as("SELECT \"table\" FROM pragma_foreign_key_list('pass_artifacts')")
                .fetch_all(&mut conn)
                .await
                .unwrap();
        assert!(fks.is_empty(), "pass_artifacts references nothing: {fks:?}");
        let triggers: Vec<(String,)> = sqlx::query_as(
            "SELECT name FROM sqlite_master WHERE type = 'trigger' AND tbl_name = 'pass_artifacts'",
        )
        .fetch_all(&mut conn)
        .await
        .unwrap();
        assert!(triggers.is_empty(), "no triggers: {triggers:?}");
        let pk: Vec<(String,)> = sqlx::query_as(
            "SELECT name FROM pragma_table_info('pass_artifacts') WHERE pk > 0 ORDER BY pk",
        )
        .fetch_all(&mut conn)
        .await
        .unwrap();
        assert_eq!(
            pk,
            [
                ("context_key".to_owned(),),
                ("focus_id".to_owned(),),
                ("kind".to_owned(),)
            ],
            "one row per chat, Focus and kind"
        );
        let version: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM schema_version WHERE version = 15")
                .fetch_one(&mut conn)
                .await
                .unwrap();
        assert_eq!(version, 1);
        assert!(
            fk_violations(&mut conn).await.is_empty(),
            "foreign_key_check must be clean"
        );
    }

    /// items.id=884: outputs_016 adds step_reviews. A populated v15 database keeps
    /// its rows and gains one empty table that references focus_runs, with no
    /// trigger and the hash and size checks.
    #[tokio::test]
    async fn outputs_v15_to_v16_adds_step_reviews_and_preserves_a_populated_database() {
        let tmp = tempfile::tempdir().unwrap();
        let mut conn = open_keyed_scratch(&tmp.path().join("outputs.db")).await;
        apply_versions_up_to(&mut conn, "outputs", 15).await;
        exec_all(
            &mut conn,
            &[
                "INSERT INTO focus_runs (id, focus_id, started_at) \
                 VALUES ('run1', 'f', '2026-01-01T00:00:00Z')",
                "INSERT INTO pass_artifacts \
                 (context_key, focus_id, kind, content, written_by_run, created_at, updated_at) \
                 VALUES ('c', 'f', 'content_brief', 'x', 'run1', \
                         '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            ],
        )
        .await;

        let applied = run_migrations(&mut conn, "outputs", Some(TEST_KEY_HEX))
            .await
            .expect("v16 must apply to a populated outputs.db");
        assert_eq!(
            applied, 9,
            "outputs_016, outputs_017, outputs_018, outputs_019, outputs_020, outputs_021, outputs_022, outputs_023 and outputs_024 were pending"
        );

        assert_eq!(row_count(&mut conn, "focus_runs").await, 1);
        assert_eq!(row_count(&mut conn, "pass_artifacts").await, 1);
        assert_eq!(row_count(&mut conn, "step_reviews").await, 0);

        let fks: Vec<(String,)> =
            sqlx::query_as("SELECT \"table\" FROM pragma_foreign_key_list('step_reviews')")
                .fetch_all(&mut conn)
                .await
                .unwrap();
        assert_eq!(fks, [("focus_runs".to_owned(),)]);
        let triggers: Vec<(String,)> = sqlx::query_as(
            "SELECT name FROM sqlite_master WHERE type = 'trigger' AND tbl_name = 'step_reviews'",
        )
        .fetch_all(&mut conn)
        .await
        .unwrap();
        assert!(triggers.is_empty(), "no triggers: {triggers:?}");
        // A review needs a real run and a 64 character hash.
        let orphan = sqlx::query(
            "INSERT INTO step_reviews (review_id, focus_run_id, action_id, prompt_sha, \
             prompt_len, outcome, created_at, updated_at) \
             VALUES ('r', 'no-run', 'a', ?, 1, 'pending', 't', 't')",
        )
        .bind("a".repeat(64))
        .execute(&mut conn)
        .await;
        assert!(orphan.is_err(), "focus_run_id references focus_runs");
        let short_hash = sqlx::query(
            "INSERT INTO step_reviews (review_id, focus_run_id, action_id, prompt_sha, \
             prompt_len, outcome, created_at, updated_at) \
             VALUES ('r', 'run1', 'a', 'short', 1, 'pending', 't', 't')",
        )
        .execute(&mut conn)
        .await;
        assert!(short_hash.is_err(), "prompt_sha is a 64 character hash");
        let version: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM schema_version WHERE version = 16")
                .fetch_one(&mut conn)
                .await
                .unwrap();
        assert_eq!(version, 1);
        assert!(
            fk_violations(&mut conn).await.is_empty(),
            "foreign_key_check must be clean"
        );
    }

    /// items.id=593: outputs_021 adds nightly_judge_drops. A populated v20 database
    /// keeps its rows and the new table starts empty.
    #[tokio::test]
    async fn outputs_v20_to_v21_keeps_rows_and_adds_an_empty_drop_table() {
        let tmp = tempfile::tempdir().unwrap();
        let mut conn = open_keyed_scratch(&tmp.path().join("outputs.db")).await;
        apply_versions_up_to(&mut conn, "outputs", 20).await;
        exec_all(
            &mut conn,
            &[
                "INSERT INTO focus_runs (id, focus_id, started_at) \
                 VALUES ('run1', 'f', '2026-01-01T00:00:00Z')",
                "INSERT INTO outputs (id, focus_run_id, output_type, created_at, updated_at) \
                 VALUES ('o1', 'run1', 'doc', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            ],
        )
        .await;

        let applied = run_migrations(&mut conn, "outputs", Some(TEST_KEY_HEX))
            .await
            .expect("v21 must apply to a populated outputs.db");
        assert_eq!(
            applied, 4,
            "outputs_021, outputs_022, outputs_023 and outputs_024 were pending"
        );
        assert_eq!(row_count(&mut conn, "focus_runs").await, 1);
        assert_eq!(row_count(&mut conn, "outputs").await, 1);
        assert_eq!(row_count(&mut conn, "nightly_judge_drops").await, 0);
    }

    /// items.id=888 stage 4: outputs_019 adds focus_runs.context_key. A populated v18 database
    /// keeps its row, and the new column is NULL for it (a resumed run then has no chat:
    /// no latch read, no approval, as before this migration).
    #[tokio::test]
    async fn outputs_v18_to_v19_adds_context_key_null_for_existing_rows() {
        let tmp = tempfile::tempdir().unwrap();
        let mut conn = open_keyed_scratch(&tmp.path().join("outputs.db")).await;
        apply_versions_up_to(&mut conn, "outputs", 18).await;
        exec_all(
            &mut conn,
            &[
                "INSERT INTO focus_runs (id, focus_id, started_at, user_input, external_input) \
                 VALUES ('run1', 'f', '2026-01-01T00:00:00Z', 'User: hi', 'User: hi')",
            ],
        )
        .await;

        let applied = run_migrations(&mut conn, "outputs", Some(TEST_KEY_HEX))
            .await
            .expect("v19 must apply to a populated outputs.db");
        assert_eq!(
            applied, 6,
            "outputs_019, outputs_020, outputs_021, outputs_022, outputs_023 and outputs_024 were pending"
        );

        let row: (Option<String>, Option<String>) =
            sqlx::query_as("SELECT user_input, context_key FROM focus_runs WHERE id = 'run1'")
                .fetch_one(&mut conn)
                .await
                .unwrap();
        assert_eq!(row, (Some("User: hi".to_owned()), None));
    }

    /// items.id=883: outputs_018 adds focus_runs.external_input. A populated v17 database
    /// keeps its row, and the new column is NULL for it (which a resumed run reads as an
    /// empty external input, never as a copy of user_input).
    #[tokio::test]
    async fn outputs_v17_to_v18_adds_external_input_null_for_existing_rows() {
        let tmp = tempfile::tempdir().unwrap();
        let mut conn = open_keyed_scratch(&tmp.path().join("outputs.db")).await;
        apply_versions_up_to(&mut conn, "outputs", 17).await;
        exec_all(
            &mut conn,
            &[
                "INSERT INTO focus_runs (id, focus_id, started_at, user_input) \
                 VALUES ('run1', 'f', '2026-01-01T00:00:00Z', 'User: hi')",
            ],
        )
        .await;

        let applied = run_migrations(&mut conn, "outputs", Some(TEST_KEY_HEX))
            .await
            .expect("v18 must apply to a populated outputs.db");
        assert_eq!(
            applied, 7,
            "outputs_018, outputs_019, outputs_020, outputs_021, outputs_022, outputs_023 and outputs_024 were pending"
        );

        let row: (Option<String>, Option<String>) =
            sqlx::query_as("SELECT user_input, external_input FROM focus_runs WHERE id = 'run1'")
                .fetch_one(&mut conn)
                .await
                .unwrap();
        assert_eq!(row, (Some("User: hi".to_owned()), None));
    }

    /// items.id=901: outputs_017 adds plan_approvals and run_parks. A populated v16
    /// database keeps its rows and gains two empty tables with no foreign key and no
    /// trigger (items.id=633 rebuilds focus_runs and must not have to carry them), and the
    /// checks refuse a short digest and a negative ceiling.
    #[tokio::test]
    async fn outputs_v16_to_v17_adds_the_run_plan_tables_and_preserves_a_populated_database() {
        let tmp = tempfile::tempdir().unwrap();
        let mut conn = open_keyed_scratch(&tmp.path().join("outputs.db")).await;
        apply_versions_up_to(&mut conn, "outputs", 16).await;
        exec_all(
            &mut conn,
            &[
                "INSERT INTO focus_runs (id, focus_id, started_at) \
                 VALUES ('run1', 'f', '2026-01-01T00:00:00Z')",
                "INSERT INTO pass_artifacts \
                 (context_key, focus_id, kind, content, written_by_run, created_at, updated_at) \
                 VALUES ('c', 'f', 'content_brief', 'x', 'run1', \
                         '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            ],
        )
        .await;

        let applied = run_migrations(&mut conn, "outputs", Some(TEST_KEY_HEX))
            .await
            .expect("v17 must apply to a populated outputs.db");
        assert_eq!(
            applied, 8,
            "outputs_017, outputs_018, outputs_019, outputs_020, outputs_021, outputs_022, outputs_023 and outputs_024 were pending"
        );

        assert_eq!(row_count(&mut conn, "focus_runs").await, 1);
        assert_eq!(row_count(&mut conn, "pass_artifacts").await, 1);
        assert_eq!(row_count(&mut conn, "plan_approvals").await, 0);
        assert_eq!(row_count(&mut conn, "run_parks").await, 0);

        for table in ["plan_approvals", "run_parks"] {
            let fks: Vec<(String,)> = sqlx::query_as(&format!(
                "SELECT \"table\" FROM pragma_foreign_key_list('{table}')"
            ))
            .fetch_all(&mut conn)
            .await
            .unwrap();
            assert!(fks.is_empty(), "{table} has no foreign key: {fks:?}");
            let triggers: Vec<(String,)> = sqlx::query_as(&format!(
                "SELECT name FROM sqlite_master WHERE type = 'trigger' AND tbl_name = '{table}'"
            ))
            .fetch_all(&mut conn)
            .await
            .unwrap();
            assert!(triggers.is_empty(), "{table} has no trigger: {triggers:?}");
        }
        let short_digest = sqlx::query(
            "INSERT INTO plan_approvals (context_key, focus_id, digest, ceiling_micros, \
             created_at, updated_at) VALUES ('c', 'f', 'short', 1, 't', 't')",
        )
        .execute(&mut conn)
        .await;
        assert!(short_digest.is_err(), "the digest is 64 characters");
        let negative = sqlx::query(
            "INSERT INTO plan_approvals (context_key, focus_id, digest, ceiling_micros, \
             created_at, updated_at) VALUES ('c', 'f', ?, -1, 't', 't')",
        )
        .bind("a".repeat(64))
        .execute(&mut conn)
        .await;
        assert!(negative.is_err(), "the ceiling is not negative");
        let version: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM schema_version WHERE version = 17")
                .fetch_one(&mut conn)
                .await
                .unwrap();
        assert_eq!(version, 1);
        assert!(
            fk_violations(&mut conn).await.is_empty(),
            "foreign_key_check must be clean"
        );
    }

    #[tokio::test]
    async fn personal_v1_to_v2_preserves_entity_facts_and_relationships() {
        let tmp = tempfile::tempdir().unwrap();
        let mut conn = open_keyed_scratch(&tmp.path().join("personal.db")).await;
        apply_versions_up_to(&mut conn, "personal", 1).await;
        exec_all(
            &mut conn,
            &[
                "INSERT INTO entities (id, entity_type, display_name) VALUES ('e1', 'person', 'A')",
                "INSERT INTO entities (id, entity_type, display_name) VALUES ('e2', 'person', 'B')",
                "INSERT INTO entity_facts \
                 (id, entity_id, field_name, field_value, sensitivity, source_persona_id) \
                 VALUES ('f1', 'e1', 'n', x'01', 'general', 'p')",
                // singleton (entity_id NULL) must also survive
                "INSERT INTO entity_facts \
                 (id, entity_id, field_name, field_value, sensitivity, source_persona_id) \
                 VALUES ('f2', NULL, 'n', x'02', 'general', 'p')",
                "INSERT INTO entity_relationships \
                 (id, from_entity_id, to_entity_id, relationship_type) \
                 VALUES ('r1', 'e1', 'e2', 'knows')",
            ],
        )
        .await;

        run_migrations(&mut conn, "personal", Some(TEST_KEY_HEX))
            .await
            .expect("personal must upgrade a populated v1 database");

        assert_eq!(row_count(&mut conn, "entities").await, 2);
        assert_eq!(row_count(&mut conn, "entity_facts").await, 2);
        assert_eq!(row_count(&mut conn, "entity_relationships").await, 1);
        assert!(fk_violations(&mut conn).await.is_empty());
        assert_eq!(foreign_keys_pragma(&mut conn).await, 1);
        let facts_sql: String =
            sqlx::query_scalar("SELECT sql FROM sqlite_master WHERE name = 'entity_facts'")
                .fetch_one(&mut conn)
                .await
                .unwrap();
        assert!(
            facts_sql.contains("REFERENCES entities(") && !facts_sql.contains("entities_v2"),
            "entity_facts must still reference `entities` after the rename"
        );
    }

    const FAKE_V1: &str = "CREATE TABLE IF NOT EXISTS schema_version \
        (version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL, description TEXT NOT NULL);\n\
        INSERT OR IGNORE INTO schema_version (version, applied_at, description) \
        VALUES (1, 'x', 'x');";

    async fn migration_lock_row(conn: &mut SqliteConnection) -> (Option<String>, Option<String>) {
        sqlx::query_as("SELECT locked_at, locked_by FROM migration_lock WHERE id = 1")
            .fetch_one(&mut *conn)
            .await
            .expect("migration_lock row")
    }

    #[tokio::test]
    async fn failed_step_releases_migration_lock() {
        use sqlx::Connection;
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("fake.db");
        let steps = [
            Step {
                version: 1,
                sql: FAKE_V1,
                fk_off: false,
            },
            Step {
                version: 2,
                sql: "CREATE TABLE IF NOT EXISTS u (id INTEGER);\n\
                      INSERT INTO no_such_table (id) VALUES (1);",
                fk_off: false,
            },
        ];
        let mut conn = open_keyed_scratch(&db).await;
        let result =
            run_migrations_with_steps(&mut conn, "fake", Some(TEST_KEY_HEX), None, &steps).await;
        assert!(matches!(result, Err(MigrationError::Failed { .. })));
        // Closing the connection is what discarded the leaked release in
        // production: an open transaction is rolled back on close.
        conn.close().await.unwrap();

        let mut verify = open_keyed_scratch(&db).await;
        assert_eq!(
            migration_lock_row(&mut verify).await,
            (None, None),
            "a failed step must not leave migration_lock held"
        );
    }

    async fn fk_scratch_db(path: &Path, orphan: bool) -> SqliteConnection {
        let mut conn = open_keyed_scratch(path).await;
        exec_all(
            &mut conn,
            &[
                "CREATE TABLE p (id INTEGER PRIMARY KEY)",
                "CREATE TABLE c (id INTEGER PRIMARY KEY, pid INTEGER REFERENCES p(id))",
                "INSERT INTO p (id) VALUES (1)",
                "INSERT INTO c (id, pid) VALUES (1, 1)",
            ],
        )
        .await;
        if orphan {
            // a violation that predates the migration under test
            exec_all(
                &mut conn,
                &[
                    "PRAGMA foreign_keys=OFF",
                    "INSERT INTO c (id, pid) VALUES (2, 99)",
                    "PRAGMA foreign_keys=ON",
                ],
            )
            .await;
        }
        conn
    }

    #[tokio::test]
    async fn fk_off_step_that_creates_new_orphans_is_rejected_and_restored() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("fake.db");
        let mut conn = fk_scratch_db(&db, false).await;
        let steps = [
            Step {
                version: 1,
                sql: FAKE_V1,
                fk_off: false,
            },
            Step {
                version: 2,
                // with enforcement off this drop succeeds and orphans c(1)
                sql: "DROP TABLE p;\n\
                      INSERT OR IGNORE INTO schema_version (version, applied_at, description) \
                      VALUES (2, 'x', 'x');",
                fk_off: true,
            },
        ];
        let err = run_migrations_with_steps(&mut conn, "fake", Some(TEST_KEY_HEX), None, &steps)
            .await
            .expect_err("a step that orphans rows must be rejected");
        match err {
            MigrationError::Failed { diagnostic, .. } => {
                let d = diagnostic.unwrap_or_default();
                assert!(d.contains("foreign_key_check") && d.contains('c'), "{d}");
            }
            other => panic!("expected Failed, got {other:?}"),
        }
        assert_eq!(
            row_count(&mut conn, "p").await,
            1,
            "the drop must roll back"
        );
        assert_eq!(foreign_keys_pragma(&mut conn).await, 1);
        assert_eq!(migration_lock_row(&mut conn).await, (None, None));
    }

    #[tokio::test]
    async fn fk_off_step_is_not_blocked_by_a_preexisting_orphan() {
        let tmp = tempfile::tempdir().unwrap();
        let mut conn = fk_scratch_db(&tmp.path().join("fake.db"), true).await;
        let steps = [
            Step {
                version: 1,
                sql: FAKE_V1,
                fk_off: false,
            },
            Step {
                version: 2,
                sql: "CREATE TABLE IF NOT EXISTS z (id INTEGER);\n\
                      INSERT OR IGNORE INTO schema_version (version, applied_at, description) \
                      VALUES (2, 'x', 'x');",
                fk_off: true,
            },
        ];
        let applied =
            run_migrations_with_steps(&mut conn, "fake", Some(TEST_KEY_HEX), None, &steps)
                .await
                .expect("an existing, unrelated violation must not block the step");
        assert_eq!(applied, 2);
        assert_eq!(foreign_keys_pragma(&mut conn).await, 1);
    }

    // -- items.id=966: keys_007 (export events, Persona import aliases) --------

    const KEYS_007_TABLES: [&str; 3] = [
        "export_events",
        "export_event_personas",
        "persona_import_aliases",
    ];

    fn keys_steps_up_to(version: u32) -> Vec<Step> {
        get_migration_steps("keys")
            .into_iter()
            .filter(|s| s.version <= version)
            .collect()
    }

    /// A version 6 database in a real encrypted file, with a Persona name and a
    /// provider key in it.
    async fn populated_keys_v6(path: &Path, key: &str) {
        use sqlx::Connection;
        let mut conn = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .connect()
            .await
            .unwrap();
        run_migrations_with_steps(&mut conn, "keys", Some(key), None, &keys_steps_up_to(6))
            .await
            .expect("version 6");
        exec_all(
            &mut conn,
            &[
                "INSERT INTO persona_registry \
                    (persona_id, display_name, persona_type, color, created_at) \
                 VALUES ('p-1', 'Health', 'protected', '#112233', '2026-01-01T00:00:00Z')",
                "INSERT INTO integration_keys \
                    (id, provider, key_type, credential_label, credential, auth_type, created_at) \
                 VALUES ('k-1', 'fixture-host', 'qr_hosted', 'fixture-host', 'secret', \
                         'api_key', '2026-01-01T00:00:00Z')",
            ],
        )
        .await;
        assert_eq!(get_applied_version(&mut conn).await, 6);
        for table in KEYS_007_TABLES {
            assert!(!table_exists(&mut conn, table).await, "{table} before");
        }
        conn.close().await.unwrap();
    }

    async fn assert_old_rows_survive(conn: &mut SqliteConnection) {
        let name: String = sqlx::query_scalar(
            "SELECT display_name FROM persona_registry WHERE persona_id = 'p-1'",
        )
        .fetch_one(&mut *conn)
        .await
        .unwrap();
        assert_eq!(name, "Health");
        let credential: String =
            sqlx::query_scalar("SELECT credential FROM integration_keys WHERE id = 'k-1'")
                .fetch_one(&mut *conn)
                .await
                .unwrap();
        assert_eq!(credential, "secret");
    }

    #[tokio::test]
    async fn keys_007_upgrades_a_populated_version_6_file_once() {
        use sqlx::Connection;
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("integration_keys.db");
        populated_keys_v6(&db, TEST_KEY_HEX).await;

        let mut conn = open_keyed_scratch(&db).await;
        let applied = run_migrations_with_steps(
            &mut conn,
            "keys",
            Some(TEST_KEY_HEX),
            None,
            &keys_steps_up_to(7),
        )
        .await
        .unwrap();
        assert_eq!(applied, 1, "only version 7 was pending");
        assert_eq!(get_applied_version(&mut conn).await, 7);
        for table in KEYS_007_TABLES {
            assert!(table_exists(&mut conn, table).await, "{table}");
            assert_eq!(row_count(&mut conn, table).await, 0, "{table}");
        }
        assert_old_rows_survive(&mut conn).await;
        conn.close().await.unwrap();

        let mut again = open_keyed_scratch(&db).await;
        let applied = run_migrations_with_steps(
            &mut again,
            "keys",
            Some(TEST_KEY_HEX),
            None,
            &keys_steps_up_to(7),
        )
        .await
        .unwrap();
        assert_eq!(applied, 0);
        assert_old_rows_survive(&mut again).await;
    }

    /// A version 7 that fails at its very last statement, after every table, index
    /// and its own version row, leaves nothing of itself and no lock. The real
    /// file then applies.
    #[tokio::test]
    async fn a_failing_keys_007_leaves_version_6_and_a_free_lock() {
        use sqlx::Connection;
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("integration_keys.db");
        populated_keys_v6(&db, TEST_KEY_HEX).await;

        let mut steps = keys_steps_up_to(7);
        let last = steps.last_mut().expect("version 7");
        assert_eq!(last.version, 7);
        last.sql = Box::leak(
            format!("{}\nINSERT INTO no_such_table (id) VALUES (1);\n", last.sql).into_boxed_str(),
        );
        let mut conn = open_keyed_scratch(&db).await;
        let result =
            run_migrations_with_steps(&mut conn, "keys", Some(TEST_KEY_HEX), None, &steps).await;
        match result {
            Err(MigrationError::Failed { diagnostic, .. }) => {
                assert!(diagnostic.unwrap_or_default().contains("no_such_table"));
            }
            other => panic!("expected Failed, got {other:?}"),
        }
        conn.close().await.unwrap();

        let mut verify = open_keyed_scratch(&db).await;
        assert_eq!(get_applied_version(&mut verify).await, 6);
        let left: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master \
             WHERE name LIKE '%export_event%' OR name LIKE '%persona_import%'",
        )
        .fetch_one(&mut verify)
        .await
        .unwrap();
        assert_eq!(left, 0, "no table or index of version 7 stays");
        assert_eq!(migration_lock_row(&mut verify).await, (None, None));
        assert_old_rows_survive(&mut verify).await;

        let applied = run_migrations_with_steps(
            &mut verify,
            "keys",
            Some(TEST_KEY_HEX),
            None,
            &keys_steps_up_to(7),
        )
        .await
        .expect("the real version 7 applies after the failure");
        assert_eq!(applied, 1);
        for table in KEYS_007_TABLES {
            assert!(table_exists(&mut verify, table).await, "{table}");
        }
        assert_old_rows_survive(&mut verify).await;
    }

    // -- items.id=637: keys_009 (confirmed recovery phrases) -------------------

    /// The migration's number, read from the file list, so a renumbering does
    /// not edit these tests.
    fn confirmations_version() -> u32 {
        get_migration_steps("keys")
            .into_iter()
            .find(|s| s.sql.contains("recovery_confirmations"))
            .expect("the confirmations migration")
            .version
    }

    #[tokio::test]
    async fn the_recovery_confirmations_migration_upgrades_a_populated_file_once() {
        use sqlx::Connection;
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("integration_keys.db");
        populated_keys_v6(&db, TEST_KEY_HEX).await;
        let version = confirmations_version();
        let mut conn = open_keyed_scratch(&db).await;
        run_migrations_with_steps(
            &mut conn,
            "keys",
            Some(TEST_KEY_HEX),
            None,
            &keys_steps_up_to(version - 1),
        )
        .await
        .unwrap();
        assert!(!table_exists(&mut conn, "recovery_confirmations").await);

        run_migrations(&mut conn, "keys", Some(TEST_KEY_HEX))
            .await
            .unwrap();
        assert!(table_exists(&mut conn, "recovery_confirmations").await);
        assert_eq!(row_count(&mut conn, "recovery_confirmations").await, 0);
        assert_old_rows_survive(&mut conn).await;
        assert_eq!(
            run_migrations(&mut conn, "keys", Some(TEST_KEY_HEX))
                .await
                .unwrap(),
            0
        );
        conn.close().await.unwrap();
    }

    /// The opener the app uses upgrades an old file the first time it opens it.
    #[tokio::test]
    async fn the_keys_opener_upgrades_an_old_file() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().unwrap();
        std::env::set_var("QR_DATA_ROOT", tempdir.path());
        let user_id = "keys-007-user";
        let dir = tempdir.path().join("users").join(user_id);
        std::fs::create_dir_all(&dir).unwrap();
        let key = dk(user_id, DbPurpose::IntegrationKeys, subkeys::ACCOUNT_SCOPE);
        populated_keys_v6(&dir.join("integration_keys.db"), &key).await;

        let opened = crate::persistence::integration_keys_store::open_integration_keys_db(
            user_id,
            TEST_KEY_HEX,
        )
        .await;

        match saved_root {
            Some(v) => std::env::set_var("QR_DATA_ROOT", v),
            None => std::env::remove_var("QR_DATA_ROOT"),
        }
        let mut conn = opened.expect("the opener");
        let latest = get_migration_steps("keys").iter().map(|s| s.version).max();
        assert_eq!(Some(get_applied_version(&mut conn).await), latest);
        for table in KEYS_007_TABLES {
            assert!(table_exists(&mut conn, table).await, "{table}");
        }
        assert_old_rows_survive(&mut conn).await;
    }

    // -- items.id=756: keys_012 (one Preferred per scope, newest wins) --------

    /// id, user, persona, focus, provider, preference, enabled_at, created_at
    type PreferenceFixtureRow<'a> = (
        &'a str,
        &'a str,
        Option<&'a str>,
        Option<&'a str>,
        &'a str,
        &'a str,
        Option<&'a str>,
        &'a str,
    );

    /// A version 9 file in a real encrypted file holding two and three
    /// Preferred providers at one scope, as rows written before items.id=756.
    async fn keys_v9_with_double_preferred(path: &Path) -> SqliteConnection {
        let mut conn = open_keyed_scratch(path).await;
        run_migrations_with_steps(
            &mut conn,
            "keys",
            Some(TEST_KEY_HEX),
            None,
            &keys_steps_up_to(9),
        )
        .await
        .expect("version 9");
        let rows: &[PreferenceFixtureRow] = &[
            // id, user, persona, focus, provider, preference, enabled_at, created_at
            (
                "a-old",
                "u1",
                None,
                None,
                "prov-a",
                "preferred",
                Some("2026-01-01T00:00:00Z"),
                "2026-01-01T00:00:00Z",
            ),
            (
                "a-new",
                "u1",
                None,
                None,
                "prov-b",
                "preferred",
                Some("2026-02-01T00:00:00Z"),
                "2026-01-02T00:00:00Z",
            ),
            (
                "a-none",
                "u1",
                None,
                None,
                "prov-c",
                "preferred",
                None,
                "2026-03-01T00:00:00Z",
            ),
            (
                "a-allowed",
                "u1",
                None,
                None,
                "prov-d",
                "allowed",
                Some("2026-04-01T00:00:00Z"),
                "2026-01-01T00:00:00Z",
            ),
            // A tie on enabled_at: the later created_at wins.
            (
                "p-first",
                "u1",
                Some("p1"),
                None,
                "prov-a",
                "preferred",
                Some("2026-05-01T00:00:00Z"),
                "2026-05-01T00:00:00Z",
            ),
            (
                "p-second",
                "u1",
                Some("p1"),
                None,
                "prov-b",
                "preferred",
                Some("2026-05-01T00:00:00Z"),
                "2026-05-02T00:00:00Z",
            ),
            // One Preferred at a scope, and the same providers at another scope.
            (
                "f-only",
                "u1",
                None,
                Some("f1"),
                "prov-a",
                "preferred",
                Some("2026-01-01T00:00:00Z"),
                "2026-01-01T00:00:00Z",
            ),
            (
                "u2-a",
                "u2",
                None,
                None,
                "prov-a",
                "preferred",
                Some("2026-01-01T00:00:00Z"),
                "2026-01-01T00:00:00Z",
            ),
        ];
        for (id, user, persona, focus, provider, pref, enabled, created) in rows {
            sqlx::query(
                "INSERT INTO user_provider_preference
                 (id, user_id, persona_id, focus_id, provider_id, login_available,
                  user_preference, enabled_at, created_at, plan_key, model_id)
                 VALUES (?, ?, ?, ?, ?, 1, ?, ?, ?, 'plan', 'model')",
            )
            .bind(id)
            .bind(user)
            .bind(persona)
            .bind(focus)
            .bind(provider)
            .bind(pref)
            .bind(enabled)
            .bind(created)
            .execute(&mut conn)
            .await
            .expect("fixture row");
        }
        conn
    }

    async fn preference_of(conn: &mut SqliteConnection, id: &str) -> (String, Option<String>) {
        sqlx::query_as(
            "SELECT user_preference, enabled_at FROM user_provider_preference WHERE id = ?",
        )
        .bind(id)
        .fetch_one(&mut *conn)
        .await
        .expect("row")
    }

    #[tokio::test]
    async fn keys_012_keeps_the_newest_preferred_at_each_scope_and_changes_nothing_else() {
        use sqlx::Connection;
        let tmp = tempfile::tempdir().unwrap();
        let mut conn = keys_v9_with_double_preferred(&tmp.path().join("integration_keys.db")).await;
        let three_preferred: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM user_provider_preference
             WHERE user_id = 'u1' AND persona_id IS NULL AND focus_id IS NULL
               AND user_preference = 'preferred'",
        )
        .fetch_one(&mut conn)
        .await
        .unwrap();
        assert_eq!(
            three_preferred, 3,
            "the file holds three Preferred at one scope"
        );

        run_migrations(&mut conn, "keys", Some(TEST_KEY_HEX))
            .await
            .expect("migrate");

        for (id, want) in [
            ("a-old", "allowed"),
            ("a-new", "preferred"),
            ("a-none", "allowed"),
            ("a-allowed", "allowed"),
            ("p-first", "allowed"),
            ("p-second", "preferred"),
            ("f-only", "preferred"),
            ("u2-a", "preferred"),
        ] {
            assert_eq!(preference_of(&mut conn, id).await.0, want, "{id}");
        }
        // Only user_preference changed.
        assert_eq!(
            preference_of(&mut conn, "a-old").await.1.as_deref(),
            Some("2026-01-01T00:00:00Z")
        );
        let kept: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM user_provider_preference
             WHERE plan_key = 'plan' AND model_id = 'model'",
        )
        .fetch_one(&mut conn)
        .await
        .unwrap();
        assert_eq!(kept, 8);
        // A second run changes nothing.
        assert_eq!(
            run_migrations(&mut conn, "keys", Some(TEST_KEY_HEX))
                .await
                .unwrap(),
            0
        );
        conn.close().await.unwrap();
    }

    /// keys_013 adds copied_from_scope to the existing rows as NULL (a copy made
    /// before it cannot be told from a choice) and checks its values.
    #[tokio::test]
    async fn keys_013_adds_the_copy_mark_as_null_and_checks_it() {
        use sqlx::Connection;
        let tmp = tempfile::tempdir().unwrap();
        let mut conn = keys_v9_with_double_preferred(&tmp.path().join("integration_keys.db")).await;
        run_migrations(&mut conn, "keys", Some(TEST_KEY_HEX))
            .await
            .unwrap();
        let marked: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM user_provider_preference WHERE copied_from_scope IS NOT NULL",
        )
        .fetch_one(&mut conn)
        .await
        .unwrap();
        assert_eq!(marked, 0);
        for ok in ["account", "persona"] {
            sqlx::query(
                "UPDATE user_provider_preference SET copied_from_scope = ? WHERE id = 'f-only'",
            )
            .bind(ok)
            .execute(&mut conn)
            .await
            .unwrap();
        }
        assert!(sqlx::query(
            "UPDATE user_provider_preference SET copied_from_scope = 'focus' WHERE id = 'f-only'"
        )
        .execute(&mut conn)
        .await
        .is_err());
        conn.close().await.unwrap();
    }

    /// items.id=756: keys_012 and keys_013 come straight after keys_011. A file at 11, the
    /// version of next, reaches 13 and records every listed version once.
    #[tokio::test]
    async fn the_keys_versions_after_11_follow_on() {
        use sqlx::Connection;
        let listed: Vec<u32> = get_migration_steps("keys")
            .iter()
            .map(|s| s.version)
            .collect();
        assert_eq!(listed, (1..=14).collect::<Vec<u32>>());
        let tmp = tempfile::tempdir().unwrap();
        let mut conn = keys_v9_with_double_preferred(&tmp.path().join("integration_keys.db")).await;
        run_migrations_with_steps(
            &mut conn,
            "keys",
            Some(TEST_KEY_HEX),
            None,
            &keys_steps_up_to(11),
        )
        .await
        .unwrap();
        let applied = run_migrations(&mut conn, "keys", Some(TEST_KEY_HEX))
            .await
            .unwrap();
        // 12 and 13 (items.id=756), and 14 (items.id=1085).
        assert_eq!(applied, 3);
        let recorded: Vec<i64> =
            sqlx::query_scalar("SELECT version FROM schema_version ORDER BY version")
                .fetch_all(&mut conn)
                .await
                .unwrap();
        assert_eq!(recorded, (1..=14).collect::<Vec<i64>>());
        conn.close().await.unwrap();
    }

    // -- items.id=1061: keys_008 (user-added library models, model speed) ---

    const KEYS_008_TABLES: [&str; 2] = ["user_local_models", "model_speed"];

    /// One row for every version 7 table that the migrator does not fill.
    const KEYS_007_ROWS: &[&str] = &[
        "INSERT INTO integration_keys \
            (id, provider, key_type, credential_label, credential, auth_type, created_at) \
         VALUES ('k-1', 'fixture-host', 'qr_hosted', 'fixture-host', 'secret', 'api_key', 't')",
        "INSERT INTO provider_consent (id, provider_id, attributes_hash, consented_at) \
         VALUES ('c-1', 'p', 'h', 't')",
        "INSERT INTO provider_limits \
            (id, metric, period, scope_kind, limit_value, created_at, updated_at) \
         VALUES ('l-1', 'requests', 'day', 'all', 5, 't', 't')",
        "INSERT INTO provider_usage_ledger (id, recorded_at, provider_id, model_id) \
         VALUES ('u-1', 't', 'p', 'm')",
        "INSERT INTO price_overrides (provider_id, model_id, pricing, updated_at) \
         VALUES ('p', 'm', '{}', 't')",
        "INSERT INTO calibration (provider_id, model_id, updated_at) VALUES ('p', 'm', 't')",
        "INSERT INTO provider_rate_snapshot (provider_id, observed_at) VALUES ('p', 't')",
        "INSERT INTO provider_live_models (provider_id, model_id, first_seen_at, last_seen_at) \
         VALUES ('p', 'm', 't', 't')",
        "INSERT INTO provider_model_refresh (provider_id, refreshed_at, listed_count) \
         VALUES ('p', 't', 1)",
        "INSERT INTO persona_registry \
            (persona_id, display_name, persona_type, color, created_at) \
         VALUES ('p-1', 'Health', 'protected', '#112233', 't')",
        "INSERT INTO user_provider_preference \
            (id, user_id, provider_id, user_preference, created_at) \
         VALUES ('r-1', 'u', 'p', 'allowed', 't')",
        "INSERT INTO group_sync_settings (persona_id, group_id, folder_path, updated_at) \
         VALUES ('p-1', 'g', 'f', 't')",
        "INSERT INTO persona_share_sync_settings \
            (persona_id, share_id, role, folder_path, updated_at) \
         VALUES ('p-1', 's', 'owner', 'f', 't')",
        "INSERT INTO persona_view_share_settings \
            (recipient_user_id, share_id, folder_path, updated_at) \
         VALUES ('u2', 's', 'f', 't')",
        "INSERT INTO export_events (export_id, exported_at) VALUES ('e-1', 't')",
        "INSERT INTO export_event_personas (export_id, persona_id, section_count, fact_count) \
         VALUES ('e-1', 'p-1', 1, 2)",
        "INSERT INTO persona_import_aliases (source_persona_id, persona_id, created_at) \
         VALUES ('old', 'p-1', 't')",
    ];

    /// A version 7 database in a real encrypted file, with a row in every
    /// table.
    async fn populated_keys_v7(path: &Path, key: &str) {
        use sqlx::Connection;
        let mut conn = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .connect()
            .await
            .unwrap();
        run_migrations_with_steps(&mut conn, "keys", Some(key), None, &keys_steps_up_to(7))
            .await
            .expect("version 7");
        exec_all(&mut conn, KEYS_007_ROWS).await;
        assert_eq!(get_applied_version(&mut conn).await, 7);
        for table in KEYS_008_TABLES {
            assert!(!table_exists(&mut conn, table).await, "{table} before");
        }
        conn.close().await.unwrap();
    }

    /// Every row of every version 7 table as text, and every object's SQL.
    /// The two bookkeeping tables are left out: a migration writes them.
    async fn keys_v7_content(conn: &mut SqliteConnection) -> Vec<String> {
        keys_content(conn, &KEYS_008_TABLES).await
    }

    /// keys_v7_content with the skipped tables stated.
    async fn keys_content(conn: &mut SqliteConnection, skip: &[&str]) -> Vec<String> {
        let objects: Vec<(String, String, Option<String>)> =
            sqlx::query_as("SELECT name, type, sql FROM sqlite_master ORDER BY name")
                .fetch_all(&mut *conn)
                .await
                .unwrap();
        let mut out = Vec::new();
        for (name, kind, sql) in objects {
            if skip.iter().any(|t| name.contains(t)) {
                continue;
            }
            out.push(format!("{name} {sql:?}"));
            if kind != "table" || name == "schema_version" || name == "migration_lock" {
                continue;
            }
            let columns: Vec<String> =
                sqlx::query_scalar(&format!("SELECT name FROM pragma_table_info('{name}')"))
                    .fetch_all(&mut *conn)
                    .await
                    .unwrap();
            let quoted: Vec<String> = columns.iter().map(|c| format!("quote({c})")).collect();
            let rows: Vec<String> = sqlx::query_scalar(&format!(
                "SELECT {} FROM {name} ORDER BY 1",
                quoted.join(" || ',' || ")
            ))
            .fetch_all(&mut *conn)
            .await
            .unwrap();
            assert!(!rows.is_empty(), "{name} needs a row in KEYS_007_ROWS");
            out.extend(rows);
        }
        out
    }

    #[tokio::test]
    async fn keys_008_upgrades_a_populated_version_7_file_once() {
        use sqlx::Connection;
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("integration_keys.db");
        populated_keys_v7(&db, TEST_KEY_HEX).await;
        let mut conn = open_keyed_scratch(&db).await;
        let before = keys_v7_content(&mut conn).await;

        let applied = run_migrations_with_steps(
            &mut conn,
            "keys",
            Some(TEST_KEY_HEX),
            None,
            &keys_steps_up_to(8),
        )
        .await
        .unwrap();
        assert_eq!(applied, 1, "only version 8 was pending");
        assert_eq!(get_applied_version(&mut conn).await, 8);
        for table in KEYS_008_TABLES {
            assert!(table_exists(&mut conn, table).await, "{table}");
            assert_eq!(row_count(&mut conn, table).await, 0, "{table}");
        }
        assert_eq!(keys_v7_content(&mut conn).await, before);
        conn.close().await.unwrap();

        let mut again = open_keyed_scratch(&db).await;
        let applied = run_migrations_with_steps(
            &mut again,
            "keys",
            Some(TEST_KEY_HEX),
            None,
            &keys_steps_up_to(8),
        )
        .await
        .unwrap();
        assert_eq!(applied, 0);
        assert_eq!(keys_v7_content(&mut again).await, before);
    }

    /// A version 8 that fails at its very last statement leaves nothing of
    /// itself and no lock. The real file then applies.
    #[tokio::test]
    async fn a_failing_keys_008_leaves_version_7_and_a_free_lock() {
        use sqlx::Connection;
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("integration_keys.db");
        populated_keys_v7(&db, TEST_KEY_HEX).await;

        let mut steps = keys_steps_up_to(8);
        let last = steps.last_mut().expect("version 8");
        assert_eq!(last.version, 8);
        last.sql = Box::leak(
            format!("{}\nINSERT INTO no_such_table (id) VALUES (1);\n", last.sql).into_boxed_str(),
        );
        let mut conn = open_keyed_scratch(&db).await;
        let before = keys_v7_content(&mut conn).await;
        let result =
            run_migrations_with_steps(&mut conn, "keys", Some(TEST_KEY_HEX), None, &steps).await;
        match result {
            Err(MigrationError::Failed { diagnostic, .. }) => {
                assert!(diagnostic.unwrap_or_default().contains("no_such_table"));
            }
            other => panic!("expected Failed, got {other:?}"),
        }
        conn.close().await.unwrap();

        let mut verify = open_keyed_scratch(&db).await;
        assert_eq!(get_applied_version(&mut verify).await, 7);
        for table in KEYS_008_TABLES {
            assert!(!table_exists(&mut verify, table).await, "{table}");
        }
        assert_eq!(migration_lock_row(&mut verify).await, (None, None));
        assert_eq!(keys_v7_content(&mut verify).await, before);

        let applied = run_migrations_with_steps(
            &mut verify,
            "keys",
            Some(TEST_KEY_HEX),
            None,
            &keys_steps_up_to(8),
        )
        .await
        .expect("the real version 8 applies after the failure");
        assert_eq!(applied, 1);
        assert_eq!(keys_v7_content(&mut verify).await, before);
    }

    /// items.id=637 after items.id=1061: a version 7 database and a version 8
    /// one with models in it both reach 9 with every row as it was.
    #[tokio::test]
    async fn keys_009_upgrades_populated_version_7_and_version_8_files() {
        use sqlx::Connection;
        assert_eq!(confirmations_version(), 9);
        for from in [7, 8] {
            let tmp = tempfile::tempdir().unwrap();
            let db = tmp.path().join("integration_keys.db");
            populated_keys_v7(&db, TEST_KEY_HEX).await;
            let mut conn = open_keyed_scratch(&db).await;
            if from == 8 {
                run_migrations_with_steps(
                    &mut conn,
                    "keys",
                    Some(TEST_KEY_HEX),
                    None,
                    &keys_steps_up_to(8),
                )
                .await
                .unwrap();
                exec_all(
                    &mut conn,
                    &[
                        "INSERT INTO user_local_models (name, pin, size_bytes, added_at) \
                         VALUES ('m:1b', \
                         '0000000000000000000000000000000000000000000000000000000000000000', \
                         1, 't')",
                        "INSERT INTO model_speed (model, samples_json, updated_at) \
                         VALUES ('m:1b', '[]', 't')",
                    ],
                )
                .await;
            }
            assert_eq!(get_applied_version(&mut conn).await, from);
            // Version 8's tables are compared only where they already exist.
            let mut skip = vec!["recovery_confirmations"];
            if from == 7 {
                skip.extend(KEYS_008_TABLES);
            }
            let before = keys_content(&mut conn, &skip).await;

            run_migrations_with_steps(
                &mut conn,
                "keys",
                Some(TEST_KEY_HEX),
                None,
                &keys_steps_up_to(confirmations_version()),
            )
            .await
            .unwrap();
            assert_eq!(get_applied_version(&mut conn).await, 9, "from {from}");
            assert!(table_exists(&mut conn, "recovery_confirmations").await);
            // The file's own row, not the runner's fallback for a file that
            // records another number.
            let recorded: String =
                sqlx::query_scalar("SELECT description FROM schema_version WHERE version = 9")
                    .fetch_one(&mut conn)
                    .await
                    .unwrap();
            assert!(recorded.starts_with("items.id=637"), "{recorded}");
            for table in KEYS_008_TABLES {
                let rows = i64::from(from == 8);
                assert_eq!(
                    row_count(&mut conn, table).await,
                    rows,
                    "{table} from {from}"
                );
            }
            assert_eq!(keys_content(&mut conn, &skip).await, before, "from {from}");
            conn.close().await.unwrap();
        }
    }

    // -- DB1-1: a leaked migration_lock -------------------------------------

    fn fake_v1_steps() -> [Step; 1] {
        [Step {
            version: 1,
            sql: FAKE_V1,
            fk_off: false,
        }]
    }

    /// A migrated scratch file whose migration_lock row is then set by hand,
    /// as a holder that never reached release_lock() would leave it.
    async fn scratch_with_held_lock(db: &Path, locked_by: &str) {
        let mut conn = open_keyed_scratch(db).await;
        run_migrations_with_steps(
            &mut conn,
            "fake",
            Some(TEST_KEY_HEX),
            None,
            &fake_v1_steps(),
        )
        .await
        .expect("scratch file must migrate");
        sqlx::query("UPDATE migration_lock SET locked_at = ?, locked_by = ? WHERE id = 1")
            .bind(now())
            .bind(locked_by)
            .execute(&mut conn)
            .await
            .unwrap();
        use sqlx::Connection;
        conn.close().await.unwrap();
    }

    #[tokio::test]
    async fn a_lock_leaked_by_this_process_does_not_block_the_next_open_of_the_file() {
        // A dropped open future (a timeout, a Stop) leaves this process's own
        // lock row behind. The path lock rules out a live holder in this
        // process, so the next open of that file must not wait 5 minutes.
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("fake.db");
        scratch_with_held_lock(&db, &process_id()).await;
        let mut conn = open_keyed_scratch(&db).await;
        let result = run_migrations_with_steps(
            &mut conn,
            "fake",
            Some(TEST_KEY_HEX),
            Some(&db),
            &fake_v1_steps(),
        )
        .await;
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(migration_lock_row(&mut conn).await, (None, None));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_lock_left_by_a_dead_process_on_this_host_is_reclaimed_at_once() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("fake.db");
        let host = gethostname::gethostname().to_string_lossy().into_owned();
        let dead = crate::test_support::procs::dead_pid();
        scratch_with_held_lock(&db, &format!("{host}:{dead}:an-older-run")).await;
        let mut conn = open_keyed_scratch(&db).await;
        let result = run_migrations_with_steps(
            &mut conn,
            "fake",
            Some(TEST_KEY_HEX),
            None,
            &fake_v1_steps(),
        )
        .await;
        assert!(result.is_ok(), "{result:?}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_fresh_lock_held_by_a_live_process_still_blocks() {
        // The reclaim must not take a lock from a process that may still be
        // migrating: a live pid on this host, or another host.
        let tmp = tempfile::tempdir().unwrap();
        let host = gethostname::gethostname().to_string_lossy().into_owned();
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn sleep");
        for (n, holder) in [
            format!("{host}:{}:another-run", child.id()),
            "some-other-host:1:another-run".to_owned(),
        ]
        .into_iter()
        .enumerate()
        {
            let db = tmp.path().join(format!("fake-{n}.db"));
            scratch_with_held_lock(&db, &holder).await;
            let mut conn = open_keyed_scratch(&db).await;
            let result = run_migrations_with_steps(
                &mut conn,
                "fake",
                Some(TEST_KEY_HEX),
                Some(&db),
                &fake_v1_steps(),
            )
            .await;
            assert!(
                matches!(result, Err(MigrationError::Locked)),
                "{holder}: {result:?}"
            );
        }
        let _ = child.kill();
        let _ = child.wait();
    }

    // -- DB1-2: a failed integrity check must not be skipped later ----------

    #[tokio::test]
    async fn a_failed_integrity_check_keeps_failing_later_opens_of_the_same_file() {
        use sqlx::Connection;
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("damaged.db");
        // A row that breaks its table's CHECK constraint: both integrity_check
        // and quick_check report it.
        let mut conn = open_keyed_scratch(&db).await;
        exec_all(
            &mut conn,
            &[
                "CREATE TABLE t (x INTEGER CHECK (x > 0))",
                "PRAGMA ignore_check_constraints = ON",
                "INSERT INTO t (x) VALUES (-1)",
            ],
        )
        .await;
        conn.close().await.unwrap();

        let mut first = open_keyed_scratch(&db).await;
        let first = run_migrations_with_steps(
            &mut first,
            "fake",
            Some(TEST_KEY_HEX),
            Some(&db),
            &fake_v1_steps(),
        )
        .await;
        assert!(
            matches!(first, Err(MigrationError::Failed { .. })),
            "the first open reports the damage: {first:?}"
        );
        let mut second = open_keyed_scratch(&db).await;
        let second = run_migrations_with_steps(
            &mut second,
            "fake",
            Some(TEST_KEY_HEX),
            Some(&db),
            &fake_v1_steps(),
        )
        .await;
        assert!(
            matches!(second, Err(MigrationError::Failed { .. })),
            "a later open of the same damaged file must fail too: {second:?}"
        );
    }

    // -- Efficiency 1 Fix A: what is skipped and what is not -----------------------

    /// A second open of a file this process already migrated runs nothing: it does not
    /// even take the migration lock, so it returns at once while another connection
    /// holds the write lock. A different key, a file replaced at the same path, and a
    /// rotation's forget all make the next open migrate again.
    #[tokio::test]
    async fn fix_a_a_migrated_file_is_not_migrated_again_until_it_or_its_key_changes() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let saved_network = std::env::var("QR_NETWORK_STORAGE").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());
        std::env::remove_var("QR_NETWORK_STORAGE");
        let (user_id, persona_id) = ("fixa-user", "fixa-persona");
        let db_path = tempdir
            .path()
            .join("users")
            .join(user_id)
            .join("personas")
            .join(persona_id)
            .join("messages.db");
        let key = dk(user_id, DbPurpose::Messages, persona_id);

        migrate_messages_db(user_id, persona_id, TEST_KEY_HEX)
            .await
            .expect("first open migrates");
        assert!(already_migrated_this_run(&db_path, "messages", Some(&key)));
        assert!(
            !already_migrated_this_run(&db_path, "messages", Some(&"ab".repeat(32))),
            "another key is not the same entry"
        );

        // Another connection holds the write lock for longer than the busy timeout.
        // A skipped open touches nothing, so it returns at once.
        let mut writer = open_verify_conn(&db_path, Some(&key)).await;
        sqlx::query("BEGIN IMMEDIATE")
            .execute(&mut writer)
            .await
            .unwrap();
        let start = std::time::Instant::now();
        let second = migrate_messages_db(user_id, persona_id, TEST_KEY_HEX).await;
        let took = start.elapsed();
        sqlx::query("ROLLBACK").execute(&mut writer).await.unwrap();
        drop(writer);

        // A rotation forgets the user's files; another user's entry is kept.
        crate::persistence::migrations::forget_migrated_files_of_user("someone-else");
        let kept = already_migrated_this_run(&db_path, "messages", Some(&key));
        let forget = ForgetMigratedFiles::for_user(user_id);
        let forgotten = !already_migrated_this_run(&db_path, "messages", Some(&key));
        drop(forget);
        migrate_messages_db(user_id, persona_id, TEST_KEY_HEX)
            .await
            .unwrap();
        let again = already_migrated_this_run(&db_path, "messages", Some(&key));

        // The file replaced at the same path (a new file): migrated again.
        std::fs::remove_file(&db_path).unwrap();
        for side in ["-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{side}", db_path.display()));
        }
        std::fs::write(&db_path, b"").unwrap();
        let replaced_skipped = already_migrated_this_run(&db_path, "messages", Some(&key));
        let reopened = migrate_messages_db(user_id, persona_id, TEST_KEY_HEX).await;

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }
        if let Some(v) = saved_network {
            std::env::set_var("QR_NETWORK_STORAGE", v);
        }
        assert_eq!(second.unwrap(), 0);
        assert!(
            took < std::time::Duration::from_secs(1),
            "a skipped open waits for nothing: {took:?}"
        );
        assert!(kept, "another user's forget keeps this entry");
        assert!(forgotten, "the rotation's forget drops it");
        assert!(again, "the next open records it again");
        assert!(!replaced_skipped, "a replaced file is a new file");
        assert!(
            reopened.is_ok_and(|n| n > 0),
            "the replaced file is migrated again"
        );
    }

    // -- Efficiency 1 Fix A: timing --------------------------------------------

    /// Efficiency 1 Fix A: the time of one open, as the app opens a store (migrate, then
    /// the caller's own connection), repeated on the same files. Run by hand:
    /// cargo test --lib -- --ignored --nocapture fix_a_open_timing
    #[tokio::test]
    #[ignore]
    async fn fix_a_open_timing() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let saved_network = std::env::var("QR_NETWORK_STORAGE").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());
        std::env::remove_var("QR_NETWORK_STORAGE");
        let (user_id, persona_id) = ("timing-user", "timing-persona");
        const N: u32 = 200;
        let mut lines = Vec::new();
        for name in ["outputs", "personal", "messages"] {
            let open = || async {
                match name {
                    "outputs" => drop(
                        crate::persistence::output_store::open_outputs_db(
                            user_id,
                            persona_id,
                            TEST_KEY_HEX,
                        )
                        .await
                        .unwrap(),
                    ),
                    "personal" => drop(
                        crate::persistence::personal_store::open_personal_db(
                            user_id,
                            persona_id,
                            TEST_KEY_HEX,
                        )
                        .await
                        .unwrap(),
                    ),
                    _ => drop(
                        crate::persistence::message_store::open_messages_db(
                            user_id,
                            persona_id,
                            TEST_KEY_HEX,
                        )
                        .await
                        .unwrap(),
                    ),
                }
            };
            open().await; // creates and migrates the file
            let start = std::time::Instant::now();
            for _ in 0..N {
                open().await;
            }
            let per = start.elapsed().as_secs_f64() * 1000.0 / f64::from(N);
            lines.push(format!("{name}.db: {per:.2} ms per open ({N} opens)"));
        }
        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }
        if let Some(v) = saved_network {
            std::env::set_var("QR_NETWORK_STORAGE", v);
        }
        for l in lines {
            println!("FIX_A_TIMING {l}");
        }
    }

    // -- DB1-3: an open while another connection writes ---------------------

    #[tokio::test]
    async fn an_open_waits_for_another_connections_write_instead_of_failing() {
        use sqlx::Connection;
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let saved_network = std::env::var("QR_NETWORK_STORAGE").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());
        std::env::remove_var("QR_NETWORK_STORAGE");

        let (user_id, persona_id) = ("busy-user", "busy-persona");
        migrate_messages_db(user_id, persona_id, TEST_KEY_HEX)
            .await
            .expect("first open creates the file");
        let db_path = tempdir
            .path()
            .join("users")
            .join(user_id)
            .join("personas")
            .join(persona_id)
            .join("messages.db");
        let key = dk(user_id, DbPurpose::Messages, persona_id);

        // Another connection holds the write lock for a short while, as a
        // run saving a message would.
        let mut writer = open_verify_conn(&db_path, Some(&key)).await;
        sqlx::query("BEGIN IMMEDIATE")
            .execute(&mut writer)
            .await
            .unwrap();
        let release = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            sqlx::query("COMMIT").execute(&mut writer).await.unwrap();
            writer.close().await.unwrap();
        });

        // Efficiency 1 Fix A would skip this second open of a file already migrated in
        // this process; forget it so the open runs the v1 replay this test is about.
        forget_migrated_for_test(&db_path);
        let result = migrate_messages_db(user_id, persona_id, TEST_KEY_HEX).await;
        release.await.unwrap();

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }
        if let Some(v) = saved_network {
            std::env::set_var("QR_NETWORK_STORAGE", v);
        }
        assert!(
            result.is_ok(),
            "an open must wait for the writer (busy_timeout), not fail at once: {result:?}"
        );
    }

    /// DB1-3: the step's own transaction. Another connection takes the write lock
    /// after the migration lock was acquired; the v1 replay reads before it
    /// writes, so without a write as its first statement it fails at once.
    #[tokio::test]
    async fn a_migration_step_waits_for_a_writer_that_arrives_after_the_lock() {
        use sqlx::Connection;
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("fake.db");
        let mut conn = open_keyed_scratch(&db).await;
        run_migrations_with_steps(
            &mut conn,
            "fake",
            Some(TEST_KEY_HEX),
            None,
            &fake_v1_steps(),
        )
        .await
        .expect("scratch file must migrate");

        let mut writer = open_keyed_scratch(&db).await;
        sqlx::query("BEGIN IMMEDIATE")
            .execute(&mut writer)
            .await
            .unwrap();
        let release = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            sqlx::query("COMMIT").execute(&mut writer).await.unwrap();
            writer.close().await.unwrap();
        });
        // A read, then a write: the shape of a v1 replay over a real schema.
        let reads_first = [Step {
            version: 1,
            sql: "SELECT version FROM schema_version;\n\
                  INSERT OR IGNORE INTO schema_version (version, applied_at, description) \
                  VALUES (1, 'x', 'x');",
            fk_off: false,
        }];
        let result = run_pending(&mut conn, "fake", None, &reads_first).await;
        release.await.unwrap();
        assert!(result.is_ok(), "{result:?}");
    }

    // -- items.id=261: migration failure and rollback paths (tests only) ------
    //
    // Each test drives run_migrations_with_steps on a keyed scratch file with
    // invented steps, closes the connection (which is what would discard an
    // open transaction), and checks the file from a NEW connection.

    async fn count_rows(conn: &mut SqliteConnection, sql: &str) -> i64 {
        sqlx::query_scalar(sql)
            .fetch_one(&mut *conn)
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"))
    }

    fn failed_diagnostic(result: &Result<u32, MigrationError>) -> (String, String) {
        match result {
            Err(MigrationError::Failed {
                plain_language,
                diagnostic,
                ..
            }) => (
                plain_language.clone(),
                diagnostic.clone().unwrap_or_default(),
            ),
            other => panic!("expected MigrationError::Failed, got {other:?}"),
        }
    }

    /// A failure in version 3 keeps version 2, which committed in its own
    /// SAVEPOINT, and leaves nothing of version 3. A later run with version 3
    /// fixed applies version 3 only: version 2 is not run again (its SQL here
    /// would fail on a re-run, so a re-run would show).
    #[tokio::test]
    async fn i261_a_later_version_failing_keeps_the_earlier_ones_and_a_retry_applies_only_the_rest()
    {
        use sqlx::Connection;
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("fake.db");
        let v1 = Step {
            version: 1,
            sql: FAKE_V1,
            fk_off: false,
        };
        let v2 = Step {
            version: 2,
            sql: "CREATE TABLE a (id INTEGER);",
            fk_off: false,
        };
        let bad_v3 = Step {
            version: 3,
            sql: "CREATE TABLE b (id INTEGER);\n\
                  INSERT INTO b (id) VALUES (1);\n\
                  INSERT INTO no_such_table (id) VALUES (1);",
            fk_off: false,
        };
        let mut conn = open_keyed_scratch(&db).await;
        let first = run_migrations_with_steps(
            &mut conn,
            "fake",
            Some(TEST_KEY_HEX),
            None,
            &[v1, v2, bad_v3],
        )
        .await;
        let (_, diagnostic) = failed_diagnostic(&first);
        assert!(diagnostic.contains("no_such_table"), "{diagnostic}");
        conn.close().await.unwrap();

        let mut verify = open_keyed_scratch(&db).await;
        assert_eq!(get_applied_version(&mut verify).await, 2);
        assert!(table_exists(&mut verify, "a").await, "version 2 stays");
        assert!(
            !table_exists(&mut verify, "b").await,
            "nothing of version 3 stays"
        );
        assert_eq!(
            count_rows(
                &mut verify,
                "SELECT COUNT(*) FROM schema_version WHERE version = 3"
            )
            .await,
            0
        );
        assert_eq!(migration_lock_row(&mut verify).await, (None, None));
        verify.close().await.unwrap();

        let good_v3 = Step {
            version: 3,
            sql: "CREATE TABLE b (id INTEGER);",
            fk_off: false,
        };
        let mut again = open_keyed_scratch(&db).await;
        let second = run_migrations_with_steps(
            &mut again,
            "fake",
            Some(TEST_KEY_HEX),
            None,
            &[
                Step {
                    version: 1,
                    sql: FAKE_V1,
                    fk_off: false,
                },
                Step {
                    version: 2,
                    sql: "CREATE TABLE a (id INTEGER);",
                    fk_off: false,
                },
                good_v3,
            ],
        )
        .await;
        assert_eq!(
            second.expect("the fixed version applies"),
            1,
            "only version 3 ran"
        );
        assert_eq!(get_applied_version(&mut again).await, 3);
        assert!(table_exists(&mut again, "b").await);
        assert_eq!(count_rows(&mut again, "SELECT COUNT(*) FROM b").await, 0);
    }

    /// A step that changes rows and then fails takes the row changes back with
    /// it, not only its new tables: the UPDATE, DELETE and INSERT before the
    /// failing statement are all undone.
    #[tokio::test]
    async fn i261_a_failing_step_undoes_its_row_changes_as_well_as_its_tables() {
        use sqlx::Connection;
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("fake.db");
        let base = [
            Step {
                version: 1,
                sql: FAKE_V1,
                fk_off: false,
            },
            Step {
                version: 2,
                sql: "CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT NOT NULL);\n\
                      INSERT INTO t (id, v) VALUES (1, 'one');\n\
                      INSERT INTO t (id, v) VALUES (2, 'two');",
                fk_off: false,
            },
        ];
        let mut conn = open_keyed_scratch(&db).await;
        run_migrations_with_steps(&mut conn, "fake", Some(TEST_KEY_HEX), None, &base)
            .await
            .expect("the base applies");
        conn.close().await.unwrap();

        let failing = [
            Step {
                version: 1,
                sql: FAKE_V1,
                fk_off: false,
            },
            Step {
                version: 2,
                sql: base[1].sql,
                fk_off: false,
            },
            Step {
                version: 3,
                sql: "UPDATE t SET v = 'changed';\n\
                      DELETE FROM t WHERE id = 2;\n\
                      INSERT INTO t (id, v) VALUES (3, 'three');\n\
                      ALTER TABLE t ADD COLUMN w TEXT;\n\
                      INSERT INTO t (id, v) VALUES (1, 'duplicate key');",
                fk_off: false,
            },
        ];
        let mut conn = open_keyed_scratch(&db).await;
        let result =
            run_migrations_with_steps(&mut conn, "fake", Some(TEST_KEY_HEX), None, &failing).await;
        failed_diagnostic(&result);
        conn.close().await.unwrap();

        let mut verify = open_keyed_scratch(&db).await;
        assert_eq!(get_applied_version(&mut verify).await, 2);
        let rows: Vec<(i64, String)> = sqlx::query_as("SELECT id, v FROM t ORDER BY id")
            .fetch_all(&mut verify)
            .await
            .unwrap();
        assert_eq!(
            rows,
            vec![(1, "one".to_owned()), (2, "two".to_owned())],
            "every row change of the failed version is undone"
        );
        let columns: Vec<(i64, String, String, i64, Option<String>, i64)> =
            sqlx::query_as("PRAGMA table_info(t)")
                .fetch_all(&mut verify)
                .await
                .unwrap();
        assert!(
            !columns.iter().any(|c| c.1 == "w"),
            "the ALTER TABLE of the failed version is undone"
        );
    }

    /// The version 1 file re-runs on every open. When that re-run fails on a
    /// file already at version 2, the file keeps version 2 and its data, nothing
    /// the failed re-run created stays, and the lock is free.
    #[tokio::test]
    async fn i261_a_failing_v1_rerun_on_a_migrated_file_changes_nothing() {
        use sqlx::Connection;
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("fake.db");
        let v2 = Step {
            version: 2,
            sql: "CREATE TABLE kept (id INTEGER);\nINSERT INTO kept (id) VALUES (7);",
            fk_off: false,
        };
        let mut conn = open_keyed_scratch(&db).await;
        run_migrations_with_steps(
            &mut conn,
            "fake",
            Some(TEST_KEY_HEX),
            None,
            &[
                Step {
                    version: 1,
                    sql: FAKE_V1,
                    fk_off: false,
                },
                v2,
            ],
        )
        .await
        .expect("the base applies");
        conn.close().await.unwrap();

        let bad_v1 = Box::leak(
            format!(
                "{FAKE_V1}\nCREATE TABLE IF NOT EXISTS extra (id INTEGER);\n\
                 INSERT INTO no_such_table (id) VALUES (1);"
            )
            .into_boxed_str(),
        );
        let mut conn = open_keyed_scratch(&db).await;
        let result = run_migrations_with_steps(
            &mut conn,
            "fake",
            Some(TEST_KEY_HEX),
            None,
            &[
                Step {
                    version: 1,
                    sql: bad_v1,
                    fk_off: false,
                },
                Step {
                    version: 2,
                    sql: "CREATE TABLE kept (id INTEGER);",
                    fk_off: false,
                },
            ],
        )
        .await;
        failed_diagnostic(&result);
        conn.close().await.unwrap();

        let mut verify = open_keyed_scratch(&db).await;
        assert_eq!(get_applied_version(&mut verify).await, 2);
        assert!(!table_exists(&mut verify, "extra").await);
        assert_eq!(count_rows(&mut verify, "SELECT id FROM kept").await, 7);
        assert_eq!(migration_lock_row(&mut verify).await, (None, None));
    }

    /// An FK-off step that fails with an SQL error (not a foreign-key violation)
    /// undoes its work and turns enforcement back on for the same connection.
    #[tokio::test]
    async fn i261_an_fk_off_step_that_fails_restores_foreign_keys_and_undoes_its_work() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("fake.db");
        let mut conn = open_keyed_scratch(&db).await;
        assert_eq!(foreign_keys_pragma(&mut conn).await, 1);
        let result = run_migrations_with_steps(
            &mut conn,
            "fake",
            Some(TEST_KEY_HEX),
            None,
            &[
                Step {
                    version: 1,
                    sql: FAKE_V1,
                    fk_off: false,
                },
                Step {
                    version: 2,
                    sql: "CREATE TABLE p (id INTEGER PRIMARY KEY);\n\
                          INSERT INTO p (id) VALUES (1);\n\
                          INSERT INTO no_such_table (id) VALUES (1);",
                    fk_off: true,
                },
            ],
        )
        .await;
        failed_diagnostic(&result);
        assert_eq!(
            foreign_keys_pragma(&mut conn).await,
            1,
            "foreign-key enforcement is back on after the failed FK-off step"
        );
        assert!(!table_exists(&mut conn, "p").await);
        assert_eq!(get_applied_version(&mut conn).await, 1);
    }

    /// The error a failed step returns names the table and column of a broken
    /// constraint, never the row value that broke it, in the diagnostic or in
    /// the words shown to the user.
    #[tokio::test]
    async fn i261_a_failure_carries_no_row_value() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("fake.db");
        let secret = "jane.private@example.com";
        let sql = Box::leak(
            format!(
                "CREATE TABLE people (email TEXT UNIQUE, age INTEGER CHECK (age > 0));\n\
                 INSERT INTO people (email, age) VALUES ('{secret}', 40);\n\
                 INSERT INTO people (email, age) VALUES ('{secret}', 41);"
            )
            .into_boxed_str(),
        );
        let mut conn = open_keyed_scratch(&db).await;
        let result = run_migrations_with_steps(
            &mut conn,
            "fake",
            Some(TEST_KEY_HEX),
            None,
            &[
                Step {
                    version: 1,
                    sql: FAKE_V1,
                    fk_off: false,
                },
                Step {
                    version: 2,
                    sql,
                    fk_off: false,
                },
            ],
        )
        .await;
        let (plain, diagnostic) = failed_diagnostic(&result);
        assert!(diagnostic.contains("UNIQUE"), "{diagnostic}");
        assert!(!diagnostic.contains("jane"), "{diagnostic}");
        assert!(!plain.contains("jane"), "{plain}");
        let shown = format!("{}", result.unwrap_err());
        assert!(!shown.contains("jane"), "{shown}");
    }

    /// Test 6 of items.id=261, turned round by items.id=1067 (D1 ruling B): a
    /// damaged file that has a version to apply is reported BEFORE anything is
    /// applied, and keeps its old version (here 0: v1 never ran, so there is no
    /// schema_version at all), its tables and rows as they were, and a free lock.
    #[tokio::test]
    async fn i261_a_damaged_file_is_reported_and_keeps_its_old_version() {
        use sqlx::Connection;
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("damaged.db");
        let mut conn = open_keyed_scratch(&db).await;
        exec_all(
            &mut conn,
            &[
                "CREATE TABLE t (x INTEGER CHECK (x > 0))",
                "PRAGMA ignore_check_constraints = ON",
                "INSERT INTO t (x) VALUES (-1)",
            ],
        )
        .await;
        conn.close().await.unwrap();

        let mut conn = open_keyed_scratch(&db).await;
        let result = run_migrations_with_steps(
            &mut conn,
            "fake",
            Some(TEST_KEY_HEX),
            Some(&db),
            &[
                Step {
                    version: 1,
                    sql: FAKE_V1,
                    fk_off: false,
                },
                Step {
                    version: 2,
                    sql: "CREATE TABLE added (id INTEGER);",
                    fk_off: false,
                },
            ],
        )
        .await;
        let (plain, diagnostic) = failed_diagnostic(&result);
        assert!(plain.contains("found a problem"), "{plain}");
        assert!(diagnostic.is_empty());
        conn.close().await.unwrap();

        let mut verify = open_keyed_scratch(&db).await;
        assert_eq!(get_applied_version(&mut verify).await, 0, "nothing applied");
        assert!(!table_exists(&mut verify, "schema_version").await);
        assert!(!table_exists(&mut verify, "added").await);
        assert_eq!(
            row_count(&mut verify, "t").await,
            1,
            "the file is untouched"
        );
        assert_eq!(migration_lock_row(&mut verify).await, (None, None));
        assert!(failed_this_run(&db), "recorded as failed");
        assert_eq!(
            integrity_check_decision(Some(&db), 0),
            Some(true),
            "its next open runs the full check"
        );
    }

    /// items.id=1067 D3: a consistency check whose pragma RAISES an error is a
    /// failed check, not an error of its own. Here the error is SQLITE_NOTADB
    /// from a connection keyed with the wrong key, the plainest way to make the
    /// pragma raise; the trailing check used to pass such an error up with `?`
    /// as MigrationError::Sqlx (SQLite's own text, the file not recorded).
    #[tokio::test]
    async fn i1067_a_check_that_raises_an_error_is_a_failed_check() {
        use sqlx::Connection;
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("raised.db");
        let mut conn = open_keyed_scratch(&db).await;
        exec_all(&mut conn, &["CREATE TABLE t (x INTEGER)"]).await;
        conn.close().await.unwrap();
        let wrong = "1".repeat(64);
        let mut conn = SqliteConnectOptions::new()
            .filename(&db)
            .pragma("key", format!("\"x'{wrong}'\""))
            .connect()
            .await
            .unwrap();
        assert!(
            sqlx::query("PRAGMA quick_check")
                .fetch_optional(&mut conn)
                .await
                .is_err(),
            "the pragma itself raises on this connection"
        );
        assert!(!consistency_check(&mut conn, false, "fake").await);
        assert!(!consistency_check(&mut conn, true, "fake").await);
        assert!(matches!(
            damaged_file("fake"),
            MigrationError::Failed { diagnostic: None, ref plain_language, .. }
                if plain_language.contains("found a problem")
        ));
    }

    fn fake_steps(up_to: u32) -> Vec<Step> {
        let mut steps = vec![Step {
            version: 1,
            sql: FAKE_V1,
            fk_off: false,
        }];
        for (version, sql) in [
            (2, "CREATE TABLE v2 (id INTEGER);"),
            (3, "CREATE TABLE v3 (id INTEGER);"),
        ] {
            if version <= up_to {
                steps.push(Step {
                    version,
                    sql,
                    fk_off: false,
                });
            }
        }
        steps
    }

    /// A keyed scratch file migrated to `version` without a path (so nothing is
    /// recorded as checked), then given a CHECK violation.
    async fn migrated_then_damaged(db: &Path, version: u32) {
        use sqlx::Connection;
        let mut conn = open_keyed_scratch(db).await;
        run_migrations_with_steps(
            &mut conn,
            "fake",
            Some(TEST_KEY_HEX),
            None,
            &fake_steps(version),
        )
        .await
        .unwrap();
        exec_all(
            &mut conn,
            &[
                "CREATE TABLE t (x INTEGER CHECK (x > 0))",
                "PRAGMA ignore_check_constraints = ON",
                "INSERT INTO t (x) VALUES (-1)",
            ],
        )
        .await;
        conn.close().await.unwrap();
    }

    /// items.id=1067, the realistic case: a file at version 2 with damage and a
    /// version 3 to apply stays at version 2 with no version-3 table.
    #[tokio::test]
    async fn i1067_a_damaged_file_with_a_new_version_pending_stays_at_its_version() {
        use sqlx::Connection;
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("at-v2.db");
        migrated_then_damaged(&db, 2).await;
        let mut conn = open_keyed_scratch(&db).await;
        let result = run_migrations_with_steps(
            &mut conn,
            "fake",
            Some(TEST_KEY_HEX),
            Some(&db),
            &fake_steps(3),
        )
        .await;
        assert!(failed_diagnostic(&result).0.contains("found a problem"));
        conn.close().await.unwrap();
        let mut verify = open_keyed_scratch(&db).await;
        assert_eq!(get_applied_version(&mut verify).await, 2);
        assert!(!table_exists(&mut verify, "v3").await);
        assert_eq!(migration_lock_row(&mut verify).await, (None, None));
    }

    /// items.id=1067 on SQLCipher's own kind of damage: a page that no longer
    /// decrypts and checks (SQLCipher 4.21.0 reports it as quick_check rows,
    /// "btreeInitPage() returns error code 11", not as an error). A file at
    /// version 1 with such a page and a version 2 pending keeps version 1.
    #[tokio::test]
    async fn i1067_a_damaged_page_stops_the_new_version_too() {
        use sqlx::Connection;
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("page.db");
        let mut conn = open_keyed_scratch(&db).await;
        run_migrations_with_steps(&mut conn, "fake", Some(TEST_KEY_HEX), None, &fake_steps(1))
            .await
            .unwrap();
        exec_all(
            &mut conn,
            &[
                "CREATE TABLE big (id INTEGER PRIMARY KEY, v TEXT)",
                "WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM c WHERE i < 3000) \
                 INSERT INTO big (v) SELECT hex(randomblob(300)) FROM c",
            ],
        )
        .await;
        conn.close().await.unwrap();
        damage_a_middle_page(&db);
        let mut conn = open_keyed_scratch(&db).await;
        let result = run_migrations_with_steps(
            &mut conn,
            "fake",
            Some(TEST_KEY_HEX),
            Some(&db),
            &fake_steps(2),
        )
        .await;
        assert!(failed_diagnostic(&result).0.contains("found a problem"));
        conn.close().await.unwrap();
        let mut verify = open_keyed_scratch(&db).await;
        assert_eq!(get_applied_version(&mut verify).await, 1);
        assert!(!table_exists(&mut verify, "v2").await);
    }

    /// A damaged file at its latest version (only the v1 re-run to do) gets no
    /// pre-check: it is reported, as before, by the trailing quick_check, and its
    /// version does not change.
    #[tokio::test]
    async fn i1067_with_nothing_new_the_trailing_check_still_reports_the_damage() {
        use sqlx::Connection;
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("latest.db");
        migrated_then_damaged(&db, 2).await;
        let mut conn = open_keyed_scratch(&db).await;
        let result = run_migrations_with_steps(
            &mut conn,
            "fake",
            Some(TEST_KEY_HEX),
            Some(&db),
            &fake_steps(2),
        )
        .await;
        assert!(failed_diagnostic(&result).0.contains("found a problem"));
        conn.close().await.unwrap();
        let mut verify = open_keyed_scratch(&db).await;
        assert_eq!(get_applied_version(&mut verify).await, 2);
        assert!(failed_this_run(&db));
    }

    /// pre_check_decision: no path runs it; a fresh file runs it; a file that
    /// passed a check this run skips it; a file that failed one runs it again.
    #[test]
    fn i1067_pre_check_decision_branches() {
        let tmp = tempfile::tempdir().unwrap();
        let fresh = tmp.path().join("fresh.db");
        std::fs::write(&fresh, b"x").unwrap();
        assert!(pre_check_decision(None));
        assert!(pre_check_decision(Some(&fresh)));
        let passed = tmp.path().join("passed.db");
        std::fs::write(&passed, b"x").unwrap();
        record_integrity_result(&passed, true);
        assert!(is_marked_checked_for_test(&passed));
        assert!(!pre_check_decision(Some(&passed)));
        let failed = tmp.path().join("failed.db");
        std::fs::write(&failed, b"x").unwrap();
        record_integrity_result(&failed, false);
        assert!(pre_check_decision(Some(&failed)));
    }

    /// A healthy file with a new version passes the pre-check, gets the version,
    /// and the trailing full check still runs and marks it checked (D1).
    #[tokio::test]
    async fn i1067_a_healthy_file_passes_the_pre_check_and_keeps_the_trailing_check() {
        use sqlx::Connection;
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("healthy.db");
        let mut conn = open_keyed_scratch(&db).await;
        run_migrations_with_steps(&mut conn, "fake", Some(TEST_KEY_HEX), None, &fake_steps(1))
            .await
            .unwrap();
        assert!(!is_marked_checked_for_test(&db));
        let applied = run_migrations_with_steps(
            &mut conn,
            "fake",
            Some(TEST_KEY_HEX),
            Some(&db),
            &fake_steps(3),
        )
        .await
        .unwrap();
        assert_eq!(applied, 2);
        assert!(
            is_marked_checked_for_test(&db),
            "the trailing check ran and passed"
        );
        conn.close().await.unwrap();
    }

    /// Overwrites 64 bytes in the middle of a page halfway through the file, past
    /// page 1 (the header) so the file still opens with its key.
    fn damage_a_middle_page(db: &Path) {
        use std::io::{Seek, SeekFrom, Write};
        let len = std::fs::metadata(db).unwrap().len();
        let page = 4096;
        let at = (len / page / 2).max(2) * page + 1024;
        let mut file = std::fs::OpenOptions::new().write(true).open(db).unwrap();
        file.seek(SeekFrom::Start(at)).unwrap();
        file.write_all(&[0x5a; 64]).unwrap();
    }
}

/// items.id=1079: the upgrade from the Quick Ask ids, over databases built at the
/// versions before it.
#[cfg(test)]
mod item_1079_tests {
    use super::*;
    use sqlx::sqlite::SqliteConnectOptions;
    use sqlx::{ConnectOptions, Row, SqliteConnection};

    const KEY: &str = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";

    /// An in-memory database of `prefix` at `version`, foreign keys and checks off.
    async fn old_db(
        prefix: &str,
        version: u32,
        key: Option<&str>,
    ) -> (SqliteConnection, tempfile::TempDir) {
        // A file with its key, or a plain database in memory.
        let dir = tempfile::tempdir().unwrap();
        let mut options = SqliteConnectOptions::new()
            .filename(":memory:")
            .foreign_keys(false);
        if let Some(k) = key {
            options = options
                .filename(dir.path().join("old.db"))
                .create_if_missing(true)
                .pragma("key", format!("\"x'{k}'\""));
        }
        let mut conn = options.connect().await.unwrap();
        let steps: Vec<Step> = get_migration_steps(prefix)
            .into_iter()
            .filter(|s| s.version <= version)
            .collect();
        run_migrations_with_steps(&mut conn, prefix, key, None, &steps)
            .await
            .unwrap();
        for pragma in [
            "PRAGMA foreign_keys = OFF",
            "PRAGMA ignore_check_constraints = ON",
        ] {
            sqlx::query(pragma).execute(&mut conn).await.unwrap();
        }
        (conn, dir)
    }

    /// One row: `values`, and '1' in every other column that must have a value.
    async fn put(conn: &mut SqliteConnection, table: &str, values: &[(&str, &str)]) {
        let mut names: Vec<String> = Vec::new();
        let mut binds: Vec<String> = Vec::new();
        for c in sqlx::query(&format!("PRAGMA table_info({table})"))
            .fetch_all(&mut *conn)
            .await
            .unwrap()
        {
            let name: String = c.get("name");
            let needed = c.get::<i64, _>("notnull") == 1
                && c.get::<Option<String>, _>("dflt_value").is_none();
            match values.iter().find(|(n, _)| *n == name) {
                Some((_, v)) => binds.push((*v).to_owned()),
                None if needed => binds.push("1".to_owned()),
                None => continue,
            }
            names.push(name);
        }
        let marks = vec!["?"; names.len()].join(",");
        let sql = format!("INSERT INTO {table} ({}) VALUES ({marks})", names.join(","));
        let mut q = sqlx::query(&sql);
        for b in &binds {
            q = q.bind(b);
        }
        q.execute(conn)
            .await
            .unwrap_or_else(|e| panic!("{table}: {e}"));
    }

    async fn strings(conn: &mut SqliteConnection, sql: &str) -> Vec<String> {
        sqlx::query_scalar(sql).fetch_all(conn).await.unwrap()
    }

    #[tokio::test]
    async fn settings_are_carried_whole_to_both_keys_and_no_row_is_made_up() {
        let (mut conn, _dir) = old_db("shared", 56, None).await;
        // The first Persona has no quick-ask row: version 1's replay must not make one.
        for (id, at) in [("p-first", "2026-01-01"), ("p-has", "2026-02-01")] {
            put(&mut conn, "personas", &[("id", id), ("created_at", at)]).await;
        }
        sqlx::query("DELETE FROM focus_settings")
            .execute(&mut conn)
            .await
            .unwrap();
        put(
            &mut conn,
            "focus_settings",
            &[
                ("persona_id", "p-has"),
                ("focus_id", "quick-ask"),
                ("context_flow", "isolated"),
                ("library_visibility", "private"),
                ("privacy_tier", "1"),
                ("max_permitted_tier", "local_only"),
                ("focus_profile", "protected"),
                ("voice_override", "v"),
                ("created_at", "c"),
                ("updated_at", "u"),
                ("collection_consent", "granted"),
                ("collection_consent_version", "3"),
            ],
        )
        .await;
        put(
            &mut conn,
            "focus_settings_friction_decisions",
            &[
                ("id", "d1"),
                ("persona_id", "p-has"),
                ("focus_id", "quick-ask"),
            ],
        )
        .await;

        // Twice: version 1 replays on every open.
        for _ in 0..2 {
            run_migrations(&mut conn, "shared", None).await.unwrap();
        }

        let rows = strings(
            &mut conn,
            "SELECT persona_id || '|' || focus_id || '|' || context_flow || '|' ||
                    library_visibility || '|' || privacy_tier || '|' || max_permitted_tier
                    || '|' || focus_profile || '|' || voice_override || '|' || created_at
                    || '|' || updated_at || '|' || collection_consent || '|' ||
                    collection_consent_version
             FROM focus_settings
             WHERE focus_id IN ('quick-ask', 'quiet-rabbit-chat', 'cloud-chat')
             ORDER BY persona_id, focus_id",
        )
        .await;
        let rest = "isolated|private|1|local_only|protected|v|c|u|granted|3";
        assert_eq!(
            rows,
            vec![
                format!("p-has|cloud-chat|{rest}"),
                format!("p-has|quiet-rabbit-chat|{rest}"),
            ]
        );
        assert_eq!(
            strings(
                &mut conn,
                "SELECT focus_id FROM focus_settings_friction_decisions"
            )
            .await,
            vec!["quiet-rabbit-chat"]
        );
    }

    /// items.id=902 (messages_013): a chat from before the column is the plain chat.
    #[tokio::test]
    async fn a_chat_from_before_its_focus_column_has_none() {
        let (mut conn, _dir) = old_db("messages", 12, Some(KEY)).await;
        put(
            &mut conn,
            "chats",
            &[("id", "c1"), ("context_key", "chat-1"), ("title", "kept")],
        )
        .await;
        // Twice: a second open replays nothing.
        for _ in 0..2 {
            run_migrations(&mut conn, "messages", Some(KEY))
                .await
                .unwrap();
        }
        let rows = strings(
            &mut conn,
            "SELECT id || '|' || context_key || '|' || title || '|' || (focus_id IS NULL)
             FROM chats",
        )
        .await;
        assert_eq!(rows, vec!["c1|chat-1|kept|1"]);
    }

    /// items.id=902 (shared_064): the seven Writing Assistant rows that only ask the
    /// user something say that they use the writing model. Nothing else of the Focus
    /// changes, its prompts included.
    #[tokio::test]
    async fn the_question_rows_ask_for_the_writing_model_and_nothing_else_changes() {
        const FOCUS: &str = "SELECT p.sequence_index || '|' || p.action_id || '|'
                || COALESCE(p.block_stable_id, '') || '|' || COALESCE(p.guard_var, '') || '|'
                || COALESCE(p.guard_op, '') || '|' || COALESCE(p.guard_value, '') || '|'
                || COALESCE(p.guard_clauses, '') || '|' || COALESCE(p.store_op, '') || '|'
                || COALESCE(p.store_target, '') || '|' || COALESCE(p.store_args, '')
             FROM focus_block_compositions p WHERE p.focus_id = 'writing-assistant'
             ORDER BY p.sequence_index";
        const ROWS: &str = "SELECT c.customization FROM focus_block_compositions p
             JOIN focus_block_customization c ON c.composition_id = p.id
             WHERE p.focus_id = 'writing-assistant' ORDER BY p.sequence_index, c.id";
        let (mut conn, _dir) = old_db("shared", 63, None).await;
        let focus = strings(&mut conn, FOCUS).await;
        let before = strings(&mut conn, ROWS).await;
        assert_eq!(run_migrations(&mut conn, "shared", None).await.unwrap(), 1);
        assert_eq!(strings(&mut conn, FOCUS).await, focus);
        let after = strings(&mut conn, ROWS).await;
        assert_eq!(after.len(), before.len());
        let mut asking = Vec::new();
        for (old, new) in before.iter().zip(&after) {
            let old: serde_json::Value = serde_json::from_str(old).unwrap();
            let mut new: serde_json::Value = serde_json::from_str(new).unwrap();
            let asked = new.as_object_mut().unwrap().remove("uses_writing_model");
            assert_eq!(old, new);
            if let Some(asked) = asked {
                assert_eq!(asked, true);
                asking.push(new["output_var"].as_str().unwrap().to_owned());
            }
        }
        assert_eq!(
            asking,
            [
                "brief_ask_purpose",
                "brief_ask_recipient",
                "brief_ask_points",
                "brief_ask_both",
                "brief_retry",
                "length_reply",
                "section_none_reply"
            ]
        );
    }

    /// Every outputs table with a Focus column is seeded, so a table added to the
    /// schema before this version and left out of outputs_022 shows here.
    #[tokio::test]
    async fn every_outputs_row_of_the_old_focus_moves() {
        let (mut conn, _dir) = old_db("outputs", 21, Some(KEY)).await;
        let tables = strings(
            &mut conn,
            "SELECT m.name || '.' || c.name FROM sqlite_master m, pragma_table_info(m.name) c
             WHERE m.type = 'table' AND c.name IN ('focus_id', 'focus_slug') ORDER BY 1",
        )
        .await;
        for t in &tables {
            let (table, column) = t.split_once('.').unwrap();
            let mut values = vec![(column, "quick-ask")];
            if table == "run_history" || table == "outputs" {
                values.push(("output_type", "quick_ask"));
            }
            put(&mut conn, table, &values).await;
        }

        run_migrations(&mut conn, "outputs", Some(KEY))
            .await
            .unwrap();

        let mut left = Vec::new();
        for t in &tables {
            let (table, column) = t.split_once('.').unwrap();
            let got = strings(&mut conn, &format!("SELECT {column} FROM {table}")).await;
            if got != vec!["quiet-rabbit-chat"] {
                left.push(t.clone());
            }
        }
        // Only Focus store steps write these two, and plain chat has none.
        assert_eq!(
            left,
            vec!["case_records.focus_id", "config_deltas.focus_id"],
            "{tables:?}"
        );
        for table in ["run_history", "outputs"] {
            let sql = format!("SELECT output_type FROM {table}");
            assert_eq!(strings(&mut conn, &sql).await, vec!["chat"], "{table}");
        }
    }
}

#[cfg(test)]
#[path = "migrations_damaged_open_tests.rs"]
mod damaged_open_tests;
