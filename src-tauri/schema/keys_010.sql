-- persistence/schema/keys_010.sql
-- Per-user integration keys database schema: integration_keys.db
-- Migration version: 10
--
-- items.id=1038 (decisions.id=1015): who this account is when it shares a
-- Persona, whose codes its user has checked, and the key of each share.
--
--   identity_key        the account's one random Ed25519 seed. A key change
--                       re-keys this file and carries it unchanged
--   identity_contacts   another account on this computer whose code was typed
--                       in, and the identity key pinned for it
--   persona_share_keys  each share this account sent or accepted: its key K,
--                       the other account, the Persona, the highest sequence
--                       number, when it was revoked, and on the recipient's
--                       side when the accept finished (NULL until shared.db
--                       has it, so a failed accept can be tried again). shared.db says which
--                       shares exist, and these rows say what they are allowed
--                       to do, because shared.db can be edited without a key
--
-- A missing row permits nothing: an account whose integration_keys.db was set
-- aside holds received shares, sends nothing and gets a new identity.
--
-- CREATION ONLY, as keys_007 explains: a migration here that fails blocks the
-- account.
--
-- SCHEMA AUTHORING RULE (migrations.rs): no semicolons inside string
-- literals -- parse_statements() is not a general-purpose SQL parser.

CREATE TABLE IF NOT EXISTS identity_key (
    id                  INTEGER PRIMARY KEY CHECK (id = 1),
    seed                BLOB NOT NULL CHECK (length(seed) = 32),
    replaced_previous   INTEGER NOT NULL CHECK (replaced_previous IN (0, 1)),
    created_at          TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS identity_contacts (
    user_id             TEXT PRIMARY KEY,
    code                TEXT NOT NULL,
    public_key_hex      TEXT,
    sharing_epoch       INTEGER NOT NULL DEFAULT 0,
    checked_at          TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS persona_share_keys (
    share_id            TEXT PRIMARY KEY,
    role                TEXT NOT NULL CHECK (role IN ('owner', 'recipient')),
    share_type          TEXT NOT NULL CHECK (share_type IN ('synced', 'view_only')),
    persona_id          TEXT,
    peer_user_id        TEXT NOT NULL,
    share_key           BLOB NOT NULL CHECK (length(share_key) = 32),
    last_sequence       INTEGER NOT NULL DEFAULT 0,
    revoked_at          TEXT,
    accept_completed_at TEXT,
    created_at          TEXT NOT NULL
);

INSERT OR IGNORE INTO schema_version (version, applied_at, description)
VALUES (10, datetime('now'), 'items.id=1038 (decisions.id=1015): sharing identity, checked codes, share keys');
