//! A spare copy of shared.db (items.id=1083). shared.db holds the only wraps of
//! every account's data key: lost or damaged, nobody can sign in, and the app
//! used to look freshly installed.
//!
//! `refresh` writes the whole file to instance/shared.spare.db (the ruling: all
//! of it, so that limits on what a Focus may do come back too). `recover` runs
//! before the migration at startup and uses the spare only when the real file
//! is damaged, missing or has lost its accounts while account folders are
//! there. The damaged file is set aside, never deleted. A spare can be older
//! than the file it replaces, so each account is told to check its settings.

use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Path, PathBuf};

use sqlx::{ConnectOptions, Connection};

use crate::auth::{key_rotation_io as io, keys_salvage};

const SPARE: &str = "shared.spare.db";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Nothing to do.
    Fine,
    /// The spare copy is now shared.db.
    Restored,
    /// Damaged (or without its accounts) and no spare to use.
    DamagedNoSpare,
    /// Gone, account folders are there, and no spare to use.
    MissingNoSpare,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Missing,
    /// Readable, with at least one account.
    WithAccounts,
    NoAccounts,
    Damaged,
    /// Busy, a read error: not judged and not touched.
    Unsure,
}

fn main_path(root: &Path) -> PathBuf {
    root.join("instance").join("shared.db")
}

fn spare_path(root: &Path) -> PathBuf {
    root.join("instance").join(SPARE)
}

fn account_dirs(root: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(root.join("users")) else {
        return Vec::new();
    };
    entries.flatten().map(|e| e.path()).collect()
}

/// Written into an account's folder at each sign-in: the folder is an account.
const SIGNED_IN: &str = "signed_in";

pub fn mark_signed_in(user_id: &str) {
    let Ok(dir) = crate::persistence::path_segment::user_dir(user_id) else {
        return;
    };
    if let Err(e) = std::fs::write(dir.join(SIGNED_IN), b"") {
        log::warn!("shared_spare: couldn't mark an account folder: {e}");
    }
}

/// An account that was signed in at least once: it carries the mark, or (from
/// before the mark) has its keys file, or what is left of one, and a
/// `personas` folder. A creation that stopped has neither, and must not keep a
/// fresh install from creating its account.
fn is_account_folder(dir: &Path) -> bool {
    if dir.join(SIGNED_IN).is_file() {
        return true;
    }
    dir.join("personas").is_dir()
        && std::fs::read_dir(dir).is_ok_and(|entries| {
            entries.flatten().any(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("integration_keys.db")
            })
        })
}

pub fn account_folders_exist(root: &Path) -> bool {
    account_dirs(root).iter().any(|d| is_account_folder(d))
}

fn says_damaged(e: &sqlx::Error) -> bool {
    let text = e.to_string();
    // SQLite: 11 corrupt, 26 not a database.
    text.contains("(code: 11)") || text.contains("(code: 26)") || text.contains("(code: 267)")
}

async fn state_of(path: &Path) -> State {
    match std::fs::metadata(path) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return State::Missing,
        Err(_) => return State::Unsure,
    }
    let judged = async {
        let mut conn = crate::providers::utils::quiet_connect_options()
            .filename(path)
            .create_if_missing(false)
            .connect()
            .await?;
        let rows: Vec<String> = sqlx::query_scalar("PRAGMA quick_check")
            .fetch_all(&mut conn)
            .await?;
        if rows.iter().any(|r| r != "ok") {
            return Ok(State::Damaged);
        }
        let users: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'users'",
        )
        .fetch_one(&mut conn)
        .await?;
        let any = users > 0
            && sqlx::query_scalar::<_, i64>("SELECT count(*) FROM users")
                .fetch_one(&mut conn)
                .await?
                > 0;
        conn.close().await?;
        Ok::<_, sqlx::Error>(if any {
            State::WithAccounts
        } else {
            State::NoAccounts
        })
    };
    match judged.await {
        Ok(state) => state,
        Err(e) if says_damaged(&e) => State::Damaged,
        Err(e) => {
            log::warn!("shared_spare: couldn't check a database: {e}");
            State::Unsure
        }
    }
}

