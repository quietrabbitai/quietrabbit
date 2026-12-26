// src-tauri/src/persistence/real_file_store_tests.rs
//
// items.id=214: real encrypted-file tests for the stores whose own suites run on
// an in-memory database only: entity_store, source_registry_store, dedup_store and
// disclosure_log_store. Their in-memory suites build a PARTIAL schema by hand
// (dedup_store's applies personal_001, 002, 003 and 011 only), so they never see
// the real migration chain, the SQLCipher key or a file on disk. Every test here
// goes through the store's own public entry points, which open the Persona's
// personal.db with open_personal_db under a temporary QR_DATA_ROOT, one
// connection per call, so each read proves the write reached the encrypted file.
//
// output_store is not here: its suite already drives open_outputs_db on real files
// (open_outputs_db_self_heals_a_never_created_file and about 40 more).

use std::path::PathBuf;

use sqlx::Connection;

use crate::conductor::privacy::logger::{DisclosureLogEntry, DisclosureLogger};
use crate::persistence::dedup_store::{
    list_pending_candidates, resolve_candidate, scan_for_duplicates, CombineRule,
    FocusDedupDeclaration, MatchStrategy, Resolution, UserGeneratedField, AS_IS_COLUMNS,
    FRESH_COLUMNS, JOINED_COLUMNS,
};
use crate::persistence::disclosure_log_store::{write_web_search, SqliteDisclosureLogger};
use crate::persistence::entity_store::{
    create_entity, get_entity, list_entities, retire_entity, update_entity, EntityFilter,
    EntityUpdate, OwnerFilter, ParentFilter,
};
use crate::persistence::personal_store::{
    create_entity_fact_with_policy_conn, open_personal_db, save_personal_field,
};
use crate::persistence::source_registry_store::{
    apply_source_update, get_source, import_record, list_record_ids_for_source, list_sources,
    mark_source_imported, register_source, set_source_status, RefreshVerdict,
};

const USER: &str = "store-214-user";
const PERSONA: &str = "store-214-persona";
const KEY: &str = "2140214021402140214021402140214021402140214021402140214021402141";
const OTHER_KEY: &str = "5555555555555555555555555555555555555555555555555555555555555555";

/// Points QR_DATA_ROOT at a fresh directory for one test and restores it.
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
        match self.saved.take() {
            Some(v) => std::env::set_var("QR_DATA_ROOT", v),
            None => std::env::remove_var("QR_DATA_ROOT"),
        }
    }
}

fn persona_dir() -> PathBuf {
    crate::persistence::path_segment::persona_dir(USER, PERSONA).unwrap()
}

fn personal_db_path() -> PathBuf {
    persona_dir().join("personal.db")
}

/// Whether `needle` appears in any file under the Persona's folder (the -wal and
/// -shm files included).
fn on_disk_in_clear(needle: &str) -> bool {
    fn walk(dir: &std::path::Path, needle: &[u8]) -> bool {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return false;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if walk(&path, needle) {
                    return true;
                }
            } else if let Ok(bytes) = std::fs::read(&path) {
                if bytes.windows(needle.len()).any(|w| w == needle) {
                    return true;
                }
            }
        }
        false
    }
    walk(&persona_dir(), needle.as_bytes())
}

/// Active recipes no Focus owns. Named in full, not EntityFilter::active_of_type
/// (owner Any): entity_store's scan refuses an Any-owner filter outside that file
/// (items.id=891), and these test entities are created unowned.
fn active_unowned_recipes() -> EntityFilter {
    EntityFilter {
        entity_type: Some("recipe".to_owned()),
        status: Some("active".to_owned()),
        parent: ParentFilter::Any,
        owner: OwnerFilter::Unowned,
    }
}

fn url_decl() -> FocusDedupDeclaration {
    FocusDedupDeclaration {
        focus_slug: "cooking".to_owned(),
        content_fields: vec!["steps".to_owned()],
        key_difference_fields: Vec::new(),
        user_generated_fields: Vec::new(),
        strategies: vec![MatchStrategy::SourceUrl],
        overlap_threshold: 0.6,
        duplicate_question: None,
    }
}

