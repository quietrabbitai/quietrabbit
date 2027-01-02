// items.id=1051: Export to Word. The save window is stood in for by a closure.
// No Privacy Filter is installed here, so every export below is one with the
// filter unavailable.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use docx_rust::DocxFile;
use sqlx::Row;

use super::*;
use crate::auth::registry::{key_hex, KeyRegistry, UnlockedKey};
use crate::auth::{data_key, epoch_guard, kdf, sharing_keypair, user_store};
use crate::persistence::{migrations, output_store, persona_store};
use crate::test_support::ENV_MUTEX;

const USER: &str = "doc-export-user";
const NAME: &str = "Writer";
const PERSONA: &str = "0b9c3f0e-8f3a-4c1d-9a2b-3c4d5e6f7a8b";
const PASSWORD: &str = "a long account passphrase";

struct Env {
    _lock: tokio::sync::MutexGuard<'static, ()>,
    root: tempfile::TempDir,
    saved_root: Option<String>,
    pool: sqlx::SqlitePool,
    registry: Arc<KeyRegistry>,
    dek: [u8; kdf::MASTER_KEY_LEN],
}

impl Drop for Env {
    fn drop(&mut self) {
        epoch_guard::clear_resident_for(USER);
        match &self.saved_root {
            Some(v) => std::env::set_var("QR_DATA_ROOT", v),
            None => std::env::remove_var("QR_DATA_ROOT"),
        }
    }
}

fn unlocked(dek: [u8; kdf::MASTER_KEY_LEN]) -> UnlockedKey {
    let (private, _) = sharing_keypair::derive_sharing_keypair(&dek, USER, 1);
    UnlockedKey {
        user_id: USER.to_owned(),
        data_key: dek,
        key_epoch: 1,
        sharing_private_key: private.to_bytes(),
        unlocked_at: crate::providers::utils::now(),
    }
}

impl Env {
    async fn new() -> Env {
        let lock = ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let root = tempfile::tempdir().unwrap();
        std::env::set_var("QR_DATA_ROOT", root.path());
        migrations::migrate_shared_db().await.unwrap();
        let pool =
            sqlx::SqlitePool::connect_with(crate::providers::utils::connect_options_unencrypted(
                &crate::providers::utils::db_path_shared(),
            ))
            .await
            .unwrap();
        let salt = kdf::generate_salt().unwrap();
        let pk = kdf::derive_password_key(PASSWORD.as_bytes(), &salt, 1024, 1, 1).unwrap();
        let material = data_key::create_account_key_material(USER, &pk).unwrap();
        let (_, public) = sharing_keypair::derive_sharing_keypair(&material.dek, USER, 1);
        user_store::create_user_with_wrapper(
            &pool,
            USER,
            NAME,
            "admin",
            true,
            &salt,
            1024,
            1,
            1,
            public.as_bytes(),
            &material.wrapper,
        )
        .await
        .unwrap();
        persona_store::create_persona_anchor_for_test(&pool, PERSONA, USER)
            .await
            .unwrap();
        epoch_guard::set_resident(USER, 1);
        let registry = Arc::new(KeyRegistry::default());
        let dek = *material.dek;
        registry.replace(unlocked(dek)).await;
        let key = key_hex(&dek);
        migrations::migrate_outputs_db(USER, PERSONA, &key)
            .await
            .unwrap();
        migrations::migrate_personal_db(USER, PERSONA, &key)
            .await
            .unwrap();
        Env {
            _lock: lock,
            root,
            saved_root,
            pool,
            registry,
            dek,
        }
    }

    fn key(&self) -> String {
        key_hex(&self.dek).to_string()
    }

    /// A saved draft holding `text`.
    async fn document(&self, text: &str) -> String {
        let run = output_store::create_ingest_focus_run(USER, PERSONA, &self.key())
            .await
            .unwrap();
        output_store::save_output(
            USER,
            PERSONA,
            &self.key(),
            &run,
            "letter",
            text,
            "general",
            None,
            None,
        )
        .await
        .unwrap()
    }

    fn folder(&self) -> PathBuf {
        let dir = self.root.path().join("Chosen Folder");
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    async fn export_to(
        &self,
        id: &str,
        password: Option<&str>,
        path: Option<PathBuf>,
    ) -> Result<DocumentExported, DocumentExportError> {
        run_export(
            &self.registry,
            &self.pool,
            PERSONA,
            id,
            password.map(|p| Zeroizing::new(p.to_owned())),
            |_| async move { path },
        )
        .await
    }

    /// (event, file name, every other text the row holds) per export row.
    async fn records(&self) -> Vec<(String, String, String)> {
        let mut conn =
            crate::persistence::personal_store::open_personal_db(USER, PERSONA, &self.key())
                .await
                .unwrap();
        sqlx::query(
            "SELECT json_extract(extra_metadata, '$.event_type'), exported_file_name,
                    action_id || focus_run_id || fields_shared || fields_abstracted
                    || fields_withheld || COALESCE(search_query, '') AS rest
             FROM disclosure_log",
        )
        .fetch_all(&mut conn)
        .await
        .unwrap()
        .iter()
        .map(|r| (r.get(0), r.get(1), r.get(2)))
        .collect()
    }

    /// (status, exported_at is set)
    async fn stamped(&self, id: &str) -> (String, bool) {
        let record = output_store::get_output(USER, PERSONA, &self.key(), id)
            .await
            .unwrap()
            .unwrap();
        (record.status, record.exported_at.is_some())
    }

    async fn failed_sign_ins(&self) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM auth_failures")
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }
}

