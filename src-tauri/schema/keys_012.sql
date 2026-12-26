-- persistence/schema/keys_012.sql
-- Per-user integration keys database schema: integration_keys.db
-- Migration version: 12
--
-- items.id=756 D2 (Jason's ruling, 2026-12-20): repair rows that already hold two
-- or more Preferred providers at ONE scope. Since items.id=756 C1,
-- user_provider_preference_store::upsert_preference keeps one Preferred per
-- scope, but rows written before it (a crash inside the old non-atomic switch
-- loop in commands/qr_hosted.rs, or another writer) may still hold two, which
-- the resolver reads as NotConfigured. The newest stays Preferred: the latest
-- enabled_at, then the latest created_at, then the larger id (only to make a
-- tie deterministic). Every other Preferred row at that scope becomes Allowed;
-- nothing else on the row changes.
--
-- A scope is what get_preference_at_scope matches: the same user_id, the same
-- persona_id (NULL counts as equal to NULL) and the same focus_id. Two rows at
-- DIFFERENT scopes (a narrower copy of an older choice) are not this repair's:
-- keys_013.sql and items.id=756 C2 handle copies made from now on.
--
-- Idempotent by its nature: run twice, the second run finds one Preferred per
-- scope and changes nothing.

UPDATE user_provider_preference
SET user_preference = 'allowed'
WHERE user_preference = 'preferred'
  AND id <> (
      SELECT newest.id
      FROM user_provider_preference AS newest
      WHERE newest.user_id = user_provider_preference.user_id
        AND newest.persona_id IS user_provider_preference.persona_id
        AND newest.focus_id IS user_provider_preference.focus_id
        AND newest.user_preference = 'preferred'
      ORDER BY newest.enabled_at DESC, newest.created_at DESC, newest.id DESC
      LIMIT 1
  );

INSERT OR IGNORE INTO schema_version (version, applied_at, description)
VALUES (12, datetime('now'), 'items.id=756: one Preferred provider per scope, newest wins');
