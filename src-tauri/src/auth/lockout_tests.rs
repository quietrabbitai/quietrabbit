//! Policy tests with an injected clock (items.id=632).

use super::*;
use crate::test_support::ENV_MUTEX;

struct Env {
    _lock: tokio::sync::MutexGuard<'static, ()>,
    _root: tempfile::TempDir,
    saved_root: Option<String>,
    pool: sqlx::SqlitePool,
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
    Env {
        _lock: lock,
        _root: root,
        saved_root,
        pool,
    }
}

fn t0() -> DateTime<Utc> {
    parse("2026-06-01T12:00:00+00:00").unwrap()
}

fn mins(n: i64) -> Duration {
    Duration::minutes(n)
}

fn secs(n: i64) -> Duration {
    Duration::seconds(n)
}

impl Env {
    async fn fail(&self, key: &LockKey, at: DateTime<Utc>) {
        record_failure_at(&self.pool, key, FailureKind::Password, at)
            .await
            .unwrap();
    }

    /// `n` wrong passwords a second apart, starting at `at`.
    async fn fails(&self, key: &LockKey, n: i64, at: DateTime<Utc>) {
        for i in 0..n {
            self.fail(key, at + secs(i)).await;
        }
    }

    async fn left(&self, key: &LockKey, at: DateTime<Utc>) -> Option<u32> {
        remaining_secs_at(&self.pool, key, at).await.unwrap()
    }

    async fn count(&self, table: &str) -> i64 {
        sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {table}"))
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }
}

fn alice() -> LockKey {
    LockKey::account("Alice")
}

#[tokio::test]
async fn the_fifth_failure_within_the_window_locks_that_key_only() {
    let e = env().await;
    e.fails(&alice(), 4, t0()).await;
    assert_eq!(e.left(&alice(), t0() + secs(4)).await, None);
    e.fail(&alice(), t0() + secs(4)).await;
    assert_eq!(e.left(&alice(), t0() + secs(4)).await, Some(300));
    assert_eq!(e.left(&LockKey::account("Bob"), t0() + secs(4)).await, None);
}

#[tokio::test]
async fn five_failures_spread_past_the_window_do_not_lock() {
    let e = env().await;
    for i in 0..5 {
        // 4 minutes apart: never more than four inside 15 minutes.
        e.fail(&alice(), t0() + mins(4 * i)).await;
    }
    assert_eq!(e.left(&alice(), t0() + mins(16)).await, None);
    // The window's edge itself is inside it.
    let e2 = LockKey::account("Edge");
    e.fails(&e2, 4, t0()).await;
    e.fail(&e2, t0() + mins(15)).await;
    assert!(e.left(&e2, t0() + mins(15)).await.is_some());
}

#[tokio::test]
async fn each_further_lock_needs_five_new_failures_and_doubles_to_an_hour() {
    let e = env().await;
    let mut at = t0();
    for minutes in [5, 10, 20, 40, 60, 60] {
        e.fails(&alice(), 4, at).await;
        assert_eq!(e.left(&alice(), at + secs(4)).await, None, "{minutes}");
        e.fail(&alice(), at + secs(4)).await;
        let locked_at = at + secs(4);
        assert_eq!(
            e.left(&alice(), locked_at).await,
            Some(u32::try_from(minutes * 60).unwrap())
        );
        // Expiry: one second left, then none.
        let end = locked_at + mins(minutes);
        assert_eq!(e.left(&alice(), end - secs(1)).await, Some(1));
        assert_eq!(e.left(&alice(), end).await, None);
        at = end + secs(1);
    }
}

