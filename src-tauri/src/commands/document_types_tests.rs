// src-tauri/src/commands/document_types_tests.rs
//
// items.id=905 series A: the document-type settings commands through their
// *_for_session bodies, against a real shared.db and the Persona's encrypted
// personal.db under a scratch data root.

use super::*;
use crate::persistence::persona_store;
use crate::test_support::ENV_MUTEX;

const MASTER_KEY: [u8; crate::auth::kdf::MASTER_KEY_LEN] =
    [0xA9u8; crate::auth::kdf::MASTER_KEY_LEN];

struct Env {
    _tempdir: tempfile::TempDir,
    _lock: tokio::sync::MutexGuard<'static, ()>,
    saved_root: Option<String>,
    pool: sqlx::SqlitePool,
    user: String,
    persona: String,
    key: String,
}

impl Drop for Env {
    fn drop(&mut self) {
        match &self.saved_root {
            Some(v) => std::env::set_var("QR_DATA_ROOT", v),
            None => std::env::remove_var("QR_DATA_ROOT"),
        }
    }
}

async fn env() -> Env {
    let lock = ENV_MUTEX.lock().await;
    let saved_root = std::env::var("QR_DATA_ROOT").ok();
    let tempdir = tempfile::tempdir().expect("tempdir");
    std::env::set_var("QR_DATA_ROOT", tempdir.path());
    crate::persistence::migrations::migrate_shared_db()
        .await
        .expect("shared.db");
    let pool =
        sqlx::SqlitePool::connect_with(crate::providers::utils::connect_options_unencrypted(
            &crate::providers::utils::db_path_shared(),
        ))
        .await
        .expect("pool");
    let key = crate::auth::registry::key_hex_plain(&MASTER_KEY);
    let user = uuid::Uuid::new_v4().to_string();
    crate::auth::user_store::create_user(
        &pool,
        &user,
        "Type User",
        "user",
        false,
        &[0u8; crate::auth::kdf::SALT_LEN],
        crate::auth::kdf::DEFAULT_ARGON2_MEMORY_KIB,
        crate::auth::kdf::DEFAULT_ARGON2_ITERATIONS,
        crate::auth::kdf::DEFAULT_ARGON2_PARALLELISM,
        &[0u8; 32],
    )
    .await
    .expect("create_user");
    let persona = uuid::Uuid::new_v4().to_string();
    persona_store::create_persona(&pool, &persona, "P", "personal", &user, &key, None)
        .await
        .expect("create_persona");
    Env {
        _tempdir: tempdir,
        _lock: lock,
        saved_root,
        pool,
        user,
        persona,
        key,
    }
}

fn warm() -> SettingsPatch {
    SettingsPatch {
        tone: Some("warm".to_owned()),
        ..Default::default()
    }
}

#[tokio::test]
async fn save_get_and_clear_through_the_commands() {
    let e = env().await;
    let got =
        get_document_type_settings_for_session(&e.pool, &e.user, &e.key, &e.persona, "rma_letter")
            .await
            .unwrap();
    assert_eq!(got.saved, None);
    assert_eq!(got.resolved, got.default);

    let saved = save_document_type_adjustment_for_session(
        &e.pool,
        &e.user,
        &e.key,
        &e.persona,
        "rma_letter",
        &warm(),
    )
    .await
    .unwrap();
    assert_eq!(saved.saved, Some(warm()));
    assert_eq!(saved.resolved.tone, "warm");
    assert_eq!(saved.resolved.directness, saved.default.directness);

    let cleared = clear_document_type_adjustment_for_session(
        &e.pool,
        &e.user,
        &e.key,
        &e.persona,
        "rma_letter",
    )
    .await
    .unwrap();
    assert_eq!(cleared.saved, None);
    assert_eq!(cleared.resolved, cleared.default);
}

