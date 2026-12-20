-- group_004.sql
--
-- items.id=660 U2 and U3 (decisions.id=920, 1000). Signed documents and
-- permission manifests need two counters and one timestamp.
--
-- documents.version: the monotonic version of the document's CONTENT, carried
-- inside the signed bytes of its sync file. It is also the pin: a pulled file
-- is applied only when its version is strictly higher than this one, so a
-- replayed or rolled-back file is refused. A document written before this
-- file is set to version 1 below, and its next edit makes it 2. A new
-- document starts at 1.
--
-- documents.permissions_version: the same for the document's permission
-- manifest, which has its own version and is signed on its own.
--
-- group_members.removed_at: when THIS install first learned that the member
-- was removed. A removed member's file counts only if it was signed before
-- then. The signed time is the signer's own claim, so it can be back-dated:
-- see .claude/rules/group-sync.md for what limits that.
--
-- SCHEMA AUTHORING RULE (migrations.rs): no semicolons inside string
-- literals or comments -- parse_statements() is not a general-purpose SQL
-- parser.

ALTER TABLE documents ADD COLUMN version INTEGER NOT NULL DEFAULT 0 CHECK (version >= 0);

ALTER TABLE documents ADD COLUMN permissions_version INTEGER NOT NULL DEFAULT 0 CHECK (permissions_version >= 0);

ALTER TABLE group_members ADD COLUMN removed_at TEXT;

-- A document that already exists is version 1, so that a first push of it
-- carries a version above 0 and its next edit is strictly higher.
UPDATE documents SET version = 1, permissions_version = 1;

INSERT OR IGNORE INTO schema_version (version, applied_at, description)
VALUES (4, datetime('now'),
    'items.id=660 U2/U3: document and manifest versions, member removed_at');