#[tokio::test]
async fn a_reset_clears_the_count_and_the_level_and_keeps_the_history() {
    let e = env().await;
    e.fails(&alice(), 5, t0()).await;
    e.fails(&alice(), 5, t0() + mins(6)).await;
    assert_eq!(e.left(&alice(), t0() + mins(6) + secs(4)).await, Some(600));
    reset_at(&e.pool, &alice(), t0() + mins(7)).await.unwrap();
    assert_eq!(e.left(&alice(), t0() + mins(7)).await, None);
    assert_eq!(e.count("auth_failures").await, 10);

    // Four earlier failures are spent too: it takes five new ones.
    e.fails(&alice(), 4, t0() + mins(8)).await;
    assert_eq!(e.left(&alice(), t0() + mins(9)).await, None);
    e.fail(&alice(), t0() + mins(9)).await;
    assert_eq!(e.left(&alice(), t0() + mins(9)).await, Some(300), "level 1");
}

#[tokio::test]
async fn phrase_failures_are_kept_and_never_counted() {
    let e = env().await;
    for i in 0..20 {
        record_failure_at(&e.pool, &alice(), FailureKind::Phrase, t0() + secs(i))
            .await
            .unwrap();
    }
    e.fails(&alice(), 4, t0() + mins(1)).await;
    assert_eq!(e.left(&alice(), t0() + mins(2)).await, None);
    assert_eq!(e.count("auth_failures").await, 24);
}

#[tokio::test]
async fn only_an_explicit_disabled_turns_it_off() {
    let e = env().await;
    e.fails(&alice(), 5, t0()).await;
    let set = |sql: &'static str| sqlx::query(sql).execute(&e.pool);
    set("UPDATE instance_config SET value = 'disabled' WHERE key = 'auth_lockout_enabled'")
        .await
        .unwrap();
    assert_eq!(e.left(&alice(), t0() + secs(10)).await, None);
    set("DELETE FROM instance_config WHERE key = 'auth_lockout_enabled'")
        .await
        .unwrap();
    assert!(e.left(&alice(), t0() + secs(10)).await.is_some());
}

#[tokio::test]
async fn a_clock_moved_back_does_not_stretch_a_lock() {
    let e = env().await;
    e.fails(&alice(), 5, t0()).await;
    let back = t0() - Duration::days(3);
    assert_eq!(e.left(&alice(), back).await, Some(300));
    assert_eq!(e.left(&alice(), back + mins(5)).await, None);
}

#[tokio::test]
async fn after_a_success_a_clock_moved_back_still_locks_after_five() {
    let e = env().await;
    reset_at(&e.pool, &alice(), t0()).await.unwrap();
    let back = t0() - Duration::days(3);
    e.fails(&alice(), 4, back).await;
    assert_eq!(e.left(&alice(), back + secs(4)).await, None);
    e.fail(&alice(), back + secs(4)).await;
    assert_eq!(e.left(&alice(), back + secs(4)).await, Some(300));
}

#[tokio::test]
async fn after_a_lock_a_clock_moved_back_still_locks_after_five() {
    let e = env().await;
    e.fails(&alice(), 5, t0()).await;
    // No lock check in between: the record alone must cope.
    let back = t0() - Duration::days(3);
    e.fails(&alice(), 5, back).await;
    assert_eq!(e.left(&alice(), back + secs(4)).await, Some(600), "level 2");
}

#[tokio::test]
async fn failures_dated_in_the_future_are_ignored() {
    let e = env().await;
    e.fails(&alice(), 4, t0() + Duration::days(1)).await;
    e.fail(&alice(), t0()).await;
    assert_eq!(e.left(&alice(), t0()).await, None);
}