#[tokio::test]
async fn each_refusal_has_its_own_code() {
    let e = env().await;
    let off = SettingsPatch {
        tone: Some("furious".to_owned()),
        ..Default::default()
    };
    assert_eq!(
        save_document_type_adjustment_for_session(
            &e.pool,
            &e.user,
            &e.key,
            &e.persona,
            "rma_letter",
            &off
        )
        .await
        .unwrap_err(),
        "invalid_settings"
    );
    assert_eq!(
        get_document_type_settings_for_session(
            &e.pool,
            &e.user,
            &e.key,
            &e.persona,
            "no_such_type"
        )
        .await
        .unwrap_err(),
        "not_found"
    );
    assert_eq!(
        clear_document_type_adjustment_for_session(
            &e.pool,
            &e.user,
            &e.key,
            &e.persona,
            "no_such_type"
        )
        .await
        .unwrap_err(),
        "not_found"
    );
    let stranger = uuid::Uuid::new_v4().to_string();
    assert_eq!(
        get_document_type_settings_for_session(&e.pool, &e.user, &e.key, &stranger, "rma_letter")
            .await
            .unwrap_err(),
        crate::auth::session::PERSONA_NOT_FOUND
    );
    // An unreadable saved row is reported, and clearing it is the way out.
    let mut conn =
        crate::persistence::personal_store::open_personal_db(&e.user, &e.persona, &e.key)
            .await
            .unwrap();
    sqlx::query("INSERT INTO document_type_adjustments VALUES ('rma_letter', '{\"tier\":3}', 't')")
        .execute(&mut conn)
        .await
        .unwrap();
    drop(conn);
    assert_eq!(
        get_document_type_settings_for_session(&e.pool, &e.user, &e.key, &e.persona, "rma_letter")
            .await
            .unwrap_err(),
        "unreadable"
    );
    clear_document_type_adjustment_for_session(&e.pool, &e.user, &e.key, &e.persona, "rma_letter")
        .await
        .unwrap();
}

/// items.id=905 series B: custom types through the commands.
#[tokio::test]
async fn custom_types_through_the_commands_and_their_codes() {
    let e = env().await;
    let base = registry()
        .unwrap()
        .document_type("cover_letter")
        .unwrap()
        .clone();
    let req = NewCustomType {
        base_id: "cover_letter",
        name: "Short cover letter",
        settings: base.settings.clone(),
        context_fields: vec!["job_title".to_owned()],
        sender: vec![SenderField::Name],
    };
    let made = create_custom_document_type_for_session(&e.pool, &e.user, &e.key, &e.persona, &req)
        .await
        .unwrap();
    assert_eq!(made.based_on, "cover_letter");
    assert_eq!(made.context_fields, vec!["job_title".to_owned()]);
    assert_eq!(
        list_custom_document_types_for_session(&e.pool, &e.user, &e.key, &e.persona)
            .await
            .unwrap(),
        vec![made.clone()]
    );
    assert_eq!(
        create_custom_document_type_for_session(&e.pool, &e.user, &e.key, &e.persona, &req)
            .await
            .unwrap_err(),
        "name_taken"
    );
    let wider = NewCustomType {
        name: "Wider",
        context_fields: vec!["salary".to_owned()],
        ..req.clone()
    };
    assert_eq!(
        create_custom_document_type_for_session(&e.pool, &e.user, &e.key, &e.persona, &wider)
            .await
            .unwrap_err(),
        "widens_base"
    );
    let unnamed = NewCustomType {
        name: " ",
        ..req.clone()
    };
    assert_eq!(
        create_custom_document_type_for_session(&e.pool, &e.user, &e.key, &e.persona, &unnamed)
            .await
            .unwrap_err(),
        "invalid_name"
    );
    let renamed = rename_custom_document_type_for_session(
        &e.pool, &e.user, &e.key, &e.persona, &made.id, "Brief",
    )
    .await
    .unwrap();
    assert_eq!(renamed.name, "Brief");
    assert_eq!(
        rename_custom_document_type_for_session(
            &e.pool,
            &e.user,
            &e.key,
            &e.persona,
            "cover_letter",
            "Mine",
        )
        .await
        .unwrap_err(),
        "not_found"
    );
    delete_custom_document_type_for_session(&e.pool, &e.user, &e.key, &e.persona, &made.id)
        .await
        .unwrap();
    assert_eq!(
        delete_custom_document_type_for_session(&e.pool, &e.user, &e.key, &e.persona, &made.id)
            .await
            .unwrap_err(),
        "not_found"
    );
    let stranger = uuid::Uuid::new_v4().to_string();
    assert_eq!(
        list_custom_document_types_for_session(&e.pool, &e.user, &e.key, &stranger)
            .await
            .unwrap_err(),
        crate::auth::session::PERSONA_NOT_FOUND
    );
}

#[test]
fn every_error_code_has_a_placeholder_key_in_en_json() {
    let json: serde_json::Value =
        serde_json::from_str(include_str!("../../../frontend/src/i18n/en.json")).unwrap();
    for code in ERROR_CODES {
        let text = json["documentType"]["error"][code]
            .as_str()
            .unwrap_or_else(|| panic!("en.json has no documentType.error.{code}"));
        assert!(!text.trim().is_empty(), "{code}");
        assert!(!text.contains("QR"), "the UI never says QR");
    }
    assert_eq!(
        json["documentType"]["error"].as_object().unwrap().len(),
        ERROR_CODES.len()
    );
}

