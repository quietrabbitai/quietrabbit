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

// ---------------------------------------------------------------------------
// Task 230: items.id=905 meets items.id=1105 (the writing model).
// ---------------------------------------------------------------------------

/// The stored hardware profile of a computer with `vram` MB of graphics memory and
/// 32 GB of main memory; `installed`: whether the writing model is there.
async fn computer(e: &Env, vram: u32, installed: bool) {
    let v = serde_json::to_string(&crate::conductor::writing_profile::tests::computer(
        vram, 32000,
    ))
    .unwrap();
    sqlx::query(
        "INSERT OR REPLACE INTO instance_config (key, value) \
         VALUES ('hardware_profile_json', ?)",
    )
    .bind(v)
    .execute(&e.pool)
    .await
    .unwrap();
    sqlx::query("UPDATE providers SET installed = ? WHERE id = 'ollama:gemma4:12b'")
        .bind(installed)
        .execute(&e.pool)
        .await
        .unwrap();
}

fn card8() -> &'static crate::conductor::model_block::document_type::Registry {
    crate::conductor::writing_profile::registry_for(
        crate::conductor::writing_profile::profiles().first(),
    )
    .unwrap()
}

type Asked = std::sync::Mutex<Vec<(String, crate::conductor::tokens::ActionDefinition)>>;

/// A preview model that records what it was asked.
struct Recording(Asked);

impl crate::conductor::document_preview::PreviewModel for Recording {
    fn write<'a>(
        &'a self,
        model_id: &'a str,
        step: &'a crate::conductor::tokens::ActionDefinition,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<String, String>> + Send + 'a>>
    {
        self.0
            .lock()
            .unwrap()
            .push((model_id.to_owned(), step.clone()));
        Box::pin(async { Ok("A preview.".to_owned()) })
    }
}

/// Task 230 F1 (decisions.id=1017, one writing model per computer): on a computer
/// that runs the writing model, the preview is written as a run would write it, on
/// the writing model in the tested (card8) wording, a custom type with only the
/// fields it keeps; without the model it refuses in the run's own words
/// (writing_model_needed) and asks no model. Before, it drafted today's wording on
/// whatever local model the resolver picked, or said no_local_model.
#[tokio::test]
async fn on_a_capable_computer_the_preview_follows_the_writing_model() {
    use crate::persistence::custom_document_type_store::{create_custom_type, NewCustomType};
    let e = env().await;
    let reg = registry().unwrap();
    let cover = reg.document_type("cover_letter").unwrap();
    let mine = create_custom_type(
        &e.user,
        &e.persona,
        &e.key,
        reg,
        &NewCustomType {
            base_id: "cover_letter",
            name: "Short cover letter",
            settings: cover.settings.clone(),
            context_fields: Vec::new(),
            sender: vec![SenderField::Name],
        },
    )
    .await
    .unwrap();
    let preview = |id: String, settings: Settings, model: &'static Recording| {
        let (pool, user, key, persona) = (
            e.pool.clone(),
            e.user.clone(),
            e.key.clone(),
            e.persona.clone(),
        );
        async move {
            preview_document_type_for_session(&pool, &user, &key, &persona, &id, &settings, model)
                .await
        }
    };
    let asked: &'static Recording = Box::leak(Box::new(Recording(Default::default())));

    // Capable, no writing model: refused in the run's words, no model asked.
    computer(&e, 8589, false).await;
    for id in ["personal_note".to_owned(), mine.id.clone()] {
        assert_eq!(
            preview(id, cover.settings.clone(), asked)
                .await
                .unwrap_err(),
            crate::conductor::writing_profile::NEEDED_CODE
        );
    }
    assert!(asked.0.lock().unwrap().is_empty());

    // With it: the writing model and the tested wording.
    computer(&e, 8589, true).await;
    let note = reg.document_type("personal_note").unwrap();
    assert_eq!(
        preview(note.id.clone(), note.settings.clone(), asked)
            .await
            .unwrap(),
        "A preview."
    );
    assert_eq!(
        preview(mine.id.clone(), cover.settings.clone(), asked)
            .await
            .unwrap(),
        "A preview."
    );
    let got = asked.0.lock().unwrap().clone();
    assert_eq!(got.len(), 2);
    for ((model, step), id) in got.iter().zip(["personal_note", "cover_letter"]) {
        assert_eq!(model, "gemma4:12b-it-q4_K_M", "{id}");
        let tested = card8().document_type(id).unwrap();
        assert!(
            step.prompt_template.contains(tested.format_note.as_str()),
            "{id}: the tested wording"
        );
        assert!(
            !step
                .prompt_template
                .contains(reg.document_type(id).unwrap().format_note.as_str()),
            "{id}: not today's wording"
        );
        let temperature = step.options_override["temperature"].as_f64().unwrap();
        assert!(
            (temperature - f64::from(tested.params.draft.temperature)).abs() < 1e-6,
            "{id}: the tested temperature, not {temperature}"
        );
    }
    // The custom type keeps only the sender's name, in the tested wording too.
    let custom_prompt = &got[1].1.prompt_template;
    assert!(custom_prompt.contains("Alex Morgan"));
    assert!(!custom_prompt.contains("12 Elm Row"));
    assert!(!custom_prompt.contains("Corner Books"));
}

