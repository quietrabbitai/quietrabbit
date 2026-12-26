//! Windows ownership of QR's own Ollama sidecar and its runners (items.id=1045,
//! decisions.id=999): one Job Object per start. Windows builds only, where the
//! crate also knows this module as `ollama_ownership` (see `lib.rs`), so the
//! sidecar code calls both platforms' ownership by one name.
//!
//! # What QR will terminate
//! Its own job and nothing else. `serve` is created suspended, put into a new
//! job and only then resumed, so every process it ever starts is in that job
//! from its first instruction. A process QR did not start cannot be in it,
//! which makes membership the whole ownership proof: there is no name match, no
//! pidfile and no reclaim. A job member with an unexpected executable name is
//! logged and terminated with the rest.
//!
//! # A QR that dies
//! The job is set to kill on close and its handle is not inheritable, so when
//! this process ends for any reason (a crash, End task, `TerminateProcess`) the
//! kernel closes the last handle and ends the whole tree. That is why nothing
//! is left for a later start to reclaim.
//!
//! # Ollama's own job
//! Ollama 0.40.19 puts each model runner into a job of its own
//! (`llm/runner_job_windows.go`) and kills the runner if that fails. That job
//! nests inside this one, which therefore sets no limit other than kill on
//! close: UI limits would make nesting fail. GPU discovery runners are not put
//! into Ollama's job; this one holds them.
//!
//! There is no graceful stop: `TerminateJobObject` ends the processes at once.

use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
use windows_sys::Win32::Foundation::{
    ERROR_INSUFFICIENT_BUFFER, ERROR_MORE_DATA, HANDLE, INVALID_HANDLE_VALUE, NO_ERROR,
};
use windows_sys::Win32::NetworkManagement::IpHelper::{
    GetExtendedTcpTable, MIB_TCP6ROW_OWNER_PID, MIB_TCP6TABLE_OWNER_PID, MIB_TCPROW_OWNER_PID,
    MIB_TCPTABLE_OWNER_PID, MIB_TCP_STATE_ESTAB, TCP_TABLE_CLASS, TCP_TABLE_OWNER_PID_CONNECTIONS,
    TCP_TABLE_OWNER_PID_LISTENER,
};
use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectBasicProcessIdList,
    JobObjectExtendedLimitInformation, QueryInformationJobObject, SetInformationJobObject,
    TerminateJobObject, JOBOBJECT_BASIC_PROCESS_ID_LIST, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows_sys::Win32::System::Threading::{
    OpenThread, ResumeThread, CREATE_NO_WINDOW, CREATE_SUSPENDED, THREAD_SUSPEND_RESUME,
};

pub use crate::ollama_members::member_is_provable;

// ---------------------------------------------------------------------------
// The job
// ---------------------------------------------------------------------------

struct Job {
    /// Closed when the last [`SidecarGroup`] is dropped, which ends every
    /// process still in the job.
    handle: OwnedHandle,
    /// The `serve` process the job was made for.
    leader: u32,
}

/// The handle of one sidecar start and everything it spawned: a Job Object
/// here, a process group on unix (`ollama_ownership`).
#[derive(Clone)]
pub struct SidecarGroup(Arc<Job>);

impl SidecarGroup {
    fn job(&self) -> HANDLE {
        self.0.handle.as_raw_handle()
    }
}