#[tokio::test]
async fn an_entity_round_trips_through_the_encrypted_personal_db() {
    let _root = DataRoot::new().await;
    let id = create_entity(
        USER,
        PERSONA,
        KEY,
        "recipe",
        "Seed Loaf",
        &["seedy".to_owned()],
        None,
        None,
    )
    .await
    .expect("create on a real file");
    assert!(personal_db_path().exists(), "the store created the file");

    let got = get_entity(USER, PERSONA, KEY, &id)
        .await
        .unwrap()
        .expect("read back from the file");
    assert_eq!(got.display_name, "Seed Loaf");
    assert_eq!(got.aliases, vec!["seedy".to_owned()]);
    assert_eq!(got.status, "active");
    // personal_002 and 007 (the real chain) set this default; the in-memory
    // suites only see it when they apply those files themselves.
    assert_eq!(got.modification_state, "user_created");

    let update = EntityUpdate {
        display_name: Some("Seeded Loaf".to_owned()),
        ..Default::default()
    };
    update_entity(USER, PERSONA, KEY, &id, &update)
        .await
        .unwrap();
    let listed = list_entities(USER, PERSONA, KEY, &active_unowned_recipes())
        .await
        .unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].display_name, "Seeded Loaf");

    retire_entity(USER, PERSONA, KEY, &id, "archived")
        .await
        .unwrap();
    assert!(list_entities(USER, PERSONA, KEY, &active_unowned_recipes())
        .await
        .unwrap()
        .is_empty());
    let retired = get_entity(USER, PERSONA, KEY, &id).await.unwrap().unwrap();
    assert_eq!(retired.status, "archived");
    // A status the real CHECK refuses is refused before it reaches the file.
    assert!(retire_entity(USER, PERSONA, KEY, &id, "gone")
        .await
        .is_err());
}

#[tokio::test]
async fn a_source_and_its_imported_record_round_trip_through_the_encrypted_file() {
    let _root = DataRoot::new().await;
    let source = register_source(USER, PERSONA, KEY, "cooking", "paprika_import", None, None)
        .await
        .expect("register on a real file");
    let got = get_source(USER, PERSONA, KEY, &source)
        .await
        .unwrap()
        .expect("read back");
    assert_eq!(got.focus_slug, "cooking");
    assert_eq!(got.status, "active");

    // Every status the Rust side accepts is one the real table's CHECK accepts.
    for status in ["pending_refresh", "archived", "active"] {
        set_source_status(USER, PERSONA, KEY, &source, status)
            .await
            .unwrap_or_else(|e| panic!("status {status}: {e}"));
        let listed = list_sources(USER, PERSONA, KEY, "cooking", Some(status))
            .await
            .unwrap();
        assert_eq!(listed.len(), 1, "status {status}");
    }

    let record = import_record(
        USER,
        PERSONA,
        KEY,
        &source,
        "recipe",
        "Imported Bun",
        &[],
        Some("https://example.invalid/bun"),
        None,
    )
    .await
    .expect("import on a real file");
    let entity = get_entity(USER, PERSONA, KEY, &record)
        .await
        .unwrap()
        .expect("the imported record is an entity");
    assert_eq!(entity.source_registry_id.as_deref(), Some(source.as_str()));
    assert_eq!(entity.modification_state, "pristine");
    assert_eq!(
        entity.source_url.as_deref(),
        Some("https://example.invalid/bun")
    );
}

#[tokio::test]
async fn a_duplicate_pair_is_found_listed_and_resolved_in_the_encrypted_file() {
    let _root = DataRoot::new().await;
    let decl = url_decl();
    let source = register_source(USER, PERSONA, KEY, "cooking", "paprika_import", None, None)
        .await
        .unwrap();
    let url = Some("https://example.invalid/same");
    let a = import_record(
        USER,
        PERSONA,
        KEY,
        &source,
        "recipe",
        "Rye A",
        &[],
        url,
        None,
    )
    .await
    .unwrap();
    let b = import_record(
        USER,
        PERSONA,
        KEY,
        &source,
        "recipe",
        "Rye B",
        &[],
        url,
        None,
    )
    .await
    .unwrap();

    let ids = vec![a.clone(), b.clone()];
    let created = scan_for_duplicates(USER, PERSONA, KEY, &decl, &ids)
        .await
        .expect("scan on a real file");
    assert_eq!(created.len(), 1, "one pair by source URL");
    let pending = list_pending_candidates(USER, PERSONA, KEY, "cooking")
        .await
        .unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].match_basis, "url_match");

    resolve_candidate(
        USER,
        PERSONA,
        KEY,
        &decl,
        &pending[0].id,
        Resolution::ConfirmedDistinct,
    )
    .await
    .expect("resolve on a real file");
    assert!(list_pending_candidates(USER, PERSONA, KEY, "cooking")
        .await
        .unwrap()
        .is_empty());
    // A confirmed-distinct pair is never surfaced again.
    let again = scan_for_duplicates(USER, PERSONA, KEY, &decl, &ids)
        .await
        .unwrap();
    assert!(again.is_empty(), "{again:?}");
    // Both records survive untouched.
    for id in [&a, &b] {
        let e = get_entity(USER, PERSONA, KEY, id).await.unwrap().unwrap();
        assert_eq!(e.status, "active");
    }
}

