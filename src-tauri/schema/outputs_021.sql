-- outputs_021.sql
--
-- items.id=593 (Jason's ruling of 2026-12-21): the nightly quality pass records a
-- verdict it DROPPED (below the confidence floor), so that output is never judged
-- again (ruling D2: each output is judged once). One row per dropped output, in the
-- Persona's encrypted outputs.db beside the output it names.
--
-- NOT A SCORE. It is not a model_quality_scores row, carries no score or rating, and
-- nothing but the pass's selection reads it: it never feeds model_capabilities or the
-- 10 rated runs.
--
-- NO CONTENT COLUMN: no output text and none of the judge's reasons (D6).
--
-- DELETION. ON DELETE CASCADE: the marker goes with its output row. A soft-deleted
-- output (deleted_at) keeps its row and so keeps its marker.
--
-- items.id=633 must absorb this file with the other outputs files.
--
-- SCHEMA AUTHORING RULE (migrations.rs): no semicolons inside string literals or
-- comments -- parse_statements() is not a general-purpose SQL parser.

CREATE TABLE IF NOT EXISTS nightly_judge_drops (
    output_id    TEXT PRIMARY KEY NOT NULL REFERENCES outputs(id) ON DELETE CASCADE,
    judge_model  TEXT NOT NULL,
    confidence   REAL NOT NULL CHECK (confidence >= 0.0 AND confidence <= 1.0),
    recorded_at  TEXT NOT NULL
);

INSERT OR IGNORE INTO schema_version (version, applied_at, description)
VALUES (21, datetime('now'),
    'items.id=593: nightly_judge_drops, the outputs whose judge verdict was dropped');