/// An unnamed, non-inheritable job that kills its processes when closed.
fn create_job() -> io::Result<OwnedHandle> {
    // SAFETY: null security attributes (a non-inheritable handle) and no name.
    let raw = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if raw.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw` is a handle this function just created and owns.
    let job = unsafe { OwnedHandle::from_raw_handle(raw) };

    // SAFETY: an all-zero JOBOBJECT_EXTENDED_LIMIT_INFORMATION means no limit.
    let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: the pointer and length describe `limits`, which outlives the call.
    let ok = unsafe {
        SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            std::ptr::from_ref(&limits).cast(),
            std::mem::size_of_val(&limits) as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(job)
}

/// Kills and reaps a child that is not going to be used.
fn discard(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// Spawns `cmd` suspended, with no console window, and puts it into `job`. A
/// child that cannot be put into the job is killed before it runs.
fn start_suspended_in(cmd: &mut Command, job: HANDLE) -> io::Result<Child> {
    cmd.creation_flags(CREATE_SUSPENDED | CREATE_NO_WINDOW);
    let mut child = cmd.spawn()?;
    // SAFETY: both handles are open for the duration of the call.
    let ok = unsafe { AssignProcessToJobObject(job, child.as_raw_handle()) };
    if ok == 0 {
        let error = io::Error::last_os_error();
        discard(&mut child);
        return Err(io::Error::other(format!(
            "could not put the process into its job: {error}"
        )));
    }
    Ok(child)
}

/// Resumes the threads of a process created suspended. `std` gives no handle to
/// the main thread, so it is found in a snapshot of all threads.
pub(crate) fn resume(pid: u32) -> io::Result<()> {
    // SAFETY: no pointer arguments.
    let raw = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if raw == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw` is a handle this function just created and owns.
    let snapshot = unsafe { OwnedHandle::from_raw_handle(raw) };

    // SAFETY: THREADENTRY32 is plain data; dwSize is set before use.
    let mut entry: THREADENTRY32 = unsafe { std::mem::zeroed() };
    entry.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
    let mut resumed = false;
    // SAFETY: the snapshot is open and `entry` is writable.
    let mut more = unsafe { Thread32First(snapshot.as_raw_handle(), &mut entry) };
    while more != 0 {
        if entry.th32OwnerProcessID == pid {
            // SAFETY: no pointer arguments.
            let raw = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID) };
            if raw.is_null() {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: `raw` is a handle this function just opened and owns.
            let thread = unsafe { OwnedHandle::from_raw_handle(raw) };
            // SAFETY: the thread handle is open.
            let previous = unsafe { ResumeThread(thread.as_raw_handle()) };
            if previous == u32::MAX {
                return Err(io::Error::last_os_error());
            }
            resumed |= previous > 0;
        }
        // SAFETY: as for Thread32First.
        more = unsafe { Thread32Next(snapshot.as_raw_handle(), &mut entry) };
    }
    if !resumed {
        return Err(io::Error::other("found no suspended thread to resume"));
    }
    Ok(())
}

/// Starts `cmd` as the first process of a new job. It runs only after it is in
/// the job; if any step fails nothing is left running.
pub(crate) fn spawn_in_new_job(cmd: &mut Command) -> io::Result<(Child, SidecarGroup)> {
    let job = create_job()?;
    let mut child = start_suspended_in(cmd, job.as_raw_handle())?;
    if let Err(e) = resume(child.id()) {
        discard(&mut child);
        return Err(e);
    }
    let group = SidecarGroup(Arc::new(Job {
        handle: job,
        leader: child.id(),
    }));
    Ok((child, group))
}

/// The pids of the processes running in the job.
fn members(job: HANDLE) -> io::Result<Vec<u32>> {
    // The list is a header of two u32 followed by usize pids: a usize buffer
    // is aligned for it, and its first element holds the header on 64 bit.
    let mut room = 64usize;
    loop {
        let mut buffer = vec![0usize; room + 1];
        // SAFETY: the pointer and length describe `buffer`.
        let ok = unsafe {
            QueryInformationJobObject(
                job,
                JobObjectBasicProcessIdList,
                buffer.as_mut_ptr().cast(),
                std::mem::size_of_val(buffer.as_slice()) as u32,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(ERROR_MORE_DATA as i32) && room < (1 << 16) {
                room *= 4;
                continue;
            }
            return Err(error);
        }
        let list = buffer.as_ptr().cast::<JOBOBJECT_BASIC_PROCESS_ID_LIST>();
        // SAFETY: the call filled the header, and `NumberOfProcessIdsInList`
        // pids follow it inside `buffer`.
        let ids = unsafe {
            std::slice::from_raw_parts(
                std::ptr::addr_of!((*list).ProcessIdList).cast::<usize>(),
                (*list).NumberOfProcessIdsInList as usize,
            )
        };
        return Ok(ids.iter().map(|&pid| pid as u32).collect());
    }
}

/// Logs the members not named like the sidecar or a runner. They are in QR's
/// job, so something QR started made them; they are terminated with the rest.
fn log_unexpected(ids: &[u32]) {
    let pids: Vec<Pid> = ids.iter().map(|&pid| Pid::from_u32(pid)).collect();
    let mut sys = System::new();
    sys.refresh_processes_specifics(
        ProcessesToUpdate::Some(&pids),
        true,
        ProcessRefreshKind::everything(),
    );
    for pid in pids {
        let exe = sys.process(pid).and_then(|p| p.exe());
        if !member_is_provable(exe) {
            log::info!(
                "ollama_job: ending a job member that is not the sidecar or a runner: pid {} ({})",
                pid.as_u32(),
                exe.and_then(Path::file_name)
                    .map_or_else(|| "?".into(), |n| n.to_string_lossy().into_owned())
            );
        }
    }
}

// ---------------------------------------------------------------------------
// The interface shared with `ollama_ownership`
// ---------------------------------------------------------------------------

/// What [`kill_process_group`] did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GroupKill {
    /// Processes that were in the job when it was terminated.
    pub signalled: usize,
    /// Processes still in the job afterwards.
    pub survivors: usize,
}

