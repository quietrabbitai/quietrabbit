-- personal_013.sql
--
-- items.id=635: TWO-PHASE GROUP-KEY ROTATION. Number checked against the live
-- schema directory on the build date: personal_012 was the latest. Numbers
-- before the items.id=633 cutover are provisional, since the cutover folds
-- every prefix into one baseline.
--
-- group_keys.pending_group_key_hex: the new key of a rotation that has started
-- but not finished. auth::group_membership::apply_pending_rotations writes it
-- here first, re-keys group.db, checks group.db opens under it, and only then
-- moves it into group_key_hex and clears this column. So at every point one of
-- the two stored keys opens group.db, and a restart (commands::auth::
-- finish_login) or the next rotation pass finds out which by opening the file.
-- NULL means no rotation is in progress for the group, which is every row that
-- exists today.
--
-- SCHEMA AUTHORING RULE (migrations.rs): no semicolons inside string literals.

ALTER TABLE group_keys ADD COLUMN pending_group_key_hex TEXT;