#[tokio::test]
async fn a_disclosure_log_entry_reaches_the_encrypted_file() {
    use sqlx::Row;
    let _root = DataRoot::new().await;
    let logger = SqliteDisclosureLogger::new(USER, PERSONA, KEY);
    let entry = DisclosureLogEntry {
        action_id: "step-214".to_owned(),
        focus_run_id: "run-214".to_owned(),
        execution_tier: 2,
        abstraction_tier: Some(1),
        provider: Some("anthropic".to_owned()),
        fields_shared: vec!["field_a".to_owned()],
        fields_abstracted: indexmap::IndexMap::new(),
        fields_withheld: vec!["field_b".to_owned()],
        override_declined: true,
        event_type: "store_214_event".to_owned(),
        category: None,
        fact_key: None,
    };
    let id = logger.write(entry).await.expect("write to a real file");

    let mut conn = open_personal_db(USER, PERSONA, KEY).await.unwrap();
    let row = sqlx::query(
        "SELECT action_id, focus_run_id, fields_shared, extra_metadata, declined_at
         FROM disclosure_log WHERE id = ?",
    )
    .bind(&id)
    .fetch_one(&mut conn)
    .await
    .expect("the row is in the file");
    assert_eq!(row.get::<String, _>("action_id"), "step-214");
    assert_eq!(row.get::<String, _>("focus_run_id"), "run-214");
    let shared: Vec<String> = serde_json::from_str(&row.get::<String, _>("fields_shared")).unwrap();
    assert_eq!(shared, vec!["field_a".to_owned()]);
    assert!(row
        .get::<String, _>("extra_metadata")
        .contains("store_214_event"));
    assert!(
        row.get::<Option<String>, _>("declined_at").is_some(),
        "a declined override is stamped"
    );
    conn.close().await.unwrap();

    // The audit log cannot be written under another key.
    let wrong = SqliteDisclosureLogger::new(USER, PERSONA, OTHER_KEY);
    let refused = wrong
        .write(DisclosureLogEntry {
            action_id: "step-x".to_owned(),
            focus_run_id: "run-x".to_owned(),
            execution_tier: 1,
            abstraction_tier: None,
            provider: None,
            fields_shared: Vec::new(),
            fields_abstracted: indexmap::IndexMap::new(),
            fields_withheld: Vec::new(),
            override_declined: false,
            event_type: "x".to_owned(),
            category: None,
            fact_key: None,
        })
        .await;
    assert!(refused.is_err(), "another key cannot write the log");
}

#[tokio::test]
async fn another_key_cannot_read_and_the_names_are_not_on_disk_in_clear() {
    let _root = DataRoot::new().await;
    let marker = "Zebrafish Marker 214";
    let id = create_entity(USER, PERSONA, KEY, "recipe", marker, &[], None, None)
        .await
        .unwrap();
    let source = register_source(USER, PERSONA, KEY, "cooking", "paprika_import", None, None)
        .await
        .unwrap();
    assert!(get_entity(USER, PERSONA, KEY, &id).await.unwrap().is_some());

    assert!(
        get_entity(USER, PERSONA, OTHER_KEY, &id).await.is_err(),
        "another key cannot open the file"
    );
    assert!(get_source(USER, PERSONA, OTHER_KEY, &source).await.is_err());
    assert!(
        !on_disk_in_clear(marker),
        "the entity's name is not in any file of the Persona folder in clear"
    );
    assert!(!on_disk_in_clear("paprika_import"));
    // The right key still reads it after the refused opens.
    assert_eq!(
        get_entity(USER, PERSONA, KEY, &id)
            .await
            .unwrap()
            .unwrap()
            .display_name,
        marker
    );
}

