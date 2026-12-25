-- personal_017.sql
--
-- items.id=1089 (decisions.id=1013): a remembered privacy answer belongs to one
-- provider, to all online services, or to copies. Keep private counts everywhere.
-- Numbers before the items.id=633 cutover are provisional. items.id=973 also wants
-- 017 and whichever lands second renumbers.
--
-- scope: everywhere (keep_private only), provider (provider_id names it), online,
-- copy. detail_text is what the answer was about, for the list of remembered
-- answers (items.id=1096). It is NULL for a row copied from the old table until
-- the detail is next seen. personal.db is encrypted.
--
-- THE OLD ROWS. Only keep_private is copied. A release named no provider, so it is
-- asked once more, and the old table is dropped.
--
-- SCHEMA AUTHORING RULE (migrations.rs): no semicolons inside string literals.

CREATE TABLE IF NOT EXISTS pf_remembered_answers (
    id                  TEXT NOT NULL PRIMARY KEY,
    persona_id          TEXT NOT NULL,
    fact_key            TEXT NOT NULL,
    category            TEXT NOT NULL,
    scope               TEXT NOT NULL
                            CHECK (scope IN ('everywhere', 'provider', 'online', 'copy')),
    provider_id         TEXT NOT NULL DEFAULT '',
    decision            TEXT NOT NULL
                            CHECK (decision IN ('generalize', 'keep_private', 'release_original')),
    suggestion_text     TEXT,
    user_modified_text  TEXT,
    detail_text         TEXT,
    created_at          TEXT NOT NULL,
    UNIQUE (persona_id, fact_key, scope, provider_id),
    CHECK ((scope = 'everywhere') = (decision = 'keep_private')),
    CHECK ((scope = 'provider') = (provider_id <> ''))
);

INSERT OR IGNORE INTO pf_remembered_answers
    (id, persona_id, fact_key, category, scope, provider_id, decision,
     suggestion_text, user_modified_text, detail_text, created_at)
SELECT id, persona_id, fact_key, category, 'everywhere', '', decision,
       suggestion_text, user_modified_text, NULL, created_at
  FROM pf_standing_preferences
 WHERE decision = 'keep_private';

DROP TABLE pf_standing_preferences;

INSERT OR IGNORE INTO schema_version (version, applied_at, description)
VALUES (17, datetime('now'),
    'items.id=1089 (decisions.id=1013): pf_remembered_answers, one answer per destination, keep private everywhere. pf_standing_preferences dropped after copying its keep_private rows');
