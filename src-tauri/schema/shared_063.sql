-- shared_063.sql
--
-- items.id=1105: the writing model's name in Ollama's library. Under the name
-- gemma4:12b a Mac with an Apple chip downloads another build (MLX) than the one
-- the app pins, and the app then refuses it. gemma4:12b-it-q4_K_M holds only the
-- pinned build (providers/curated_models.rs, the rule at the pins).
--
-- The row keeps its id, its install flag and the user's "turned off" choice: the
-- id is a key that other tables and stores refer to, not a name sent to Ollama.
-- A copy already on disk under the old name gets the new one at the next start,
-- with no download (providers/local_model_reconcile.rs).
--
-- SCHEMA AUTHORING RULE (migrations.rs): no semicolons inside string literals
-- and no comment text on a line that ends with a semicolon.

UPDATE providers SET local_model_tag = 'gemma4:12b-it-q4_K_M'
WHERE id = 'ollama:gemma4:12b' AND local_model_tag = 'gemma4:12b';

INSERT OR IGNORE INTO schema_version (version, applied_at, description)
VALUES (63, datetime('now'), 'items.id=1105: the writing model under the name that holds only the pinned build');
