// Sign-in with a damaged account file (items.id=1083), on real encrypted
// files. A file is damaged by writing a new copy over it, so that it is a new
// file to this process and is checked again, as at a real start.

use std::path::{Path, PathBuf};

use sqlx::{ConnectOptions, Connection};
use tauri::Manager;

use super::tests::{do_login, mock_app_with_registry, setup};
use crate::auth::registry::{key_hex, KeyRegistry};
use crate::auth::subkeys::{self, DbPurpose};

pub(super) const PASSWORD: &str = "right-password";

#[allow(dead_code)] // `env` is held for its Drop.
pub(super) struct Account {
    pub(super) env: super::tests::TestEnv,
    pub(super) app: tauri::App<tauri::test::MockRuntime>,
    pub(super) user_id: String,
    pub(super) dek: [u8; 32],
    pub(super) epoch: u64,
}

impl Account {
    /// A signed-up account, signed out again, with its files closed.
    pub(super) async fn new() -> Self {
        let env = setup().await;
        let app = mock_app_with_registry(env.pool.clone());
        do_login(&app, "Alice", PASSWORD).await.unwrap();
        let registry = app.state::<KeyRegistry>();
        let (user_id, dek, epoch) = registry
            .with_key(|k| (k.user_id.clone(), k.data_key, k.key_epoch))
            .await
            .unwrap();
        registry.clear().await;
        let account = Self {
            env,
            app,
            user_id,
            dek,
            epoch,
        };
        account.closed().await;
        account
    }

    pub(super) fn dir(&self) -> PathBuf {
        crate::persistence::path_segment::user_dir(&self.user_id).unwrap()
    }

    pub(super) fn keys(&self) -> PathBuf {
        self.dir().join("integration_keys.db")
    }

    pub(super) fn cookies(&self) -> PathBuf {
        self.dir().join("cloud_chat_cookies.db")
    }

    pub(super) fn db_key(&self, purpose: DbPurpose) -> String {
        subkeys::db_key_hex(
            &self.user_id,
            &key_hex(&self.dek),
            purpose,
            subkeys::ACCOUNT_SCOPE,
        )
        .unwrap()
        .to_string()
    }

    /// Wait until no connection holds an account file (a dropped connection
    /// closes on its own thread), then forget what this process knows of them.
    pub(super) async fn closed(&self) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        for db in [self.keys(), self.cookies()] {
            while sidecar(&db, "-wal").exists() {
                assert!(std::time::Instant::now() < deadline, "{db:?} stays open");
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        }
        crate::persistence::migrations::forget_migrated_files_of_user(&self.user_id);
    }

    pub(super) async fn sign_in(&self, password: &str) -> Result<(), String> {
        do_login(&self.app, "Alice", password).await
    }

    /// A Persona's facts file, which also opens under this account's key.
    pub(super) async fn add_persona_facts_file(&self, persona_id: &str) {
        crate::persistence::migrations::migrate_personal_db(
            &self.user_id,
            persona_id,
            &key_hex(&self.dek),
        )
        .await
        .unwrap();
    }

    /// Run one statement against the keys database, then close it.
    pub(super) async fn keys_sql(&self, sql: &[&str]) {
        let mut conn = crate::providers::utils::connect_options_encrypted(
            &self.keys(),
            &self.db_key(DbPurpose::IntegrationKeys),
        )
        .unwrap()
        .connect()
        .await
        .unwrap();
        for statement in sql {
            sqlx::query(statement).execute(&mut conn).await.unwrap();
        }
        conn.close().await.unwrap();
        self.closed().await;
    }
}

pub(super) fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut p = path.as_os_str().to_owned();
    p.push(suffix);
    PathBuf::from(p)
}

/// Replace `path` with a new file holding its bytes after `change`.
pub(super) fn rewrite(path: &Path, change: impl FnOnce(&mut Vec<u8>)) -> Vec<u8> {
    let mut bytes = std::fs::read(path).unwrap();
    change(&mut bytes);
    let tmp = sidecar(path, ".test-tmp");
    std::fs::write(&tmp, &bytes).unwrap();
    std::fs::rename(&tmp, path).unwrap();
    bytes
}