#[tokio::test]
async fn a_corrupt_personal_db_is_an_error_and_is_left_untouched() {
    let _root = DataRoot::new().await;
    std::fs::create_dir_all(persona_dir()).unwrap();
    let garbage: Vec<u8> = (0..8192u32).map(|i| (i * 31 % 251) as u8).collect();
    std::fs::write(personal_db_path(), &garbage).unwrap();

    assert!(get_entity(USER, PERSONA, KEY, "any").await.is_err());
    assert!(
        create_entity(USER, PERSONA, KEY, "recipe", "x", &[], None, None)
            .await
            .is_err(),
        "nothing is written into a file that does not open"
    );
    assert_eq!(
        std::fs::read(personal_db_path()).unwrap(),
        garbage,
        "the damaged file is left as it was"
    );
}

// -- failure part way ---------------------------------------------------------
// Each of these writes is two statements or more. A trigger in the real file makes
// a later one fail, so the earlier ones must not stay. The same call then succeeds
// once the trigger is gone, so the failure was the trigger's and not the setup's.

/// Run one statement in the Persona's personal.db and close the connection.
async fn exec(sql: &str) {
    let mut conn = open_personal_db(USER, PERSONA, KEY).await.unwrap();
    sqlx::query(sql).execute(&mut conn).await.unwrap();
    conn.close().await.unwrap();
}

/// The first column of every row of a query on the Persona's personal.db.
async fn column(sql: &str) -> Vec<String> {
    let mut conn = open_personal_db(USER, PERSONA, KEY).await.unwrap();
    let values = sqlx::query_scalar(sql).fetch_all(&mut conn).await.unwrap();
    conn.close().await.unwrap();
    values
}

// write_web_search inserts the row and then sets search_query on it. Its
// transaction is in the public function only.
#[tokio::test]
async fn a_web_search_row_never_exists_without_its_text() {
    let _root = DataRoot::new().await;
    exec(
        "CREATE TRIGGER t214 BEFORE UPDATE OF search_query ON disclosure_log
         BEGIN SELECT RAISE(ABORT, 't214'); END",
    )
    .await;
    let search = || {
        write_web_search(
            USER,
            PERSONA,
            KEY,
            "run-214",
            "store_214_search",
            Some("synthetic bakery hours"),
        )
    };

    let failed = search().await.unwrap_err().to_string();
    assert!(failed.contains("t214"), "{failed}");
    assert!(column("SELECT id FROM disclosure_log").await.is_empty());

    exec("DROP TRIGGER t214").await;
    search().await.unwrap();
    assert_eq!(
        column("SELECT search_query FROM disclosure_log").await,
        ["synthetic bakery hours"]
    );
    assert!(!on_disk_in_clear("synthetic bakery hours"));
}

// update_entity writes the change and then flips pristine to user_modified, inside
// a SAVEPOINT that only the public function has.
#[tokio::test]
async fn an_update_that_cannot_mark_the_record_edited_changes_nothing() {
    let _root = DataRoot::new().await;
    let source = register_source(USER, PERSONA, KEY, "cooking", "paprika_import", None, None)
        .await
        .unwrap();
    let id = import_record(
        USER,
        PERSONA,
        KEY,
        &source,
        "recipe",
        "Imported Loaf",
        &[],
        None,
        None,
    )
    .await
    .unwrap();
    exec(
        "CREATE TRIGGER t214 BEFORE UPDATE OF modification_state ON entities
         BEGIN SELECT RAISE(ABORT, 't214'); END",
    )
    .await;
    let update = EntityUpdate {
        display_name: Some("My Loaf".to_owned()),
        ..Default::default()
    };

    let failed = update_entity(USER, PERSONA, KEY, &id, &update)
        .await
        .unwrap_err()
        .to_string();
    assert!(failed.contains("t214"), "{failed}");
    let kept = get_entity(USER, PERSONA, KEY, &id).await.unwrap().unwrap();
    assert_eq!(kept.display_name, "Imported Loaf");
    assert_eq!(kept.modification_state, "pristine");

    exec("DROP TRIGGER t214").await;
    update_entity(USER, PERSONA, KEY, &id, &update)
        .await
        .unwrap();
    let edited = get_entity(USER, PERSONA, KEY, &id).await.unwrap().unwrap();
    assert_eq!(edited.display_name, "My Loaf");
    assert_eq!(edited.modification_state, "user_modified");
}