fn text_of(path: &Path) -> String {
    let file = DocxFile::from_file(path).expect("opens");
    let docx = file.parse().expect("parses");
    docx.document
        .body
        .content
        .iter()
        .filter_map(|c| match c {
            docx_rust::document::BodyContent::Paragraph(p) => Some(p.text()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn files_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

const SAVED: DocumentExported = DocumentExported {
    saved: true,
    marked: true,
};

/// Each exports with no password, and the file holds the document's text.
async fn exports_without_a_password(text: &str) {
    let env = Env::new().await;
    let id = env.document(text).await;
    let path = env.folder().join("letter.docx");
    assert_eq!(check(&env, &id).await, Vec::<String>::new());
    assert_eq!(
        env.export_to(&id, None, Some(path.clone())).await,
        Ok(SAVED)
    );
    assert_eq!(text_of(&path), text);
    assert_eq!(env.records().await.len(), 1);
}

async fn check(env: &Env, id: &str) -> Vec<String> {
    check_export(&env.registry, &env.pool, PERSONA, id)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_medical_document_exports() {
    exports_without_a_password(
        "Discharge summary\nDiagnosis: type 2 diabetes. Metformin 500 mg twice daily.\nHIV test: negative.",
    )
    .await;
}

#[tokio::test]
async fn a_financial_document_exports() {
    exports_without_a_password(
        "Household budget\nSalary: $84,000. Mortgage: $2,150 a month. Debt: $12,400.",
    )
    .await;
}

#[tokio::test]
async fn a_long_document_exports() {
    exports_without_a_password(&"One line of an invented report.\n".repeat(40_000)).await;
}

#[tokio::test]
async fn a_sensitivity_label_does_not_matter() {
    let env = Env::new().await;
    let run = output_store::create_ingest_focus_run(USER, PERSONA, &env.key())
        .await
        .unwrap();
    for label in ["personal", "medical", "financial"] {
        let id = output_store::save_output(
            USER,
            PERSONA,
            &env.key(),
            &run,
            "letter",
            "Text.",
            label,
            None,
            None,
        )
        .await
        .unwrap();
        let path = env.folder().join(format!("{label}.docx"));
        assert_eq!(env.export_to(&id, None, Some(path)).await, Ok(SAVED));
    }
    assert_eq!(files_in(&env.folder()).len(), 3);
}

/// One detail of each class. All invented.
const DETAILS: [(&str, &str); 3] = [
    ("card_number", "My card number is 4111 1111 1111 1111."),
    ("password", "password: Tr0ub4dor&3xyz"),
    ("security_code", "The CVV is 737."),
];

#[tokio::test]
async fn each_class_of_detail_asks_for_the_password() {
    let env = Env::new().await;
    for (n, (kind, text)) in DETAILS.iter().enumerate() {
        let id = env.document(text).await;
        let path = env.folder().join(format!("{n}.docx"));
        assert_eq!(check(&env, &id).await, [*kind], "{text}");
        assert_eq!(
            env.export_to(&id, None, Some(path.clone())).await,
            Err(DocumentExportError::PasswordRequired {
                kinds: vec![(*kind).to_owned()]
            })
        );
        assert!(!path.exists());
        assert_eq!(env.failed_sign_ins().await, 0);
        assert_eq!(env.records().await.len(), n);
        assert_eq!(
            env.export_to(&id, Some(PASSWORD), Some(path.clone())).await,
            Ok(SAVED)
        );
        assert_eq!(text_of(&path), *text);
    }
}

#[tokio::test]
async fn a_wrong_password_gives_no_file_and_counts_toward_the_sign_in_limit() {
    let env = Env::new().await;
    let id = env.document(DETAILS[0].1).await;
    let path = env.folder().join("card.docx");
    assert_eq!(
        env.export_to(&id, Some("not the password"), Some(path.clone()))
            .await,
        Err(DocumentExportError::InvalidCredentials)
    );
    assert_eq!(env.failed_sign_ins().await, 1);
    for _ in 0..10 {
        let _ = env
            .export_to(&id, Some("not the password"), Some(path.clone()))
            .await;
    }
    // Locked: the right password is not checked either.
    assert!(matches!(
        env.export_to(&id, Some(PASSWORD), Some(path.clone())).await,
        Err(DocumentExportError::AccountLocked { .. })
    ));
    assert!(!path.exists());
    assert!(env.records().await.is_empty());
    assert_eq!(env.stamped(&id).await, ("draft".to_owned(), false));
}

#[tokio::test]
async fn the_save_window_is_not_opened_before_the_password() {
    let env = Env::new().await;
    let id = env.document(DETAILS[1].1).await;
    for password in [None, Some("not the password")] {
        let out = run_export(
            &env.registry,
            &env.pool,
            PERSONA,
            &id,
            password.map(|p| Zeroizing::new(p.to_owned())),
            |_| async { panic!("the save window opened") },
        )
        .await;
        assert!(out.is_err());
    }
}

#[tokio::test]
async fn the_record_holds_the_file_name_and_no_folder_or_content() {
    let env = Env::new().await;
    let id = env.document("Unrepeatable-content-marker.").await;
    let path = env.folder().join("My letter.docx");
    env.export_to(&id, None, Some(path)).await.unwrap();
    let records = env.records().await;
    let (event, name, rest) = &records[0];
    assert_eq!(
        (event.as_str(), name.as_str()),
        ("word_export", "My letter.docx")
    );
    for leak in ["Chosen Folder", "Unrepeatable-content-marker", "/"] {
        assert!(!rest.contains(leak) && !name.contains(leak), "{leak}");
    }
}

#[tokio::test]
async fn the_record_exists_when_the_file_then_fails() {
    let env = Env::new().await;
    let id = env.document("Text.").await;
    let path = env.root.path().join("no such folder").join("x.docx");
    assert_eq!(
        env.export_to(&id, None, Some(path)).await,
        Err(DocumentExportError::WriteFailed)
    );
    let records = env.records().await;
    assert_eq!(
        records.len(),
        2,
        "the export row is kept, and a row says it failed"
    );
    assert_eq!(records[0].0, "word_export");
    assert_eq!(records[1].0, "word_export_failed");
    assert_eq!(env.stamped(&id).await, ("draft".to_owned(), false));
}

/// items.id=908 (184-F2): What QR shared lists a saved file, and not one whose
/// write failed.
#[tokio::test]
async fn a_file_that_was_never_written_is_not_listed_as_saved() {
    let env = Env::new().await;
    let id = env.document("Text.").await;
    let failed = env.root.path().join("no such folder").join("Lost.docx");
    assert_eq!(
        env.export_to(&id, None, Some(failed)).await,
        Err(DocumentExportError::WriteFailed)
    );
    env.export_to(&id, None, Some(env.folder().join("Kept.docx")))
        .await
        .unwrap();

    let raw = crate::persistence::shared_log_read::load_raw(USER, PERSONA, &env.key(), None, 0)
        .await
        .unwrap();
    let listed: Vec<&str> = raw
        .aggregates
        .iter()
        .map(|a| a.event_type.as_str())
        .collect();
    assert_eq!(listed, vec!["word_export"], "one saved file is listed");
    let mut conn = crate::persistence::personal_store::open_personal_db(USER, PERSONA, &env.key())
        .await
        .unwrap();
    // Both exports' runs, as a caller might ask for them.
    let runs: Vec<String> = sqlx::query_scalar("SELECT DISTINCT focus_run_id FROM disclosure_log")
        .fetch_all(&mut conn)
        .await
        .unwrap();
    assert_eq!(runs.len(), 2);
    let details = crate::persistence::shared_log_read::disclosure_details(&mut conn, &runs, 0)
        .await
        .unwrap();
    let names: Vec<Option<String>> = details.iter().map(|d| d.file_name.clone()).collect();
    assert_eq!(names, vec![Some("Kept.docx".to_owned())]);
}

#[tokio::test]
async fn no_record_means_no_file() {
    let env = Env::new().await;
    let id = env.document("Text.").await;
    let mut conn = crate::persistence::personal_store::open_personal_db(USER, PERSONA, &env.key())
        .await
        .unwrap();
    sqlx::query("DROP TABLE disclosure_log")
        .execute(&mut conn)
        .await
        .unwrap();
    let path = env.folder().join("x.docx");
    assert_eq!(
        env.export_to(&id, None, Some(path)).await,
        Err(DocumentExportError::Internal)
    );
    assert!(files_in(&env.folder()).is_empty());
}

#[tokio::test]
async fn cancel_writes_and_records_nothing() {
    let env = Env::new().await;
    let id = env.document("Text.").await;
    assert_eq!(
        env.export_to(&id, None, None).await,
        Ok(DocumentExported {
            saved: false,
            marked: false
        })
    );
    assert!(env.records().await.is_empty());
    assert_eq!(env.stamped(&id).await, ("draft".to_owned(), false));
}

#[tokio::test]
async fn the_extension_is_added_but_never_over_a_file_the_window_did_not_confirm() {
    let env = Env::new().await;
    let id = env.document("New text.").await;
    let dir = env.folder();
    env.export_to(&id, None, Some(dir.join("notes")))
        .await
        .unwrap();
    assert_eq!(files_in(&dir), ["notes.docx"]);

    std::fs::write(dir.join("old.txt.docx"), b"keep me").unwrap();
    assert_eq!(
        env.export_to(&id, None, Some(dir.join("old.txt"))).await,
        Err(DocumentExportError::NameTaken {
            name: "old.txt.docx".to_owned()
        })
    );
    assert_eq!(std::fs::read(dir.join("old.txt.docx")).unwrap(), b"keep me");
    assert_eq!(env.records().await.len(), 1);

    // The window asked before this one, so it is replaced.
    env.export_to(&id, None, Some(dir.join("old.txt.docx")))
        .await
        .unwrap();
    assert_eq!(text_of(&dir.join("old.txt.docx")), "New text.");
    assert_eq!(files_in(&dir), ["notes.docx", "old.txt.docx"]);
}

#[tokio::test]
async fn the_suggested_name_holds_nothing_of_the_document() {
    let env = Env::new().await;
    let id = env.document("../../Secret title\nText.").await;
    let seen = std::sync::Mutex::new(String::new());
    run_export(&env.registry, &env.pool, PERSONA, &id, None, |name| {
        *seen.lock().unwrap() = name;
        async { None }
    })
    .await
    .unwrap();
    let name = seen.into_inner().unwrap();
    assert!(
        name.starts_with("Document ") && name.ends_with(".docx"),
        "{name}"
    );
    assert_eq!(name.len(), "Document 2026-01-01.docx".len());
}

#[tokio::test]
async fn nothing_is_held_while_the_window_is_open_and_a_lock_there_stops_the_save() {
    let env = Env::new().await;
    let id = env.document("Text.").await;
    let path = env.folder().join("x.docx");
    let registry = env.registry.clone();
    let chosen = path.clone();
    let out = run_export(
        &env.registry,
        &env.pool,
        PERSONA,
        &id,
        None,
        |_| async move {
            assert_eq!(crate::auth::writer_gate::live_leases(USER), 0);
            registry.clear().await;
            Some(chosen)
        },
    )
    .await;
    assert_eq!(out, Err(DocumentExportError::SessionEnded));
    assert!(!path.exists());
    registry_restore(&env).await;
    assert!(env.records().await.is_empty());
}

async fn registry_restore(env: &Env) {
    env.registry.replace(unlocked(env.dek)).await;
}

#[tokio::test]
async fn any_status_exports_and_only_a_finalized_one_changes() {
    let env = Env::new().await;
    let id = env.document("Text.").await;
    let dir = env.folder();
    env.export_to(&id, None, Some(dir.join("a.docx")))
        .await
        .unwrap();
    assert_eq!(env.stamped(&id).await, ("draft".to_owned(), true));

    let mut conn = output_store::open_outputs_db(USER, PERSONA, &env.key())
        .await
        .unwrap();
    sqlx::query("UPDATE outputs SET status = 'finalized' WHERE id = ?")
        .bind(&id)
        .execute(&mut conn)
        .await
        .unwrap();
    for name in ["b.docx", "c.docx"] {
        assert_eq!(
            env.export_to(&id, None, Some(dir.join(name))).await,
            Ok(SAVED)
        );
        assert_eq!(
            env.stamped(&id).await,
            ("potentially-stale".to_owned(), true)
        );
    }
    assert_eq!(env.records().await.len(), 3);
}

#[tokio::test]
async fn an_imported_or_empty_or_unknown_document_is_not_exported() {
    let env = Env::new().await;
    let id = env.document("Text.").await;
    let empty = env.document("").await;
    let mut conn = output_store::open_outputs_db(USER, PERSONA, &env.key())
        .await
        .unwrap();
    sqlx::query("UPDATE outputs SET source = 'external_ingested' WHERE id = ?")
        .bind(&id)
        .execute(&mut conn)
        .await
        .unwrap();
    for (document, error) in [
        (id.as_str(), DocumentExportError::Imported),
        (empty.as_str(), DocumentExportError::NoText),
        ("nothing", DocumentExportError::NotFound),
    ] {
        assert_eq!(env.export_to(document, None, None).await, Err(error));
    }
    let other = run_export(
        &env.registry,
        &env.pool,
        "1b9c3f0e-8f3a-4c1d-9a2b-3c4d5e6f7a8b",
        &empty,
        None,
        |_| async { None },
    )
    .await;
    assert_eq!(other, Err(DocumentExportError::NotFound));
}
