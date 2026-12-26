-- items.id=1079: the rows of the retired Quick Ask Focus move to
-- quiet-rabbit-chat, so a parked run still finds its Focus and a document filed
-- under it keeps its protection (commands/library.rs visibility_focus_id reads
-- the settings row of focus_slug). Saved replies labelled quick_ask read chat.
-- case_records and config_deltas have no quick-ask rows: only a Focus store
-- step writes them. items.id=633 absorbs this file.

UPDATE focus_runs SET focus_id = 'quiet-rabbit-chat' WHERE focus_id = 'quick-ask';

UPDATE run_history SET focus_id = 'quiet-rabbit-chat' WHERE focus_id = 'quick-ask';

UPDATE run_history SET output_type = 'chat' WHERE output_type = 'quick_ask';

UPDATE topics SET focus_id = 'quiet-rabbit-chat' WHERE focus_id = 'quick-ask';

UPDATE classification_preferences SET focus_id = 'quiet-rabbit-chat' WHERE focus_id = 'quick-ask';

UPDATE session_variables SET focus_id = 'quiet-rabbit-chat' WHERE focus_id = 'quick-ask';

UPDATE pass_artifacts SET focus_id = 'quiet-rabbit-chat' WHERE focus_id = 'quick-ask';

UPDATE plan_approvals SET focus_id = 'quiet-rabbit-chat' WHERE focus_id = 'quick-ask';

UPDATE document_sessions SET focus_id = 'quiet-rabbit-chat' WHERE focus_id = 'quick-ask';

UPDATE outputs SET focus_slug = 'quiet-rabbit-chat' WHERE focus_slug = 'quick-ask';

UPDATE outputs SET output_type = 'chat' WHERE output_type = 'quick_ask';

INSERT OR IGNORE INTO schema_version (version, applied_at, description)
VALUES (22, datetime('now'), 'items.id=1079: quick-ask rows moved to quiet-rabbit-chat');