// import_record creates the entity and then stamps its source edge.
#[tokio::test]
async fn an_import_that_cannot_stamp_its_source_leaves_no_record() {
    let _root = DataRoot::new().await;
    let source = register_source(USER, PERSONA, KEY, "cooking", "paprika_import", None, None)
        .await
        .unwrap();
    exec(
        "CREATE TRIGGER t214 BEFORE UPDATE OF source_registry_id ON entities
         BEGIN SELECT RAISE(ABORT, 't214'); END",
    )
    .await;
    let import = || {
        import_record(
            USER,
            PERSONA,
            KEY,
            &source,
            "recipe",
            "Imported Loaf",
            &[],
            None,
            None,
        )
    };

    let failed = import().await.unwrap_err().to_string();
    assert!(failed.contains("t214"), "{failed}");
    assert!(column("SELECT id FROM entities").await.is_empty());

    exec("DROP TRIGGER t214").await;
    let id = import().await.unwrap();
    assert_eq!(column("SELECT id FROM entities").await, [id]);
}

// The in-memory suite cannot make a user's edit the way the app does: the flip to
// user_modified is in the public update_entity, which opens its own file.
#[tokio::test]
async fn a_refresh_after_the_users_edit_does_not_overwrite_it() {
    let _root = DataRoot::new().await;
    let source = register_source(USER, PERSONA, KEY, "cooking", "paprika_import", None, None)
        .await
        .unwrap();
    let id = import_record(
        USER,
        PERSONA,
        KEY,
        &source,
        "recipe",
        "Source Loaf",
        &[],
        None,
        None,
    )
    .await
    .unwrap();
    let rename = |name: &str| EntityUpdate {
        display_name: Some(name.to_owned()),
        ..Default::default()
    };

    let first = apply_source_update(USER, PERSONA, KEY, &id, &rename("Source Loaf 2"))
        .await
        .unwrap();
    assert_eq!(first, RefreshVerdict::AutoAccept);
    update_entity(USER, PERSONA, KEY, &id, &rename("My Loaf"))
        .await
        .unwrap();
    let second = apply_source_update(USER, PERSONA, KEY, &id, &rename("Source Loaf 3"))
        .await
        .unwrap();
    assert_eq!(second, RefreshVerdict::Conflict);
    let kept = get_entity(USER, PERSONA, KEY, &id).await.unwrap().unwrap();
    assert_eq!(kept.display_name, "My Loaf");

    mark_source_imported(USER, PERSONA, KEY, &source)
        .await
        .unwrap();
    let stamped = get_source(USER, PERSONA, KEY, &source)
        .await
        .unwrap()
        .unwrap();
    assert!(stamped.last_imported_at.is_some());
    assert_eq!(
        list_record_ids_for_source(USER, PERSONA, KEY, &source)
            .await
            .unwrap(),
        [id]
    );
}

/// Two imported records with one source URL, and the candidate that pairs them.
/// Returns (candidate, the record KeepA keeps, the record it removes).
async fn a_candidate_pair() -> (String, String, String) {
    let source = register_source(USER, PERSONA, KEY, "cooking", "paprika_import", None, None)
        .await
        .unwrap();
    let mut ids = Vec::new();
    for name in ["Rye A", "Rye B"] {
        let url = Some("https://example.invalid/same");
        ids.push(
            import_record(USER, PERSONA, KEY, &source, "recipe", name, &[], url, None)
                .await
                .unwrap(),
        );
    }
    scan_for_duplicates(USER, PERSONA, KEY, &merge_decl(), &ids)
        .await
        .unwrap();
    let pending = list_pending_candidates(USER, PERSONA, KEY, "cooking")
        .await
        .unwrap()
        .remove(0);
    (pending.id, pending.record_id_a, pending.record_id_b)
}

fn merge_decl() -> FocusDedupDeclaration {
    FocusDedupDeclaration {
        user_generated_fields: vec![UserGeneratedField {
            field_name: "notes".to_owned(),
            combine: CombineRule::ConcatenateWithAttribution,
        }],
        ..url_decl()
    }
}

/// The settings a test writes a "notes" fact with.
#[derive(Clone, Copy)]
struct Note {
    sensitivity: &'static str,
    tier2: &'static str,
    tier3: &'static str,
    /// The Persona the row says it lives in.
    lives_in: &'static str,
    /// Some: exported from that Persona (cross_persona_export = 1).
    origin: Option<&'static str>,
}