/// Damage inside the first page, past the salt.
pub(super) fn break_first_page(path: &Path) -> Vec<u8> {
    rewrite(path, |bytes| {
        bytes[200..232].iter_mut().for_each(|b| *b ^= 0xA5)
    })
}

fn break_salt(path: &Path) -> Vec<u8> {
    rewrite(path, |bytes| {
        bytes[0..16].iter_mut().for_each(|b| *b ^= 0xA5)
    })
}

/// Every page authentic, and quick_check does not say ok.
pub(super) async fn break_structure(account: &Account) {
    account
        .keys_sql(&[
            "PRAGMA ignore_check_constraints=ON",
            "INSERT INTO provider_limits (id, metric, period, scope_kind, scope_id, limit_value, \
             warn_at_pct, created_at, updated_at) VALUES ('bad', 'requests', 'day', 'all', NULL, \
             -1, 80, 't', 't')",
        ])
        .await;
    // A new file to this process, so that it is checked again.
    rewrite(&account.keys(), |_| {});
}

/// The files set aside beside `db`, sidecars left out.
pub(super) fn set_aside_of(db: &Path) -> Vec<PathBuf> {
    let prefix = format!("{}.damaged-e", db.file_name().unwrap().to_string_lossy());
    let mut found: Vec<PathBuf> = std::fs::read_dir(db.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            let name = p.file_name().unwrap().to_string_lossy().into_owned();
            name.starts_with(&prefix) && !name.ends_with("-wal") && !name.ends_with("-shm")
        })
        .collect();
    found.sort();
    found
}

/// Signed in, the damaged file kept byte for byte, a sound new one in its place.
async fn assert_recovered(account: &Account, db: &Path, purpose: DbPurpose, damaged: &[u8]) {
    account.sign_in(PASSWORD).await.unwrap();
    assert!(account.app.state::<KeyRegistry>().is_occupied().await);
    let aside = set_aside_of(db);
    assert_eq!(aside.len(), 1, "{aside:?}");
    assert_eq!(std::fs::read(&aside[0]).unwrap(), damaged, "kept as it was");
    let health = crate::auth::key_rotation_io::assess_db(db, &account.db_key(purpose)).await;
    assert_eq!(
        health.unwrap(),
        crate::auth::key_rotation_io::DbHealth::Sound
    );
}

#[tokio::test]
async fn a_damaged_keys_file_is_set_aside_and_sign_in_works() {
    for damage in [break_first_page, break_salt] {
        let account = Account::new().await;
        let damaged = damage(&account.keys());
        assert_recovered(
            &account,
            &account.keys(),
            DbPurpose::IntegrationKeys,
            &damaged,
        )
        .await;
    }
}

#[tokio::test]
async fn a_cut_short_keys_file_is_set_aside() {
    let account = Account::new().await;
    let damaged = rewrite(&account.keys(), |bytes| {
        bytes.truncate(bytes.len() / 2 + 100)
    });
    assert_recovered(
        &account,
        &account.keys(),
        DbPurpose::IntegrationKeys,
        &damaged,
    )
    .await;
}

#[tokio::test]
async fn a_damaged_cookies_file_is_set_aside_and_sign_in_works() {
    let account = Account::new().await;
    let damaged = break_first_page(&account.cookies());
    assert_recovered(
        &account,
        &account.cookies(),
        DbPurpose::CloudCookies,
        &damaged,
    )
    .await;
}

#[tokio::test]
async fn both_account_files_damaged_and_a_persona_file_sound_recovers_both() {
    let account = Account::new().await;
    account.add_persona_facts_file("p-proof").await;
    break_first_page(&account.keys());
    break_first_page(&account.cookies());
    account.sign_in(PASSWORD).await.unwrap();
    assert_eq!(set_aside_of(&account.keys()).len(), 1);
    assert_eq!(set_aside_of(&account.cookies()).len(), 1);
}

#[tokio::test]
async fn with_no_file_left_to_prove_the_key_nothing_is_moved() {
    let account = Account::new().await;
    let keys = break_first_page(&account.keys());
    let cookies = break_first_page(&account.cookies());
    // Any Persona file would also open under this account's key.
    let _ = std::fs::remove_dir_all(account.dir().join("personas"));
    let answer = account.sign_in(PASSWORD).await.unwrap_err();
    assert_eq!(answer, "account_file_damaged");
    assert_eq!(std::fs::read(account.keys()).unwrap(), keys);
    assert_eq!(std::fs::read(account.cookies()).unwrap(), cookies);
    assert!(set_aside_of(&account.keys()).is_empty());
}