/// The settings panel's commands only label and adjust: the module names no spend
/// gate, provider, plan, approval or tier.
#[test]
fn the_commands_raise_nothing_and_approve_nothing() {
    let src = include_str!("document_types.rs");
    let prod = src.split("#[cfg(test)]").next().unwrap();
    let code: String = prod
        .lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n");
    for banned in [
        "spend::",
        "plan_approval",
        "provider",
        "max_permitted_tier",
        "ExternalAccess",
    ] {
        assert!(!code.contains(banned), "{banned}");
    }
}

/// Task 200 F2: a name the type rule refuses (a % marker, a brace) is
/// invalid_name on a create AND on a rename. Before, a rename stored it and every
/// later list of the Persona's custom types failed as unreadable; a create gave
/// invalid_settings.
#[tokio::test]
async fn a_name_the_type_rule_refuses_is_invalid_name_and_breaks_nothing() {
    let e = env().await;
    let base = registry()
        .unwrap()
        .document_type("cover_letter")
        .unwrap()
        .clone();
    let req = NewCustomType {
        base_id: "cover_letter",
        name: "Short cover letter",
        settings: base.settings.clone(),
        context_fields: vec!["job_title".to_owned()],
        sender: vec![SenderField::Name],
    };
    let made = create_custom_document_type_for_session(&e.pool, &e.user, &e.key, &e.persona, &req)
        .await
        .unwrap();
    for bad in ["100% formal", "My {letter}", "Notes }"] {
        assert_eq!(
            rename_custom_document_type_for_session(
                &e.pool, &e.user, &e.key, &e.persona, &made.id, bad,
            )
            .await
            .unwrap_err(),
            "invalid_name",
            "{bad}"
        );
        let named = NewCustomType {
            name: bad,
            ..req.clone()
        };
        assert_eq!(
            create_custom_document_type_for_session(&e.pool, &e.user, &e.key, &e.persona, &named)
                .await
                .unwrap_err(),
            "invalid_name",
            "{bad}"
        );
    }
    assert_eq!(
        list_custom_document_types_for_session(&e.pool, &e.user, &e.key, &e.persona)
            .await
            .unwrap(),
        vec![made],
        "the list still reads"
    );
}

/// Task 200 F2: the limit of custom types has its own code, not invalid_settings.
#[tokio::test]
async fn the_limit_of_custom_types_has_its_own_code() {
    use crate::persistence::custom_document_type_store::MAX_CUSTOM_TYPES;
    let e = env().await;
    let base = registry()
        .unwrap()
        .document_type("cover_letter")
        .unwrap()
        .clone();
    let names: Vec<String> = (0..=MAX_CUSTOM_TYPES)
        .map(|i| format!("Type {i}"))
        .collect();
    for (i, name) in names.iter().enumerate() {
        let req = NewCustomType {
            base_id: "cover_letter",
            name,
            settings: base.settings.clone(),
            context_fields: Vec::new(),
            sender: Vec::new(),
        };
        let got =
            create_custom_document_type_for_session(&e.pool, &e.user, &e.key, &e.persona, &req)
                .await;
        if i < MAX_CUSTOM_TYPES {
            got.unwrap();
        } else {
            assert_eq!(got.unwrap_err(), "too_many");
        }
    }
}