/// A native fact of this Persona, open at both tiers.
fn plain(sensitivity: &'static str) -> Note {
    Note {
        sensitivity,
        tier2: "pass",
        tier3: "pass",
        lives_in: PERSONA,
        origin: None,
    }
}

/// A medical fact exported from `origin`, not permitted at either tier.
fn exported(origin: &'static str) -> Note {
    Note {
        tier2: "not_permitted",
        tier3: "not_permitted",
        origin: Some(origin),
        ..plain("medical")
    }
}

/// Give a record a "notes" fact through the real fact writer.
async fn add_note(entity: &str, value: &str, note: &Note) {
    let mut conn = open_personal_db(USER, PERSONA, KEY).await.unwrap();
    create_entity_fact_with_policy_conn(
        &mut conn,
        Some(entity),
        "notes",
        value,
        note.sensitivity,
        note.tier2,
        note.tier3,
        "interview",
        note.lives_in,
        note.origin.is_some(),
        note.origin,
        None,
    )
    .await
    .unwrap();
    conn.close().await.unwrap();
}

/// A record's "notes" fact in use, as
/// value|sensitivity|tier2|tier3|lives in|exported|origin. One line at most.
async fn notes_of(entity: &str) -> Vec<String> {
    column(&format!(
        "SELECT field_value || '|' || sensitivity || '|' || abstraction_tier2 || '|' ||
                abstraction_tier3 || '|' || source_persona_id || '|' ||
                cross_persona_export || '|' || IFNULL(origin_persona_id, '-')
         FROM entity_facts
         WHERE entity_id = '{entity}' AND field_name = 'notes' AND valid_until IS NULL"
    ))
    .await
}

// The merge writes the carried fact, then the loser's tombstone, then the
// candidate's status. No suite ran a KeepA or KeepB on a real file.
#[tokio::test]
async fn a_merge_is_whole_or_not_at_all() {
    let _root = DataRoot::new().await;
    let (candidate, winner, loser) = a_candidate_pair().await;
    add_note(&loser, "synthetic crust note", &plain("medical")).await;
    exec(
        "CREATE TRIGGER t214 BEFORE UPDATE ON dedup_candidates
         BEGIN SELECT RAISE(ABORT, 't214'); END",
    )
    .await;
    let decl = merge_decl();
    let resolve = || resolve_candidate(USER, PERSONA, KEY, &decl, &candidate, Resolution::KeepA);
    let notes_of_winner = format!(
        "SELECT field_value || '|' || sensitivity || '|' || source_persona_id
         FROM entity_facts WHERE entity_id = '{winner}' AND field_name = 'notes'"
    );

    let failed = resolve().await.unwrap_err().to_string();
    assert!(failed.contains("t214"), "{failed}");
    assert!(column(&notes_of_winner).await.is_empty());
    let untouched = get_entity(USER, PERSONA, KEY, &loser)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(untouched.status, "active");

    exec("DROP TRIGGER t214").await;
    resolve().await.expect("still pending after the failed try");
    assert_eq!(
        column(&notes_of_winner).await,
        [format!("synthetic crust note|medical|{PERSONA}")]
    );
    let removed = get_entity(USER, PERSONA, KEY, &loser)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(removed.status, "user_deleted");
    assert!(list_pending_candidates(USER, PERSONA, KEY, "cooking")
        .await
        .unwrap()
        .is_empty());
    assert!(!on_disk_in_clear("synthetic crust note"));
}

