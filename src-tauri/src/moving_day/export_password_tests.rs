// The account is built directly and the key installed by hand, as the rotation
// engine's tests do: no sign-in, so no background task is running.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use sqlx::{Column, Row, TypeInfo, ValueRef};
use tokio::sync::oneshot;

use super::*;
use crate::auth::idle_timeout::{self, LockReason};
use crate::auth::registry::{GroupKeyRegistry, UnlockedKey};
use crate::auth::{data_key, epoch_guard, kdf, sharing_keypair};
use crate::persistence::migrations;
use crate::provider_credentials::session::ConnectSessions;
use crate::test_support::ENV_MUTEX;

const USER: &str = "export-pw-user";
const NAME: &str = "Exporter";
/// Test-only passwords. The words are canaries for the leak test.
const ACCOUNT_PW: &str = "canary-account passphrase \u{ff56}\u{ff11}";
const FILE_PW: &str = "canary-export passphrase for the file";
const OTHER_PW: &str = "canary-another passphrase for a file";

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
    let (sharing_private, _) = sharing_keypair::derive_sharing_keypair(&dek, USER, 1);
    UnlockedKey {
        user_id: USER.to_owned(),
        data_key: dek,
        key_epoch: 1,
        sharing_private_key: sharing_private.to_bytes(),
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
        let pk = kdf::derive_password_key(ACCOUNT_PW.as_bytes(), &salt, 1024, 1, 1).unwrap();
        let material = data_key::create_account_key_material(USER, &pk).unwrap();
        let (_, sharing_public) = sharing_keypair::derive_sharing_keypair(&material.dek, USER, 1);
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
            sharing_public.as_bytes(),
            &material.wrapper,
        )
        .await
        .unwrap();
        epoch_guard::set_resident(USER, 1);
        let registry = Arc::new(KeyRegistry::default());
        let dek = *material.dek;
        registry.replace(unlocked(dek)).await;
        Env {
            _lock: lock,
            root,
            saved_root,
            pool,
            registry,
            dek,
        }
    }

    async fn submit(&self, password: &str) -> Result<(), ExportPasswordError> {
        check_and_hold(
            &self.registry,
            &self.pool,
            Zeroizing::new(password.to_owned()),
        )
        .await
    }

    async fn submit_with(
        &self,
        password: &str,
        hook: impl Future<Output = ()>,
    ) -> Result<(), ExportPasswordError> {
        check_with(
            &self.registry,
            &self.pool,
            Zeroizing::new(password.to_owned()),
            hook,
        )
        .await
    }

    /// The counted attempts, all of which must be this account's.
    async fn attempts(&self) -> i64 {
        let names: Vec<String> = sqlx::query_scalar("SELECT display_name FROM auth_failures")
            .fetch_all(&self.pool)
            .await
            .unwrap();
        assert!(names.iter().all(|n| n == NAME), "{names:?}");
        names.len() as i64
    }

    /// For a test of something else that submits more than five times.
    async fn lockout_off(&self) {
        self.sql(
            "UPDATE instance_config SET value = 'disabled' WHERE key = 'auth_lockout_enabled'",
        )
        .await;
    }

    async fn sql(&self, statement: &str) {
        sqlx::query(statement).execute(&self.pool).await.unwrap();
    }

    fn holding(&self) -> bool {
        self.registry.is_holding_export_password()
    }

    async fn held_text(&self) -> Option<String> {
        self.registry
            .take_export_password()
            .await
            .map(|held| held.as_str().to_owned())
    }

    async fn lock(&self, reason: LockReason) {
        idle_timeout::lock_session(
            &self.pool,
            &self.registry,
            &GroupKeyRegistry::default(),
            &ConnectSessions::default(),
            Some(USER),
            reason,
        )
        .await
        .unwrap();
    }
}

// ---------------------------------------------------------------------------
// The answers, and counting
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_different_password_is_held_and_counted_once() {
    let env = Env::new().await;
    assert_eq!(env.attempts().await, 0);
    assert_eq!(env.submit(FILE_PW).await, Ok(()));
    assert_eq!(env.attempts().await, 1);
    assert_eq!(env.held_text().await.as_deref(), Some(FILE_PW));
}

