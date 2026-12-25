---
paths:
  - "src-tauri/src/persistence/**"
  - "src-tauri/schema/**"
  - "src-tauri/src/data_dir_mode.rs"
  - "src-tauri/src/group_sync/**"
---

## Rust/Tauri Architecture

### SQLCipher + sqlx connection pattern
sqlx with SQLCipher-linked libsqlite3-sys. Not bundled vanilla SQLite.
PRAGMA key MUST be set before PRAGMA journal_mode on every connection.
sqlx sends a connection's pragmas inside connect(), from fixed slots that put
key and cipher_compatibility ahead of journal_mode (no after_connect hook).
Connection topology: open single connections on demand per DB file.
Do not use a keyed pool — many small per-scope encrypted DBs. Reaffirmed
with full reasoning by items.id=475 (2026-09-11): PRAGMA key uses a raw
hex-blob literal, not a passphrase, so SQLCipher's KDF is bypassed and
re-keying per connection is already cheap — the usual argument for pooling
encrypted connections doesn't apply here. The real reason not to pool is
security-boundary lifetime: a pooled connection stays unlocked past
KeyRegistry's clear() at logout/idle-timeout, silently extending decrypted
access beyond the window that boundary exists to enforce. shared.db is the
one exception — genuinely unencrypted, pooled via items.id=483. Build that pool with
providers::utils::shared_pool_options(): a connection given back inside a transaction is closed, not
reused (after a failed rollback it would hold the write lock and lose later commits; items.id=1028).
SQLCipher linkage: libsqlite3-sys sqlcipher feature (D6-346).
Dropping a sqlx connection does not close it before the next statement runs
(its worker thread closes it later): close() it first when the next step needs
the file to itself, such as leaving WAL mode (items.id=1022).

## SQLCipher check and the key choke point (items.id=1001, decisions.id=983)
GATE-CRITICAL. A plain SQLite (tested: 3.54.1) accepts PRAGMA key with no error,
writes plaintext, and returns no rows for PRAGMA cipher_version. A dynamic
build can be bound to one at load time.
- persistence/sqlcipher_guard.rs ensure_sqlcipher(): an unkeyed :memory:
  connection through libsqlite3_sys; passes only on a cipher_version of 4.18.0 or newer (MINIMUM_VERSION,
  items.id=1091: the oldest QR is built or tested with). No rows, NULL, blank, no version number, an
  older one, an open error and a query error all fail. A pass is cached, a failure never is.
- It is a PROCESS gate: no query can run on a connection before its key.
- FAIL CLOSED TWICE. main.rs runs it after the CEF helper dispatch and before
  the runtime, so before any database: one line on stderr, exit 1, no dialog.
  The choke point runs it again.
- THE ONLY NON-TEST CODE THAT BUILDS A KEY: keyed(options, key_hex),
  key_statements(key_hex), rekey_statement(new_key_hex), all returning Result.
  providers::utils::connect_options_encrypted goes through keyed() and returns
  Result. A new opener uses these, on quiet_connect_options(), and adds
  journal_mode after. The scan only_this_module_builds_a_key_or_rekey_pragma
  fails on anything else in src/ or examples/ (textual: a pragma name built at
  run time would pass it). The epoch-guard, subkeys and pool scans look for
  these names: a new helper goes into all three.
- A failed check must never look like a wrong key: key rotation moves sidecar
  files only on "not a database", so probe_open reports Failed.
- migrate_db_file checks before it creates an encrypted file.
- Try the startup refusal on Linux: LD_PRELOAD=/usr/lib/libsqlite3.so.0 on a
  debug build, with a throwaway XDG_DATA_HOME.
- It does not show that encryption works; tests/sqlcipher_linkage.rs does.

## SQLCipher requirement (moved from CLAUDE.md Core Tenets)
System libsqlcipher.so at /usr/lib/ on Garuda.
Order: check, key, cipher_compatibility, journal_mode.

