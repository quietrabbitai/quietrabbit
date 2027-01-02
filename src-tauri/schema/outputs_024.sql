-- items.id=263 U4 (decisions.id=1014 addendum 2026-12-26): the waiting list of
-- facts Quiet Rabbit noticed in a chat and the user has not yet saved or dismissed.
-- One per Persona, in its encrypted outputs.db: never exported, shared or synced.
--
--   NOTHING LEAVES BECAUSE OF ITS AGE (point (d)): a suggestion leaves when the user
--   saves it, dismisses it, or archives the chat it came from (chat_clear.rs).
--   ONE PER LABEL (point (e)): a newer different value replaces the older one
--   (the partial unique index); the same value again moves to where it was last
--   said. A dismissed fact is not suggested again (fact_suggestion_dismissals).
--   A HIGH-RISK DETAIL (point (f)) is a row with its kind and the message it stands
--   in, never the number: value is NULL and held_kind names the kind.
-- No quote is kept. 'document' is accepted for items.id=976, which adds its writer
-- and its delete path; nothing writes it yet.

CREATE TABLE IF NOT EXISTS fact_suggestions (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    source_kind   TEXT NOT NULL CHECK (source_kind IN ('chat', 'document')),
    -- The chat's context_key, or a document id.
    source_id     TEXT NOT NULL,
    -- The chat message the fact stands in.
    message_id    TEXT,
    label         TEXT NOT NULL,
    -- The label's words, evened (conductor/facts/labels.rs label_key).
    label_key     TEXT NOT NULL,
    value         TEXT,
    held_kind     TEXT,
    sensitivity   TEXT NOT NULL
                      CHECK (sensitivity IN ('general', 'personal', 'medical', 'financial')),
    noticed_at    TEXT NOT NULL,
    CHECK ((value IS NULL) = (held_kind IS NOT NULL)),
    CHECK (held_kind IS NULL OR message_id IS NOT NULL)
);

CREATE UNIQUE INDEX IF NOT EXISTS idx_fact_suggestions_label
    ON fact_suggestions (label_key) WHERE held_kind IS NULL;

CREATE UNIQUE INDEX IF NOT EXISTS idx_fact_suggestions_held
    ON fact_suggestions (held_kind, message_id) WHERE held_kind IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_fact_suggestions_source
    ON fact_suggestions (source_kind, source_id);

-- A dismissed suggestion's fingerprint: a SHA-256 of the label's words and the
-- evened value, or of the kind and the message id for a high-risk detail. Never
-- the value itself.
CREATE TABLE IF NOT EXISTS fact_suggestion_dismissals (
    fingerprint   TEXT PRIMARY KEY NOT NULL,
    dismissed_at  TEXT NOT NULL
);

INSERT OR IGNORE INTO schema_version (version, applied_at, description)
VALUES (24, datetime('now'), 'items.id=263: the waiting list of noticed facts and its dismissals');
