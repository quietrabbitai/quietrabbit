-- personal_020.sql
--
-- items.id=1083: a second copy of the Persona's name, type and colour, so that
-- they can be restored when the settings file that holds persona_registry
-- (integration_keys.db) is damaged. persona_registry stays the authority:
-- this row is read only when a Persona has no registry entry.
--
-- IT NEVER LEAVES THIS COMPUTER. Only persistence/persona_label_store.rs names
-- the table (pinned by test), so no export, sync, share or view copy carries it.
--
-- SCHEMA AUTHORING RULE (migrations.rs): no semicolons inside string literals.

CREATE TABLE IF NOT EXISTS persona_label (
    persona_id   TEXT PRIMARY KEY,
    display_name TEXT NOT NULL,
    persona_type TEXT NOT NULL,
    color        TEXT,
    created_at   TEXT NOT NULL
);