#[tokio::test]
async fn a_keys_file_that_fails_its_structure_check_is_rebuilt() {
    let account = Account::new().await;
    break_structure(&account).await;
    account.sign_in(PASSWORD).await.unwrap();
    let aside = set_aside_of(&account.keys());
    assert_eq!(aside.len(), 1, "{aside:?}");
    // Not byte for byte: the migration that failed its check had replayed
    // version 1 first. The bad row is still in the kept file.
    let mut kept = crate::providers::utils::connect_options_encrypted(
        &aside[0],
        &account.db_key(DbPurpose::IntegrationKeys),
    )
    .unwrap()
    .connect()
    .await
    .unwrap();
    let bad: i64 = sqlx::query_scalar("SELECT count(*) FROM provider_limits WHERE id = 'bad'")
        .fetch_one(&mut kept)
        .await
        .unwrap();
    assert_eq!(bad, 1);
}

#[tokio::test]
async fn a_wrong_password_on_a_damaged_file_is_only_a_wrong_password() {
    let account = Account::new().await;
    let damaged = break_first_page(&account.keys());
    let answer = account.sign_in("wrong-password").await.unwrap_err();
    assert_eq!(answer, "invalid credentials");
    assert_eq!(std::fs::read(account.keys()).unwrap(), damaged);
    assert!(set_aside_of(&account.keys()).is_empty());
}

#[tokio::test]
async fn a_busy_keys_file_is_not_called_damaged() {
    let account = Account::new().await;
    let mut other = crate::providers::utils::connect_options_encrypted(
        &account.keys(),
        &account.db_key(DbPurpose::IntegrationKeys),
    )
    .unwrap()
    .connect()
    .await
    .unwrap();
    for statement in ["PRAGMA locking_mode=EXCLUSIVE", "BEGIN EXCLUSIVE"] {
        sqlx::query(statement).execute(&mut other).await.unwrap();
    }
    let answer = account.sign_in(PASSWORD).await.unwrap_err();
    assert_eq!(answer, "account_file_busy");
    assert!(set_aside_of(&account.keys()).is_empty());
    other.close().await.unwrap();
}

/// items.id=1083: what can still be read comes back, and a consent does not.
#[tokio::test]
async fn sign_in_carries_the_safe_rows_into_the_new_keys_file() {
    let account = Account::new().await;
    account
        .keys_sql(&[
            "INSERT INTO provider_consent (id, provider_id, attributes_hash, consented_at, \
             no_cap_confirmed) VALUES ('c', 'p', 'h', 'now', 1)",
            "INSERT INTO persona_registry (persona_id, display_name, persona_type, created_at) \
             VALUES ('pe', 'Kept', 'standard', 'now')",
        ])
        .await;
    break_structure(&account).await;
    account.sign_in(PASSWORD).await.unwrap();
    let key = account.db_key(DbPurpose::IntegrationKeys);
    let mut conn = crate::providers::utils::connect_options_encrypted(&account.keys(), &key)
        .unwrap()
        .connect()
        .await
        .unwrap();
    for (sql, want) in [
        (
            "SELECT count(*) FROM persona_registry WHERE display_name = 'Kept'",
            1,
        ),
        ("SELECT count(*) FROM provider_consent", 0),
    ] {
        let n: i64 = sqlx::query_scalar(sql).fetch_one(&mut conn).await.unwrap();
        assert_eq!(n, want, "{sql}");
    }
}

async fn notice_kinds(account: &Account) -> Vec<crate::commands::key_rotation::DamagedKind> {
    crate::commands::key_rotation::get_damaged_data_notice(account.app.state(), account.app.state())
        .await
        .unwrap()
        .into_iter()
        .map(|d| d.kind)
        .collect()
}

