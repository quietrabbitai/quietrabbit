-- personal_015.sql
--
-- items.id=1059 (decisions.id=942 Q13 and Q18): VOICE PER DOCUMENT TYPE and the
-- usual launch mode and strategy per document type. Numbers before the
-- items.id=633 cutover are provisional, and items.id=939 also has a
-- personal_015.sql on its own branch: whichever lands second is renumbered.
--
-- voice_profiles.document_type: the document type this row speaks for. NULL
-- means every type, which is every row written before this file. At one
-- precedence a typed row beats an untyped one. A higher precedence still wins.
-- Typed rows stay on this device: persona shares and sync leave them out.
-- The value is not checked against the shipped registry, because custom types
-- (items.id=905) carry their own ids.
--
-- document_type_preferences: what the user usually picks for a Focus and
-- document type. It may preselect a chooser. It never approves a hosted step
-- (decisions.id=942 Q3). personal.db is per Persona, so there is no persona_id.
--
-- SCHEMA AUTHORING RULE (migrations.rs): no semicolons inside string literals.

ALTER TABLE voice_profiles ADD COLUMN document_type TEXT CHECK (document_type IS NULL OR document_type <> '');

CREATE TABLE IF NOT EXISTS document_type_preferences (
    focus_id      TEXT NOT NULL CHECK (focus_id <> ''),
    document_type TEXT NOT NULL CHECK (document_type <> ''),
    launch_mode   TEXT,
    strategy      TEXT CHECK (strategy IN ('local', 'paid_api', 'manual_handoff')),
    origin        TEXT NOT NULL CHECK (origin IN ('user_set', 'learned_confirmed')),
    created_at    TEXT NOT NULL,
    updated_at    TEXT NOT NULL,
    PRIMARY KEY (focus_id, document_type),
    CHECK (launch_mode IS NOT NULL OR strategy IS NOT NULL)
);

INSERT OR IGNORE INTO schema_version (version, applied_at, description)
VALUES (15, datetime('now'),
    'items.id=1059: voice_profiles.document_type and document_type_preferences');
