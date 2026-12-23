-- QR: personal_015.sql
-- items.id=939 (Web Search, decisions.id=1007 addendum (b)).
--
-- disclosure_log.search_query: the text of a web search the user approved, as it
-- was sent to DuckDuckGo, shown in What QR shared. NULL on every other row and on
-- a cancelled search. A recorded exception to the rule that raw values are not
-- written to the disclosure log, for this text only. personal.db is encrypted.
--
-- SCHEMA AUTHORING RULE (migrations.rs): no semicolons inside string literals.

ALTER TABLE disclosure_log ADD COLUMN search_query TEXT;

INSERT OR IGNORE INTO schema_version (version, applied_at, description)
VALUES (15, datetime('now'),
    'items.id=939: disclosure_log.search_query, the approved web search text');
