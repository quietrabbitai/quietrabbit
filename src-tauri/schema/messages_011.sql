-- messages_011.sql
--
-- items.id=908: the check of a draft against what the user wrote speaks in the
-- chat as a message of its own, written by code.
--
-- messages.kind is 'text' for every ordinary row and 'fact_check' for a check
-- message. TEXT with no CHECK, as chat_bindings.kind (messages_007.sql): the Rust
-- store writes the only two values.
--
-- messages.check_json is the check's state (conductor::fact_check_chat::CheckRecord),
-- NULL on a text row. It holds values from the draft and lives only in this
-- encrypted database.
--
-- SCHEMA AUTHORING RULE (migrations.rs): no semicolons inside string literals
-- and no comment text on a line that ends with a semicolon.

ALTER TABLE messages ADD COLUMN kind TEXT NOT NULL DEFAULT 'text';

ALTER TABLE messages ADD COLUMN check_json TEXT;

INSERT OR IGNORE INTO schema_version (version, applied_at, description)
VALUES (11, datetime('now'),
    'items.id=908: messages.kind and messages.check_json for the draft check message');