## Opening a store while something else holds it (items.id=1028)
- A leaked migration_lock is reclaimed at once when its holder is known to be gone (this process
  while it holds the file's path_lock, an earlier process with this pid, a dead pid on this host);
  another host or a running pid keeps the 300 s age rule (lock_holder_is_gone).
- A full integrity check marks a file checked only when it returned ok. The entry is for that file
  (path and file identity), so a file put in its place is checked again. A failed file gets the check
  again on every open. A check whose pragma raises an error (SQLITE_CORRUPT, SQLITE_NOTADB) counts
  as failed: the same plain message, and the file is recorded as failed (items.id=1067 D3).
- Before a NEW version is applied (version 1 counts only on a version-0 file), run_pending runs a
  quick_check under the migration lock, unless this process already saw the file pass. A failed
  pre-check applies nothing: the file keeps its old version and is recorded as failed. A passed
  pre-check records nothing, and the trailing check still runs (items.id=1067, D1 and D2).
- The lock identity "host:pid:uuid" is built once per process, so a host rename does not change it.
- Each migration step's SAVEPOINT starts with a no-op write to the migration_lock row, so the write
  lock is taken by the first statement and busy_timeout applies (a read upgraded to a write fails at
  once).

## Migrating once per process (Efficiency 1 Fix A)
- migrate_db_file skips a file this process already migrated: same path, same file on disk (device
  and inode on unix, volume serial and file ID on Windows, plus creation time; items.id=700) and same key (a SHA-256 of the key hex, never the key). A skipped open
  takes no migration lock, writes nothing and replays no v1 schema. A file that failed its integrity
  check is never skipped. So a table dropped behind the app's back is not recreated until the next
  process start: a test that edits a migrated file calls forget_migrated_for_test first.
- Key rotation (and so restore, which runs as one) forgets every file under users/{user_id}/ when it
  starts and when it ends (ForgetMigratedFiles). A future import that replaces files must call
  forget_migrated_files_of_user too.
- epoch_guard::ensure_current reads through the shared.db pool main.rs registers
  (register_shared_pool). With no pool for this data root, or no connection free now (try_acquire:
  an idle one may be promised to a queued caller), it opens its own read-only connection, so it never
  waits on the pool.

## Schema Authoring Rule
Do not use semicolons inside string literals in .sql files.
parse_statements() (migrations.rs) is not a general-purpose SQL parser.
A migration that drops a table another table still references via FOREIGN
KEY must be listed in FK_OFF_MIGRATIONS (migrations.rs) -- DROP TABLE
triggers ON DELETE CASCADE the same as an explicit DELETE would, not just
the latter; the every_drop_table_is_fk_off_or_audited test enforces this
(items.id=585/586).

## Data root (items.id=798, decisions.id=992)
- data_dir_mode::data_root_dir is the only place that asks Tauri for a data directory (a test
  scans src/): app_local_data_dir on Windows, app_data_dir elsewhere. Windows' app-data directory
  is the roaming profile. CEF has no Windows pane yet; whoever builds one keeps its run data under
  LocalAppData.
- migrate_db_file closes its connection (close(), not drop): Windows cannot rename an open file.

## On disk (items.id=1029, audit M-9 and efficiency 6)
- main() sets umask 077; data_dir_mode::prepare_data_root makes the data root 0700 and repairs an
  open root or instance/ at every start. Unix only. A file QR writes for the user is therefore 0600.
  The one child that gets the original umask back is the browser (provider_credentials/opener.rs).
- QR leaves through _exit, so the exit handler truncates shared.db's WAL itself
  (truncate_shared_db_wal, 1 s bound; false means another connection kept it busy).
- secure_delete is on from the SQLCipher build (-DSQLITE_SECURE_DELETE), not from a pragma; a test in
  providers/utils.rs pins it.

## Ids that become folder names (items.id=636)
Build every per-account, Persona, group and share folder with persistence::path_segment (user_dir,
persona_dir, group_dir, view_share_dir), never by joining an id. The strict rule is
[A-Za-z0-9_-]{1,64}; output, focus and topic ids get check_loose, which on every OS also refuses what
Windows reads as another path or a device (: < > " | ? *, a trailing dot or space, CON, NUL, COM1 and the
like; items.id=1030 R42-4). migrate_db_file and connect_options_encrypted check a finished path again. The refusal never echoes the id.

## Group sync files (items.id=657)
- A file is written fresh to <name>.tmp in rollback-journal mode and renamed over the target.
- A pull opens read-only and immutable with trusted_schema off, and refuses a link, a file over 64 MiB,
  a document id that differs from the file name, an owner change, and a last-changed time unreadable or
  over 5 minutes ahead. A refusal is only logged: nothing on screen says so.

## Provider service addresses (items.id=1035)
A hosted call requires the provider's address to equal the one this build's own migrations seed
(providers/seeded_address.rs runs them into an in-memory database; no list in code, decisions.id=872
point 7). A migration that changes an address needs no code change. The address, headers and required
options are part of the consent hash, so changing them asks for consent again.
- macOS full sync (items.id=1083): quiet_connect_options sets `fullfsync` and `checkpoint_fullfsync` on
  macOS. Every writing opener must build on it. Its speed cost is not measured.
