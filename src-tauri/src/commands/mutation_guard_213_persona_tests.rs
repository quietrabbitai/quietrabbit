// Handoff 28 task 213: a test that catches a mutation no existing test noticed
// (main 568ad49d). Included into commands::persona's tests (include!), for its
// setup. Every value is invented.

mod mutation_guard_213 {
    use super::*;

    /// K10 (commands/persona.rs update_focus_settings): moving an open Focus to
    /// the Protected profile goes through the friction gate.
    #[tokio::test]
    async fn k10_moving_a_focus_to_protected_trips_the_friction_gate() {
        let _env = setup().await;
        persona_store::create_persona(
            &_env.pool,
            PERSONA_ID,
            "Health Persona",
            "personal",
            USER_ID,
            &key_hex(&MASTER_KEY),
            None,
        )
        .await
        .expect("create_persona must succeed");

        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        populate_registry(&registry, USER_ID, MASTER_KEY).await;
        let pool = app.state::<sqlx::SqlitePool>();

        let err = update_focus_settings(
            registry,
            UpdateFocusSettingsRequest {
                persona_id: PERSONA_ID.to_owned(),
                focus_id: "quiet-rabbit-chat".to_owned(),
                context_flow: None,
                library_visibility: None,
                privacy_tier: None,
                max_permitted_tier: None,
                focus_profile: Some("protected".to_owned()),
            },
            pool,
        )
        .await
        .expect_err("moving to Protected must trip the friction gate");

        let detail: FrictionGateDetail =
            serde_json::from_str(&err).expect("gate error must be FrictionGateDetail JSON");
        assert!(detail.moves_to_protected);
        assert!(!detail.privacy_would_loosen && !detail.max_permitted_tier_would_loosen);
    }
}
