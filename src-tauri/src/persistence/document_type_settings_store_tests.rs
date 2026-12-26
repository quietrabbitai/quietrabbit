// src-tauri/src/persistence/document_type_settings_store_tests.rs
//
// items.id=905 series A: the saved adjustments on the REAL encrypted personal.db
// (full migration chain, the SQLCipher key, a file on disk), and the layer-2 seam
// that reads them.

use super::*;
use crate::conductor::model_block::document_type::{registry, Latitude};
use crate::conductor::run_settings::{saved_settings_patch, SavedSettingsContext};

const USER: &str = "dts-905-user";
const PERSONA: &str = "dts-905-persona";
const OTHER_PERSONA: &str = "dts-905-other";
const KEY: &str = "9059059059059059059059059059059059059059059059059059059059059051";
const OTHER_KEY: &str = "7777777777777777777777777777777777777777777777777777777777777777";

struct DataRoot {
    _lock: tokio::sync::MutexGuard<'static, ()>,
    saved: Option<String>,
    _dir: tempfile::TempDir,
}

impl DataRoot {
    async fn new() -> Self {
        let lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved = std::env::var("QR_DATA_ROOT").ok();
        let dir = tempfile::tempdir().unwrap();
        std::env::set_var("QR_DATA_ROOT", dir.path());
        Self {
            _lock: lock,
            saved,
            _dir: dir,
        }
    }
}

impl Drop for DataRoot {
    fn drop(&mut self) {
        match &self.saved {
            Some(v) => std::env::set_var("QR_DATA_ROOT", v),
            None => std::env::remove_var("QR_DATA_ROOT"),
        }
    }
}

fn warmer() -> SettingsPatch {
    SettingsPatch {
        tone: Some("warm".to_owned()),
        length: Some("short".to_owned()),
        ..Default::default()
    }
}

async fn put_raw(persona: &str, document_type: &str, json: &str) {
    let mut conn = open_personal_db(USER, persona, KEY).await.unwrap();
    sqlx::query(
        "INSERT OR REPLACE INTO document_type_adjustments (document_type, patch_json, updated_at)
         VALUES (?, ?, 'now')",
    )
    .bind(document_type)
    .bind(json)
    .execute(&mut conn)
    .await
    .unwrap();
}

