-- shared_062.sql
--
-- Written as shared_061; renumbered to 062 when the series were joined
-- (handoff 29): shared_061 is the writing model row of items.id=1105.
--
-- items.id=1085 U5 (plan chat_session_handoffs.id=1003, item B, part b): which
-- older model a model replaces, so the app can tell a user of the older one that
-- a newer version is available and offer to move (update, review everything, or
-- keep the old one).
--
--   provider_models.replaces   the model_id of ONE older model of the SAME
--                              provider, or NULL. Set by a release migration or
--                              a signed catalog, ONLY from the vendor's own
--                              statement that this model replaces that one
--                              (curator rule; names are never guessed).
--
-- What the column does NOT do: it changes no selection, no consent and no
-- price, retires nothing and authorises nothing (spend/consent_terms.rs lists it
-- as Ignored). A false value can only show a user a summary they may answer.
-- Catalog apply checks it names a model of the provider, never itself, that a
-- model has at most one live successor, and that no chain loops.
--
-- SCHEMA AUTHORING RULE (migrations.rs): no semicolons inside string literals
-- or comments of a statement.

ALTER TABLE provider_models ADD COLUMN replaces TEXT
    CHECK (replaces IS NULL OR length(replaces) BETWEEN 1 AND 200);

INSERT OR IGNORE INTO schema_version (version, applied_at, description)
VALUES (62, datetime('now'),
    'items.id=1085 U5: provider_models.replaces');
