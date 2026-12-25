-- messages_009.sql
--
-- items.id=1098 (decisions.id=1014 point 2): word search over past chats.
-- messages_fts indexes messages.content as outputs_fts does (outputs_001.sql):
-- external content, kept by triggers, filled once by 'rebuild'. It holds no
-- row of its own for a deleted message.
--
-- The index is keyed on the implicit rowid of messages, which VACUUM may
-- renumber. Nothing may VACUUM messages.db (persistence/chat_search_store.rs
-- has the scan test).
--
-- Numbered 9: 8 is unused and stays so (items.id=908 takes 11). The gap is
-- safe because the runner applies every version above the highest one a
-- database has, so it needs rising numbers, not unbroken ones. Never add 8
-- later: a database already at 9 or above would skip it.
--
-- SCHEMA AUTHORING RULE (migrations.rs): no semicolons inside string literals
-- -- parse_statements() is not a general-purpose SQL parser.

CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts USING fts5(
    content,
    content='messages',
    content_rowid='rowid',
    tokenize='porter unicode61 remove_diacritics 2'
);

CREATE TRIGGER IF NOT EXISTS messages_fts_insert
    AFTER INSERT ON messages BEGIN
    INSERT INTO messages_fts(rowid, content) VALUES (new.rowid, new.content);
END;

CREATE TRIGGER IF NOT EXISTS messages_fts_update
    AFTER UPDATE OF content ON messages BEGIN
    INSERT INTO messages_fts(messages_fts, rowid, content)
    VALUES ('delete', old.rowid, old.content);
    INSERT INTO messages_fts(rowid, content) VALUES (new.rowid, new.content);
END;

CREATE TRIGGER IF NOT EXISTS messages_fts_delete
    AFTER DELETE ON messages BEGIN
    INSERT INTO messages_fts(messages_fts, rowid, content)
    VALUES ('delete', old.rowid, old.content);
END;

INSERT INTO messages_fts(messages_fts) VALUES ('rebuild');

INSERT OR IGNORE INTO schema_version (version, applied_at, description)
VALUES (9, datetime('now'),
    'items.id=1098: messages_fts, the word index of past chats');
