-- shared_055.sql
--
-- items.id=593 (items.id=52 Part 2, decisions.id=847 and 848), Jason's ruling D7
-- of 2026-12-20: the nightly quality pass keeps its own completion key, so the
-- Part 1 self-check (nightly_batch_last_run_at, shared_022.sql) keeps its timing.
--
-- quality_pass_done_at: RFC3339 UTC timestamp of the last day's quality pass that
-- FINISHED (the day's cap reached or nothing left to judge), or '' before the
-- first one. conductor::nightly_quality reads it to decide whether today's pass is
-- still owed (fire late, never skip, like nightly_batch) and as the lookback start
-- (never more than 7 days back, D2). It holds no content, ids or scores.
--
-- Number checked against the live schema directory on the build date: shared_054
-- was the latest. Numbers before the items.id=633 cutover are provisional.
--
-- SCHEMA AUTHORING RULE (migrations.rs): no semicolons inside string literals.

INSERT OR IGNORE INTO instance_config VALUES ('quality_pass_done_at', '');

INSERT OR IGNORE INTO schema_version (version, applied_at, description)
VALUES (55, datetime('now'),
    'items.id=593: instance_config quality_pass_done_at, the nightly quality pass completion key (D7)');