#[tokio::test]
async fn the_account_password_is_refused_counted_once_and_not_held() {
    let env = Env::new().await;
    assert_eq!(
        env.submit(ACCOUNT_PW).await,
        Err(ExportPasswordError::SameAsAccount)
    );
    assert_eq!(env.attempts().await, 1);
    assert!(!env.holding());
}

/// The derivation normalises to NFKC, so another spelling of the account
/// password is the account password.
#[tokio::test]
async fn another_spelling_of_the_account_password_is_the_same_password() {
    let env = Env::new().await;
    let plain = "canary-account passphrase v1";
    assert_ne!(plain, ACCOUNT_PW);
    assert_eq!(
        env.submit(plain).await,
        Err(ExportPasswordError::SameAsAccount)
    );
    assert_eq!(env.attempts().await, 1);
    assert!(!env.holding());
}

/// The account was rotated elsewhere: the password still signs in, but gives a
/// data key other than the one this session holds. It is still the account
/// password.
#[tokio::test]
async fn a_password_that_opens_the_account_is_the_same_whatever_key_the_session_holds() {
    let env = Env::new().await;
    let other_key = *data_key::generate_dek().unwrap();
    assert_ne!(other_key, env.dek);
    env.registry.replace(unlocked(other_key)).await;
    assert_eq!(
        env.submit(ACCOUNT_PW).await,
        Err(ExportPasswordError::SameAsAccount)
    );
    assert_eq!(env.attempts().await, 1);
    assert!(!env.holding());
}

#[tokio::test]
async fn every_answered_submit_writes_one_row() {
    let env = Env::new().await;
    env.lockout_off().await;
    let mut expected = 0;
    for password in [
        FILE_PW, ACCOUNT_PW, OTHER_PW, ACCOUNT_PW, ACCOUNT_PW, FILE_PW,
    ] {
        let _ = env.submit(password).await;
        expected += 1;
        assert_eq!(env.attempts().await, expected);
    }
}

/// This is also what shows that the rules come BEFORE the account check: had the
/// account been looked at, the attempt would be counted.
#[tokio::test]
async fn a_submit_the_rules_reject_is_not_counted() {
    let env = Env::new().await;
    for (password, error) in [
        ("", ExportPasswordError::Empty),
        ("fourteen chars", ExportPasswordError::TooShort),
        // An entry of the pinned public list.
        ("123456789daniel", ExportPasswordError::Blocked),
    ] {
        assert_eq!(env.submit(password).await, Err(error), "{error:?}");
        assert!(!env.holding());
    }
    assert_eq!(env.attempts().await, 0);
}

#[tokio::test]
async fn no_answer_means_no_row_and_nothing_held() {
    let env = Env::new().await;

    env.sql("UPDATE user_salts SET kdf_iterations = 0").await;
    for password in [FILE_PW, ACCOUNT_PW] {
        assert_eq!(
            env.submit(password).await,
            Err(ExportPasswordError::Internal),
            "a derivation that cannot run"
        );
    }
    env.sql("UPDATE user_salts SET kdf_iterations = 1").await;

    env.sql("UPDATE user_key_wrappers SET pending_rotation = 'rotation-1'")
        .await;
    assert_eq!(
        env.submit(FILE_PW).await,
        Err(ExportPasswordError::RotationInProgress)
    );
    env.sql("UPDATE user_key_wrappers SET pending_rotation = NULL")
        .await;

    env.registry.clear().await;
    assert_eq!(
        env.submit(FILE_PW).await,
        Err(ExportPasswordError::NotLoggedIn)
    );

    assert_eq!(env.attempts().await, 0);
    assert!(!env.holding());
}

