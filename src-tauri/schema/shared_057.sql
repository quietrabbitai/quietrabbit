-- items.id=1079 (decisions.id=1009 point 1): Quick Ask is retired. Plain chat
-- has its own Focus id, quiet-rabbit-chat, and Cloud Chat's per-Persona
-- ceiling its own key, cloud-chat (a settings row only, not a Focus). Each
-- quick-ask row is copied whole to both keys and then removed, so no ceiling
-- can rise. A Persona without a quick-ask row gets no row: a missing row stays
-- the stricter setting. items.id=633 absorbs this file.

INSERT OR IGNORE INTO focus_settings
    (persona_id, focus_id, context_flow, library_visibility, privacy_tier,
     max_permitted_tier, focus_profile, voice_override, created_at, updated_at,
     collection_consent, collection_consent_version)
SELECT persona_id, 'cloud-chat', context_flow, library_visibility, privacy_tier,
       max_permitted_tier, focus_profile, voice_override, created_at, updated_at,
       collection_consent, collection_consent_version
FROM focus_settings WHERE focus_id = 'quick-ask';

INSERT OR IGNORE INTO focus_settings
    (persona_id, focus_id, context_flow, library_visibility, privacy_tier,
     max_permitted_tier, focus_profile, voice_override, created_at, updated_at,
     collection_consent, collection_consent_version)
SELECT persona_id, 'quiet-rabbit-chat', context_flow, library_visibility, privacy_tier,
       max_permitted_tier, focus_profile, voice_override, created_at, updated_at,
       collection_consent, collection_consent_version
FROM focus_settings WHERE focus_id = 'quick-ask';

DELETE FROM focus_settings WHERE focus_id = 'quick-ask';

UPDATE focus_settings_friction_decisions SET focus_id = 'quiet-rabbit-chat'
WHERE focus_id = 'quick-ask';

INSERT OR IGNORE INTO schema_version (version, applied_at, description)
VALUES (57, datetime('now'),
    'items.id=1079: quick-ask settings carried to quiet-rabbit-chat and cloud-chat');
