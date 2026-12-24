-- persistence/schema/keys_009.sql
-- Per-user integration keys database schema: integration_keys.db
-- Migration version: 9
--
-- items.id=637 (Jason's ruling, 2026-12-24): which recovery phrase this account
-- has confirmed it wrote down.
--
--   recovery_confirmations   one row for each recovery PUBLIC key that was
--                            confirmed, or is about to be adopted by a change
--                            the person confirmed
--
-- The account is confirmed when a row matches the recovery public key in
-- shared.db. No row, or a row for another key, reads as not confirmed and the
-- app asks again.
--
-- WHY PER USER AND ENCRYPTED: shared.db can be written by anything running as
-- the user. A row here needs the data key, so it cannot be forged from outside,
-- and a key rotation carries it with the database.
--
-- A public key and a time. No word of any phrase, and nothing derived from one
-- beyond the public key shared.db already holds.
--
-- CREATION ONLY, for the reason keys_007.sql gives: this database is migrated
-- at every open, sign-in included.

CREATE TABLE IF NOT EXISTS recovery_confirmations (
    recovery_public_key_hex TEXT PRIMARY KEY,
    confirmed_at            TEXT NOT NULL
);

INSERT OR IGNORE INTO schema_version (version, applied_at, description)
VALUES (9, datetime('now'), 'items.id=637: confirmed recovery phrases');
