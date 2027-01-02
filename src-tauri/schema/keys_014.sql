-- persistence/schema/keys_014.sql
-- Per-user integration keys database schema: integration_keys.db
-- Migration version: 14
--
-- items.id=1085 U6 (plan chat_session_handoffs.id=1003, item B): what the user
-- answered when a newer version of a model they use arrived.
--
--   model_update_choice   one row per (provider, the model the user was on):
--                         the version the answer was about, 'keep' or
--                         'update', and the SHA-256 of that version's terms as
--                         the summary showed them. A keep is not asked again
--                         for that version; a later version asks once. It
--                         agrees to nothing: consent is judged as before
--                         (spend/consent_terms.rs). "Review everything" is not
--                         stored: it ends in update or keep.
--
-- NO COLUMN HOLDS CONTENT: ids, a word, a hash and a time.
--
-- CREATION ONLY. SCHEMA AUTHORING RULE (migrations.rs): no semicolons inside
-- string literals or comments of a statement.

CREATE TABLE IF NOT EXISTS model_update_choice (
    provider_id     TEXT NOT NULL CHECK (length(provider_id) BETWEEN 1 AND 200),
    from_model      TEXT NOT NULL CHECK (length(from_model) BETWEEN 1 AND 200),
    to_model        TEXT NOT NULL CHECK (length(to_model) BETWEEN 1 AND 200),
    answer          TEXT NOT NULL CHECK (answer IN ('keep', 'update')),
    terms_hash      TEXT NOT NULL
                        CHECK (length(terms_hash) = 64 AND terms_hash NOT GLOB '*[^0-9a-f]*'),
    answered_at     TEXT NOT NULL,
    PRIMARY KEY (provider_id, from_model)
);

INSERT OR IGNORE INTO schema_version (version, applied_at, description)
VALUES (14, datetime('now'), 'items.id=1085 U6: model_update_choice');