/// The person is told, until they say they have read it. With nothing of the
/// settings file readable that is one sentence, not a list of losses.
#[tokio::test]
async fn sign_in_says_what_was_lost_until_dismissed() {
    use crate::commands::key_rotation::DamagedKind as K;
    let account = Account::new().await;
    break_first_page(&account.keys());
    break_first_page(&account.cookies());
    account.add_persona_facts_file("p-proof").await;
    account.sign_in(PASSWORD).await.unwrap();
    let mut told = notice_kinds(&account).await;
    told.retain(|k| *k != K::CloudChatSignIns);
    assert_eq!(told, [K::SettingsUnreadable]);
    crate::commands::key_rotation::dismiss_damaged_data_notice(
        account.app.state(),
        account.app.state(),
    )
    .await
    .unwrap();
    assert_eq!(notice_kinds(&account).await, []);
}

/// The app stopped with the keys file set aside and no new one in place yet.
#[tokio::test]
async fn sign_in_finishes_a_replacement_that_was_stopped() {
    let account = Account::new().await;
    account
        .keys_sql(&[
            "INSERT INTO persona_registry (persona_id, display_name, persona_type, \
                     created_at) VALUES ('pe', 'Kept', 'standard', 'now')",
        ])
        .await;
    let keys = account.keys();
    let aside = sidecar(&keys, ".damaged-e1");
    std::fs::write(sidecar(&keys, ".salvage"), "integration_keys.db.damaged-e1").unwrap();
    std::fs::rename(&keys, &aside).unwrap();

    account.sign_in(PASSWORD).await.unwrap();
    let key = account.db_key(DbPurpose::IntegrationKeys);
    let mut conn = crate::providers::utils::connect_options_encrypted(&keys, &key)
        .unwrap()
        .connect()
        .await
        .unwrap();
    let n: i64 =
        sqlx::query_scalar("SELECT count(*) FROM persona_registry WHERE persona_id = 'pe'")
            .fetch_one(&mut conn)
            .await
            .unwrap();
    assert_eq!(n, 1);
    assert!(!sidecar(&keys, ".salvage").exists());
}

/// With account folders here and no account row, no new account is offered or
/// made.
#[tokio::test]
async fn an_emptied_account_list_never_offers_a_new_account() {
    let _lock = crate::test_support::ENV_MUTEX.lock().await;
    let saved = std::env::var("QR_DATA_ROOT").ok();
    let root = tempfile::tempdir().unwrap();
    std::env::set_var("QR_DATA_ROOT", root.path());
    crate::persistence::migrations::migrate_shared_db()
        .await
        .unwrap();
    let pool =
        sqlx::SqlitePool::connect_with(crate::providers::utils::connect_options_unencrypted(
            &crate::providers::utils::db_path_shared(),
        ))
        .await
        .unwrap();
    let folder = crate::persistence::path_segment::user_dir("u1").unwrap();
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("signed_in"), b"").unwrap();
    let app = mock_app_with_registry(pool.clone());
    let asked = crate::commands::auth::get_bootstrap_state(app.state()).await;
    assert_eq!(asked.map(drop), Err("account_list_lost".to_owned()));
    let made = crate::commands::auth::create_account(
        "Bob".to_owned(),
        "a long enough passphrase".to_owned(),
        "a long enough passphrase".to_owned(),
        app.state(),
        app.state(),
        app.state(),
    )
    .await;
    assert_eq!(made, Err("account_list_lost".to_owned()));
    pool.close().await;
    match saved {
        Some(v) => std::env::set_var("QR_DATA_ROOT", v),
        None => std::env::remove_var("QR_DATA_ROOT"),
    }
}