/// How often, and how many times, the job is checked after terminating it.
const EXIT_POLL: Duration = Duration::from_millis(50);
const EXIT_POLLS: u32 = 40;

/// Terminates the job. `None` when it was already empty.
fn terminate(group: &SidecarGroup) -> Option<usize> {
    let ids = match members(group.job()) {
        Ok(ids) if ids.is_empty() => return None,
        Ok(ids) => ids,
        Err(e) => {
            log::warn!("ollama_job: could not list the job's processes: {e}");
            Vec::new()
        }
    };
    log_unexpected(&ids);
    // SAFETY: the job handle is open.
    if unsafe { TerminateJobObject(group.job(), 1) } == 0 {
        log::warn!(
            "ollama_job: could not terminate the sidecar's job: {}",
            io::Error::last_os_error()
        );
    }
    Some(ids.len())
}

/// How many processes are still in the job; one if that cannot be told, so
/// the caller treats the job as not yet gone.
fn still_running(group: &SidecarGroup) -> usize {
    members(group.job()).map_or(1, |ids| ids.len())
}

/// Ends every process of one sidecar start.
pub async fn kill_process_group(group: &SidecarGroup) -> GroupKill {
    let Some(signalled) = terminate(group) else {
        return GroupKill::default();
    };
    for _ in 0..EXIT_POLLS {
        if still_running(group) == 0 {
            break;
        }
        tokio::time::sleep(EXIT_POLL).await;
    }
    GroupKill {
        signalled,
        survivors: still_running(group),
    }
}

/// [`kill_process_group`] for a thread that has no runtime: the forced exit.
pub fn kill_process_group_blocking(group: &SidecarGroup) -> GroupKill {
    let Some(signalled) = terminate(group) else {
        return GroupKill::default();
    };
    for _ in 0..EXIT_POLLS {
        if still_running(group) == 0 {
            break;
        }
        std::thread::sleep(EXIT_POLL);
    }
    GroupKill {
        signalled,
        survivors: still_running(group),
    }
}

/// The job of the sidecar started last, for the forced exit, which has no
/// access to the sidecar manager's lock.
static LIVE_GROUP: Mutex<Option<SidecarGroup>> = Mutex::new(None);

fn live_group() -> MutexGuard<'static, Option<SidecarGroup>> {
    LIVE_GROUP.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Keeps the job of the sidecar just started. Nothing is written to disk.
pub fn record_spawn(_pid: u32, group: &SidecarGroup) {
    *live_group() = Some(group.clone());
}

/// Forgets the job made for the sidecar with this pid, if it is the live one.
pub fn remove_record(pid: u32) {
    let mut live = live_group();
    if live.as_ref().is_some_and(|g| g.0.leader == pid) {
        *live = None;
    }
}

/// Ends the live sidecar when the exit cleanup hung (`exit_deadline`).
pub fn stop_live_group_before_exit() {
    let group = live_group().take();
    if let Some(group) = group {
        let outcome = kill_process_group_blocking(&group);
        log::info!(
            "ollama_job: forced exit stopped the sidecar: ended {}, still running {}",
            outcome.signalled,
            outcome.survivors
        );
    }
}

