// src-tauri/src/doc_parse_windows.rs
//
// items.id=838 (decisions.id=927 point 6): the Windows limits of the
// parse-mode child. The child is created suspended, put into a Job Object of
// its own and only then resumed, so it runs no instruction outside its limits,
// and the document's bytes reach its stdin only after that. The pattern is
// ollama_job.rs's (items.id=1045): a non-inheritable, unnamed job that kills
// on close, CREATE_SUSPENDED, AssignProcessToJobObject, then a resume of the
// main thread found by ollama_job::resume.
//
// THE LIMITS. JOB_OBJECT_LIMIT_PROCESS_MEMORY and JOB_OBJECT_LIMIT_JOB_MEMORY
// (committed memory, the same 2 GiB number as Linux's RLIMIT_AS, which there
// also counts the loader's mappings: on Windows the figure is looser, and is
// UNMEASURED until items.id=700/701), JOB_OBJECT_LIMIT_PROCESS_TIME (the CPU
// limit, as RLIMIT_CPU), JOB_OBJECT_LIMIT_ACTIVE_PROCESS = 1 (the child cannot
// start another process), JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION (no error
// report dialog and no dump holding the document, as RLIMIT_CORE = 0) and
// JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE (the job's handle is the kill switch: when
// the parent drops it, or the app dies, the child dies).
//
// FAIL CLOSED. If the job cannot be made, its limits cannot be set, or the
// child cannot be put into it, the child is killed before it runs and the file
// is refused (ParseFailure::Limit). There is no path that parses unlimited.
//
// COMPILE-CHECKED for the Windows MSVC targets, never run on Windows. The
// runner tests are named in task169-RETURN.md (items.id=700, 701).

use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};

use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    SetInformationJobObject, TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_ACTIVE_PROCESS, JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION,
    JOB_OBJECT_LIMIT_JOB_MEMORY, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOB_OBJECT_LIMIT_PROCESS_MEMORY, JOB_OBJECT_LIMIT_PROCESS_TIME,
};
pub use windows_sys::Win32::System::Threading::{CREATE_NO_WINDOW, CREATE_SUSPENDED};

/// The exit code a job kill gives the child. Not EXIT_OK, so never text.
pub const KILLED_EXIT_CODE: u32 = 0xC000_013A; // STATUS_CONTROL_C_EXIT, a kill

/// 100-nanosecond units per second (PerProcessUserTimeLimit's unit).
const TICKS_PER_SEC: i64 = 10_000_000;

/// The limit flags every parse job carries.
pub const PARSE_JOB_FLAGS: u32 = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
    | JOB_OBJECT_LIMIT_PROCESS_MEMORY
    | JOB_OBJECT_LIMIT_JOB_MEMORY
    | JOB_OBJECT_LIMIT_PROCESS_TIME
    | JOB_OBJECT_LIMIT_ACTIVE_PROCESS
    | JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION;

/// The limit block for one child. Pure, so a test can read it back.
pub fn parse_job_limits(memory_bytes: u64, cpu_secs: u64) -> JOBOBJECT_EXTENDED_LIMIT_INFORMATION {
    // SAFETY: an all-zero JOBOBJECT_EXTENDED_LIMIT_INFORMATION means no limit.
    let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
    let memory = usize::try_from(memory_bytes).unwrap_or(usize::MAX);
    let cpu = i64::try_from(cpu_secs)
        .ok()
        .and_then(|s| s.checked_mul(TICKS_PER_SEC))
        .unwrap_or(i64::MAX);
    limits.BasicLimitInformation.LimitFlags = PARSE_JOB_FLAGS;
    limits.BasicLimitInformation.PerProcessUserTimeLimit = cpu;
    limits.BasicLimitInformation.ActiveProcessLimit = 1;
    limits.ProcessMemoryLimit = memory;
    limits.JobMemoryLimit = memory;
    limits
}

/// One child's job. Dropping it closes the handle, which kills the child.
pub struct ParseJob(OwnedHandle);

