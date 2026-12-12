-- shared_052.sql
--
-- items.id=1028: a key rotation can leave a damaged database behind, set aside
-- beside the original. Its item row is the record of that, and this column
-- says whether the user has dismissed the notice about it.
--
-- SCHEMA AUTHORING RULE (migrations.rs): no semicolons inside string
-- literals -- parse_statements() is not a general-purpose SQL parser.

ALTER TABLE user_key_rotation_items ADD COLUMN notice_seen INTEGER NOT NULL DEFAULT 0;

INSERT OR IGNORE INTO schema_version (version, applied_at, description)
VALUES (52, datetime('now'),
    'items.id=1028: user_key_rotation_items.notice_seen for the damaged-data notice');