#[tokio::test]
async fn old_rows_are_pruned_for_every_key_alike_and_never_an_active_lock() {
    let e = env().await;
    let unknown = LockKey::unknown(&[7u8; 32]);
    for key in [alice(), unknown] {
        e.fails(&key, 5, t0()).await;
    }
    let bob = LockKey::account("Bob");
    e.fail(&bob, t0() + Duration::days(29)).await;
    assert_eq!(e.count("auth_failures").await, 11, "29 days: all kept");
    assert_eq!(e.count("auth_lockouts").await, 2);

    e.fail(&bob, t0() + Duration::days(31)).await;
    assert_eq!(e.count("auth_failures").await, 2, "Bob's two");
    assert_eq!(e.count("auth_lockouts").await, 0);

    // A lock row with a failure left stays, however old its lock.
    let carol = LockKey::account("Carol");
    e.fails(&carol, 5, t0() + Duration::days(40)).await;
    e.fail(&carol, t0() + Duration::days(60)).await;
    e.fail(&bob, t0() + Duration::days(72)).await;
    assert_eq!(e.count("auth_lockouts").await, 1);

    // An active lock survives a prune that runs during it.
    let dan = LockKey::account("Dan");
    e.fails(&dan, 5, t0() + Duration::days(80)).await;
    e.fail(&bob, t0() + Duration::days(80) + mins(1)).await;
    assert!(e
        .left(&dan, t0() + Duration::days(80) + mins(1))
        .await
        .is_some());
}

#[tokio::test]
async fn parallel_records_lock_exactly_once() {
    let e = env().await;
    let key = alice();
    let all = (0..5).map(|_| record_failure_at(&e.pool, &key, FailureKind::Password, t0()));
    for result in futures_util::future::join_all(all).await {
        result.unwrap();
    }
    let level: i64 = sqlx::query_scalar("SELECT lock_level FROM auth_lockouts")
        .fetch_one(&e.pool)
        .await
        .unwrap();
    assert_eq!(level, 1);
}

/// A refused lock write takes the failure row back with it.
#[tokio::test]
async fn the_count_and_the_lock_are_one_transaction() {
    let e = env().await;
    e.fails(&alice(), 4, t0()).await;
    sqlx::query(
        "CREATE TRIGGER refuse_lock BEFORE INSERT ON auth_lockouts
         BEGIN SELECT RAISE(ABORT, 'refused'); END",
    )
    .execute(&e.pool)
    .await
    .unwrap();
    assert!(
        record_failure_at(&e.pool, &alice(), FailureKind::Password, t0() + secs(4))
            .await
            .is_err()
    );
    assert_eq!(e.count("auth_failures").await, 4);
}

#[tokio::test]
async fn the_name_salt_is_random_per_install_and_then_stable() {
    let first = {
        let e = env().await;
        let a = name_salt(&e.pool).await.unwrap();
        assert_eq!(a, name_salt(&e.pool).await.unwrap());
        assert_eq!(a.len(), kdf::SALT_LEN);
        a
    };
    let e = env().await;
    assert_ne!(first, name_salt(&e.pool).await.unwrap());
}

#[tokio::test]
async fn the_attempt_gate_is_released_on_a_panic_and_on_a_dropped_future() {
    let panicked = tokio::spawn(async {
        let _gate = attempt_gate().await;
        panic!("inside an attempt");
    })
    .await;
    assert!(panicked.is_err());

    let (held_tx, held_rx) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        let _gate = attempt_gate().await;
        held_tx.send(()).ok();
        std::future::pending::<()>().await;
    });
    held_rx.await.unwrap();
    let wait = std::time::Duration::from_millis(50);
    assert!(
        tokio::time::timeout(wait, attempt_gate()).await.is_err(),
        "a held gate makes the next attempt wait"
    );
    task.abort();
    assert!(task.await.is_err());
    tokio::time::timeout(std::time::Duration::from_secs(30), attempt_gate())
        .await
        .expect("released");
}

/// R29-5 (items.id=1047): a successful sign-in resets the lockout while it
/// still holds attempt_gate, so the reset can only clear failures counted
/// before the right password. Played in the order login now uses: right
/// password, reset, gate released; then five wrong guesses lock the key, and
/// that lock stays.
#[tokio::test]
async fn a_lock_written_after_a_sign_in_has_reset_the_lockout_survives() {
    let e = env().await;
    let key = LockKey::account("Alice");
    // Attempt::count reads the wall clock, so the story runs just before it.
    let at = Utc::now() - secs(60);
    let ok = begin_attempt_at(&e.pool, &key, at).await.unwrap();
    ok.discard(&e.pool).await;
    reset_at(&e.pool, &key, at + secs(1)).await.unwrap();
    // The gate is released here; the databases are opened after it.
    for i in 0..5 {
        let a = begin_attempt_at(&e.pool, &key, at + secs(2 + i))
            .await
            .unwrap();
        a.count(&e.pool).await;
    }
    assert!(
        e.left(&key, at + secs(10)).await.is_some(),
        "five wrong guesses after the sign-in lock the key, and nothing resets it"
    );
}