impl ParseJob {
    /// An unnamed, non-inheritable job with the parse limits set, or the
    /// reason it could not be made.
    pub fn new(memory_bytes: u64, cpu_secs: u64) -> io::Result<Self> {
        // SAFETY: null security attributes (a non-inheritable handle), no name.
        let raw = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw` is a handle this function just created and owns.
        let job = Self(unsafe { OwnedHandle::from_raw_handle(raw) });
        let limits = parse_job_limits(memory_bytes, cpu_secs);
        // SAFETY: the pointer and length describe `limits`, which outlives
        // the call.
        let ok = unsafe {
            SetInformationJobObject(
                job.0.as_raw_handle(),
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

    /// Puts a process created suspended into the job.
    ///
    /// # Safety
    /// `process` must be an open handle to a process, valid for the call.
    pub unsafe fn assign(&self, process: RawHandle) -> io::Result<()> {
        // SAFETY: the job handle is open, and the caller vouches for `process`.
        if unsafe { AssignProcessToJobObject(self.0.as_raw_handle(), process) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Ends every process in the job now.
    pub fn terminate(&self) {
        // SAFETY: an open job handle and an exit code.
        unsafe {
            TerminateJobObject(self.0.as_raw_handle(), KILLED_EXIT_CODE);
        }
    }

    pub fn handle(&self) -> RawHandle {
        self.0.as_raw_handle()
    }
}

/// Resumes the main thread of a process created suspended (ollama_job.rs's
/// ToolHelp walk; std gives no thread handle).
pub fn resume(pid: u32) -> io::Result<()> {
    crate::ollama_job::resume(pid)
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    use windows_sys::Win32::System::JobObjects::{IsProcessInJob, QueryInformationJobObject};

    const GIB: u64 = 1024 * 1024 * 1024;

    /// A child that runs until it is killed. `for /L` with a step of 0 never
    /// reaches its end, and both it and `rem` are part of cmd.exe, so this is
    /// one process (ActiveProcessLimit is 1). It reads no stdin.
    const RUNS_UNTIL_KILLED: &str = "for /L %i in (1,0,1) do @rem";

    #[test]
    fn the_limit_block_carries_every_limit() {
        let l = parse_job_limits(2 * GIB, 20);
        assert_eq!(l.BasicLimitInformation.LimitFlags, PARSE_JOB_FLAGS);
        assert_eq!(l.ProcessMemoryLimit, (2 * GIB) as usize);
        assert_eq!(l.JobMemoryLimit, (2 * GIB) as usize);
        assert_eq!(
            l.BasicLimitInformation.PerProcessUserTimeLimit,
            20 * TICKS_PER_SEC
        );
        assert_eq!(l.BasicLimitInformation.ActiveProcessLimit, 1);
    }

    #[test]
    fn a_cpu_limit_that_overflows_is_the_largest_not_none() {
        let l = parse_job_limits(GIB, u64::MAX);
        assert_eq!(l.BasicLimitInformation.PerProcessUserTimeLimit, i64::MAX);
    }

    /// Runner test (items.id=700): the job the kernel holds has the limits.
    #[test]
    fn the_kernel_job_reads_back_with_the_limits() {
        let job = ParseJob::new(2 * GIB, 20).expect("a job");
        // SAFETY: an all-zero block is a valid out-buffer.
        let mut back: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        let mut len = 0u32;
        // SAFETY: the buffer and its size describe `back`.
        let ok = unsafe {
            QueryInformationJobObject(
                job.handle(),
                JobObjectExtendedLimitInformation,
                std::ptr::from_mut(&mut back).cast(),
                std::mem::size_of_val(&back) as u32,
                &mut len,
            )
        };
        assert_ne!(ok, 0);
        assert_eq!(back.BasicLimitInformation.LimitFlags, PARSE_JOB_FLAGS);
        assert_eq!(back.ProcessMemoryLimit, (2 * GIB) as usize);
    }

    /// Runner test (items.id=700): a process created suspended and assigned is
    /// in the job before it runs, and closing the job kills it.
    #[test]
    fn a_suspended_child_is_in_the_job_and_dies_with_it() {
        use std::os::windows::process::CommandExt;
        let job = ParseJob::new(2 * GIB, 20).expect("a job");
        let mut child = Command::new("cmd.exe")
            .args(["/c", RUNS_UNTIL_KILLED])
            .creation_flags(CREATE_SUSPENDED | CREATE_NO_WINDOW)
            .spawn()
            .expect("spawn");
        // SAFETY: the child's handle is open until it is dropped below.
        unsafe { job.assign(child.as_raw_handle()) }.expect("assign");
        let mut in_job = 0;
        // SAFETY: an open process handle, an open job handle, an out-bool.
        unsafe { IsProcessInJob(child.as_raw_handle(), job.handle(), &mut in_job) };
        assert_ne!(in_job, 0, "in the job while still suspended");
        resume(child.id()).expect("resume");
        std::thread::sleep(Duration::from_secs(1));
        let early = child.try_wait().expect("try_wait");
        assert!(
            early.is_none(),
            "ended before the job was closed: {early:?}"
        );
        drop(job);
        // The exit code of a child killed this way is not asserted.
        let closed = Instant::now();
        while child.try_wait().expect("try_wait").is_none() {
            if closed.elapsed() >= Duration::from_secs(5) {
                let _ = child.kill();
                let _ = child.wait();
                panic!("closing the job did not kill the child");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Runner test (items.id=700): ActiveProcessLimit = 1, so the child
    /// cannot start a process of its own. Outside a job the same script exits
    /// with the inner cmd.exe's 7; in the job the outer one runs ("started")
    /// and does not get that 7.
    #[test]
    fn the_child_cannot_start_another_process() {
        use std::os::windows::process::CommandExt;
        let script = r"echo started & %SystemRoot%\System32\cmd.exe /d /c exit 7";
        let control = Command::new("cmd.exe")
            .args(["/c", script])
            .creation_flags(CREATE_NO_WINDOW)
            .status()
            .expect("the control");
        assert_eq!(control.code(), Some(7), "outside a job the inner one runs");

        let job = ParseJob::new(2 * GIB, 20).expect("a job");
        let child = Command::new("cmd.exe")
            .args(["/c", script])
            .stdout(Stdio::piped())
            .creation_flags(CREATE_SUSPENDED | CREATE_NO_WINDOW)
            .spawn()
            .expect("spawn");
        // SAFETY: the child's handle is open until wait_with_output takes it.
        unsafe { job.assign(child.as_raw_handle()) }.expect("assign");
        resume(child.id()).expect("resume");
        let out = child.wait_with_output().expect("wait");
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains("started"), "the outer cmd ran: {text:?}");
        assert_ne!(
            out.status.code(),
            Some(7),
            "the inner cmd.exe must not have run"
        );
    }
}