/// items.id=905 series B part 2 (task 202): a custom type from a finished document
/// takes the kind of document and the settings its chat's run used (the stored
/// answer, the saved adjustment, the run's change), and the base's fields. A request
/// after the chat's settings changed is settings_changed; a document whose run has
/// no chat is no_document_type; an unknown one not_found.
#[tokio::test]
async fn a_custom_type_from_a_finished_document_copies_its_settings() {
    use crate::persistence::output_store;
    let e = env().await;
    let reg = registry().unwrap();
    const WA: &str = "writing-assistant";
    const CHAT: &str = "chat-from-output";
    let config = crate::conductor::launch_config::read_validated(&e.pool, WA, reg)
        .await
        .unwrap()
        .unwrap();
    let q = config
        .question_for_slot("document_type")
        .unwrap()
        .id
        .clone();
    let answer = |v: &str| crate::commands::launch::LaunchAnswerInput {
        question_id: q.clone(),
        value: v.to_owned(),
    };
    crate::commands::launch::submit_launch_answers_for_session(
        &e.pool,
        &e.user,
        &e.key,
        &e.persona,
        CHAT,
        WA,
        &[answer("rma_letter")],
        Some(r#"{"tone":"warm"}"#),
    )
    .await
    .unwrap();
    save_document_type_adjustment_for_session(
        &e.pool,
        &e.user,
        &e.key,
        &e.persona,
        "rma_letter",
        &SettingsPatch {
            formality: Some("casual".to_owned()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    let seed = |run: &'static str, chat: Option<&'static str>| {
        let (user, persona, key) = (e.user.clone(), e.persona.clone(), e.key.clone());
        async move {
            output_store::test_seed_focus_run(&user, &persona, &key, run, WA)
                .await
                .unwrap();
            let mut conn = output_store::open_outputs_db(&user, &persona, &key)
                .await
                .unwrap();
            sqlx::query("UPDATE focus_runs SET context_key = ? WHERE id = ?")
                .bind(chat)
                .bind(run)
                .execute(&mut conn)
                .await
                .unwrap();
            output_store::save_output(
                &user,
                &persona,
                &key,
                run,
                "document",
                "Dear shop,",
                "general",
                None,
                None,
            )
            .await
            .unwrap()
        }
    };
    let doc = seed("run-from-output", Some(CHAT)).await;
    let made = create_custom_type_from_output_for_session(
        &e.pool,
        &e.user,
        &e.key,
        &e.persona,
        &doc,
        "My returns letter",
    )
    .await
    .unwrap();
    let base = reg.document_type("rma_letter").unwrap();
    assert_eq!(made.based_on, "rma_letter");
    assert_eq!(made.name, "My returns letter");
    assert_eq!(made.settings.tone, "warm", "the run's change");
    assert_eq!(made.settings.formality, "casual", "the saved adjustment");
    assert_eq!(made.settings.pacing, base.settings.pacing);
    assert_eq!(made.sender, base.sender);

    // A run with no chat, and an unknown document.
    let lone = seed("run-no-chat", None).await;
    assert_eq!(
        create_custom_type_from_output_for_session(
            &e.pool, &e.user, &e.key, &e.persona, &lone, "Other"
        )
        .await
        .unwrap_err(),
        "no_document_type"
    );
    assert_eq!(
        create_custom_type_from_output_for_session(
            &e.pool,
            &e.user,
            &e.key,
            &e.persona,
            "no-such-output",
            "Other"
        )
        .await
        .unwrap_err(),
        "not_found"
    );

    // The chat's change moved after the document: its settings are not copied.
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    crate::commands::launch::submit_launch_answers_for_session(
        &e.pool,
        &e.user,
        &e.key,
        &e.persona,
        CHAT,
        WA,
        &[answer("rma_letter")],
        Some(r#"{"tone":"firm"}"#),
    )
    .await
    .unwrap();
    assert_eq!(
        create_custom_type_from_output_for_session(
            &e.pool, &e.user, &e.key, &e.persona, &doc, "Later"
        )
        .await
        .unwrap_err(),
        "settings_changed"
    );
}

/// items.id=905 series C (task 202): the preview command. With no local model on
/// this computer (the test data root has none) it says so and asks no model; an
/// unknown type is not_found and an off-scale setting invalid_settings.
#[tokio::test]
async fn the_preview_needs_a_local_model_and_checks_its_input() {
    use crate::conductor::document_preview::PreviewModel;
    struct Never;
    impl PreviewModel for Never {
        fn write<'a>(
            &'a self,
            _model_id: &'a str,
            _step: &'a crate::conductor::tokens::ActionDefinition,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<String, String>> + Send + 'a>>
        {
            panic!("no model may be asked without a local model");
        }
    }
    let e = env().await;
    let reg = registry().unwrap();
    let t = reg.document_type("personal_note").unwrap();
    let got = preview_document_type_for_session(
        &e.pool,
        &e.user,
        &e.key,
        &e.persona,
        &t.id,
        &t.settings,
        &Never,
    )
    .await;
    assert_eq!(got.unwrap_err(), "no_local_model");
    assert_eq!(
        preview_document_type_for_session(
            &e.pool,
            &e.user,
            &e.key,
            &e.persona,
            "c_000000000000",
            &t.settings,
            &Never,
        )
        .await
        .unwrap_err(),
        "not_found"
    );
    let mut off = t.settings.clone();
    off.tone = "furious".to_owned();
    assert_eq!(
        preview_document_type_for_session(
            &e.pool, &e.user, &e.key, &e.persona, &t.id, &off, &Never,
        )
        .await
        .unwrap_err(),
        "invalid_settings"
    );
}
