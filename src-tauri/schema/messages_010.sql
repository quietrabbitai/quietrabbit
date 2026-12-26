-- messages_010.sql
--
-- items.id=1098: the vectors search by meaning compares. One row per piece of
-- a message (chat_search/meaning.rs). mark names the model, its digest and the
-- piece rule that made the vector, and rows of another mark are removed. dims
-- 0 with an empty vector marks a piece the model refused.
--
-- The vectors are derived from message text, so they live only here, in the
-- encrypted messages.db, and leave with the message: the triggers remove them
-- on deletion and on a change of content.
--
-- SCHEMA AUTHORING RULE (migrations.rs): no semicolons inside string literals
-- -- parse_statements() is not a general-purpose SQL parser.

CREATE TABLE IF NOT EXISTS message_vectors (
    message_id TEXT NOT NULL,
    piece INTEGER NOT NULL,
    mark TEXT NOT NULL,
    dims INTEGER NOT NULL,
    vector BLOB NOT NULL,
    PRIMARY KEY (message_id, piece)
);

CREATE TRIGGER IF NOT EXISTS message_vectors_delete
    AFTER DELETE ON messages BEGIN
    DELETE FROM message_vectors WHERE message_id = old.id;
END;

CREATE TRIGGER IF NOT EXISTS message_vectors_update
    AFTER UPDATE OF content ON messages BEGIN
    DELETE FROM message_vectors WHERE message_id = old.id;
END;

INSERT OR IGNORE INTO schema_version (version, applied_at, description)
VALUES (10, datetime('now'),
    'items.id=1098: message_vectors for search of past chats by meaning');