/// A damaged file of one Persona is listed, set aside only when asked, and the
/// others are left alone.
#[tokio::test]
async fn a_damaged_persona_file_is_set_aside_when_asked() {
    use crate::commands::key_rotation::DamagedKind;
    use crate::commands::persona_files::{
        list_damaged_persona_files, set_aside_damaged_persona_file,
    };
    let account = Account::new().await;
    let persona: String = sqlx::query_scalar("SELECT persona_id FROM user_personas")
        .fetch_one(&account.env.pool)
        .await
        .unwrap();
    account.add_persona_facts_file(&persona).await;
    crate::persistence::migrations::forget_migrated_files_of_user(&account.user_id);
    let personal = account
        .dir()
        .join("personas")
        .join(&persona)
        .join("personal.db");
    let damaged = break_first_page(&personal);
    account
        .keys_sql(&[&format!(
            "INSERT INTO persona_share_sync_settings (persona_id, share_id, role, folder_path, \
             updated_at) VALUES ('{persona}', 'out', 'owner', '/f', 'n'), \
             ('{persona}', 'in', 'recipient', '/g', 'n')"
        )])
        .await;
    account.sign_in(PASSWORD).await.unwrap();
    let list =
        || list_damaged_persona_files(persona.clone(), account.app.state(), account.app.state());
    assert_eq!(list().await.unwrap(), [DamagedKind::PersonalFacts]);
    assert_eq!(
        std::fs::read(&personal).unwrap(),
        damaged,
        "listing moves nothing"
    );

    for kind in [DamagedKind::ChatHistory, DamagedKind::PersonalFacts] {
        set_aside_damaged_persona_file(
            persona.clone(),
            kind,
            account.app.state(),
            account.app.state(),
        )
        .await
        .unwrap();
    }
    assert_eq!(list().await.unwrap(), []);
    // No empty copy is ever pushed to the people it was shared with.
    let key = account.db_key(DbPurpose::IntegrationKeys);
    let mut conn = crate::providers::utils::connect_options_encrypted(&account.keys(), &key)
        .unwrap()
        .connect()
        .await
        .unwrap();
    let left: Vec<String> = sqlx::query_scalar("SELECT share_id FROM persona_share_sync_settings")
        .fetch_all(&mut conn)
        .await
        .unwrap();
    assert_eq!(left, ["in"]);
    let aside = set_aside_of(&personal);
    assert_eq!(aside.len(), 1);
    assert_eq!(std::fs::read(&aside[0]).unwrap(), damaged);
}

/// A file that could be read in part keeps its list.
#[tokio::test]
async fn a_partly_readable_keys_file_keeps_the_list_of_losses() {
    use crate::commands::key_rotation::DamagedKind as K;
    let account = Account::new().await;
    account
        .keys_sql(&[
            "INSERT INTO provider_consent (id, provider_id, attributes_hash, consented_at, \
             no_cap_confirmed) VALUES ('c', 'p', 'h', 'now', 1)",
        ])
        .await;
    break_structure(&account).await;
    account.sign_in(PASSWORD).await.unwrap();
    let told = notice_kinds(&account).await;
    assert!(told.contains(&K::SettingsFile), "{told:?}");
    assert!(told.contains(&K::ConsentsAskedAgain), "{told:?}");
    assert!(!told.contains(&K::SettingsUnreadable), "{told:?}");
}

/// The phrase gate is told that the record was lost with the file, so that it
/// does not say the person never confirmed; a new confirmation ends that.
#[tokio::test]
async fn a_confirmation_lost_with_the_file_is_said_to_be_lost() {
    let account = Account::new().await;
    let status = || async {
        super::get_recovery_phrase_status(
            account.app.state::<KeyRegistry>(),
            account.app.state::<sqlx::SqlitePool>(),
        )
        .await
        .unwrap()
    };
    account.sign_in(PASSWORD).await.unwrap();
    assert!(!status().await.confirmation_lost, "nothing was lost");
    account.app.state::<KeyRegistry>().clear().await;
    account.closed().await;

    break_first_page(&account.keys());
    account.sign_in(PASSWORD).await.unwrap();
    let after = status().await;
    assert!(!after.confirmed && after.confirmation_lost);
    // The notice is dismissed and the person signs in again: still so.
    crate::commands::key_rotation::dismiss_damaged_data_notice(
        account.app.state::<KeyRegistry>(),
        account.app.state::<sqlx::SqlitePool>(),
    )
    .await
    .unwrap();
    assert!(status().await.confirmation_lost);

    let public = account
        .app
        .state::<KeyRegistry>()
        .with_key(|k| (k.user_id.clone(), k.data_key, k.key_epoch))
        .await
        .unwrap();
    crate::persistence::recovery_confirmation_store::record(
        &public.0, &public.1, public.2, &[7u8; 32],
    )
    .await
    .unwrap();
    assert!(!status().await.confirmation_lost);
}