/// Nothing to reclaim: the kernel ended any earlier QR's job when that process
/// ended. Always `false` (nothing was signalled).
pub async fn reclaim_orphans(_models_dir: &Path, _qr_exe_path: &Path) -> bool {
    false
}

/// Test-only: unix records its groups in a pidfile; here there is none.
#[cfg(test)]
pub fn recorded_groups_for_test() -> Vec<(u32, u32)> {
    Vec::new()
}

// ---------------------------------------------------------------------------
// Who holds a port (PROC-6)
// ---------------------------------------------------------------------------

/// The owner-pid table of `class` for one address family, as the bytes
/// Windows filled (a u32 buffer: the rows are all u32 aligned).
fn owner_table(family: u16, class: TCP_TABLE_CLASS) -> Option<Vec<u32>> {
    let mut bytes = 16 * 1024u32;
    // The table can grow between the size answer and the next call.
    for _ in 0..5 {
        let mut buffer = vec![0u32; (bytes as usize).div_ceil(4)];
        // SAFETY: `bytes` is at most the size of `buffer`.
        let result = unsafe {
            GetExtendedTcpTable(
                buffer.as_mut_ptr().cast(),
                &mut bytes,
                0,
                u32::from(family),
                class,
                0,
            )
        };
        match result {
            NO_ERROR => return Some(buffer),
            ERROR_INSUFFICIENT_BUFFER => continue,
            _ => return None,
        }
    }
    None
}

/// The port of a table row: the low 16 bits, in network byte order.
fn row_port(local_port: u32) -> u16 {
    u16::from_be(local_port as u16)
}

/// The processes listening on `port`, on any address, IPv4 and IPv6 (a
/// wildcard listener also takes 127.0.0.1). `None` if Windows did not answer.
pub(crate) fn listening_pids(port: u16) -> Option<Vec<u32>> {
    let v4 = owner_table(AF_INET, TCP_TABLE_OWNER_PID_LISTENER)?;
    let v6 = owner_table(AF_INET6, TCP_TABLE_OWNER_PID_LISTENER)?;
    let mut pids = Vec::new();
    let table = v4.as_ptr().cast::<MIB_TCPTABLE_OWNER_PID>();
    // SAFETY: Windows filled the header and `dwNumEntries` rows after it.
    let rows = unsafe {
        std::slice::from_raw_parts(
            std::ptr::addr_of!((*table).table).cast::<MIB_TCPROW_OWNER_PID>(),
            (*table).dwNumEntries as usize,
        )
    };
    pids.extend(
        rows.iter()
            .filter(|row| row_port(row.dwLocalPort) == port)
            .map(|row| row.dwOwningPid),
    );
    let table = v6.as_ptr().cast::<MIB_TCP6TABLE_OWNER_PID>();
    // SAFETY: as above.
    let rows = unsafe {
        std::slice::from_raw_parts(
            std::ptr::addr_of!((*table).table).cast::<MIB_TCP6ROW_OWNER_PID>(),
            (*table).dwNumEntries as usize,
        )
    };
    pids.extend(
        rows.iter()
            .filter(|row| row_port(row.dwLocalPort) == port)
            .map(|row| row.dwOwningPid),
    );
    Some(pids)
}

/// The owner of the server end of one IPv4 loopback connection: the socket
/// whose local side is `127.0.0.1:server_port` and whose peer is
/// `127.0.0.1:client_port`, established (items.id=1075). `None` if Windows did
/// not answer or holds no such connection.
pub(crate) fn connection_pid(server_port: u16, client_port: u16) -> Option<u32> {
    let table = owner_table(AF_INET, TCP_TABLE_OWNER_PID_CONNECTIONS)?;
    let table = table.as_ptr().cast::<MIB_TCPTABLE_OWNER_PID>();
    // SAFETY: Windows filled the header and `dwNumEntries` rows after it.
    let rows = unsafe {
        std::slice::from_raw_parts(
            std::ptr::addr_of!((*table).table).cast::<MIB_TCPROW_OWNER_PID>(),
            (*table).dwNumEntries as usize,
        )
    };
    // Addresses are in network byte order, as their bytes lie in memory.
    let loopback = u32::from_ne_bytes([127, 0, 0, 1]);
    rows.iter()
        .find(|row| {
            row.dwState == MIB_TCP_STATE_ESTAB as u32
                && row.dwLocalAddr == loopback
                && row.dwRemoteAddr == loopback
                && row_port(row.dwLocalPort) == server_port
                && row_port(row.dwRemotePort) == client_port
        })
        .map(|row| row.dwOwningPid)
}