/// A locked account is refused before any derivation: the derivation here is
/// broken, so reaching it would answer Internal.
#[tokio::test]
async fn a_locked_account_is_refused_before_any_derivation() {
    let env = Env::new().await;
    env.sql(
        "INSERT INTO auth_lockouts (display_name, locked_until, failure_count, locked_at)
         VALUES ('Exporter', '2999-01-01T00:00:00+00:00', 5, '2026-01-01T00:00:00+00:00')",
    )
    .await;
    env.sql("UPDATE user_salts SET kdf_iterations = 0").await;
    for password in [FILE_PW, ACCOUNT_PW] {
        assert!(matches!(
            env.submit(password).await,
            Err(ExportPasswordError::AccountLocked { .. })
        ));
    }
    assert_eq!(env.attempts().await, 0);
    assert!(!env.holding());
}

/// Five submits lock the account, the one that matched it included
/// (items.id=632 rider 3), and the next answers before deriving.
#[tokio::test]
async fn every_export_row_counts_toward_the_lock_a_match_included() {
    let env = Env::new().await;
    for _ in 0..4 {
        assert_eq!(env.submit(FILE_PW).await, Ok(()));
    }
    assert_eq!(
        env.submit(ACCOUNT_PW).await,
        Err(ExportPasswordError::SameAsAccount)
    );
    let kinds: Vec<String> = sqlx::query_scalar("SELECT kind FROM auth_failures")
        .fetch_all(&env.pool)
        .await
        .unwrap();
    assert_eq!(kinds, vec!["password"; 5]);
    assert!(matches!(
        env.submit(FILE_PW).await,
        Err(ExportPasswordError::AccountLocked { .. })
    ));
    assert_eq!(env.attempts().await, 5);
}

// ---------------------------------------------------------------------------
// Fail closed
// ---------------------------------------------------------------------------

#[tokio::test]
async fn when_the_attempt_cannot_be_counted_there_is_no_answer() {
    let env = Env::new().await;
    env.sql(
        "CREATE TRIGGER refuse_count BEFORE INSERT ON auth_failures
         BEGIN SELECT RAISE(ABORT, 'refused'); END",
    )
    .await;
    assert_eq!(
        env.submit(ACCOUNT_PW).await,
        Err(ExportPasswordError::AttemptNotSaved),
        "never 'same' without its row"
    );
    assert_eq!(
        env.submit(FILE_PW).await,
        Err(ExportPasswordError::AttemptNotSaved),
        "never 'differs' without its row"
    );
    assert!(!env.holding());
    assert_eq!(env.attempts().await, 0);
}

// ---------------------------------------------------------------------------
// One at a time, and the guard on every way out
// ---------------------------------------------------------------------------