/// Task 230 F2: a custom type made from a finished document copies the settings
/// its run used. On a computer that runs the writing model a run's layer 1 is the
/// card8 default of the type (rma_letter: latitude framed), so that is what is
/// copied; before, today's default (strict) was copied, settings the document was
/// not written with. On a smaller computer, today's default, as before.
#[tokio::test]
async fn a_custom_type_from_a_document_copies_the_default_its_run_used() {
    use crate::conductor::model_block::document_type::Latitude;
    use crate::persistence::output_store;
    let e = env().await;
    let reg = registry().unwrap();
    const WA: &str = "writing-assistant";
    const CHAT: &str = "chat-from-output-card8";
    let config = crate::conductor::launch_config::read_validated(&e.pool, WA, reg)
        .await
        .unwrap()
        .unwrap();
    let q = config
        .question_for_slot("document_type")
        .unwrap()
        .id
        .clone();
    crate::commands::launch::submit_launch_answers_for_session(
        &e.pool,
        &e.user,
        &e.key,
        &e.persona,
        CHAT,
        WA,
        &[crate::commands::launch::LaunchAnswerInput {
            question_id: q,
            value: "rma_letter".to_owned(),
        }],
        None,
    )
    .await
    .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    output_store::test_seed_focus_run(&e.user, &e.persona, &e.key, "run-card8", WA)
        .await
        .unwrap();
    let mut conn = output_store::open_outputs_db(&e.user, &e.persona, &e.key)
        .await
        .unwrap();
    sqlx::query("UPDATE focus_runs SET context_key = ? WHERE id = 'run-card8'")
        .bind(CHAT)
        .execute(&mut conn)
        .await
        .unwrap();
    drop(conn);
    let doc = output_store::save_output(
        &e.user,
        &e.persona,
        &e.key,
        "run-card8",
        "document",
        "Dear shop,",
        "general",
        None,
        None,
    )
    .await
    .unwrap();
    let card8_rma = card8()
        .document_type("rma_letter")
        .unwrap()
        .settings
        .clone();
    let today_rma = reg.document_type("rma_letter").unwrap().settings.clone();
    assert_eq!(card8_rma.latitude, Latitude::Framed);
    assert_eq!(today_rma.latitude, Latitude::Strict);
    for (vram, name, want) in [
        (8589, "From the writing model", &card8_rma),
        (6000, "From a smaller computer", &today_rma),
    ] {
        computer(&e, vram, true).await;
        let made = create_custom_type_from_output_for_session(
            &e.pool, &e.user, &e.key, &e.persona, &doc, name,
        )
        .await
        .unwrap();
        assert_eq!(made.based_on, "rma_letter");
        assert_eq!(&made.settings, want, "{vram}");
    }
}

/// Task 230 F3: the document-type panel shows the default a run on this computer
/// starts from (the card8 default on a computer that runs the writing model,
/// downloaded or not), and a saved adjustment resolves on top of it; on a smaller
/// computer, today's default.
#[tokio::test]
async fn the_panel_shows_the_default_a_run_on_this_computer_uses() {
    let e = env().await;
    let reg = registry().unwrap();
    save_document_type_adjustment_for_session(
        &e.pool,
        &e.user,
        &e.key,
        &e.persona,
        "rma_letter",
        &warm(),
    )
    .await
    .unwrap();
    let card8_rma = card8()
        .document_type("rma_letter")
        .unwrap()
        .settings
        .clone();
    let today_rma = reg.document_type("rma_letter").unwrap().settings.clone();
    for (vram, installed, want) in [
        (8589, true, &card8_rma),
        (8589, false, &card8_rma),
        (6000, true, &today_rma),
    ] {
        computer(&e, vram, installed).await;
        let v = get_document_type_settings_for_session(
            &e.pool,
            &e.user,
            &e.key,
            &e.persona,
            "rma_letter",
        )
        .await
        .unwrap();
        assert_eq!(&v.default, want, "{vram} {installed}");
        let mut resolved = want.clone();
        resolved.tone = "warm".to_owned();
        assert_eq!(v.resolved, resolved, "{vram} {installed}");
    }
}

/// Task 230: the commands take no Focus and follow DOCUMENT_TYPE_FOCUS's pass, so it
/// must ask for a document type and be the Focus of every writing profile; that it
/// is the only Focus with launch questions at all is pinned in launch_config's
/// only_the_writing_assistant_declares_questions. A second such Focus breaks one of
/// them: the commands would then need a Focus argument.
#[tokio::test]
async fn the_document_type_focus_asks_for_a_document_type() {
    use crate::conductor::launch_config::{read_validated, SLOT_DOCUMENT_TYPE};
    let e = env().await;
    let config = read_validated(&e.pool, DOCUMENT_TYPE_FOCUS, registry().unwrap())
        .await
        .unwrap()
        .expect("the Focus has launch questions");
    assert!(config.question_for_slot(SLOT_DOCUMENT_TYPE).is_some());
    assert!(crate::conductor::writing_profile::profiles()
        .iter()
        .all(|p| p.focus_id == DOCUMENT_TYPE_FOCUS));
}
