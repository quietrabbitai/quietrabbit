-- persistence/schema/keys_007.sql
-- Per-user integration keys database schema: integration_keys.db
-- Migration version: 7
--
-- items.id=966 (decisions.id=971 J7, 974): the account-level records of Moving
-- Day.
--
--   export_events            one row for each export file that was made
--   export_event_personas    the Personas in it, with how many sections and
--                            facts each gave. The account deletion gate
--                            (decisions.id=970) reads these to ask whether a
--                            recent export exists
--   persona_import_aliases   which local Persona stands for a Persona id found
--                            in an imported file. Import always creates a new
--                            Persona id, so a later import of the same file is
--                            recognised through this
--
-- WHY PER USER AND ENCRYPTED: shared.db is readable without the password
-- (decisions.id=862). Which Personas exist, and when they were exported, belong
-- behind it.
--
-- NO COLUMN HOLDS CONTENT: ids, times and counts only. No name, no password, no
-- path and no free text. Keep it that way.
--
-- CREATION ONLY. This database is migrated at every open, sign-in included, and
-- it holds the Persona names, the provider keys and the database a restore
-- proves its key against, so a migration here that fails blocks the account.
-- This file creates tables and indexes and changes nothing that exists.
--
-- persona_import_aliases is a table of its own, with no foreign key to
-- persona_registry, on purpose: persona_registry_store::upsert_conn is INSERT OR
-- REPLACE with a fixed column list, which would wipe an added column, and a
-- replace deletes the old row, so a cascade would drop the alias on a rename.
-- persona_registry_store::delete_conn removes the aliases that point at a
-- Persona.
--
-- Times are fixed-width UTC (2026-11-28T10:00:00.000Z), written by the stores,
-- so text order is time order.
--
-- No cross-database foreign keys (Persona rows live in shared.db).
--
-- SCHEMA AUTHORING RULE (migrations.rs): no semicolons inside string
-- literals -- parse_statements() is not a general-purpose SQL parser.

CREATE TABLE IF NOT EXISTS export_events (
    export_id           TEXT PRIMARY KEY,
    exported_at         TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_export_events_at
    ON export_events (exported_at);

CREATE TABLE IF NOT EXISTS export_event_personas (
    export_id           TEXT NOT NULL REFERENCES export_events(export_id) ON DELETE CASCADE,
    persona_id          TEXT NOT NULL,
    section_count       INTEGER NOT NULL CHECK (section_count >= 0),
    fact_count          INTEGER NOT NULL CHECK (fact_count >= 0),
    PRIMARY KEY (export_id, persona_id)
);

CREATE TABLE IF NOT EXISTS persona_import_aliases (
    source_persona_id   TEXT PRIMARY KEY,
    persona_id          TEXT NOT NULL,
    created_at          TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_persona_import_aliases_target
    ON persona_import_aliases (persona_id);

INSERT OR IGNORE INTO schema_version (version, applied_at, description)
VALUES (7, datetime('now'), 'items.id=966 (decisions.id=971, 974): export events and Persona import aliases');