// Merge carries a fact with every setting and all provenance. A migration that
// adds an entity_facts column fails the first assertion until dedup_store says
// what a merge does with it.
#[tokio::test]
async fn a_merged_copy_keeps_the_facts_export_mark_and_policy() {
    let _root = DataRoot::new().await;
    let (candidate, winner, loser) = a_candidate_pair().await;

    let mut placed: Vec<&str> =
        [&FRESH_COLUMNS[..], &JOINED_COLUMNS[..], &AS_IS_COLUMNS[..]].concat();
    placed.sort_unstable();
    assert_eq!(
        column(
            "SELECT name FROM pragma_table_xinfo('entity_facts') WHERE hidden = 0 ORDER BY name"
        )
        .await,
        placed,
        "every stored column is in exactly one list"
    );

    add_note(&loser, "synthetic crust note", &exported("other-persona")).await;
    exec(
        "UPDATE entity_facts SET source = 'extract_confirm', valid_from = '2020-01-02T00:00:00Z',
                extra_metadata = '{\"k\":1}', forked_from_instance_id = 'fork-214',
                forked_at = '2020-01-03T00:00:00Z', abstraction_tier3 = 'range_only'",
    )
    .await;
    let row = |entity: &str| {
        let fields = [&JOINED_COLUMNS[..], &AS_IS_COLUMNS[..]]
            .concat()
            .iter()
            .map(|c| format!("IFNULL({c}, '-')"))
            .collect::<Vec<_>>()
            .join(" || '|' || ");
        format!("SELECT {fields} FROM entity_facts WHERE entity_id = '{entity}'")
    };

    resolve_candidate(
        USER,
        PERSONA,
        KEY,
        &merge_decl(),
        &candidate,
        Resolution::KeepA,
    )
    .await
    .unwrap();

    let expected = format!(
        "medical|not_permitted|range_only|{PERSONA}|1|other-persona|-|notes|extract_confirm|\
         2020-01-02T00:00:00Z|{{\"k\":1}}|fork-214|2020-01-03T00:00:00Z"
    );
    assert_eq!(column(&row(&winner)).await, std::slice::from_ref(&expected));
    assert_eq!(column(&row(&loser)).await, [expected]);
}

/// Merge a pair whose two records both hold "notes", and return the kept record's
/// fact and how many "notes" rows it has in all. `first` is record A's fact and
/// `second` record B's, whichever is kept.
async fn merged(
    decl: FocusDedupDeclaration,
    winner_note: (&str, Note),
    loser_note: (&str, Note),
    resolution: Resolution,
) -> (String, usize) {
    let _root = DataRoot::new().await;
    let (candidate, a, b) = a_candidate_pair().await;
    let (winner, loser) = match resolution {
        Resolution::KeepB => (b, a),
        _ => (a, b),
    };
    add_note(&winner, winner_note.0, &winner_note.1).await;
    add_note(&loser, loser_note.0, &loser_note.1).await;

    resolve_candidate(USER, PERSONA, KEY, &decl, &candidate, resolution)
        .await
        .unwrap();

    let mut active = notes_of(&winner).await;
    assert_eq!(active.len(), 1);
    let rows = column(&format!(
        "SELECT id FROM entity_facts WHERE entity_id = '{winner}' AND field_name = 'notes'"
    ))
    .await
    .len();
    (active.remove(0), rows)
}

#[tokio::test]
async fn joined_notes_are_held_to_the_stricter_setting_on_every_point() {
    let strict = Note {
        tier2: "omit",
        tier3: "not_permitted",
        ..plain("medical")
    };
    let open = plain("general");
    // Stricter on one point each, so neither side can be taken whole.
    let mixed_a = Note {
        tier2: "summarize",
        ..plain("financial")
    };
    let mixed_b = Note {
        tier3: "omit",
        ..plain("personal")
    };
    let joined = "w\n\n[from merged duplicate] l";
    for resolution in [Resolution::KeepA, Resolution::KeepB] {
        for (winner, loser, held) in [
            (open, strict, "medical|omit|not_permitted"),
            (strict, open, "medical|omit|not_permitted"),
            (mixed_a, mixed_b, "financial|summarize|omit"),
            (mixed_b, mixed_a, "financial|summarize|omit"),
        ] {
            let got = merged(merge_decl(), ("w", winner), ("l", loser), resolution).await;
            // Updated in place: no provenance differs.
            assert_eq!(got, (format!("{joined}|{held}|{PERSONA}|0|-"), 1));
        }
    }
}

#[tokio::test]
async fn joined_notes_from_another_persona_stay_marked_as_such() {
    let native = plain("general");
    let theirs = exported("other-persona");
    let second = exported("third-persona");
    // A row that says it lives elsewhere without the export mark.
    let foreign = Note {
        lives_in: "other-persona",
        ..plain("general")
    };
    let joined = "w\n\n[from merged duplicate] l";
    let held = "medical|not_permitted|not_permitted";
    let line = |settings: &str| format!("{joined}|{settings}");
    for resolution in [Resolution::KeepA, Resolution::KeepB] {
        let run = |winner, loser| merged(merge_decl(), ("w", winner), ("l", loser), resolution);
        // The loser brings the mark: the winner's row is ended and a new one made.
        assert_eq!(
            run(native, theirs).await,
            (line(&format!("{held}|{PERSONA}|1|other-persona")), 2)
        );
        // The winner has it already.
        assert_eq!(
            run(theirs, native).await,
            (line(&format!("{held}|{PERSONA}|1|other-persona")), 1)
        );
        // Two origins: the winner's stays.
        assert_eq!(
            run(second, theirs).await,
            (line(&format!("{held}|{PERSONA}|1|third-persona")), 1)
        );
        for (winner, loser) in [(native, foreign), (foreign, native)] {
            let (got, _) = run(winner, loser).await;
            assert_eq!(got, line("general|pass|pass|other-persona|0|-"));
        }
    }
}

