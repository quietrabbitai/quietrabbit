-- personal_014.sql
--
-- items.id=660 U5 (decisions.id=920 point 5): THE GROUP-KEY GENERATION COUNTER.
-- Number checked against the live schema directory on the build date:
-- personal_013 was the latest. Numbers before the items.id=633 cutover are
-- provisional.
--
-- group_keys.key_generation: how many times the group's key has been replaced,
-- starting at 1 for the key the group was made with, or for the key an
-- invitation handed this Persona. Every signed rotation envelope carries the
-- generation it creates, and a receiver applies only an envelope whose
-- generation is higher than this one, so an old envelope, or an applied row put
-- back to pending, can not return the group to an older key (audit R42-1b).
-- 0 means a row written before the counter existed, which any signed
-- generation is higher than.
--
-- group_keys.pending_key_generation: the generation of the pending key
-- (pending_group_key_hex), written in the same statement. promote_pending_group_key
-- moves it into key_generation in the same statement that moves the key, so the
-- counter and the key can not disagree after a stop at any point (items.id=635).
--
-- SCHEMA AUTHORING RULE (migrations.rs): no semicolons inside string literals.

ALTER TABLE group_keys ADD COLUMN key_generation INTEGER NOT NULL DEFAULT 0 CHECK (key_generation >= 0);

ALTER TABLE group_keys ADD COLUMN pending_key_generation INTEGER CHECK (pending_key_generation IS NULL OR pending_key_generation >= 0);

INSERT OR IGNORE INTO schema_version (version, applied_at, description)
VALUES (14, datetime('now'),
    'items.id=660 U5: group_keys.key_generation and pending_key_generation, the group-key generation counter');
