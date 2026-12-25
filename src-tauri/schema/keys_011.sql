-- persistence/schema/keys_011.sql
-- Per-user integration keys database schema: integration_keys.db
-- Migration version: 11 (10 is items.id=1038 part 2's)
--
-- items.id=731 (Jason, 2026-12-24): consent is judged for the model being used.
--
--   provider_consent.consented_document  what was agreed: the provider's terms
--                            and one model's (spend/consent_terms.rs).
--                            attributes_hash is its SHA-256. A row written
--                            before this version has none and asks once.
--   provider_consent.model_id  the model that document describes
--   model_baseline           what a model looked like when last agreed, chosen
--                            or first used. Authorises nothing without a
--                            consent row
--   model_followed           the model a user with no selection stays on, so a
--                            moved catalog default moves nobody
--
-- SCHEMA AUTHORING RULE (migrations.rs): no semicolons inside string literals
-- or comments of a statement.

ALTER TABLE provider_consent ADD COLUMN consented_document TEXT;

ALTER TABLE provider_consent ADD COLUMN model_id TEXT;

CREATE TABLE IF NOT EXISTS model_baseline (
    provider_id         TEXT NOT NULL,
    model_id            TEXT NOT NULL,
    document            TEXT NOT NULL CHECK (json_valid(document)),
    recorded_at         TEXT NOT NULL,
    PRIMARY KEY (provider_id, model_id)
);

CREATE TABLE IF NOT EXISTS model_followed (
    provider_id         TEXT PRIMARY KEY,
    model_id            TEXT NOT NULL,
    set_at              TEXT NOT NULL
);

INSERT OR IGNORE INTO schema_version (version, applied_at, description)
VALUES (11, datetime('now'), 'items.id=731: consented document and model per consent row, model_baseline and model_followed');
