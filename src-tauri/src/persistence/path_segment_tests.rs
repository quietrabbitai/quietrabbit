//! items.id=636 (handoff 5 task 24): a user_id, persona_id, group_id or share
//! id that is used as a folder name must match `[A-Za-z0-9_-]{1,64}`. Anything
//! else (`..`, `/`, NUL, an over-long id) is refused with a typed error before
//! any folder or database file is created.
//!
//! These tests go through the real openers, so they fail on the unpatched
//! code, where the ids were joined into paths unchecked.

use std::path::{Path, PathBuf};

const KEY: &str = "deadbeef00112233445566778899aabbccddeeff00112233445566778899aabb";
const REFUSAL: &str = "characters that can't be used in a file name";

/// Points the data root at `<tmp>/data` for the test, so a path that climbs
/// out of the root lands in `<tmp>` where the test can see it.
struct Root {
    _tmp: tempfile::TempDir,
    outer: PathBuf,
    data: PathBuf,
    saved: Option<String>,
}

impl Root {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let outer = tmp.path().to_path_buf();
        let data = outer.join("data");
        std::fs::create_dir_all(&data).unwrap();
        let saved = std::env::var("QR_DATA_ROOT").ok();
        crate::providers::utils::clear_data_root();
        std::env::set_var("QR_DATA_ROOT", &data);
        Self {
            _tmp: tmp,
            outer,
            data,
            saved,
        }
    }

    /// Every file and folder under `<tmp>`, relative to it, sorted.
    fn everything(&self) -> Vec<String> {
        fn walk(base: &Path, dir: &Path, out: &mut Vec<String>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                out.push(crate::test_support::slashed(
                    path.strip_prefix(base).unwrap(),
                ));
                if path.is_dir() {
                    walk(base, &path, out);
                }
            }
        }
        let mut out = Vec::new();
        walk(&self.outer, &self.outer, &mut out);
        out.sort();
        out
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        match &self.saved {
            Some(v) => std::env::set_var("QR_DATA_ROOT", v),
            None => std::env::remove_var("QR_DATA_ROOT"),
        }
    }
}

fn refused<T: std::fmt::Debug, E: std::fmt::Display>(result: Result<T, E>, what: &str) {
    match result {
        Ok(v) => panic!("{what}: expected a refusal, got Ok({v:?})"),
        Err(e) => assert!(
            e.to_string().contains(REFUSAL),
            "{what}: expected the unsafe-id refusal, got: {e}"
        ),
    }
}

fn only_the_data_folder(root: &Root, what: &str) {
    assert_eq!(
        root.everything(),
        vec!["data".to_string()],
        "{what}: nothing may be created anywhere"
    );
    assert!(root.data.read_dir().unwrap().next().is_none());
}

#[tokio::test]
async fn i636_an_account_id_that_climbs_out_is_refused_and_creates_nothing() {
    let _lock = crate::test_support::ENV_MUTEX.lock().await;
    let root = Root::new();
    refused(
        crate::persistence::migrations::migrate_personal_db("../../outside", "p1", KEY).await,
        "user_id ../../outside",
    );
    only_the_data_folder(&root, "user_id ../../outside");
}

#[tokio::test]
async fn i636_a_persona_id_with_a_slash_is_refused_and_creates_nothing() {
    let _lock = crate::test_support::ENV_MUTEX.lock().await;
    let root = Root::new();
    refused(
        crate::persistence::migrations::migrate_outputs_db("user-1", "a/b", KEY).await,
        "persona_id a/b",
    );
    only_the_data_folder(&root, "persona_id a/b");
}

#[tokio::test]
async fn i636_an_absolute_persona_id_is_refused_and_creates_nothing() {
    let _lock = crate::test_support::ENV_MUTEX.lock().await;
    let root = Root::new();
    let elsewhere = root.outer.join("elsewhere");
    refused(
        crate::persistence::migrations::migrate_messages_db(
            "user-1",
            elsewhere.to_str().unwrap(),
            KEY,
        )
        .await,
        "absolute persona_id",
    );
    only_the_data_folder(&root, "absolute persona_id");
}

#[tokio::test]
async fn i636_a_nul_in_an_id_is_refused_with_the_typed_error() {
    let _lock = crate::test_support::ENV_MUTEX.lock().await;
    let root = Root::new();
    refused(
        crate::persistence::migrations::migrate_messages_db("user-1", "p\0x", KEY).await,
        "persona_id with NUL",
    );
    refused(
        crate::persistence::migrations::migrate_keys_db("u\0", KEY).await,
        "user_id with NUL",
    );
    only_the_data_folder(&root, "NUL");
}