#[tokio::test]
async fn the_settings_are_joined_whenever_the_losers_text_is_in_the_result() {
    let open = plain("general");
    let strict = exported("other-persona");
    let kept_open = |value: &str| (format!("{value}|general|pass|pass|{PERSONA}|0|-"), 1);
    let taken = |value: &str| {
        (
            format!("{value}|medical|not_permitted|not_permitted|{PERSONA}|1|other-persona"),
            2,
        )
    };
    let with = |combine| {
        let mut decl = merge_decl();
        decl.user_generated_fields[0].combine = combine;
        decl
    };
    for resolution in [Resolution::KeepA, Resolution::KeepB] {
        let run = |rule, winner: &'static str, loser: &'static str| {
            merged(with(rule), (winner, open), (loser, strict), resolution)
        };
        // Equal text, even under the rule that otherwise keeps the winner alone.
        for rule in [
            CombineRule::ConcatenateWithAttribution,
            CombineRule::KeepWinner,
        ] {
            assert_eq!(run(rule, "same", "same").await, taken("same"));
        }
        // The result is the winner's value, but the loser's parts are in it.
        assert_eq!(run(CombineRule::Union, "a, b", "b").await, taken("a, b"));
        // The winner's value alone: nothing changes.
        assert_eq!(run(CombineRule::KeepWinner, "w", "l").await, kept_open("w"));
        assert_eq!(run(CombineRule::Max, "5", "4").await, kept_open("5"));
        // The loser's number is the result.
        assert_eq!(run(CombineRule::Max, "4", "5").await, taken("5"));
    }
}

// The path that ends a row and writes another is inside the same SAVEPOINT.
#[tokio::test]
async fn a_merge_that_needs_a_new_row_is_whole_or_not_at_all() {
    let _root = DataRoot::new().await;
    let (candidate, winner, loser) = a_candidate_pair().await;
    add_note(&winner, "w", &plain("general")).await;
    add_note(&loser, "l", &exported("other-persona")).await;
    exec(
        "CREATE TRIGGER t214 BEFORE UPDATE ON dedup_candidates
         BEGIN SELECT RAISE(ABORT, 't214'); END",
    )
    .await;
    let before = notes_of(&winner).await;

    let failed = resolve_candidate(
        USER,
        PERSONA,
        KEY,
        &merge_decl(),
        &candidate,
        Resolution::KeepA,
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(failed.contains("t214"), "{failed}");
    assert_eq!(notes_of(&winner).await, before);
    assert_eq!(
        column(&format!(
            "SELECT id FROM entity_facts WHERE entity_id = '{winner}'"
        ))
        .await
        .len(),
        1
    );
}

// items.id=973 (decisions.id=1012 points 3 and 5): the typed save, on a real file.
#[tokio::test]
async fn a_typed_card_is_saved_marked_and_recorded_and_a_password_is_not_saved() {
    let _env = DataRoot::new().await;
    let save = |name: &'static str, value: &'static str| {
        save_personal_field(
            USER, PERSONA, KEY, name, value, "personal", "user", "self", "pass", "pass", "ipc",
            None,
        )
    };
    let err = save("password", "Rm4!vexed99").await.unwrap_err();
    assert_eq!(err.to_string(), "fact_not_saved:password");
    let id = save("card", "4111 1111 1111 1111").await.unwrap();
    let mut conn = open_personal_db(USER, PERSONA, KEY).await.unwrap();
    let rows: Vec<(String, Option<i64>)> =
        sqlx::query_as("SELECT id, restricted FROM entity_facts")
            .fetch_all(&mut conn)
            .await
            .unwrap();
    assert_eq!(rows, vec![(id, Some(1))]);
    let events: Vec<String> = sqlx::query_scalar("SELECT event_type FROM consent_audit_records")
        .fetch_all(&mut conn)
        .await
        .unwrap();
    assert_eq!(events, ["high_sensitivity_storage"]);
}
