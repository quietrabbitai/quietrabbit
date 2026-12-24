-- persistence/schema/keys_008.sql
-- Per-user integration keys database schema: integration_keys.db
-- Migration version: 8
--
-- items.id=1061 (decisions.id=1001 point 4, D1 and D5): the models a user adds
-- from Ollama's official library, and how fast each model runs for this user.
--
--   user_local_models   one row for each added model: its name (name:tag), the
--                       pin, and what was shown when it was added. The pin is
--                       the sha256 of the registry manifest as 64 lower case
--                       hex characters, the same form as the compiled pins in
--                       providers/curated_models.rs. A row exists only for a
--                       model whose pin was verified after a pull, so there is
--                       no unpinned row (decisions.id=1001 D2)
--   model_speed         the rolling speed of a model, curated or added. What
--                       samples_json holds is the writer's (items.id=1064)
--
-- WHY PER USER AND ENCRYPTED: shared.db is readable without the password
-- (decisions.id=862) and can be rewritten without it, so a pin there would pin
-- nothing. Which models a user added is also theirs. A user's model is never a
-- row of shared.db providers.
--
-- CASE. Ollama (0.40.19, the bundled version) treats names that differ only in
-- case as one model, so both keys are COLLATE NOCASE: one model has one pin and
-- one speed, and the spelling kept is the one first stored. Names are ASCII, so
-- NOCASE covers them.
--
-- NO COLUMN HOLDS CONTENT: names, hashes, sizes, timings and times only.
--
-- CREATION ONLY. This database is migrated at every open, sign-in included, and
-- it holds the Persona names, the provider keys and the database a restore
-- proves its key against, so a migration here that fails blocks the account.
-- This file creates tables and changes nothing that exists.
--
-- No cross-database foreign keys.
--
-- SCHEMA AUTHORING RULE (migrations.rs): no semicolons inside string
-- literals -- parse_statements() is not a general-purpose SQL parser.

CREATE TABLE IF NOT EXISTS user_local_models (
    name            TEXT NOT NULL PRIMARY KEY COLLATE NOCASE
                        CHECK (length(name) BETWEEN 1 AND 160),
    pin             TEXT NOT NULL
                        CHECK (length(pin) = 64 AND pin NOT GLOB '*[^0-9a-f]*'),
    size_bytes      INTEGER NOT NULL CHECK (size_bytes > 0),
    licence_sha256  TEXT
                        CHECK (licence_sha256 IS NULL
                               OR (length(licence_sha256) = 64
                                   AND licence_sha256 NOT GLOB '*[^0-9a-f]*')),
    context_length  INTEGER CHECK (context_length IS NULL OR context_length > 0),
    think_enabled   INTEGER NOT NULL DEFAULT 0 CHECK (think_enabled IN (0, 1)),
    added_at        TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS model_speed (
    model           TEXT NOT NULL PRIMARY KEY COLLATE NOCASE
                        CHECK (length(model) BETWEEN 1 AND 160),
    samples_json    TEXT NOT NULL CHECK (length(samples_json) <= 4096),
    updated_at      TEXT NOT NULL
);

INSERT OR IGNORE INTO schema_version (version, applied_at, description)
VALUES (8, datetime('now'), 'items.id=1061 (decisions.id=1001): user_local_models and model_speed');
