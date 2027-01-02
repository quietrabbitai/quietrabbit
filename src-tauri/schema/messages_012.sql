-- messages_012.sql
--
-- items.id=1105: messages.is_draft is 1 on a reply that is a Writing Assistant
-- draft. The chat shows the check-this line under such a row. The line is never
-- part of messages.content, so no copy or export carries it. Rows written
-- before this file stay 0.
--
-- SCHEMA AUTHORING RULE (migrations.rs): no semicolons inside string literals
-- and no comment text on a line that ends with a semicolon.

ALTER TABLE messages ADD COLUMN is_draft INTEGER NOT NULL DEFAULT 0;

INSERT OR IGNORE INTO schema_version (version, applied_at, description)
VALUES (12, datetime('now'),
    'items.id=1105: messages.is_draft for the check-this line under a draft');