/// The withdrawn shares, one `share_id<TAB>time` a line, beside shared.db. A
/// restore from an older spare applies them again, so that a withdrawal never
/// comes back to life whatever happened to the refresh after it.
const WITHDRAWN: &str = "shared.withdrawn";

static WRITING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The files with a `request` not yet started.
static QUEUED: std::sync::Mutex<BTreeSet<PathBuf>> = std::sync::Mutex::new(BTreeSet::new());

fn queued() -> std::sync::MutexGuard<'static, BTreeSet<PathBuf>> {
    QUEUED.lock().unwrap_or_else(|e| e.into_inner())
}

/// Removes its file from QUEUED, also when the task is dropped unfinished.
struct Queued(PathBuf);

impl Drop for Queued {
    fn drop(&mut self) {
        queued().remove(&self.0);
    }
}

/// The file behind the pool. None for a database in memory.
fn file_of(pool: &sqlx::SqlitePool) -> Option<PathBuf> {
    let file = pool.connect_options().get_filename().to_path_buf();
    file.is_file().then_some(file)
}

/// Write the spare copy from the live pool. Never from a file with no account
/// in it, so that an emptied file does not replace a good spare. A failure
/// keeps the old spare: a damaged file or a full disk is what it is there for.
pub async fn refresh(pool: &sqlx::SqlitePool) {
    let _one = WRITING.lock().await;
    if let Err(e) = write_spare(pool).await {
        log::warn!("shared_spare: couldn't write the spare copy: {e}");
    }
}

/// After a key change the old spare holds a wrap of the old key, under which
/// the account's files no longer open: it is removed if it cannot be replaced.
/// The next startup or sign-in writes one again.
pub async fn refresh_after_key_change(pool: &sqlx::SqlitePool) {
    let _one = WRITING.lock().await;
    let Err(e) = write_spare(pool).await else {
        return;
    };
    log::warn!("shared_spare: couldn't write the spare copy after a key change: {e}");
    let Some(main) = file_of(pool) else {
        return;
    };
    if let Err(e) = io::remove_if_exists(&main.with_file_name(SPARE)) {
        log::warn!("shared_spare: couldn't remove the out-of-date spare copy: {e}");
    }
}

/// `refresh` without waiting for it, for a change that tightens something: the
/// change has happened and answers whatever becomes of the copy. Changes that
/// arrive before the copy is started share it.
pub fn request(pool: &sqlx::SqlitePool) {
    let Some(main) = file_of(pool) else {
        return;
    };
    if !queued().insert(main.clone()) {
        return;
    }
    let waiting = Queued(main);
    let pool = pool.clone();
    tokio::spawn(async move {
        let _one = WRITING.lock().await;
        // Before reading: a change from here on asks for another copy.
        drop(waiting);
        if let Err(e) = write_spare(&pool).await {
            log::warn!("shared_spare: couldn't write the spare copy: {e}");
        }
    });
}

/// Wait until every `request` has been carried out.
#[cfg(test)]
pub(crate) async fn settle() {
    while !queued().is_empty() {
        tokio::task::yield_now().await;
    }
    drop(WRITING.lock().await);
}

/// Record a withdrawn share, before the withdrawal is committed.
pub fn record_withdrawal(pool: &sqlx::SqlitePool, share_id: &str, at: &str) -> std::io::Result<()> {
    let Some(main) = file_of(pool) else {
        return Ok(());
    };
    let mut list = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(main.with_file_name(WITHDRAWN))?;
    writeln!(list, "{share_id}\t{at}")?;
    list.sync_all()
}

