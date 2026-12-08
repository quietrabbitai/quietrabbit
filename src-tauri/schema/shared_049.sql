-- shared_049.sql
--
-- items.id=632 (decisions.id=856): what the account lockout needs.
--
-- auth_failures.kind: 'password' counts toward a lock, 'phrase' (a wrong
-- recovery phrase) is history only. Rows written before this are 'password'.
--
-- auth_lockouts.lock_level: how many locks since the last reset, which sets the
-- duration. counted_from: failures at or before this time are spent (a
-- successful sign-in and each new lock move it). NULL means nothing is spent.
--
-- auth_name_salt: one random salt per install, written by the app on first use.
-- A typed name with no account is stored only as Argon2id(name, this salt),
-- because shared.db is readable from disk.
--
-- SCHEMA AUTHORING RULE (migrations.rs): no semicolons inside string
-- literals -- parse_statements() is not a general-purpose SQL parser.

ALTER TABLE auth_failures ADD COLUMN kind TEXT NOT NULL DEFAULT 'password';
ALTER TABLE auth_lockouts ADD COLUMN lock_level INTEGER NOT NULL DEFAULT 0;
ALTER TABLE auth_lockouts ADD COLUMN counted_from TEXT;

CREATE TABLE IF NOT EXISTS auth_name_salt (
    id      INTEGER PRIMARY KEY CHECK (id = 1),
    salt    BLOB NOT NULL
);

INSERT OR IGNORE INTO schema_version (version, applied_at, description)
VALUES (49, datetime('now'),
    'items.id=632: auth failure kind, lockout level and counting floor, per-install name salt');
