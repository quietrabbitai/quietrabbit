-- messages_013.sql
--
-- items.id=902: chats.focus_id, the Focus a chat belongs to, written once when
-- its row is made. NULL is the plain chat ("quiet-rabbit-chat") or an API Chat,
-- which chat_bindings names. Every row written before this file is one of the
-- two: no screen could start a chat in another Focus.
--
-- SCHEMA AUTHORING RULE (migrations.rs): no semicolons inside string literals
-- and no comment text on a line that ends with a semicolon.

ALTER TABLE chats ADD COLUMN focus_id TEXT;

INSERT OR IGNORE INTO schema_version (version, applied_at, description)
VALUES (13, datetime('now'),
    'items.id=902: chats.focus_id, the Focus a chat belongs to');
