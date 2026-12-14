-- shared_053.sql
--
-- items.id=1035 (Duet audit M-5): an applied catalog keeps its signed manifest
-- and signature, so the copy re-applied after a release migration
-- (provider_catalog::flow::reconcile_after_migration) is checked against a
-- trusted key again first. Rows applied before this column existed have none
-- and are not re-applied.
--
-- SCHEMA AUTHORING RULE (migrations.rs): no semicolons inside string
-- literals -- parse_statements() is not a general-purpose SQL parser.

ALTER TABLE provider_catalog_history ADD COLUMN manifest TEXT;
ALTER TABLE provider_catalog_history ADD COLUMN signature TEXT;

INSERT OR IGNORE INTO schema_version (version, applied_at, description)
VALUES (53, datetime('now'),
    'items.id=1035 M-5: provider_catalog_history keeps the signed manifest and signature for re-verification at reconcile');