/// R29-5 (items.id=1047), the order in source: in each sign-in success arm
/// (login and login_with_pending_rotation) the lockout is reset before the
/// attempt gate is dropped, and nothing after the drop resets it again.
#[test]
fn login_resets_the_lockout_before_it_releases_the_attempt_gate() {
    let source = include_str!("../commands/auth.rs");
    let arms: Vec<usize> = source
        .match_indices("attempt.discard(")
        .map(|(at, _)| at)
        .filter(|&at| {
            let rest = &source[at..];
            let line_end = rest.find('\n').unwrap();
            let next = rest[line_end + 1..].trim_start();
            next.starts_with("reset_lockout(")
        })
        .collect();
    assert_eq!(arms.len(), 2, "login and login_with_pending_rotation");
    for at in arms {
        let arm = &source[at..];
        let reset = arm.find("reset_lockout(").unwrap();
        let drop_gate = arm.find("drop(gate);").expect("the gate is dropped");
        assert!(reset < drop_gate, "reset before the gate is released");
        let after = &arm[drop_gate..];
        let arm_end = after.find("\n            }\n").unwrap_or(after.len());
        assert!(
            !after[..arm_end].contains("reset_lockout("),
            "no second reset after the gate is released"
        );
    }
}

/// R29-4 (items.id=1047): another connection holding shared.db's write lock
/// (no disk problem at all) is answered as Busy once the busy timeout runs
/// out, not as NotWritten, whose text tells the user to check the disk.
#[tokio::test]
async fn a_busy_shared_db_is_reported_as_busy_not_as_a_disk_that_could_not_be_written() {
    use sqlx::Connection;
    let e = env().await;
    let path = crate::providers::utils::db_path_shared();
    let mut holder = sqlx::SqliteConnection::connect_with(
        &crate::providers::utils::connect_options_unencrypted(&path),
    )
    .await
    .unwrap();
    sqlx::query("BEGIN IMMEDIATE")
        .execute(&mut holder)
        .await
        .unwrap();
    let short = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            crate::providers::utils::connect_options_unencrypted(&path)
                .busy_timeout(std::time::Duration::from_millis(200)),
        )
        .await
        .unwrap();
    let result = begin_attempt_at(&short, &LockKey::account("Alice"), t0()).await;
    sqlx::query("ROLLBACK").execute(&mut holder).await.unwrap();
    drop(e);
    match result {
        Err(BeginError::Busy(detail)) => {
            assert!(
                detail.contains("locked") || detail.contains("busy"),
                "{detail}"
            )
        }
        other => panic!("expected Busy, got {:?}", other.map(|_| "an attempt")),
    }
}

/// R29-4 (items.id=1047): the classification itself. Only SQLite's busy and
/// locked codes and a pool that timed out waiting are Busy; anything else,
/// such as a full disk or an I/O error, stays NotWritten.
#[test]
fn only_busy_locked_and_pool_timeouts_count_as_busy() {
    assert!(is_busy(&sqlx::Error::PoolTimedOut));
    assert!(!is_busy(&sqlx::Error::RowNotFound));
    assert!(!is_busy(&sqlx::Error::Io(std::io::Error::other(
        "disk full"
    ))));
    for code in [5, 6, 261, 517, 262] {
        assert!(sqlite_code_is_busy(code), "{code}");
    }
    for code in [10, 13, 19, 1811, 266, 0] {
        assert!(!sqlite_code_is_busy(code), "{code}");
    }
}
