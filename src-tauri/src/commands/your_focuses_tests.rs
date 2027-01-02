// items.id=580 with 400 (decisions.id=1052 point 2): the one setting behind the
// "Your Focuses" list, on the real commands. Included into commands::persona's
// tests (include!), for its setup. Every value is invented.

mod your_focuses {
    use super::*;
    use crate::commands::consent::{
        submit_friction_gate_decision, SubmitFrictionGateDecisionRequest,
    };
    use crate::persistence::persona_store::{CLOUD_CHAT_SETTINGS_ID, SEEDED_FOCUS_IDS};

    const FOCUS: &str = "writing-assistant";
    const VALUES: [ExternalAccess; 4] = [
        ExternalAccess::LocalOnly,
        ExternalAccess::AnonymousRequired,
        ExternalAccess::AnonymousPreferred,
        ExternalAccess::Unrestricted,
    ];

    async fn persona(pool: &sqlx::SqlitePool) {
        persona_store::create_persona(
            pool,
            PERSONA_ID,
            "List Persona",
            "personal",
            USER_ID,
            &key_hex(&MASTER_KEY),
            None,
        )
        .await
        .expect("create_persona must succeed");
    }

    /// What FocusSettingsControls sends: the one setting, and null for the rest.
    fn set_to(value: ExternalAccess) -> UpdateFocusSettingsRequest {
        UpdateFocusSettingsRequest {
            persona_id: PERSONA_ID.to_owned(),
            focus_id: FOCUS.to_owned(),
            context_flow: None,
            library_visibility: None,
            privacy_tier: None,
            max_permitted_tier: Some(value),
            focus_profile: None,
        }
    }

    /// Every change between the four values: a loosening asks first and writes
    /// nothing until it is answered, Cancel leaves the old value, Confirm and every
    /// other save store exactly the chosen one, and the hidden privacy_tier never
    /// moves.
    #[tokio::test]
    async fn every_value_round_trips_and_only_a_loosening_asks() {
        let _env = setup().await;
        persona(&_env.pool).await;
        let app = mock_app_with_registry(_env.pool.clone());
        populate_registry(&app.state::<KeyRegistry>(), USER_ID, MASTER_KEY).await;
        let read = || async {
            get_focus_settings(
                PERSONA_ID.to_owned(),
                app.state(),
                FOCUS.to_owned(),
                app.state(),
            )
            .await
            .expect("the setting is read")
        };
        let hidden = read().await.privacy_tier;

        for from in VALUES {
            for to in VALUES {
                focus_settings_store::update_focus_settings(
                    &_env.pool,
                    PERSONA_ID,
                    FOCUS,
                    None,
                    None,
                    None,
                    Some(from),
                    None,
                    None,
                )
                .await
                .expect("start value");
                let step = format!("{} to {}", from.as_str(), to.as_str());

                for answer in ["cancel", "proceed"] {
                    let saved = update_focus_settings(app.state(), set_to(to), app.state()).await;
                    if to <= from {
                        assert_eq!(
                            saved.expect("no question").max_permitted_tier,
                            to,
                            "{step}"
                        );
                        break;
                    }
                    let detail: FrictionGateDetail =
                        serde_json::from_str(&saved.expect_err("a loosening asks"))
                            .expect("the question's shape");
                    assert!(detail.max_permitted_tier_would_loosen, "{step}");
                    assert!(!detail.privacy_would_loosen, "{step}");
                    assert_eq!(detail.existing_max_permitted_tier, from, "{step}");
                    assert_eq!(read().await.max_permitted_tier, from, "{step}: asked");

                    let answered = submit_friction_gate_decision(
                        SubmitFrictionGateDecisionRequest {
                            decision: answer.to_owned(),
                            nonce: detail.nonce,
                            original_request: set_to(to),
                        },
                        app.state(),
                        app.state(),
                    )
                    .await
                    .expect("answered");
                    assert_eq!(answered.is_some(), answer == "proceed", "{step}");
                    if answer == "cancel" {
                        assert_eq!(read().await.max_permitted_tier, from, "{step}: cancelled");
                    }
                }
                let now = read().await;
                assert_eq!(now.max_permitted_tier, to, "{step}");
                assert_eq!(now.privacy_tier, hidden, "{step}: the hidden value");
            }
        }
    }

    /// The list shows a settings row when its id is a Focus. Every row a new Persona
    /// starts with is one and has a name, except Cloud Chat's settings key: nothing
    /// acts on its value, so the list must not offer it.
    #[tokio::test]
    async fn every_seeded_row_but_cloud_chats_key_names_a_focus() {
        let _env = setup().await;
        persona(&_env.pool).await;
        let app = mock_app_with_registry(_env.pool.clone());
        populate_registry(&app.state::<KeyRegistry>(), USER_ID, MASTER_KEY).await;

        let listed: Vec<String> = list_focuses(PERSONA_ID.to_owned(), app.state(), app.state())
            .await
            .expect("listed")
            .into_iter()
            .map(|f| f.focus_id)
            .collect();
        assert_eq!(listed.len(), SEEDED_FOCUS_IDS.len());
        for id in listed {
            let shipped =
                crate::commands::launch::get_focus_launch_config_for_session(&_env.pool, &id).await;
            if id == CLOUD_CHAT_SETTINGS_ID {
                assert_eq!(shipped.err().as_deref(), Some("invalid_focus_id"));
            } else {
                let name = shipped.expect("a Focus").display_name;
                assert!(!name.is_empty() && name != id, "{id}: {name}");
            }
        }
    }
}
