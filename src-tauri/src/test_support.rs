// src-tauri/src/test_support.rs
//
// Shared test-only infrastructure (items.id=205, 2026-08-01).
//
// ROOT CAUSE THIS FIXES: providers::utils, auth::user_store, and
// commands::auth each independently declared their own `static ENV_MUTEX:
// Mutex<()>` to serialize tests that mutate the process-global QR_DATA_ROOT
// env var. These were three textually-identical but STRUCTURALLY
// INDEPENDENT statics -- same name, same type, zero shared identity. Under
// cargo test's default parallel execution, a test in one module could
// freely interleave QR_DATA_ROOT mutations with a test in another module,
// since neither module's mutex had any awareness of the other's existence.
// Confirmed this session: the full suite failed 15 tests when run in
// parallel, and passed 438/438 when forced serial via --test-threads=1 --
// that gap is the signature of exactly this race, not a logic bug in any
// of the tests or the code they exercise.
//
// FIX: one true mutex, here, imported by every module that needs to
// serialize QR_DATA_ROOT-mutating tests, rather than three independent
// copies of the same pattern.

// tokio::sync::Mutex, not std::sync::Mutex: every setup() helper that uses
// this holds the guard across .await (often for the whole test, via a
// TestEnv field) by design -- that's what serializes the race described
// above -- and a std::sync::MutexGuard held across .await is exactly what
// clippy's await_holding_lock lint (correctly) flags. Same reasoning as
// auth::registry::UnlockedKey's registry Mutex.
#[cfg(test)]
pub static ENV_MUTEX: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

// ---------------------------------------------------------------------------
// KeyRegistry test harness (items.id=268)
//
// SAME ROOT CAUSE AS ABOVE, caught before it spread further: qr_hosted.rs and
// system.rs had each independently written a byte-identical
// mock_app_with_registry()/populate_registry() pair for standing up a
// KeyRegistry-backed #[tauri::command] test. items.id=268 added
// key_registry: State<'_, KeyRegistry> to four more command modules
// (persona.rs, library.rs, messages.rs, consent.rs) that need the exact
// same harness -- rather than let that become a fifth/sixth/seventh
// textually-identical copy, it's promoted here once, matching the ENV_MUTEX
// precedent above.
// ---------------------------------------------------------------------------

/// `pool` (items.id=483): every command module using this harness now runs
/// against a real shared.db SqlitePool, same as the production Tauri
/// builder's own `.manage(pool)` in main.rs -- a command that touches
/// shared.db via `State<sqlx::SqlitePool>` needs one managed here too, or
/// `app.state::<sqlx::SqlitePool>()` panics. Callers whose commands never
/// touch shared.db still pass one (their own setup()'s pool, even against a
/// tempdir that never ran migrate_shared_db) -- unused by those commands,
/// harmless, and keeps this harness single-shaped rather than forking a
/// second pool-less variant.
#[cfg(test)]
pub fn mock_app_with_registry(pool: sqlx::SqlitePool) -> tauri::App<tauri::test::MockRuntime> {
    use tauri::Manager;

    let app = tauri::test::mock_app();
    app.manage(crate::auth::registry::KeyRegistry::default());
    app.manage(crate::api_chat::review::ReviewRegistry::default());
    app.manage(pool);
    app
}