/// The Windows behaviour, run on Windows only. A "child" here is this test
/// program run again, told what to do by an environment variable.
#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::Instant;
    use windows_sys::Win32::Foundation::{GetHandleInformation, HANDLE_FLAG_INHERIT};
    use windows_sys::Win32::System::JobObjects::IsProcessInJob;

    const MODE: &str = "QR_TEST_JOB_CHILD";
    const OUT: &str = "QR_TEST_JOB_OUT";
    const SECRET: &str = "QR_TEST_JOB_SECRET";
    const CHILD_TEST: &str = "ollama_job::tests::child_process";
    const CHILD_ARGS: [&str; 3] = ["--exact", CHILD_TEST, "--nocapture"];

    /// Not a test: what a child of the tests below does. Without [`MODE`] it
    /// passes at once.
    #[test]
    fn child_process() {
        let Ok(mode) = std::env::var(MODE) else {
            return;
        };
        let out = PathBuf::from(std::env::var_os(OUT).unwrap());
        match mode.as_str() {
            "sleep" => write_whole(&out, &std::process::id().to_string()),
            // Starts a child of its own, which writes its pid to `out`.
            "parent" => {
                child("sleep", &out).status().unwrap();
            }
            "report" => {
                let cwd = std::env::current_dir().unwrap();
                let has = |name| std::env::var_os(name).is_some();
                write_whole(
                    &out,
                    &format!(
                        "{}\n{} {} {}",
                        cwd.display(),
                        has("SystemRoot"),
                        has(SECRET),
                        has("TEMP"),
                    ),
                );
            }
            other => panic!("unknown mode {other}"),
        }
        std::thread::sleep(Duration::from_secs(60));
    }

    fn child(mode: &str, out: &Path) -> Command {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args(CHILD_ARGS).env(MODE, mode).env(OUT, out);
        cmd
    }

    /// Written under another name first, so a reader never sees half of it.
    fn write_whole(path: &Path, text: &str) {
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, text).unwrap();
        std::fs::rename(&tmp, path).unwrap();
    }

    fn wait_for(path: &Path) -> String {
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(30) {
            if let Ok(text) = std::fs::read_to_string(path) {
                return text;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("{} never appeared", path.display());
    }

    fn running(pid: u32) -> bool {
        let pid = Pid::from_u32(pid);
        let mut sys = System::new();
        sys.refresh_processes_specifics(
            ProcessesToUpdate::Some(&[pid]),
            true,
            ProcessRefreshKind::everything(),
        );
        sys.process(pid).is_some()
    }

    fn gone_soon(pid: u32) -> bool {
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(10) {
            if !running(pid) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    }

    /// Kills the wrapped child on drop, so a failed assertion leaves none.
    struct KillOnDrop(Child);

    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            discard(&mut self.0);
        }
    }

    /// A job whose first process has started a child of its own. Returns the
    /// process, the job and the grandchild's pid.
    fn tree(dir: &Path) -> (KillOnDrop, SidecarGroup, u32) {
        let out = dir.join("grandchild");
        let (process, group) = spawn_in_new_job(&mut child("parent", &out)).unwrap();
        let grandchild = wait_for(&out).parse().unwrap();
        (KillOnDrop(process), group, grandchild)
    }

    #[test]
    fn the_process_is_in_the_job_before_it_runs() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("pid");
        let job = create_job().unwrap();
        let process =
            KillOnDrop(start_suspended_in(&mut child("sleep", &out), job.as_raw_handle()).unwrap());

        let mut inside = 0;
        // SAFETY: both handles are open and `inside` is writable.
        let ok =
            unsafe { IsProcessInJob(process.0.as_raw_handle(), job.as_raw_handle(), &mut inside) };
        assert!(ok != 0 && inside != 0, "not in the job while suspended");
        std::thread::sleep(Duration::from_millis(500));
        assert!(!out.exists(), "a suspended process ran");

        resume(process.0.id()).unwrap();
        assert_eq!(wait_for(&out), process.0.id().to_string());
    }

    #[test]
    fn the_job_handle_is_not_inheritable() {
        let job = create_job().unwrap();
        let mut flags = 0;
        // SAFETY: the handle is open and `flags` is writable.
        let ok = unsafe { GetHandleInformation(job.as_raw_handle(), &mut flags) };
        assert_ne!(ok, 0);
        assert_eq!(flags & HANDLE_FLAG_INHERIT, 0);
    }

    #[tokio::test]
    async fn terminating_the_job_ends_the_process_and_what_it_started() {
        let dir = tempfile::tempdir().unwrap();
        let (process, group, grandchild) = tree(dir.path());
        assert!(running(grandchild));

        let outcome = kill_process_group(&group).await;

        assert!(outcome.signalled >= 2, "{outcome:?}");
        assert_eq!(outcome.survivors, 0);
        assert!(gone_soon(process.0.id()) || !running(process.0.id()));
        assert!(gone_soon(grandchild));
        assert_eq!(kill_process_group(&group).await, GroupKill::default());
    }

    /// What happens to the tree when this process ends without cleaning up:
    /// the kernel closes the handle. The probe example shows that part.
    #[test]
    fn closing_the_last_handle_ends_the_tree() {
        let dir = tempfile::tempdir().unwrap();
        let (mut process, group, grandchild) = tree(dir.path());
        let second_owner = group.clone();
        drop(group);
        assert!(running(grandchild), "one owner is left");

        drop(second_owner);

        assert!(gone_soon(grandchild));
        process.0.wait().unwrap();
    }

    #[test]
    fn a_process_that_cannot_be_assigned_never_runs() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("pid");

        let result = start_suspended_in(&mut child("sleep", &out), std::ptr::null_mut());

        assert!(result.is_err());
        std::thread::sleep(Duration::from_secs(1));
        assert!(!out.exists());
    }

    #[tokio::test]
    async fn a_process_outside_the_job_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("outside");
        let outside = KillOnDrop(child("sleep", &out).spawn().unwrap());
        wait_for(&out);
        let (_process, group, _grandchild) = tree(dir.path());

        kill_process_group(&group).await;

        assert!(running(outside.0.id()));
    }

    #[test]
    fn a_listener_is_reported_with_its_owner() {
        for address in ["127.0.0.1:0", "[::1]:0"] {
            let listener = std::net::TcpListener::bind(address).unwrap();
            let port = listener.local_addr().unwrap().port();
            assert_eq!(
                listening_pids(port),
                Some(vec![std::process::id()]),
                "{address}"
            );
        }
    }

    /// The sidecar's own spawn path: the allowlisted environment (`SystemRoot`
    /// arrives, a secret and the user's `TEMP` do not) and HOME as the current
    /// directory.
    #[tokio::test]
    async fn the_sidecar_spawn_scrubs_the_environment_and_starts_in_its_home() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("report");
        std::env::set_var(SECRET, "secret-for-test");
        let spawned = crate::ollama_spawn_thread::spawn_with_pdeathsig(
            std::env::current_exe().unwrap(),
            CHILD_ARGS.iter().map(Into::into).collect(),
            vec![
                (MODE.into(), "report".into()),
                (OUT.into(), out.clone().into()),
                ("HOME".into(), dir.path().into()),
            ],
            None,
        )
        .await;
        std::env::remove_var(SECRET);
        let spawned = spawned.expect("spawn should succeed");

        let report = wait_for(&out);
        kill_process_group(&spawned.group).await;

        let (cwd, seen) = report.split_once('\n').unwrap();
        assert_eq!(
            std::fs::canonicalize(cwd).unwrap(),
            std::fs::canonicalize(dir.path()).unwrap()
        );
        assert_eq!(seen, "true false false", "SystemRoot, secret, TEMP");
    }
}