/// Withdraw again, in the database at `path`, whatever was withdrawn.
async fn withdraw_again(root: &Path, path: &Path) -> std::io::Result<()> {
    let list = match std::fs::read_to_string(root.join("instance").join(WITHDRAWN)) {
        Ok(list) => list,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let failed = |e: sqlx::Error| std::io::Error::other(e.to_string());
    let mut conn = crate::providers::utils::quiet_connect_options()
        .filename(path)
        .create_if_missing(false)
        .connect()
        .await
        .map_err(failed)?;
    // Only an accepted share can be withdrawn, and only those are swept for
    // the withdrawal: a copy from before the accept says so again.
    for (share_id, at) in list.lines().filter_map(|l| l.split_once('\t')) {
        sqlx::query(
            "UPDATE pending_persona_shares SET revoked_at = ?, status = 'accepted'
             WHERE id = ? AND share_type = 'view_only' AND revoked_at IS NULL",
        )
        .bind(at)
        .bind(share_id)
        .execute(&mut conn)
        .await
        .map_err(failed)?;
    }
    conn.close().await.map_err(failed)
}

async fn write_spare(
    pool: &sqlx::SqlitePool,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let Some(main) = file_of(pool) else {
        return Ok(());
    };
    let mut conn = pool.acquire().await?;
    let any: Option<i64> = sqlx::query_scalar("SELECT 1 FROM users LIMIT 1")
        .fetch_optional(&mut *conn)
        .await?;
    if any.is_none() {
        return Ok(());
    }
    let tmp = main.with_file_name("shared.spare.tmp");
    io::remove_if_exists(&tmp)?;
    sqlx::query("VACUUM INTO ?")
        .bind(tmp.to_string_lossy().into_owned())
        .execute(&mut *conn)
        .await?;
    // VACUUM does not report every kind of damage: the copy is judged before it
    // takes the good one's place.
    if state_of(&tmp).await != State::WithAccounts {
        io::remove_if_exists(&tmp)?;
        return Err("the new copy did not pass its check".into());
    }
    // No more readable than the file it copies.
    std::fs::set_permissions(&tmp, std::fs::metadata(&main)?.permissions())?;
    std::fs::OpenOptions::new()
        .write(true)
        .open(&tmp)?
        .sync_all()?;
    std::fs::rename(&tmp, main.with_file_name(SPARE))?;
    Ok(())
}

/// Run before shared.db is migrated or opened.
pub async fn recover(root: &Path) -> std::io::Result<Outcome> {
    let main = main_path(root);
    let state = state_of(&main).await;
    let folders = account_folders_exist(root);
    let lost = match state {
        State::WithAccounts | State::Unsure => false,
        State::NoAccounts | State::Missing => folders,
        State::Damaged => true,
    };
    if !lost {
        return Ok(Outcome::Fine);
    }
    let spare = spare_path(root);
    if state_of(&spare).await != State::WithAccounts {
        return Ok(if state == State::Missing {
            Outcome::MissingNoSpare
        } else {
            Outcome::DamagedNoSpare
        });
    }
    let tmp = root.join("instance").join("shared.restore.tmp");
    std::fs::copy(&spare, &tmp)?;
    // On the copy, so that it never takes the file's place without them.
    withdraw_again(root, &tmp).await?;
    if state == State::Missing {
        // Sidecars of a file that is gone must not meet the copy.
        let aside = io::aside_path(&main, 0);
        for suffix in ["-wal", "-shm", "-journal"] {
            let mut from = main.as_os_str().to_owned();
            from.push(suffix);
            let mut to = aside.as_os_str().to_owned();
            to.push(suffix);
            if Path::new(&from).exists() {
                std::fs::rename(&from, &to)?;
            }
        }
    } else {
        io::set_aside(&main, 0)?;
    }
    std::fs::rename(&tmp, &main)?;
    for dir in account_dirs(root) {
        if is_account_folder(&dir) {
            keys_salvage::add_notice(&dir, &["main_restored"])?;
        }
    }
    log::warn!("shared_spare: shared.db was replaced by its spare copy");
    Ok(Outcome::Restored)
}

#[cfg(test)]
#[path = "shared_spare_tests.rs"]
mod tests;