/// items.id=742 rider U3: close a fixture's shared.db pool when the fixture is
/// dropped. A Tauri mock app keeps the state it manages, and so its clone of the
/// pool and every connection the pool holds open, alive after the app itself is
/// dropped (Duet handoff 19 task 144's probe), so without this each fixture of a
/// module that hands its pool to a mock app leaves its SQLite connections (one
/// sqlx worker thread and up to three descriptors each) open for the rest of the
/// test binary. Closing any clone closes the pool for every clone.
///
/// LIMIT (items.id=685 found it): a dropped `PoolConnection` goes back to the
/// pool in a task sqlx spawns on the runtime that dropped it. A current-thread
/// test runtime cannot run that task while this function blocks its thread, so
/// that connection is not closed until the runtime goes away. A test that counts
/// what is left calls [`connections_returned`] first.
///
/// Runs on a thread of its own with its own runtime, so it works from a sync
/// Drop whatever runtime (or none) the dropping test runs on. Waits at most
/// `CLOSE_WAIT` for connections still checked out (a task a test left running
/// may hold one); the pool is closed either way and such a connection is closed
/// when it is given back.
#[cfg(test)]
pub fn close_pool_on_drop(pool: &sqlx::SqlitePool) {
    const CLOSE_WAIT: std::time::Duration = std::time::Duration::from_secs(5);
    let pool = pool.clone();
    let closer = std::thread::Builder::new()
        .name("qr-fixture-close".to_owned())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("a runtime to close the fixture pool");
            // The timer is made inside the runtime: it needs its reactor.
            let closed = rt.block_on(async { tokio::time::timeout(CLOSE_WAIT, pool.close()).await });
            if closed.is_err() {
                eprintln!(
                    "test_support::close_pool_on_drop: a connection was still in use after {CLOSE_WAIT:?}"
                );
            }
        })
        .expect("a thread to close the fixture pool");
    let _ = closer.join();
}

