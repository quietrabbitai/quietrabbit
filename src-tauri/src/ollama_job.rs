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
use windows_sys::Win32::Foundation::{ERROR_MORE_DATA, HANDLE, INVALID_HANDLE_VALUE};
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
fn resume(pid: u32) -> io::Result<()> {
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
