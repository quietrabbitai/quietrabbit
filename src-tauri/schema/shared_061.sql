-- shared_061.sql
--
-- items.id=1105: the writing model of Writing Assistant on a computer that can
-- run it. focus_eligible 0: the model resolver never considers this row, so no
-- other Focus and no other step can pick the model. Only the writing profile
-- (block_data/writing_profiles.json) puts a pass on it. No hardware_requirement,
-- so the recommendation engine does not offer it as a general model.
--
-- Written as shared_062 while shared_061 belonged to an unlanded series
-- (items.id=1085); renumbered to 061 when the series were joined (handoff 29).
--
-- SCHEMA AUTHORING RULE (migrations.rs): no semicolons inside string literals
-- and no comment text on a line that ends with a semicolon.

INSERT OR IGNORE INTO providers (
    id, display_name, provider_type, mode, launch_url, activation_status,
    documentation_gate, created_at, is_local, is_anonymous, retains_data,
    trains_on_data_by_default, login_required, qr_internal_eligible,
    privacy_guardian_default_level, risk_rating, hardware_requirement,
    preference_tier, local_model_tag, focus_eligible, cloud_chat_visible
) VALUES
    ('ollama:gemma4:12b', 'Gemma 4 (12B)', 'local_model', 'local', NULL,
     'active', '{}', datetime('now'), 1, 1, 0, 0, 0, 0, 'low', 1,
     NULL, 'preferred', 'gemma4:12b', 0, 0);

INSERT OR IGNORE INTO schema_version (version, applied_at, description)
VALUES (61, datetime('now'), 'items.id=1105: the Writing Assistant profile model row');