/// A hook that says when it has been reached, then waits to be released.
fn gate() -> (
    impl Future<Output = ()>,
    oneshot::Receiver<()>,
    oneshot::Sender<()>,
) {
    let (reached_tx, reached_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let hook = async move {
        let _ = reached_tx.send(());
        let _ = release_rx.await;
    };
    (hook, reached_rx, release_tx)
}

#[tokio::test]
async fn a_second_check_while_one_runs_is_busy_and_not_counted() {
    let env = Env::new().await;
    let (hook, reached, release) = gate();
    let first = env.submit_with(FILE_PW, hook);
    let second = async {
        reached.await.unwrap();
        let before = env.attempts().await;
        let answers = [env.submit(OTHER_PW).await, env.submit(ACCOUNT_PW).await];
        assert_eq!(env.attempts().await, before, "busy counts nothing");
        release.send(()).unwrap();
        answers
    };
    let (first, second) = tokio::join!(first, second);
    assert_eq!(second, [Err(ExportPasswordError::Busy); 2]);
    assert_eq!(first, Ok(()), "a busy submit does not end the running one");
    assert_eq!(env.attempts().await, 1);
    assert_eq!(env.held_text().await.as_deref(), Some(FILE_PW));
}

/// The command's future is dropped at its first pause, with the account check
/// not finished, and again once the check has answered.
#[tokio::test]
async fn a_dropped_command_releases_the_guard() {
    let env = Env::new().await;
    {
        let early = env.submit(FILE_PW);
        tokio::pin!(early);
        tokio::select! {
            biased;
            answer = &mut early => panic!("finished at once: {answer:?}"),
            () = std::future::ready(()) => {}
        }
    }
    assert!(!env.holding());
    assert_eq!(env.submit(FILE_PW).await, Ok(()), "the guard was released");

    let (hook, reached, _release) = gate();
    {
        let late = env.submit_with(ACCOUNT_PW, hook);
        tokio::pin!(late);
        tokio::select! {
            answer = &mut late => panic!("finished: {answer:?}"),
            r = reached => r.unwrap(),
        }
    }
    assert!(
        !env.holding(),
        "the earlier password went with the new submit"
    );
    assert_eq!(env.submit(OTHER_PW).await, Ok(()), "the guard was released");
}

#[tokio::test]
async fn a_panic_releases_the_guard() {
    let env = Env::new().await;
    let registry = env.registry.clone();
    let pool = env.pool.clone();
    let task = tokio::spawn(async move {
        check_with(
            &registry,
            &pool,
            Zeroizing::new(FILE_PW.to_owned()),
            async { panic!("a panic inside the check") },
        )
        .await
    });
    assert!(task.await.expect_err("it panics").is_panic());
    assert!(!env.holding());
    assert_eq!(env.submit(FILE_PW).await, Ok(()), "the guard was released");
}

#[tokio::test]
async fn every_ordinary_way_out_releases_the_guard() {
    let env = Env::new().await;
    for password in ["short", ACCOUNT_PW, FILE_PW] {
        let first = env.submit(password).await;
        assert_ne!(first, Err(ExportPasswordError::Busy));
        assert_ne!(env.submit(password).await, Err(ExportPasswordError::Busy));
    }
    env.sql("UPDATE user_salts SET kdf_iterations = 0").await;
    for _ in 0..2 {
        assert_eq!(
            env.submit(FILE_PW).await,
            Err(ExportPasswordError::Internal)
        );
    }
}

// ---------------------------------------------------------------------------
// The slot
// ---------------------------------------------------------------------------

#[tokio::test]
async fn every_new_submit_drops_the_password_held_before() {
    let env = Env::new().await;
    for (next, answer) in [
        ("short", Err(ExportPasswordError::TooShort)),
        (ACCOUNT_PW, Err(ExportPasswordError::SameAsAccount)),
    ] {
        assert_eq!(env.submit(FILE_PW).await, Ok(()));
        assert!(env.holding());
        assert_eq!(env.submit(next).await, answer);
        assert!(!env.holding(), "after {answer:?}");
    }
    assert_eq!(env.submit(FILE_PW).await, Ok(()));
    assert_eq!(env.submit(OTHER_PW).await, Ok(()));
    assert_eq!(env.held_text().await.as_deref(), Some(OTHER_PW));
}

#[tokio::test]
async fn it_can_be_taken_once() {
    let env = Env::new().await;
    assert_eq!(env.submit(FILE_PW).await, Ok(()));
    let held = env.registry.take_export_password().await.expect("held");
    assert_eq!(held.as_str(), FILE_PW);
    assert!(env.registry.is_export_password_current(&held).await);
    assert!(env.registry.take_export_password().await.is_none());
    assert!(!env.holding());
}

/// What can end an attempt.
#[derive(Debug, Clone, Copy)]
enum Ending {
    Clear,
    NewSignIn,
    Drop,
    SignOut,
    IdleLock,
}

const ENDINGS: [Ending; 5] = [
    Ending::Clear,
    Ending::NewSignIn,
    Ending::Drop,
    Ending::SignOut,
    Ending::IdleLock,
];

impl Env {
    async fn end(&self, how: Ending) {
        match how {
            Ending::Clear => self.registry.clear().await,
            // The same account again.
            Ending::NewSignIn => self.registry.replace(unlocked(self.dek)).await,
            Ending::Drop => self.registry.drop_export_password().await,
            Ending::SignOut => self.lock(LockReason::LoggedOut).await,
            Ending::IdleLock => {
                // A real expiry, through the timer's own check.
                self.sql(
                    "INSERT INTO auth_sessions (session_id, user_id, created_at, \
                     last_active_at, expires_at, is_remember_me) VALUES \
                     ('s-1', 'export-pw-user', '2020-01-01T00:00:00+00:00', \
                      '2020-01-01T00:00:00+00:00', '2999-01-01T00:00:00+00:00', 0)",
                )
                .await;
                let reason = idle_timeout::run_periodic_check(
                    &self.pool,
                    &self.registry,
                    &GroupKeyRegistry::default(),
                    &ConnectSessions::default(),
                )
                .await;
                assert_eq!(reason, Some(LockReason::Idle));
            }
        }
    }

    /// Back to a signed-in session after an ending.
    async fn again(&self) {
        // No key epoch is made resident again: nothing here opens a store, and
        // with none resident the idle check's epoch comparison passes.
        self.registry.replace(unlocked(self.dek)).await;
        self.sql("DELETE FROM auth_sessions").await;
    }
}

#[tokio::test]
async fn every_ending_empties_the_slot_and_ends_a_taken_password() {
    let env = Env::new().await;
    env.lockout_off().await;
    for how in ENDINGS {
        // Still held: it goes.
        assert_eq!(env.submit(FILE_PW).await, Ok(()), "{how:?}");
        env.end(how).await;
        assert!(!env.holding(), "{how:?}");
        assert!(
            env.registry.take_export_password().await.is_none(),
            "{how:?}"
        );
        env.again().await;

        // Already taken by an export: it is told.
        assert_eq!(env.submit(FILE_PW).await, Ok(()), "{how:?}");
        let held = env.registry.take_export_password().await.expect("held");
        env.end(how).await;
        assert!(
            !env.registry.is_export_password_current(&held).await,
            "{how:?}"
        );
        env.again().await;
        assert!(
            !env.registry.is_export_password_current(&held).await,
            "a new session does not revive it: {how:?}"
        );
    }
}

#[tokio::test]
async fn a_later_submit_ends_a_password_already_taken() {
    let env = Env::new().await;
    assert_eq!(env.submit(FILE_PW).await, Ok(()));
    let held = env.registry.take_export_password().await.expect("held");
    assert_eq!(
        env.submit("short").await,
        Err(ExportPasswordError::TooShort)
    );
    assert!(!env.registry.is_export_password_current(&held).await);
}

// ---------------------------------------------------------------------------
// Races: an ending while the check is under way
// ---------------------------------------------------------------------------

/// The ending happens after the account check and before the answer, the last
/// point at which a password could slip into an ended session. Neither answer is
/// given, nothing is held, and the attempt stays counted.
#[tokio::test]
async fn an_ending_during_the_check_gives_no_answer_and_holds_nothing() {
    let env = Env::new().await;
    env.lockout_off().await;
    let mut counted = 0;
    for how in ENDINGS {
        for password in [FILE_PW, ACCOUNT_PW] {
            let answer = env.submit_with(password, env.end(how)).await;
            counted += 1;
            assert_eq!(
                answer,
                Err(ExportPasswordError::SessionEnded),
                "{how:?}, same: {}",
                password == ACCOUNT_PW
            );
            assert!(!env.holding(), "{how:?}");
            assert_eq!(env.attempts().await, counted, "{how:?}");
            env.again().await;
        }
    }
}

/// A lock that lands at the check's first pause, before the account check has an
/// answer.
#[tokio::test]
async fn a_lock_while_the_account_check_is_under_way_holds_nothing() {
    let env = Env::new().await;
    let check = env.submit(FILE_PW);
    let lock = env.registry.clear();
    // The check is polled first: it starts its attempt, then waits on the
    // database, and the lock runs.
    let (answer, ()) = tokio::join!(biased; check, lock);
    assert_eq!(answer, Err(ExportPasswordError::SessionEnded));
    assert!(!env.holding());
}

/// A lock between the answer and the install cannot leave a password behind:
/// the install itself compares the generation.
#[tokio::test]
async fn an_install_for_an_ended_attempt_is_refused() {
    let env = Env::new().await;
    for how in ENDINGS {
        let (_, attempt) = env.registry.begin_export_attempt().await.expect("session");
        env.end(how).await;
        let held = env
            .registry
            .hold_export_password(attempt, Zeroizing::new(FILE_PW.to_owned()))
            .await;
        assert!(!held, "{how:?}");
        assert!(!env.holding(), "{how:?}");
        env.again().await;
        let held = env
            .registry
            .hold_export_password(attempt, Zeroizing::new(FILE_PW.to_owned()))
            .await;
        assert!(!held, "nor in the next session: {how:?}");
    }
}

// ---------------------------------------------------------------------------
// Nothing leaks
// ---------------------------------------------------------------------------

fn files_under(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("read_dir") {
        let path = entry.expect("entry").path();
        if path.is_dir() {
            files_under(&path, out);
        } else {
            out.push(path);
        }
    }
}

#[tokio::test]
async fn no_password_reaches_a_database_a_file_or_an_error() {
    let env = Env::new().await;
    for password in [FILE_PW, ACCOUNT_PW, OTHER_PW, FILE_PW] {
        let answer = env.submit(password).await;
        let shown = format!("{answer:?}");
        assert!(!shown.to_lowercase().contains("canary"), "{shown}");
        if let Err(e) = answer {
            assert!(!e.to_string().to_lowercase().contains("canary"), "{e}");
        }
    }
    assert!(env.holding());

    // Every cell of every table of shared.db.
    let tables: Vec<String> =
        sqlx::query_scalar("SELECT name FROM sqlite_master WHERE type = 'table'")
            .fetch_all(&env.pool)
            .await
            .unwrap();
    let mut rows_seen = 0;
    for table in tables {
        for row in sqlx::query(&format!("SELECT * FROM {table}"))
            .fetch_all(&env.pool)
            .await
            .unwrap()
        {
            rows_seen += 1;
            for column in row.columns() {
                let raw = row.try_get_raw(column.ordinal()).unwrap();
                if raw.is_null() || !matches!(raw.type_info().name(), "TEXT" | "BLOB") {
                    continue;
                }
                let bytes: Vec<u8> = row.try_get_unchecked(column.ordinal()).unwrap();
                let text = String::from_utf8_lossy(&bytes);
                assert!(!text.contains("canary"), "{table}.{}", column.name());
            }
        }
    }
    assert!(rows_seen > 3, "the walk read {rows_seen} rows");

    // The bytes of every file under the data folder, journals included.
    let mut files = Vec::new();
    files_under(env.root.path(), &mut files);
    assert!(!files.is_empty());
    for file in files {
        let bytes = std::fs::read(&file).unwrap();
        assert!(
            !bytes.windows(6).any(|w| w == b"canary"),
            "{}",
            file.display()
        );
    }
}

/// The source of the two files that touch the password, without comment lines.
fn code(source: &str) -> String {
    source
        .lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn nothing_that_touches_the_password_prints_or_can_be_printed() {
    let check = code(include_str!("export_password.rs"));
    let slot = code(include_str!("../auth/export_password_slot.rs"));
    for (what, source) in [("check", &check), ("slot", &slot)] {
        for forbidden in [
            "log::",
            "println!",
            "eprintln!",
            "print!",
            "dbg!",
            "tracing::",
        ] {
            assert!(!source.contains(forbidden), "{what}: {forbidden}");
        }
    }
    // The slot file has no Debug, Clone or Serialize of any kind: Zeroizing's
    // own Debug would print the text.
    for forbidden in ["Debug", "Clone", "Serialize", "Display"] {
        assert!(!slot.contains(forbidden), "slot: {forbidden}");
    }
    // In the check, the only derive is the error's, which holds nothing but the
    // seconds left on a lock.
    assert_eq!(check.matches("#[derive(").count(), 1);
    assert!(check.contains("#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]\npub enum"));
    assert_eq!(std::mem::size_of::<ExportPasswordError>(), 8);
}
