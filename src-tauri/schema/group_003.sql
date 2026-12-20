-- group_003.sql
--
-- items.id=659 (decisions.id=861, 918, 919, 921): the members table of a
-- group, the roster state, and the key successors. Each Persona's own local
-- group.db copy holds them, like every table in group.db, so no group_id
-- column appears (group_001.sql, same convention).
--
-- Own versioned file: group_001.sql is a v1 file that is always re-run and may
-- hold only idempotent statements, and group_002.sql has shipped to development
-- databases. Creation only: nothing here alters an earlier table.
--
-- MEMBER IDS (items.id=660 U1, decisions.id=918, audit L-27). A member is named
-- inside the group by a member id: 128 random bits, chosen by the member's own
-- install when it joins (the creator's when the group is made), unrelated to the
-- Persona id. Nothing that leaves this install (a roster, an invitation, a sync
-- file) carries a Persona id, so a person in two groups is not linkable by id.
-- Two columns hold a Persona id and are LOCAL ONLY: local_persona_id on a row
-- and the single group_self row. They say which Persona on this install a row
-- or the file stands for, and no roster or file is built from them.
--
-- WHAT A ROW IS. One row per (member_id, key_epoch): a member's signing public
-- key for one key epoch. A member who changes their password gets a second row
-- for the new epoch, and the old row stays as history.
--   signing_public_key  the pinned Ed25519 key (32 bytes). NULL only while the
--                       member is invited and has not yet joined.
--   key_epoch           the key epoch the key belongs to. 0 while invited, because
--                       the invitee's epoch is not known until they join.
--   status              invited, active or removed.
--   local_persona_id    the Persona on this install the row stands for: the
--                       invited recipient while it is invited, and this
--                       Persona's own row. NULL for every other member.
--   added_by_member_id  who added the member. For the creator, itself.
--   is_admin            1 for the group admin only (decisions.id=921). The
--                       creator is the admin, seeded when the group is made,
--                       and the flag never changes (the triggers below).
--   first_seen_at       when this install first learned the row.
--   removed_at_generation  the roster generation in which the member was
--                       removed, when status is removed.
--   verified            1 once a person compared the fingerprint and marked it
--                       checked. Trust on first use leaves it 0.
--   invitation_id       the invitation that brought the member in, while invited.
--                       An invited row has no member id yet (the invitee picks it
--                       when it joins), so its member_id is 'invited:' plus the
--                       invitation id and is replaced by the join statement.
--
-- group_self is a single row: this install's own member id for this group.
--
-- group_roster_state is a single row: the generation of the last roster this
-- install applied, who signed it, and the signature. A roster with a generation
-- no higher than this one is not applied (a rollback).
--
-- group_key_successors holds statements that a member's key changed, signed by
-- the member's old key. conflict is set when two different successors name the
-- same old key. The code that writes them is a later step of items.id=659.
--
-- ENFORCEMENT. The admin flag is immutable and there is at most one admin
-- member, in triggers, so that no code path can break it. Everything else is
-- app-layer, like group_001.sql's own SECURITY NOTE: anyone who holds the group
-- key can write this file, which is why every key and roster in it is checked
-- against a signature before it is stored.
--
-- SCHEMA AUTHORING RULE (migrations.rs): no semicolons inside string literals
-- or comments, parse_statements() is not a general-purpose SQL parser.

CREATE TABLE IF NOT EXISTS group_self (
    id          INTEGER NOT NULL PRIMARY KEY CHECK (id = 1),
    persona_id  TEXT NOT NULL,
    member_id   TEXT NOT NULL CHECK (length(member_id) = 32)
);

CREATE TABLE IF NOT EXISTS group_members (
    member_id               TEXT NOT NULL,
    local_persona_id        TEXT,
    key_epoch               INTEGER NOT NULL CHECK (key_epoch >= 0),
    signing_public_key      BLOB CHECK (signing_public_key IS NULL OR length(signing_public_key) = 32),
    status                  TEXT NOT NULL CHECK (status IN ('invited', 'active', 'removed')),
    added_by_member_id      TEXT NOT NULL,
    is_admin                INTEGER NOT NULL DEFAULT 0 CHECK (is_admin IN (0, 1)),
    first_seen_at           TEXT NOT NULL,
    removed_at_generation   INTEGER CHECK (removed_at_generation IS NULL OR removed_at_generation >= 0),
    verified                INTEGER NOT NULL DEFAULT 0 CHECK (verified IN (0, 1)),
    invitation_id           TEXT,
    PRIMARY KEY (member_id, key_epoch),
    CHECK ((status = 'invited') = (signing_public_key IS NULL)),
    CHECK (status <> 'invited' OR key_epoch = 0)
);

CREATE INDEX IF NOT EXISTS idx_group_members_status
    ON group_members (status);

CREATE TABLE IF NOT EXISTS group_roster_state (
    id                  INTEGER NOT NULL PRIMARY KEY CHECK (id = 1),
    generation          INTEGER NOT NULL CHECK (generation >= 0),
    admin_member_id     TEXT NOT NULL,
    admin_epoch         INTEGER NOT NULL CHECK (admin_epoch >= 1),
    signature           BLOB NOT NULL CHECK (length(signature) = 64)
);

CREATE TABLE IF NOT EXISTS group_key_successors (
    member_id       TEXT NOT NULL,
    old_epoch       INTEGER NOT NULL,
    new_epoch       INTEGER NOT NULL,
    new_public_key  BLOB NOT NULL CHECK (length(new_public_key) = 32),
    signature       BLOB NOT NULL CHECK (length(signature) = 64),
    received_at     TEXT NOT NULL,
    conflict        INTEGER NOT NULL DEFAULT 0 CHECK (conflict IN (0, 1)),
    PRIMARY KEY (member_id, old_epoch, new_epoch, new_public_key),
    CHECK (new_epoch > old_epoch)
);

CREATE TRIGGER IF NOT EXISTS group_members_one_admin
    BEFORE INSERT ON group_members
    WHEN NEW.is_admin = 1
     AND EXISTS (SELECT 1 FROM group_members
                 WHERE is_admin = 1 AND member_id <> NEW.member_id)
BEGIN
    SELECT RAISE(ABORT, 'a group has one admin');
END;

CREATE TRIGGER IF NOT EXISTS group_members_admin_flag_is_immutable
    BEFORE UPDATE OF is_admin ON group_members
    WHEN OLD.is_admin <> NEW.is_admin
BEGIN
    SELECT RAISE(ABORT, 'the admin flag never changes');
END;

CREATE TRIGGER IF NOT EXISTS group_members_admin_keeps_its_member_id
    BEFORE UPDATE OF member_id ON group_members
    WHEN OLD.is_admin = 1 AND OLD.member_id <> NEW.member_id
BEGIN
    SELECT RAISE(ABORT, 'the admin row keeps its member id');
END;

CREATE TRIGGER IF NOT EXISTS group_members_admin_row_is_not_deleted
    BEFORE DELETE ON group_members
    WHEN OLD.is_admin = 1
BEGIN
    SELECT RAISE(ABORT, 'the admin row is not deleted');
END;

INSERT OR IGNORE INTO schema_version (version, applied_at, description)
VALUES (3, datetime('now'),
    'items.id=659: group_members (pinned signing keys, random per-group member ids), group_self, group_roster_state and group_key_successors, with an immutable single admin (decisions.id=918, 919, 921)');
