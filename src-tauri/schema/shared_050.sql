-- shared_050.sql
--
-- items.id=632 (decisions.id=856): the account lockout ships enabled. Only the
-- shared_001 seed ever wrote this row, so no user choice is overwritten.
--
-- SCHEMA AUTHORING RULE (migrations.rs): no semicolons inside string
-- literals -- parse_statements() is not a general-purpose SQL parser.

INSERT OR REPLACE INTO instance_config VALUES ('auth_lockout_enabled', 'enabled');

INSERT OR IGNORE INTO schema_version (version, applied_at, description)
VALUES (50, datetime('now'), 'items.id=632: account lockout enabled');