#[tokio::test]
async fn an_adjustment_round_trips_and_an_empty_one_clears() {
    let _root = DataRoot::new().await;
    let reg = registry().unwrap();
    assert_eq!(
        get_adjustment(USER, PERSONA, KEY, reg, "rma_letter")
            .await
            .unwrap(),
        None
    );
    put_adjustment(USER, PERSONA, KEY, reg, "rma_letter", &warmer())
        .await
        .unwrap();
    assert_eq!(
        get_adjustment(USER, PERSONA, KEY, reg, "rma_letter")
            .await
            .unwrap(),
        Some(warmer())
    );
    // A second save replaces, field for field.
    let firmer = SettingsPatch {
        tone: Some("firm".to_owned()),
        latitude: Some(Latitude::Framed),
        ..Default::default()
    };
    put_adjustment(USER, PERSONA, KEY, reg, "rma_letter", &firmer)
        .await
        .unwrap();
    assert_eq!(
        get_adjustment(USER, PERSONA, KEY, reg, "rma_letter")
            .await
            .unwrap(),
        Some(firmer)
    );
    put_adjustment(
        USER,
        PERSONA,
        KEY,
        reg,
        "rma_letter",
        &SettingsPatch::default(),
    )
    .await
    .unwrap();
    assert_eq!(
        get_adjustment(USER, PERSONA, KEY, reg, "rma_letter")
            .await
            .unwrap(),
        None,
        "an empty patch is not stored"
    );
    put_adjustment(USER, PERSONA, KEY, reg, "rma_letter", &warmer())
        .await
        .unwrap();
    clear_adjustment(USER, PERSONA, KEY, "rma_letter")
        .await
        .unwrap();
    clear_adjustment(USER, PERSONA, KEY, "rma_letter")
        .await
        .unwrap();
    assert_eq!(
        get_adjustment(USER, PERSONA, KEY, reg, "rma_letter")
            .await
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn an_off_scale_step_or_an_unknown_type_is_refused_before_it_is_written() {
    let _root = DataRoot::new().await;
    let reg = registry().unwrap();
    let off = SettingsPatch {
        tone: Some("furious".to_owned()),
        ..Default::default()
    };
    assert!(matches!(
        put_adjustment(USER, PERSONA, KEY, reg, "rma_letter", &off).await,
        Err(DocumentTypeSettingsError::Invalid(_))
    ));
    assert!(matches!(
        put_adjustment(USER, PERSONA, KEY, reg, "not_a_type", &warmer()).await,
        Err(DocumentTypeSettingsError::UnknownType)
    ));
    assert_eq!(
        get_adjustment(USER, PERSONA, KEY, reg, "rma_letter")
            .await
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn a_stored_row_that_does_not_read_or_check_fails_the_run_closed() {
    let _root = DataRoot::new().await;
    let reg = registry().unwrap();
    let ctx = SavedSettingsContext {
        user_id: USER,
        persona_id: PERSONA,
        key_hex: KEY,
    };
    for (what, json) in [
        (
            "an unknown key",
            r#"{"tone":"warm","routing_tier":"unrestricted"}"#,
        ),
        ("an off-scale step", r#"{"tone":"furious"}"#),
        ("not JSON", "tone=warm"),
        ("a wrong type", r#"{"length":3}"#),
    ] {
        put_raw(PERSONA, "rma_letter", json).await;
        assert!(
            matches!(
                get_adjustment(USER, PERSONA, KEY, reg, "rma_letter").await,
                Err(DocumentTypeSettingsError::Unreadable(_))
            ),
            "{what}"
        );
        assert!(
            saved_settings_patch(&ctx, "rma_letter").await.is_err(),
            "{what}: the seam fails, it never answers no adjustment"
        );
    }
    // A row for a type that is no longer shipped also fails closed.
    put_raw(PERSONA, "retired_type", r#"{"tone":"warm"}"#).await;
    assert!(saved_settings_patch(&ctx, "retired_type").await.is_err());
    // The table's CHECK refuses an oversize patch even past the store.
    let mut conn = open_personal_db(USER, PERSONA, KEY).await.unwrap();
    let long = format!(r#"{{"tone":"{}"}}"#, "w".repeat(MAX_PATCH_BYTES));
    assert!(sqlx::query(
        "INSERT INTO document_type_adjustments (document_type, patch_json, updated_at)
         VALUES ('essay_section', ?, 'now')",
    )
    .bind(long)
    .execute(&mut conn)
    .await
    .is_err());
}

#[tokio::test]
async fn the_seam_reads_the_saved_patch_and_layers_it_between_default_and_run_change() {
    let _root = DataRoot::new().await;
    let reg = registry().unwrap();
    put_adjustment(USER, PERSONA, KEY, reg, "rma_letter", &warmer())
        .await
        .unwrap();
    let ctx = SavedSettingsContext {
        user_id: USER,
        persona_id: PERSONA,
        key_hex: KEY,
    };
    let saved = saved_settings_patch(&ctx, "rma_letter").await.unwrap();
    assert_eq!(saved, Some(warmer()));
    let default = &reg.document_type("rma_letter").unwrap().settings;
    let run_change = SettingsPatch {
        length: Some("long".to_owned()),
        ..Default::default()
    };
    let resolved =
        resolve_settings(default, saved.as_ref(), Some(&run_change), &reg.scales).unwrap();
    assert_eq!(resolved.tone, "warm", "saved over the default");
    assert_eq!(resolved.length, "long", "the run change over the saved");
    assert_eq!(
        resolved.directness, default.directness,
        "the rest stays the default"
    );
}

#[tokio::test]
async fn adjustments_stay_in_their_persona_and_need_its_key() {
    let _root = DataRoot::new().await;
    let reg = registry().unwrap();
    put_adjustment(USER, PERSONA, KEY, reg, "complaint_email", &warmer())
        .await
        .unwrap();
    assert_eq!(
        get_adjustment(USER, OTHER_PERSONA, KEY, reg, "complaint_email")
            .await
            .unwrap(),
        None
    );
    assert!(
        get_adjustment(USER, PERSONA, OTHER_KEY, reg, "complaint_email")
            .await
            .is_err()
    );
}

/// Only this store names the table, so no export, share or sync copy can carry it
/// (decision D6).
#[test]
fn only_this_store_names_the_table() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut stack = vec![root];
    let mut found = Vec::new();
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            if !name.ends_with(".rs") || name.starts_with("document_type_settings_store") {
                continue;
            }
            // The migration and the tests may name it; production code may not.
            if name == "migrations.rs" || name.ends_with("_tests.rs") {
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap();
            if text.contains("document_type_adjustments") {
                found.push(name);
            }
        }
    }
    assert!(found.is_empty(), "{found:?}");
}
