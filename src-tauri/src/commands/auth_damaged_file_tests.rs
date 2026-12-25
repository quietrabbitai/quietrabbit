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

#[tokio::test]
async fn a_damaged_keys_file_points_to_the_phrase_and_shows_no_database_text() {
    for damage in [break_first_page, break_salt] {
        let account = Account::new().await;
        let damaged = damage(&account.keys());
        let answer = account.sign_in(PASSWORD).await.unwrap_err();
        assert_eq!(answer, "account_file_damaged_use_phrase");
        assert_eq!(std::fs::read(account.keys()).unwrap(), damaged, "untouched");
        assert!(!account.app.state::<KeyRegistry>().is_occupied().await);
    }
}

#[tokio::test]
async fn a_damaged_cookies_file_points_to_the_phrase() {
    let account = Account::new().await;
    break_first_page(&account.cookies());
    let answer = account.sign_in(PASSWORD).await.unwrap_err();
    assert_eq!(answer, "account_file_damaged_use_phrase");
}

#[tokio::test]
async fn with_no_file_left_to_prove_the_key_no_phrase_is_promised() {
    let account = Account::new().await;
    break_first_page(&account.keys());
    break_first_page(&account.cookies());
    // Any Persona file would also open under this account's key.
    let _ = std::fs::remove_dir_all(account.dir().join("personas"));
    let answer = account.sign_in(PASSWORD).await.unwrap_err();
    assert_eq!(answer, "account_file_damaged");
}

#[tokio::test]
async fn a_structure_failure_promises_no_phrase() {
    let account = Account::new().await;
    break_structure(&account).await;
    let answer = account.sign_in(PASSWORD).await.unwrap_err();
    assert_eq!(answer, "account_file_damaged");
}

#[tokio::test]
async fn a_wrong_password_on_a_damaged_file_is_only_a_wrong_password() {
    let account = Account::new().await;
    let damaged = break_first_page(&account.keys());
    let answer = account.sign_in("wrong-password").await.unwrap_err();
    assert_eq!(answer, "invalid credentials");
    assert_eq!(std::fs::read(account.keys()).unwrap(), damaged);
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
    other.close().await.unwrap();
}
