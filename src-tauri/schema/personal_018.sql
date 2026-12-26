-- QR: personal_018.sql
-- items.id=1051 (Export to Word, decisions.id=1011 point 5).
--
-- disclosure_log.exported_file_name: the name of a file the user saved a document
-- to, shown in What QR shared. No folder, no content. NULL on every other row.
--
-- SCHEMA AUTHORING RULE (migrations.rs): no semicolons inside string literals.

ALTER TABLE disclosure_log ADD COLUMN exported_file_name TEXT;

INSERT OR IGNORE INTO schema_version (version, applied_at, description)
VALUES (18, datetime('now'),
    'items.id=1051: disclosure_log.exported_file_name, the name of an exported file');
