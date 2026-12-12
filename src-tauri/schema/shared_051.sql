-- shared_051.sql
--
-- Audit M-1: the account's data key vouches for its recovery public key.
-- recovery_key_mac_hex is a MAC of the recovery public key under the data key
-- (format in auth/data_key.rs). A rotation that re-seals the new data key to
-- the stored recovery key (a password change) checks it first, so a key
-- written into this plaintext database by anyone else is refused. NULL in a
-- row written before this migration: such a key is not vouched for until a
-- new recovery phrase is set or the phrase restores the account.
-- staged_recovery_key_mac_hex is the same MAC of the staged recovery key under
-- the staged NEW data key, checked before promotion and cleared with the
-- other staged columns.
--
-- SCHEMA AUTHORING RULE (migrations.rs): no semicolons inside string
-- literals -- parse_statements() is not a general-purpose SQL parser.

ALTER TABLE user_key_wrappers ADD COLUMN recovery_key_mac_hex TEXT;

ALTER TABLE user_key_rotations ADD COLUMN staged_recovery_key_mac_hex TEXT;

INSERT OR IGNORE INTO schema_version (version, applied_at, description)
VALUES (51, datetime('now'), 'audit M-1: recovery key MAC');
