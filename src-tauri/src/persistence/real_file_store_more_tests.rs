// src-tauri/src/persistence/real_file_store_more_tests.rs
//
// items.id=214, handoff 26 task 192: what real_file_store_tests.rs and its later
// commits do not yet drive on the REAL encrypted-open path (open_personal_db or
// open_outputs_db under a temporary QR_DATA_ROOT, the full migration chain, the
// SQLCipher key, a file on disk). Each test calls the store's public entry points
// only, one connection per call, so a read proves the write reached the file.
//
// Already covered there (not repeated): entity create/get/update/list/retire;
// source register/get/list/set_status/import/mark_imported/list_record_ids/
// apply_source_update; dedup scan/list/resolve and merges; the disclosure logger's
// write and write_web_search; another key; a corrupt file. output_store's own suite
// drives open_outputs_db on real files (about 40 tests); missing there: another key
// and the text in clear, added below.
//
// Added here: entity_store::search_entities and check_entity_cascade;
// source_registry_store::mark_record_user_modified, refresh_verdict and
// mark_records_deleted_in_source (the real CHECK on entities.status takes
// 'deleted_in_source'); disclosure_log_store::write_file_export; output_store
// under another key and on disk.

use std::path::PathBuf;

use crate::persistence::disclosure_log_store::write_file_export;
use crate::persistence::entity_store::{
    check_entity_cascade, create_entity, get_entity, search_entities, EntityFilter, OwnerFilter,
    ParentFilter,
};
use crate::persistence::output_store;
use crate::persistence::personal_store::open_personal_db;
use crate::persistence::source_registry_store::{
    import_record, mark_record_user_modified, mark_records_deleted_in_source, refresh_verdict,
    register_source, RefreshVerdict,
};

const USER: &str = "store-192-user";
const PERSONA: &str = "store-192-persona";
const KEY: &str = "1920192019201920192019201920192019201920192019201920192019201921";
const OTHER_KEY: &str = "6666666666666666666666666666666666666666666666666666666666666666";

/// task 199: another key is refused BY THE KEY, as SQLCipher says it ("file is
/// not a database"), not by any other error on the way (as
/// session_case_tests.rs checks it).
fn refused_by_the_key<T, E: std::fmt::Display>(result: Result<T, E>) {
    match result {
        Ok(_) => panic!("another key must not open the file"),
        Err(e) => assert!(
            e.to_string().contains("not a database"),
            "refused for another reason: {e}"
        ),
    }
}

