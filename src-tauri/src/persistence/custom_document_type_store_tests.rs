// src-tauri/src/persistence/custom_document_type_store_tests.rs
//
// items.id=905 series B: custom document types on the REAL encrypted personal.db
// (full migration chain, the SQLCipher key, a file on disk).

use super::*;
use crate::conductor::model_block::document_type::{registry, Latitude};

const USER: &str = "cdt-905-user";
const PERSONA: &str = "cdt-905-persona";
const OTHER_PERSONA: &str = "cdt-905-other";
const KEY: &str = "9059059059059059059059059059059059059059059059059059059059059052";
const OTHER_KEY: &str = "7777777777777777777777777777777777777777777777777777777777777778";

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

/// A cover letter without the employer and without the sender's address.
fn plain_cover_letter<'a>(name: &'a str) -> NewCustomType<'a> {
    let reg = registry().unwrap();
    let base = reg.document_type("cover_letter").unwrap();
    let mut settings = base.settings.clone();
    settings.latitude = Latitude::Framed;
    NewCustomType {
        base_id: "cover_letter",
        name,
        settings,
        context_fields: vec!["job_title".to_owned()],
        sender: vec![SenderField::Name, SenderField::Date],
    }
}

#[tokio::test]
async fn a_custom_type_round_trips_and_leaves_out_what_was_asked() {
    let _root = DataRoot::new().await;
    let reg = registry().unwrap();
    let t = create_custom_type(
        USER,
        PERSONA,
        KEY,
        reg,
        &plain_cover_letter("Short cover letter"),
    )
    .await
    .unwrap();
    assert!(t.id.starts_with("c_") && t.id.len() == 14, "{}", t.id);
    assert_eq!(t.based_on.as_deref(), Some("cover_letter"));
    assert_eq!(t.context_fields, vec!["job_title".to_owned()]);
    assert_eq!(t.sender, vec![SenderField::Name, SenderField::Date]);
    assert_eq!(t.settings.latitude, Latitude::Framed);
    let listed = list_custom_types(USER, PERSONA, KEY, reg).await.unwrap();
    assert_eq!(listed, vec![t.clone()]);
    assert_eq!(
        get_custom_type(USER, PERSONA, KEY, reg, &t.id)
            .await
            .unwrap(),
        t
    );

    let renamed = rename_custom_type(USER, PERSONA, KEY, reg, &t.id, "  Brief cover letter ")
        .await
        .unwrap();
    assert_eq!(renamed.name, "Brief cover letter");
    assert_eq!(
        get_custom_type(USER, PERSONA, KEY, reg, &t.id)
            .await
            .unwrap()
            .name,
        "Brief cover letter"
    );
    delete_custom_type(USER, PERSONA, KEY, &t.id).await.unwrap();
    assert!(list_custom_types(USER, PERSONA, KEY, reg)
        .await
        .unwrap()
        .is_empty());
    assert!(matches!(
        delete_custom_type(USER, PERSONA, KEY, &t.id).await,
        Err(CustomTypeError::NotFound)
    ));
}

