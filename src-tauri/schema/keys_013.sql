-- persistence/schema/keys_013.sql
-- Per-user integration keys database schema: integration_keys.db
-- Migration version: 13
--
-- items.id=756 D1 (b) (Jason's ruling, 2026-12-20): tell a Preferred row that a
-- model selection COPIED from a wider scope apart from one the user chose.
--
--   user_provider_preference.copied_from_scope   'account' or 'persona' when
--       user_provider_preference_store::set_model_selection made the row by
--       copying what the scope resolved to; NULL for every row the user's own
--       choice wrote (upsert_preference clears it on every write).
--
-- WHY: a model stored at a Persona or Focus row copies the provider preference
-- the scope resolved to then. When the account-wide choice later moves to
-- another provider, that copy still says Preferred and two providers resolve
-- Preferred at that scope (NotConfigured). With this mark, a new account-wide
-- Preferred also demotes a copied Preferred row of another provider at every
-- narrower scope, so the newest account choice wins over the copies.
--
-- Existing rows get NULL: a copy made before this file cannot be told from a
-- choice, so it is left as it is (it still resolves NotConfigured until the user
-- chooses again at that scope, as before).

ALTER TABLE user_provider_preference ADD COLUMN copied_from_scope TEXT
    CHECK (copied_from_scope IS NULL OR copied_from_scope IN ('account', 'persona'));

INSERT OR IGNORE INTO schema_version (version, applied_at, description)
VALUES (13, datetime('now'), 'items.id=756: mark preference rows a model selection copied');
