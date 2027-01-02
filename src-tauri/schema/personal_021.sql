-- personal_021.sql
--
-- items.id=905 (decisions.id=942 addendum 3 g, decisions.id=946 point 7): the
-- user's document-type settings, per Persona (decision D1: in this encrypted
-- file, never in shared.db).
--
-- document_type_adjustments: series A. Layer 2 of every run's settings, one row
-- per document type: a SettingsPatch as JSON, read through
-- persistence/document_type_settings_store.rs, which checks it against the
-- scales and fails the run closed when it does not read. An empty patch is never
-- stored.
--
-- custom_document_types: series B. A copy of a shipped type that can only leave
-- out what a draft reads about the user (decisions.id=946 point 7), id 'c_' and
-- twelve lower-case letters or digits, never a shipped id.
--
-- NEITHER LEAVES THIS COMPUTER (decision D6): no export, share or sync names
-- them (pinned by test).
--
-- SCHEMA AUTHORING RULE (migrations.rs): no semicolons inside string literals.

CREATE TABLE IF NOT EXISTS document_type_adjustments (
    document_type TEXT PRIMARY KEY CHECK (length(document_type) BETWEEN 1 AND 64),
    patch_json    TEXT NOT NULL CHECK (length(patch_json) <= 2048),
    updated_at    TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS custom_document_types (
    id              TEXT PRIMARY KEY CHECK (length(id) = 14 AND substr(id, 1, 2) = 'c_'),
    based_on        TEXT NOT NULL CHECK (length(based_on) BETWEEN 1 AND 64),
    name            TEXT NOT NULL CHECK (length(name) BETWEEN 1 AND 80),
    definition_json TEXT NOT NULL CHECK (length(definition_json) <= 16384),
    created_at      TEXT NOT NULL,
    updated_at      TEXT NOT NULL
);

CREATE UNIQUE INDEX IF NOT EXISTS idx_custom_document_types_name
    ON custom_document_types (name);