/// Points QR_DATA_ROOT at a fresh directory for one test and restores it.
struct DataRoot {
    _lock: tokio::sync::MutexGuard<'static, ()>,
    saved: Option<String>,
    dir: tempfile::TempDir,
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
            dir,
        }
    }

    /// Whether `needle` appears in clear in any file under the data root.
    fn in_clear(&self, needle: &str) -> bool {
        fn walk(dir: &std::path::Path, needle: &[u8]) -> bool {
            std::fs::read_dir(dir).unwrap().any(|e| {
                let path: PathBuf = e.unwrap().path();
                if path.is_dir() {
                    walk(&path, needle)
                } else {
                    std::fs::read(&path)
                        .map(|b| b.windows(needle.len()).any(|w| w == needle))
                        .unwrap_or(false)
                }
            })
        }
        walk(self.dir.path(), needle.as_bytes())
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

fn recipes() -> EntityFilter {
    EntityFilter {
        entity_type: Some("recipe".to_owned()),
        status: Some("active".to_owned()),
        owner: OwnerFilter::Unowned,
        parent: ParentFilter::Any,
    }
}

#[tokio::test]
async fn search_finds_by_name_and_alias_in_the_encrypted_file() {
    let _root = DataRoot::new().await;
    let loaf = create_entity(
        USER,
        PERSONA,
        KEY,
        "recipe",
        "Rye Loaf",
        &["dark bread".to_owned()],
        None,
        None,
    )
    .await
    .unwrap();
    create_entity(USER, PERSONA, KEY, "recipe", "Plain Bun", &[], None, None)
        .await
        .unwrap();

    let by_name = search_entities(USER, PERSONA, KEY, "rye", &recipes())
        .await
        .unwrap();
    assert_eq!(by_name.len(), 1);
    assert_eq!(by_name[0].id, loaf);
    let by_alias = search_entities(USER, PERSONA, KEY, "DARK", &recipes())
        .await
        .unwrap();
    assert_eq!(by_alias.len(), 1, "aliases are searched, case folded");
    // A LIKE wildcard in the query is matched as itself.
    assert!(search_entities(USER, PERSONA, KEY, "%", &recipes())
        .await
        .unwrap()
        .is_empty());
    refused_by_the_key(search_entities(USER, PERSONA, OTHER_KEY, "rye", &recipes()).await);
}

#[tokio::test]
async fn the_cascade_counts_children_from_the_encrypted_file() {
    let _root = DataRoot::new().await;
    let parent = create_entity(USER, PERSONA, KEY, "recipe", "Stock", &[], None, None)
        .await
        .unwrap();
    for name in ["Soup", "Stew"] {
        create_entity(USER, PERSONA, KEY, "recipe", name, &[], Some(&parent), None)
            .await
            .unwrap();
    }
    let cascade = check_entity_cascade(USER, PERSONA, KEY, &parent)
        .await
        .unwrap()
        .expect("the entity exists");
    assert_eq!(cascade.entity_id, parent);
    assert_eq!(cascade.child_entity_count, 2);
    assert_eq!(cascade.active_fact_count, 0);
    assert_eq!(cascade.superseded_fact_count, 0);
    assert!(check_entity_cascade(USER, PERSONA, KEY, "no-such-entity")
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn an_edit_and_a_tombstone_reach_the_file_and_the_real_checks_take_them() {
    let _root = DataRoot::new().await;
    let source = register_source(USER, PERSONA, KEY, "cooking", "paprika_import", None, None)
        .await
        .unwrap();
    let other = register_source(USER, PERSONA, KEY, "cooking", "paprika_import", None, None)
        .await
        .unwrap();
    let mut records = Vec::new();
    for name in ["Kept Pie", "Edited Pie", "Gone Pie"] {
        records.push(
            import_record(USER, PERSONA, KEY, &source, "recipe", name, &[], None, None)
                .await
                .unwrap(),
        );
    }
    let mine = create_entity(USER, PERSONA, KEY, "recipe", "My Pie", &[], None, None)
        .await
        .unwrap();

    assert_eq!(
        refresh_verdict(USER, PERSONA, KEY, &records[1])
            .await
            .unwrap(),
        Some(RefreshVerdict::AutoAccept)
    );
    mark_record_user_modified(USER, PERSONA, KEY, &records[1])
        .await
        .unwrap();
    mark_record_user_modified(USER, PERSONA, KEY, &mine)
        .await
        .unwrap();
    assert_eq!(
        refresh_verdict(USER, PERSONA, KEY, &records[1])
            .await
            .unwrap(),
        Some(RefreshVerdict::Conflict),
        "the edit reached the file"
    );
    // task 199: an edit marks only its own record. A record nobody edited is
    // still pristine in the file, so a refresh still takes the source's change.
    assert_eq!(
        refresh_verdict(USER, PERSONA, KEY, &records[0])
            .await
            .unwrap(),
        Some(RefreshVerdict::AutoAccept),
        "an edit marks only the record edited"
    );
    assert_eq!(
        refresh_verdict(USER, PERSONA, KEY, &mine).await.unwrap(),
        Some(RefreshVerdict::Ignore),
        "a record the user made stays theirs"
    );
    assert_eq!(
        get_entity(USER, PERSONA, KEY, &records[1])
            .await
            .unwrap()
            .unwrap()
            .modification_state,
        "user_modified"
    );

    // Another source cannot tombstone these records.
    assert_eq!(
        mark_records_deleted_in_source(USER, PERSONA, KEY, &other, &[records[2].clone()])
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        mark_records_deleted_in_source(USER, PERSONA, KEY, &source, &[records[2].clone()])
            .await
            .unwrap(),
        1,
        "the real CHECK on entities.status takes 'deleted_in_source'"
    );
    let gone = get_entity(USER, PERSONA, KEY, &records[2])
        .await
        .unwrap()
        .unwrap();
    assert_eq!(gone.status, "deleted_in_source");
    assert_eq!(
        get_entity(USER, PERSONA, KEY, &records[0])
            .await
            .unwrap()
            .unwrap()
            .status,
        "active"
    );
}

#[tokio::test]
async fn a_saved_file_reaches_the_encrypted_log_with_its_name() {
    use sqlx::Row;
    let root = DataRoot::new().await;
    let name = "Letter to the landlord 192.docx";
    write_file_export(USER, PERSONA, KEY, name)
        .await
        .expect("write on a real file");
    let mut conn = open_personal_db(USER, PERSONA, KEY).await.unwrap();
    let rows = sqlx::query(
        "SELECT exported_file_name, extra_metadata FROM disclosure_log
         WHERE exported_file_name IS NOT NULL",
    )
    .fetch_all(&mut conn)
    .await
    .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].get::<String, _>("exported_file_name"), name);
    assert!(rows[0]
        .get::<String, _>("extra_metadata")
        .contains("word_export"));
    drop(conn);
    assert!(!root.in_clear("Letter to the landlord 192"));
    refused_by_the_key(write_file_export(USER, PERSONA, OTHER_KEY, "x.docx").await);
}

#[tokio::test]
async fn another_key_cannot_open_outputs_and_an_output_is_not_on_disk_in_clear() {
    let root = DataRoot::new().await;
    output_store::test_seed_focus_run(USER, PERSONA, KEY, "run-192", "writing-assistant")
        .await
        .unwrap();
    let marker = "Otter Clause 192";
    let id = output_store::save_output(
        USER,
        PERSONA,
        KEY,
        "run-192",
        "draft",
        &format!("The {marker} stays private."),
        "personal",
        None,
        None,
    )
    .await
    .unwrap();
    assert!(output_store::get_output(USER, PERSONA, KEY, &id)
        .await
        .unwrap()
        .is_some());
    // another key cannot open outputs.db
    refused_by_the_key(output_store::open_outputs_db(USER, PERSONA, OTHER_KEY).await);
    assert!(
        !root.in_clear(marker),
        "the text is not in any file in clear"
    );
    assert!(
        output_store::get_output(USER, PERSONA, KEY, &id)
            .await
            .unwrap()
            .is_some(),
        "the right key still reads it after the refused open"
    );
}
