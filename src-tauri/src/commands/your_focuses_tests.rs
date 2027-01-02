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
            .settings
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

    /// The screen offers only what a Focus can use, so those values come with the
    /// settings: up to the Focus's own limit, one alone when it is this computer. A
    /// stored value wider than that is returned as stored: reading rewrites nothing, and
    /// a wider value is still accepted (decisions.id=891 writes one).
    #[tokio::test]
    async fn the_usable_values_come_with_the_settings_and_a_wider_value_is_kept() {
        let _env = setup().await;
        persona(&_env.pool).await;
        let app = mock_app_with_registry(_env.pool.clone());
        populate_registry(&app.state::<KeyRegistry>(), USER_ID, MASTER_KEY).await;

        let wider = ExternalAccess::Unrestricted;
        focus_settings_store::update_focus_settings(
            &_env.pool,
            PERSONA_ID,
            FOCUS,
            None,
            None,
            None,
            Some(wider),
            None,
            None,
        )
        .await
        .expect("the backend takes a wider value");
        for _ in 0..2 {
            let now = get_focus_settings(
                PERSONA_ID.to_owned(),
                app.state(),
                FOCUS.to_owned(),
                app.state(),
            )
            .await
            .expect("read");
            assert_eq!(now.usable_values, VALUES[..2], "its own limit ends the list");
            assert_eq!(now.settings.max_permitted_tier, wider, "as stored");
            assert!(!now.is_web_search_choice);
        }

        assert_eq!(usable_values("api-chat").await.unwrap(), VALUES);
        assert_eq!(usable_values("qr-admin").await.unwrap(), VALUES[..1]);
    }

    /// The web search choice is the one search_allowed acts on: of its two values the
    /// first stops searches and the second offers them, and its Focus is the one whose
    /// model never leaves this computer, as the screen says.
    #[tokio::test]
    async fn the_web_search_choice_is_what_search_allowed_reads() {
        use crate::conductor::web_search::detect::{search_allowed, FOCUS_ID, OFFER_VALUES};
        assert_eq!(OFFER_VALUES.map(|v| search_allowed(Some(v))), [false, true]);
        assert_eq!(usable_values(FOCUS_ID).await.unwrap(), OFFER_VALUES);
        assert_eq!(
            crate::conductor::lifecycle::shipped_focus_limit(FOCUS_ID)
                .await
                .unwrap(),
            ExternalAccess::LocalOnly
        );
    }

    /// The choice end to end, from a new Persona: offered, off, still off while the
    /// question is open and after Cancel, offered again after Confirm.
    #[tokio::test]
    async fn turning_web_searches_off_stops_the_offer_and_turning_them_on_asks_first() {
        use crate::conductor::web_search::approval::{Card, Notice};
        use crate::conductor::web_search::check::tests::Fake;
        use crate::conductor::web_search::detect::{self, tests::Model, DbSources};
        let _env = setup().await;
        persona(&_env.pool).await;
        let app = mock_app_with_registry(_env.pool.clone());
        populate_registry(&app.state::<KeyRegistry>(), USER_ID, MASTER_KEY).await;
        let view = get_focus_settings(
            PERSONA_ID.to_owned(),
            app.state(),
            detect::FOCUS_ID.to_owned(),
            app.state(),
        )
        .await
        .expect("read");
        assert!(view.is_web_search_choice);
        let [off, on] = view.usable_values[..] else {
            panic!("two values: {:?}", view.usable_values)
        };
        let set = |value| {
            let request = UpdateFocusSettingsRequest {
                focus_id: detect::FOCUS_ID.to_owned(),
                ..set_to(value)
            };
            update_focus_settings(app.state(), request, app.state())
        };
        let sources = DbSources {
            pool: _env.pool.clone(),
            user_id: USER_ID.to_owned(),
            persona_id: PERSONA_ID.to_owned(),
            key_hex: zeroize::Zeroizing::new(key_hex(&MASTER_KEY).to_string()),
        };
        let offered = || async {
            let card = detect::propose(
                &["gold price today?".to_owned()],
                (Some("llama3.1:8b"), None),
                &Model::says("SEARCH: gold price today"),
                &sources,
                &Fake(Ok(vec![])),
            )
            .await;
            match card {
                Some(Card::Offer { .. }) => true,
                Some(Card::Notice(Notice::LocalOnly)) => false,
                other => panic!("{other:?}"),
            }
        };
        assert!(offered().await, "a new Persona is offered searches");

        set(off).await.expect("turning off does not ask");
        assert!(!offered().await, "off");

        for (decision, after) in [("cancel", false), ("proceed", true)] {
            let detail: FrictionGateDetail =
                serde_json::from_str(&set(on).await.expect_err("turning on asks")).unwrap();
            assert!(!offered().await, "nothing changes before the answer");
            submit_friction_gate_decision(
                SubmitFrictionGateDecisionRequest {
                    decision: decision.to_owned(),
                    nonce: detail.nonce,
                    original_request: UpdateFocusSettingsRequest {
                        focus_id: detect::FOCUS_ID.to_owned(),
                        ..set_to(on)
                    },
                },
                app.state(),
                app.state(),
            )
            .await
            .expect("answered");
            assert_eq!(offered().await, after, "{decision}");
        }
    }

    /// A missing settings row is a setting that cannot be read: no search is offered, and
    /// the line does not say that searches are turned off.
    #[tokio::test]
    async fn a_missing_settings_row_is_not_called_turned_off() {
        use crate::conductor::web_search::approval::Notice;
        use crate::conductor::web_search::detect::{self, held_back, DbSources, Sources};
        let _env = setup().await;
        persona(&_env.pool).await;
        let sources = DbSources {
            pool: _env.pool.clone(),
            user_id: USER_ID.to_owned(),
            persona_id: PERSONA_ID.to_owned(),
            key_hex: zeroize::Zeroizing::new(key_hex(&MASTER_KEY).to_string()),
        };
        assert_eq!(held_back(sources.ceiling().await), None);
        sqlx::query("DELETE FROM focus_settings WHERE persona_id = ? AND focus_id = ?")
            .bind(PERSONA_ID)
            .bind(detect::FOCUS_ID)
            .execute(&_env.pool)
            .await
            .expect("row removed");
        assert_eq!(
            held_back(sources.ceiling().await),
            Some(Notice::SettingUnreadable)
        );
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