/// Lets the current runtime run until every connection of `pool` is back in it
/// (see the LIMIT on [`close_pool_on_drop`]). False if one is still out after
/// about two seconds. Only for an open pool: `close` leaves `num_idle` stale.
#[cfg(test)]
pub async fn connections_returned(pool: &sqlx::SqlitePool) -> bool {
    for _ in 0..2000 {
        if pool.num_idle() == pool.size() as usize {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    false
}

/// The fixture's connection threads, by the name prefix its connect options
/// gave them (`SqliteConnectOptions::thread_name`), counted from /proc/self/task.
/// Linux only: elsewhere 0, and the guard tests that read it are Linux only.
/// Thread names are cut at 15 bytes by the kernel, so the prefix must be short.
#[cfg(test)]
pub fn threads_named(prefix: &str) -> usize {
    let Ok(tasks) = std::fs::read_dir("/proc/self/task") else {
        return 0;
    };
    tasks
        .filter_map(|t| std::fs::read_to_string(t.ok()?.path().join("comm")).ok())
        .filter(|comm| comm.starts_with(prefix))
        .count()
}

/// The process's open descriptors on files under `dir` (deleted ones included:
/// the link then ends in " (deleted)"), from /proc/self/fd. Linux only.
#[cfg(test)]
pub fn descriptors_under(dir: &std::path::Path) -> usize {
    let Ok(fds) = std::fs::read_dir("/proc/self/fd") else {
        return 0;
    };
    let dir = dir.to_string_lossy().into_owned();
    fds.filter_map(|fd| std::fs::read_link(fd.ok()?.path()).ok())
        .filter(|target| target.to_string_lossy().starts_with(&dir))
        .count()
}

/// Waits up to two seconds for `done` to hold (a closed connection's worker
/// thread exits just after it answers the close).
#[cfg(test)]
pub fn settles(done: impl Fn() -> bool) -> bool {
    for _ in 0..40 {
        if done() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    done()
}

/// Populates an already-managed KeyRegistry. Separate from
/// mock_app_with_registry() (which only constructs the app) because
/// populating requires an .await, and #[tokio::test] already runs in a
/// Tokio runtime: tauri::async_runtime::block_on inside that context panics
/// ("cannot start a runtime from within a runtime") -- see qr_hosted.rs's
/// original version of this comment for the full history.
#[cfg(test)]
pub async fn populate_registry(
    registry: &tauri::State<'_, crate::auth::registry::KeyRegistry>,
    user_id: &str,
    master_key: [u8; crate::auth::kdf::MASTER_KEY_LEN],
) {
    let (sharing_private_key, _) =
        crate::auth::sharing_keypair::derive_sharing_keypair(&master_key, user_id, 1);
    registry
        .replace(crate::auth::registry::UnlockedKey {
            user_id: user_id.to_owned(),
            data_key: master_key,
            key_epoch: 1,
            sharing_private_key: sharing_private_key.to_bytes(),
            unlocked_at: crate::providers::utils::now(),
        })
        .await;
}

/// Inserts a bare Persona anchor row into shared.db: the id and creation time
/// are all shared.db holds about a Persona now (items.id=661). For fixtures
/// that need the foreign-key target but no name. A fixture that needs a name
/// creates the Persona with persona_store::create_persona.
#[cfg(test)]
pub async fn insert_persona_anchor(pool: &sqlx::SqlitePool, persona_id: &str) {
    sqlx::query("INSERT INTO personas (id, created_at) VALUES (?, '2026-01-01T00:00:00Z')")
        .bind(persona_id)
        .execute(pool)
        .await
        .expect("persona anchor row");
}

#[cfg(test)]
/// items.id=638: makes `user_id` a member of `persona_id` in shared.db (the
/// users, personas and user_personas rows, each only if missing), for a
/// fixture that calls a command which now checks Persona ownership.
pub async fn grant_persona(pool: &sqlx::SqlitePool, user_id: &str, persona_id: &str) {
    sqlx::query(
        "INSERT OR IGNORE INTO users (id, display_name, created_at) \
         VALUES (?, ?, '2026-01-01T00:00:00Z')",
    )
    .bind(user_id)
    .bind(format!("fixture {user_id}"))
    .execute(pool)
    .await
    .expect("fixture user row");
    sqlx::query(
        "INSERT OR IGNORE INTO personas (id, created_at) VALUES (?, '2026-01-01T00:00:00Z')",
    )
    .bind(persona_id)
    .execute(pool)
    .await
    .expect("fixture persona row");
    sqlx::query(
        "INSERT OR IGNORE INTO user_personas (user_id, persona_id, joined_at) \
         VALUES (?, ?, '2026-01-01T00:00:00Z')",
    )
    .bind(user_id)
    .bind(persona_id)
    .execute(pool)
    .await
    .expect("fixture membership row");
}

#[cfg(test)]
/// items.id=638: an in-memory shared.db stand-in holding only the membership
/// tables, with `user_id` a member of `persona_id`, for a command test that
/// needs nothing else from shared.db.
pub async fn memory_pool_with_persona(user_id: &str, persona_id: &str) -> sqlx::SqlitePool {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .expect("in-memory pool");
    for ddl in [
        "CREATE TABLE users (id TEXT PRIMARY KEY, display_name TEXT NOT NULL, created_at TEXT NOT NULL)",
        "CREATE TABLE personas (id TEXT PRIMARY KEY, created_at TEXT NOT NULL)",
        "CREATE TABLE user_personas (user_id TEXT NOT NULL, persona_id TEXT NOT NULL, \
         joined_at TEXT NOT NULL, PRIMARY KEY (user_id, persona_id))",
    ] {
        sqlx::query(ddl).execute(&pool).await.expect("membership table");
    }
    grant_persona(&pool, user_id, persona_id).await;
    pool
}

// ---------------------------------------------------------------------------
// Child-process helpers for the Ollama sidecar tests (items.id=668)
//
// Every test that spawns a child owns it through a `ChildGuard`, so a failed
// assertion cannot leave a process behind. The guard only ever signals the
// child it wraps (and, for a group leader the test itself created, that
// group): no test signals a pid it did not spawn.
// ---------------------------------------------------------------------------

#[cfg(all(test, unix))]
pub mod procs {
    use std::os::unix::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};

    /// Writes an executable file for a test to start. A child process does the
    /// writing, never this one (items.id=1101): another test thread that forks
    /// while this process has a program open for writing hands the descriptor
    /// to its child until that child's exec, and starting the program in that
    /// window fails with ETXTBSY ("text file busy").
    pub fn write_executable(dst: &Path, contents: impl AsRef<[u8]>) {
        use std::io::Write;
        let mut writer = Command::new("/bin/sh")
            .args(["-c", r#"cat > "$1""#, "sh"])
            .arg(dst)
            .stdin(Stdio::piped())
            .spawn()
            .expect("run /bin/sh");
        writer
            .stdin
            .take()
            .expect("piped stdin")
            .write_all(contents.as_ref())
            .expect("feed the writer");
        let status = writer.wait().expect("wait for the writer");
        assert!(status.success(), "could not write {dst:?}: {status}");
        make_executable(dst);
    }

    /// Copies an executable for a test to start, with `cp` for the reason given
    /// on [`write_executable`].
    pub fn copy_executable(src: impl AsRef<Path>, dst: &Path) {
        let src = src.as_ref();
        let status = Command::new("cp")
            .arg(src)
            .arg(dst)
            .status()
            .expect("run `cp`");
        assert!(
            status.success(),
            "could not copy {src:?} to {dst:?}: {status}"
        );
        make_executable(dst);
    }

    fn make_executable(path: &Path) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
            .unwrap_or_else(|e| panic!("could not make {path:?} executable: {e}"));
    }

    /// A copy of the system executable `system_exe` under the file name
    /// `name` in `dir`. Not for `sleep` or `sh`: Apple silicon kills a copy of
    /// a system binary as it starts (see [`named_sleeper`]).
    #[cfg(target_os = "linux")]
    pub fn named_copy(dir: &Path, system_exe: &str, name: &str) -> PathBuf {
        let dst = dir.join(name);
        copy_executable(system_exe, &dst);
        dst
    }

    /// Sleeps for the number of seconds in its first argument, or an hour if
    /// that is not a number, whatever else it is given. With
    /// `QR_SLEEPER_READY` set it first prints `ready`, see [`spawn_ready`].
    const SLEEPER_C: &str = r#"
#include <stdio.h>
#include <stdlib.h>
#include <unistd.h>
int main(int argc, char **argv) {
    if (getenv("QR_SLEEPER_READY")) {
        puts("ready");
        fflush(stdout);
    }
    unsigned left = argc > 1 ? (unsigned)strtoul(argv[1], 0, 10) : 0;
    for (left = left ? left : 3600; left;)
        left = sleep(left);
    return 0;
}
"#;

    /// A long-lived program under the file name `name` in `dir`. A shebang
    /// script would show its interpreter as the process's exe, so ownership
    /// tests that depend on the exe file name (`qr-ollama`, `llama-server`,
    /// ...) need a real binary under that name. It is compiled here, with `cc`,
    /// because a copy of `/bin/sleep` or `/bin/sh` does not run on Apple
    /// silicon (items.id=700).
    pub fn named_sleeper(dir: &Path, name: &str) -> PathBuf {
        static BINARY: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
        let binary = BINARY.get_or_init(|| {
            let build = tempfile::tempdir().expect("tempdir for the sleeper");
            let (source, out) = (build.path().join("sleeper.c"), build.path().join("sleeper"));
            std::fs::write(&source, SLEEPER_C).expect("write sleeper.c");
            let status = Command::new("cc")
                .arg("-o")
                .arg(&out)
                .arg(&source)
                .status()
                .expect("run `cc`");
            assert!(status.success(), "cc failed on the sleeper: {status}");
            std::fs::read(&out).expect("read the sleeper")
        });
        let dst = dir.join(name);
        write_executable(&dst, binary);
        dst
    }

    /// Spawns a [`named_sleeper`] program and returns once it is running its
    /// own code: a test must not take a process that was killed at launch for
    /// one that was spared, or for one the code under test killed.
    pub fn spawn_ready(cmd: &mut Command) -> Child {
        use std::io::BufRead;
        cmd.env("QR_SLEEPER_READY", "1").stdout(Stdio::piped());
        let mut child = cmd.spawn().expect("failed to spawn test child");
        let mut line = String::new();
        std::io::BufReader::new(child.stdout.take().expect("piped stdout"))
            .read_line(&mut line)
            .expect("read from the test child");
        if line != "ready\n" {
            let _ = child.kill();
            panic!("the test child died at launch: {:?}", child.wait());
        }
        child
    }

    /// Kills (and reaps) the wrapped child on drop. When the child is a
    /// process-group leader the test created itself, the group is killed
    /// first, while the leader is still unreaped (an unreaped pid cannot be
    /// recycled), so a member that outlived it cannot leak either.
    pub struct ChildGuard {
        child: Option<Child>,
        leads_own_group: bool,
    }

    impl ChildGuard {
        pub fn new(child: Child) -> Self {
            Self {
                child: Some(child),
                leads_own_group: false,
            }
        }

        /// For a child spawned with `process_group(0)` by the test.
        pub fn group_leader(child: Child) -> Self {
            Self {
                child: Some(child),
                leads_own_group: true,
            }
        }

        pub fn id(&self) -> u32 {
            self.child.as_ref().expect("child already reaped").id()
        }

        /// SIGKILL this child alone and reap it.
        pub fn kill_and_wait(&mut self) {
            if let Some(mut c) = self.child.take() {
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }

    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(mut c) = self.child.take() {
                if self.leads_own_group {
                    let pgid = c.id() as libc::pid_t;
                    let own = unsafe { libc::getpgid(0) };
                    if pgid > 1 && pgid != own {
                        unsafe {
                            libc::kill(-pgid, libc::SIGKILL);
                        }
                    }
                }
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }

    /// A running process whose exe is `program` (from [`named_sleeper`]), in
    /// process group `group` (`0` starts a
    /// new one, a positive pgid joins it). `extra_env` is added to its
    /// environment. One process, no children of its own.
    pub fn spawn_sleep_stub(
        program: &Path,
        group: libc::pid_t,
        extra_env: &[(&str, &str)],
    ) -> ChildGuard {
        let mut cmd = Command::new(program);
        cmd.arg("3600").stdin(Stdio::null());
        cmd.process_group(group);
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let child = spawn_ready(&mut cmd);
        if group == 0 {
            ChildGuard::group_leader(child)
        } else {
            ChildGuard::new(child)
        }
    }

    pub fn start_time_of(pid: u32) -> u64 {
        use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
        let mut sys = System::new();
        sys.refresh_processes_specifics(
            ProcessesToUpdate::Some(&[Pid::from_u32(pid)]),
            true,
            ProcessRefreshKind::everything(),
        );
        sys.process(Pid::from_u32(pid))
            .unwrap_or_else(|| panic!("pid {pid} not found"))
            .start_time()
    }

    /// The pid of a process that has already exited and been reaped: a
    /// stand-in for a dead owner or leader.
    pub fn dead_pid() -> u32 {
        let mut child = Command::new("true").spawn().expect("spawn `true`");
        let pid = child.id();
        let _ = child.wait();
        pid
    }

    /// Whether `pid` is gone, or only a zombie awaiting its parent's reap.
    pub fn is_effectively_dead(pid: u32) -> bool {
        use sysinfo::{Pid, ProcessRefreshKind, ProcessStatus, ProcessesToUpdate, System};
        let mut sys = System::new();
        sys.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            ProcessRefreshKind::everything(),
        );
        sys.process(Pid::from_u32(pid))
            .map(|p| p.status() == ProcessStatus::Zombie)
            .unwrap_or(true)
    }
}

/// Serializes on `ENV_MUTEX` (the caller holds it) and points `QR_DATA_ROOT`
/// at a scratch directory for as long as it lives, so a test that reads or
/// writes the sidecar pidfile can never touch a real one. Restores the
/// previous value on drop, including on a failed assertion.
#[cfg(test)]
pub struct DataRoot {
    saved: Option<String>,
    tmp: tempfile::TempDir,
}

#[cfg(test)]
impl DataRoot {
    pub fn isolated() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let saved = std::env::var("QR_DATA_ROOT").ok();
        std::env::set_var("QR_DATA_ROOT", tmp.path());
        Self { saved, tmp }
    }

    pub fn path(&self) -> &std::path::Path {
        self.tmp.path()
    }
}

#[cfg(test)]
impl Drop for DataRoot {
    fn drop(&mut self) {
        match &self.saved {
            Some(v) => std::env::set_var("QR_DATA_ROOT", v),
            None => std::env::remove_var("QR_DATA_ROOT"),
        }
    }
}

/// SIGKILLs a process group on drop, but refuses pgid <= 1 and this process's
/// own group. For a group the test created itself through the code under
/// test (a sidecar start), where the test has no `Child` of its own to wrap.
#[cfg(all(test, unix))]
pub struct KillGroupOnDrop(pub libc::pid_t);

#[cfg(all(test, unix))]
impl Drop for KillGroupOnDrop {
    fn drop(&mut self) {
        let own = unsafe { libc::getpgid(0) };
        if self.0 > 1 && self.0 != own {
            unsafe {
                libc::kill(-self.0, libc::SIGKILL);
            }
        }
    }
}

/// items.id=891: add a Focus-OWNED entity with one fact to a Persona's real
/// personal.db, for the tests that prove an owned entity never leaves its
/// Focus. Returns the entity id. The fact value is the distinctive text the
/// callers search the other side for.
#[cfg(test)]
pub async fn add_owned_entity_with_fact(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    owner_focus: &str,
    name: &str,
    field: &str,
    value: &str,
) -> String {
    let mut conn =
        crate::persistence::personal_store::open_personal_db(user_id, persona_id, key_hex)
            .await
            .expect("open personal.db");
    let id = crate::persistence::entity_store::create_owned_entity_conn(
        &mut conn,
        owner_focus,
        "focus_subject",
        name,
        &[],
        None,
    )
    .await
    .expect("create owned entity");
    crate::persistence::personal_store::create_entity_fact_with_provenance_conn(
        &mut conn,
        Some(id.as_str()),
        field,
        value,
        "personal",
        "test",
        persona_id,
        false,
        None,
        None,
    )
    .await
    .expect("create owned fact");
    id
}

/// A path as a `/`-separated string. The source scans compare paths as text, and on
/// Windows an unnormalised path carries backslashes: a scan then fails, or skips and
/// allows nothing it names (items.id=700).
#[cfg(test)]
pub fn slashed(path: impl AsRef<std::path::Path>) -> String {
    path.as_ref().to_string_lossy().replace('\\', "/")
}

/// Captures every `log` record emitted in this test process, so a test can
/// search them for what must never be logged. Installed at most once.
pub(crate) struct CaptureLogger;
pub(crate) static CAPTURED_LOGS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
impl log::Log for CaptureLogger {
    fn enabled(&self, _: &log::Metadata) -> bool {
        true
    }
    fn log(&self, record: &log::Record) {
        CAPTURED_LOGS
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(format!("{}", record.args()));
    }
    fn flush(&self) {}
}

/// For the scans that read what a registered command does from its own text:
/// `command`, and for a command that is only the crisis wrapper around
/// `<name>_body` (commands/crisis_refusal.rs, which pins that shape), that body
/// after it. The signature stays first.
#[cfg(test)]
pub(crate) fn with_wrapped_body(file: &str, name: &str, command: &str) -> String {
    if !command.contains("with_crisis_block(") {
        return command.to_owned();
    }
    let start = file
        .find(&format!("\nasync fn {name}_body("))
        .unwrap_or_else(|| panic!("{name} wraps a body that is not in its file"));
    let body = &file[start..];
    let end = body.find("\n}\n").expect("end of the body");
    format!("{command}{}", &body[..end])
}