#[tokio::test]
async fn a_request_that_adds_a_field_is_refused_and_writes_nothing() {
    let _root = DataRoot::new().await;
    let reg = registry().unwrap();
    let mut req = plain_cover_letter("Wider");
    req.context_fields.push("home_address".to_owned());
    assert!(matches!(
        create_custom_type(USER, PERSONA, KEY, reg, &req).await,
        Err(CustomTypeError::WidensBase(_))
    ));
    let mut req = plain_cover_letter("Wider");
    req.base_id = "personal_note";
    req.context_fields.clear();
    req.sender = vec![SenderField::Name, SenderField::Phone];
    assert!(matches!(
        create_custom_type(USER, PERSONA, KEY, reg, &req).await,
        Err(CustomTypeError::WidensBase(_))
    ));
    assert!(list_custom_types(USER, PERSONA, KEY, reg)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn names_bases_and_shipped_ids_are_checked() {
    let _root = DataRoot::new().await;
    let reg = registry().unwrap();
    // A base that is not shipped, or is itself custom, is NotFound.
    let mut req = plain_cover_letter("x");
    req.base_id = "c_000000000000";
    assert!(matches!(
        create_custom_type(USER, PERSONA, KEY, reg, &req).await,
        Err(CustomTypeError::NotFound)
    ));
    // Blank, too long or control characters in a name are refused.
    let long = "n".repeat(MAX_NAME_CHARS + 1);
    for bad in ["   ", long.as_str(), "two\nlines"] {
        assert!(
            matches!(
                create_custom_type(USER, PERSONA, KEY, reg, &plain_cover_letter(bad)).await,
                Err(CustomTypeError::Invalid(_))
            ),
            "{bad:?}"
        );
    }
    // An off-scale setting is refused.
    let mut req = plain_cover_letter("Off scale");
    req.settings.tone = "furious".to_owned();
    assert!(matches!(
        create_custom_type(USER, PERSONA, KEY, reg, &req).await,
        Err(CustomTypeError::Invalid(_))
    ));
    // The same name twice is NameTaken, for a create and for a rename.
    let a = create_custom_type(USER, PERSONA, KEY, reg, &plain_cover_letter("Same"))
        .await
        .unwrap();
    assert!(matches!(
        create_custom_type(USER, PERSONA, KEY, reg, &plain_cover_letter("Same")).await,
        Err(CustomTypeError::NameTaken)
    ));
    let b = create_custom_type(USER, PERSONA, KEY, reg, &plain_cover_letter("Other"))
        .await
        .unwrap();
    assert!(matches!(
        rename_custom_type(USER, PERSONA, KEY, reg, &b.id, "Same").await,
        Err(CustomTypeError::NameTaken)
    ));
    assert_ne!(a.id, b.id);
    // A shipped type cannot be renamed or deleted here.
    assert!(matches!(
        rename_custom_type(USER, PERSONA, KEY, reg, "cover_letter", "Mine").await,
        Err(CustomTypeError::NotFound)
    ));
    assert!(matches!(
        delete_custom_type(USER, PERSONA, KEY, "cover_letter").await,
        Err(CustomTypeError::NotFound)
    ));
}

/// A stored row that does not read, or whose id or base disagrees with its
/// column, fails closed. (A row that names a field its base does not receive is
/// read without it: a_custom_type_never_receives_more_than_its_base_does_now.)
#[tokio::test]
async fn a_stored_row_that_does_not_read_fails_closed() {
    let _root = DataRoot::new().await;
    let reg = registry().unwrap();
    let t = create_custom_type(USER, PERSONA, KEY, reg, &plain_cover_letter("Tampered"))
        .await
        .unwrap();
    let mut moved = t.clone();
    moved.based_on = Some("personal_note".to_owned());
    let mut conn = open_personal_db(USER, PERSONA, KEY).await.unwrap();
    sqlx::query("UPDATE custom_document_types SET definition_json = ? WHERE id = ?")
        .bind(serde_json::to_string(&moved).unwrap())
        .bind(&t.id)
        .execute(&mut conn)
        .await
        .unwrap();
    assert!(matches!(
        list_custom_types(USER, PERSONA, KEY, reg).await,
        Err(CustomTypeError::Unreadable(_))
    ));
    assert!(matches!(
        get_custom_type(USER, PERSONA, KEY, reg, &t.id).await,
        Err(CustomTypeError::Unreadable(_))
    ));
    sqlx::query("UPDATE custom_document_types SET definition_json = '{not json' WHERE id = ?")
        .bind(&t.id)
        .execute(&mut conn)
        .await
        .unwrap();
    assert!(matches!(
        get_custom_type(USER, PERSONA, KEY, reg, &t.id).await,
        Err(CustomTypeError::Unreadable(_))
    ));
}

#[tokio::test]
async fn custom_types_stay_in_their_persona_and_need_its_key() {
    let _root = DataRoot::new().await;
    let reg = registry().unwrap();
    let t = create_custom_type(USER, PERSONA, KEY, reg, &plain_cover_letter("Mine"))
        .await
        .unwrap();
    assert!(list_custom_types(USER, OTHER_PERSONA, KEY, reg)
        .await
        .unwrap()
        .is_empty());
    assert!(matches!(
        get_custom_type(USER, OTHER_PERSONA, KEY, reg, &t.id).await,
        Err(CustomTypeError::NotFound)
    ));
    assert!(list_custom_types(USER, PERSONA, OTHER_KEY, reg)
        .await
        .is_err());
}

/// No shipped id can look like a custom one.
#[test]
fn no_shipped_id_has_the_custom_prefix() {
    for t in &registry().unwrap().types {
        assert!(!t.id.starts_with("c_"), "{}", t.id);
    }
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
            if !name.ends_with(".rs") || name.starts_with("custom_document_type_store") {
                continue;
            }
            // The migration and the tests may name it; production code may not.
            if name == "migrations.rs" || name.ends_with("_tests.rs") {
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap();
            // The table in SQL (the command names list_custom_document_types and
            // the like hold the same letters and are not a use of the table).
            let sql_use = ["FROM ", "INTO ", "UPDATE ", "TABLE ", "JOIN "]
                .iter()
                .any(|kw| text.contains(&format!("{kw}custom_document_types")));
            if sql_use {
                found.push(name);
            }
        }
    }
    assert!(found.is_empty(), "{found:?}");
}

/// The registry as a later app version might ship it: `edit` changes the shipped
/// cover letter.
fn updated_registry(edit: impl Fn(&mut DocumentType)) -> Registry {
    let mut reg = registry().unwrap().clone();
    let base = reg
        .types
        .iter_mut()
        .find(|t| t.id == "cover_letter")
        .unwrap();
    edit(base);
    reg
}

/// Task 200 F1: an app update that rewords a shipped type, or changes its model
/// settings, does not make the custom types made from it unreadable. They read
/// the base's fixed parts as the base now has them, and keep the user's own.
#[tokio::test]
async fn a_custom_type_follows_its_base_through_an_app_update() {
    let _root = DataRoot::new().await;
    let reg = registry().unwrap();
    let t = create_custom_type(USER, PERSONA, KEY, reg, &plain_cover_letter("Short"))
        .await
        .unwrap();
    let later = updated_registry(|b| {
        b.format_note = "One page, three short paragraphs.".to_owned();
        b.params.draft.temperature = 0.3;
    });
    let listed = list_custom_types(USER, PERSONA, KEY, &later).await.unwrap();
    assert_eq!(listed.len(), 1);
    let read = &listed[0];
    assert_eq!(read.format_note, "One page, three short paragraphs.");
    assert_eq!(read.params.draft.temperature, 0.3);
    assert_eq!(read.name, "Short");
    assert_eq!(read.settings, t.settings);
    assert_eq!(read.context_fields, t.context_fields);
    assert_eq!(read.sender, t.sender);
    assert_eq!(
        get_custom_type(USER, PERSONA, KEY, &later, &t.id)
            .await
            .unwrap(),
        *read
    );
}

/// Task 200 F1: a field the base no longer receives is left out of the custom
/// type too (a custom type never receives more than its base does now), and a
/// field the base gains is not added to it.
#[tokio::test]
async fn a_custom_type_never_receives_more_than_its_base_does_now() {
    let _root = DataRoot::new().await;
    let reg = registry().unwrap();
    let t = create_custom_type(USER, PERSONA, KEY, reg, &plain_cover_letter("Narrow"))
        .await
        .unwrap();
    assert_eq!(t.context_fields, vec!["job_title".to_owned()]);
    let later = updated_registry(|b| {
        b.context_fields.retain(|f| f != "job_title");
        b.context_fields.push("new_field".to_owned());
        b.sender.retain(|f| *f != SenderField::Date);
    });
    let read = get_custom_type(USER, PERSONA, KEY, &later, &t.id)
        .await
        .unwrap();
    assert!(read.context_fields.is_empty(), "{:?}", read.context_fields);
    assert_eq!(read.sender, vec![SenderField::Name]);
    // A row written by hand with a field its base never had reads without it.
    let mut wider = t.clone();
    wider.context_fields.push("salary".to_owned());
    let mut conn = open_personal_db(USER, PERSONA, KEY).await.unwrap();
    sqlx::query("UPDATE custom_document_types SET definition_json = ? WHERE id = ?")
        .bind(serde_json::to_string(&wider).unwrap())
        .bind(&t.id)
        .execute(&mut conn)
        .await
        .unwrap();
    let read = get_custom_type(USER, PERSONA, KEY, reg, &t.id)
        .await
        .unwrap();
    assert_eq!(read.context_fields, vec!["job_title".to_owned()]);
}