#[tokio::test]
async fn i636_an_id_longer_than_64_characters_is_refused() {
    let _lock = crate::test_support::ENV_MUTEX.lock().await;
    let root = Root::new();
    let long = "a".repeat(65);
    refused(
        crate::persistence::migrations::migrate_keys_db(&long, KEY).await,
        "65-character user_id",
    );
    refused(
        crate::persistence::migrations::migrate_tier3_cookies_db(&long, KEY).await,
        "65-character user_id, cookies",
    );
    only_the_data_folder(&root, "65 characters");
}

#[tokio::test]
async fn i636_a_dot_or_empty_id_is_refused() {
    let _lock = crate::test_support::ENV_MUTEX.lock().await;
    let root = Root::new();
    for bad in ["", ".", "..", "p.1", "p 1", "p\\1"] {
        refused(
            crate::persistence::migrations::migrate_personal_db("user-1", bad, KEY).await,
            &format!("persona_id {bad:?}"),
        );
    }
    only_the_data_folder(&root, "dot or empty");
}

#[tokio::test]
async fn i636_group_and_share_ids_are_checked_too() {
    let _lock = crate::test_support::ENV_MUTEX.lock().await;
    let root = Root::new();
    refused(
        crate::persistence::migrations::migrate_group_db("..", "g1", KEY).await,
        "group persona_id ..",
    );
    refused(
        crate::persistence::migrations::migrate_group_db("p1", "../../g", KEY).await,
        "group_id ../../g",
    );
    refused(
        crate::persistence::migrations::migrate_view_cache_db("user-1", "../s", KEY).await,
        "share id ../s",
    );
    only_the_data_folder(&root, "group and share");
}

#[tokio::test]
async fn i636_focus_folders_are_not_made_for_an_unsafe_persona() {
    let _lock = crate::test_support::ENV_MUTEX.lock().await;
    let root = Root::new();
    refused(
        crate::persistence::topic_store::ensure_focus_dirs("user-1", "..", "f1", Some("t1")),
        "ensure_focus_dirs persona ..",
    );
    only_the_data_folder(&root, "focus folders");
}

#[tokio::test]
async fn i636_safe_ids_still_work() {
    let _lock = crate::test_support::ENV_MUTEX.lock().await;
    let root = Root::new();
    let max = "Z".repeat(64);
    for (user, persona) in [
        ("user-1", "persona-lib-test"),
        ("6f1c2a9e-1d2b-4c3d-9e8f-0123456789ab", "p_1"),
        (max.as_str(), max.as_str()),
    ] {
        crate::persistence::migrations::migrate_personal_db(user, persona, KEY)
            .await
            .unwrap_or_else(|e| panic!("{user}/{persona}: {e}"));
        assert!(root
            .data
            .join("users")
            .join(user)
            .join("personas")
            .join(persona)
            .join("personal.db")
            .exists());
    }
}

#[tokio::test]
async fn i636_the_encrypted_opener_never_creates_an_unsafe_path() {
    use sqlx::ConnectOptions;
    let _lock = crate::test_support::ENV_MUTEX.lock().await;
    let root = Root::new();
    let unsafe_path = root
        .data
        .join("users")
        .join("u..x")
        .join("personas")
        .join("p1")
        .join("personal.db");
    std::fs::create_dir_all(unsafe_path.parent().unwrap()).unwrap();
    let options = crate::providers::utils::connect_options_encrypted(&unsafe_path, KEY).unwrap();
    assert!(options.connect().await.is_err());
    assert!(
        !unsafe_path.exists(),
        "the database file must not be created"
    );

    let climbing = root.data.join("users").join("..").join("escape.db");
    let options = crate::providers::utils::connect_options_encrypted(&climbing, KEY).unwrap();
    assert!(options.connect().await.is_err());
    assert!(!root.data.join("escape.db").exists());
}

/// The second check (path_segment::check_db_path) stands even for a path no
/// builder made: the migrator refuses it before it creates any folder.
#[tokio::test]
async fn i636_the_migrator_refuses_a_finished_path_that_climbs_out() {
    let _lock = crate::test_support::ENV_MUTEX.lock().await;
    let root = Root::new();
    let climbing = root.data.join("users").join("..").join("escape.db");
    refused(
        crate::persistence::migrations::migrate_shared_db_at(&climbing).await,
        "a finished path with ..",
    );
    only_the_data_folder(&root, "a finished path with ..");
}
