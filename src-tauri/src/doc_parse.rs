// src-tauri/src/doc_parse.rs
//
// items.id=837 (decisions.id=927): PDF and DOCX text extraction runs in a CHILD
// process of the app binary, so a hostile file can only cost the child. Both
// parsers read untrusted bytes, and one crafted file under 2 MB grew them to
// 22-26 GB in-process (items.id=665): the read cap, a timeout and catch_unwind
// do not bound that, an allocation failure is an abort.
//
// CHILD SIDE. `dispatch_parse_mode()` is the first thing `main()` calls, before
// logging, CEF, Tokio, Tauri, the key registry or any database, and does
// nothing unless the process was started in parse mode.
//
// Protocol: argv = [exe, PARSE_ARG, "pdf" | "docx", MEMORY_CAP_ARG, <bytes>]
// (the cap is read on macOS only); the document bytes arrive
// on stdin and nothing else does (no key, no path, no secrets); the extracted
// text leaves on stdout. The exit status says what happened: EXIT_OK (text,
// possibly empty), EXIT_PARSE_ERROR (the parser refused or panicked on the
// file), EXIT_IO, EXIT_USAGE. A kill by signal (the memory limit's abort,
// SIGXCPU, a stack overflow) is the parent's to read.
//
// PARENT SIDE. `extract_in_child` spawns the child with the limits of
// `ParseLimits` applied to the CHILD only, an empty environment (except what
// the loader needs), and a wall-clock kill on timeout, oversize output, error
// and cancellation. The child is always waited for.
//   - Linux (items.id=837): RLIMIT_AS, RLIMIT_CPU, no core dump, every
//     inherited descriptor above stderr marked close-on-exec, its own process
//     group, killed as a group.
//   - Windows (items.id=838, doc_parse_windows.rs): created suspended, put
//     into a Job Object with memory, CPU, one-process and kill-on-close
//     limits, and only then resumed and sent the bytes.
//   - macOS (items.id=838, doc_parse_alloc.rs): RLIMIT_CPU, no core dump, the
//     descriptors and the process group as on Linux. macOS does not enforce
//     RLIMIT_AS, so the memory cap is the child's capped allocator, armed from
//     argv before stdin is read; a child started without a cap refuses.
// The limits are set by the parent wherever the OS lets it (Linux, Windows,
// and the CPU limit on macOS): a parser that is out of control cannot be
// trusted to limit itself. The macOS allocator is the one exception, and it is
// armed before any document byte is read. A limit that cannot be set refuses
// the file: no path parses unlimited.

use std::io::{Read, Write};

use thiserror::Error;

/// argv[1] of a parse-mode invocation. Anything else starts the real app.
pub const PARSE_ARG: &str = "--qr-parse-document";

/// argv[3] of a parse-mode invocation, followed by the memory cap in bytes
/// (items.id=838). The parent always sends it; the macOS child arms its
/// capped allocator with it and refuses to parse without it.
pub const MEMORY_CAP_ARG: &str = "--qr-memory-cap";

/// The child reads at most this many bytes from stdin (the same 100 MiB as
/// commands::ingest's MAX_INGEST_BYTES, which is what the parent sends).
pub const MAX_INPUT_BYTES: u64 = 100 * 1024 * 1024;

pub const EXIT_OK: i32 = 0;
pub const EXIT_PARSE_ERROR: i32 = 2;
pub const EXIT_IO: i32 = 3;
pub const EXIT_USAGE: i32 = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocumentKind {
    Pdf,
    Docx,
}

impl DocumentKind {
    pub fn as_arg(self) -> &'static str {
        match self {
            DocumentKind::Pdf => "pdf",
            DocumentKind::Docx => "docx",
        }
    }

    pub fn from_arg(arg: &str) -> Option<Self> {
        match arg {
            "pdf" => Some(DocumentKind::Pdf),
            "docx" => Some(DocumentKind::Docx),
            _ => None,
        }
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ParseError {
    #[error("the parser could not read the document")]
    Unreadable,
    #[error("the parser panicked on the document")]
    Panicked,
}

/// The two parsers, called the same way for every caller (the child, and the
/// in-process path of targets without child limits). Both crates parse
/// untrusted bytes and pdf-extract's own tracker documents open panics on such
/// input (jrmuizel/pdf-extract#141 and others), so a panic is caught here and
/// reported as an error instead of unwinding into the caller.
pub fn parse_document_text(kind: DocumentKind, bytes: &[u8]) -> Result<String, ParseError> {
    let parsed = std::panic::catch_unwind(|| match kind {
        DocumentKind::Pdf => pdf_extract::extract_text_from_mem(bytes).ok(),
        DocumentKind::Docx => docx_rust::DocxFile::from_reader(std::io::Cursor::new(bytes))
            .ok()?
            .parse()
            .ok()
            .map(|docx| docx.document.body.text()),
    });
    match parsed {
        Ok(Some(text)) => Ok(text),
        Ok(None) => Err(ParseError::Unreadable),
        Err(_) => Err(ParseError::Panicked),
    }
}

/// What stands around a page number, and what a font that cannot be read
/// leaves behind.
const NOT_TEXT: &str = "-–—_.,:|/\\()[]·•*\u{ad}\u{200b}\u{200c}\u{200d}\u{2060}\u{feff}\u{fffd}";

/// items.id=1090: no text a person could read: nothing, or only spaces,
/// control characters, marks and page numbers. A scan reads so. Any letter,
/// any other sign, and any figure that is not a page number, is text: the
/// notice is left out when in doubt.
pub fn has_no_readable_text(text: &str) -> bool {
    let mut digits = String::new();
    let mut chars = text.chars().peekable();
    let mut before = ' ';
    while let Some(c) = chars.next() {
        if c.is_ascii_digit() {
            digits.push(c);
        } else if !(c.is_whitespace() || c.is_control() || NOT_TEXT.contains(c)) {
            return false;
        } else if ".,:/".contains(c)
            && before.is_ascii_digit()
            && chars.peek().is_some_and(char::is_ascii_digit)
        {
            // 12.50, 10:30: a figure.
            return false;
        }
        before = c;
    }
    digits.is_empty() || is_page_numbers(&digits)
}

/// Numbers counting up by one, written one after another: the parser puts
/// nothing between numbers that stand at the same place on their pages. One
/// number of up to four digits is such a run too.
fn is_page_numbers(digits: &str) -> bool {
    (1..=digits.len().min(4)).any(|width| {
        let Ok(mut number) = digits[..width].parse::<u32>() else {
            return false;
        };
        let mut rest = digits;
        while let Some(after) = rest.strip_prefix(number.to_string().as_str()) {
            rest = after;
            number += 1;
        }
        rest.is_empty()
    })
}

/// Runs the parse-mode child when this process was started as one, and never
/// returns in that case (it ends the process with `_exit`: the atexit chain
/// segfaults once CEF's libraries are loaded, items.id=315). Returns at once,
/// touching nothing, when argv[1] is not PARSE_ARG.
pub fn dispatch_parse_mode() {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some(std::ffi::OsStr::new(PARSE_ARG)) {
        return;
    }
    let kind = args
        .next()
        .and_then(|a| a.to_str().and_then(DocumentKind::from_arg));
    let cap = memory_cap_from(args);
    let code = match (kind, arm_memory_cap(cap)) {
        (Some(kind), true) => run_child(kind),
        _ => EXIT_USAGE,
    };
    // SAFETY: _exit only terminates the process; stdout was flushed by
    // run_child and nothing here depends on destructors or atexit handlers.
    unsafe { libc::_exit(code) }
}

/// The cap after MEMORY_CAP_ARG, if the rest of argv is exactly that pair.
fn memory_cap_from(mut rest: impl Iterator<Item = std::ffi::OsString>) -> Option<u64> {
    let flag = rest.next()?;
    let value = rest.next()?;
    if flag != MEMORY_CAP_ARG || rest.next().is_some() {
        return None;
    }
    value.to_str()?.parse().ok().filter(|cap| *cap > 0)
}

/// macOS: arms the capped allocator before stdin is read; without a cap the
/// child must not parse (items.id=838). Elsewhere the parent's OS limits hold
/// the memory and the cap is not needed.
fn arm_memory_cap(cap: Option<u64>) -> bool {
    #[cfg(target_os = "macos")]
    {
        match cap.and_then(|c| usize::try_from(c).ok()) {
            Some(cap) => {
                crate::doc_parse_alloc::ALLOCATOR.arm(cap);
                true
            }
            None => false,
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = cap;
        true
    }
}

fn run_child(kind: DocumentKind) -> i32 {
    let mut bytes = Vec::new();
    if std::io::stdin()
        .lock()
        .take(MAX_INPUT_BYTES + 1)
        .read_to_end(&mut bytes)
        .is_err()
        || bytes.len() as u64 > MAX_INPUT_BYTES
    {
        return EXIT_IO;
    }
    match parse_document_text(kind, &bytes) {
        Ok(text) => {
            let mut out = std::io::stdout().lock();
            if out
                .write_all(text.as_bytes())
                .and_then(|()| out.flush())
                .is_err()
            {
                return EXIT_IO;
            }
            EXIT_OK
        }
        Err(_) => EXIT_PARSE_ERROR,
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub use isolated::{extract_in_child, interpret, ParseCommand, ParseFailure, ParseLimits};

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
mod isolated {
    use std::ffi::OsString;
    #[cfg(unix)]
    use std::io;
    #[cfg(unix)]
    use std::os::unix::process::ExitStatusExt;
    use std::path::PathBuf;
    use std::process::{ExitStatus, Stdio};
    use std::time::Duration;

    use thiserror::Error;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::process::{Child, Command};

    use super::{DocumentKind, EXIT_OK, MEMORY_CAP_ARG, PARSE_ARG};

    /// Limits on one child. Memory is the headline requirement (a timeout alone
    /// does not bound it); the wall clock and the CPU limit are belt and braces.
    #[derive(Debug, Clone, Copy)]
    pub struct ParseLimits {
        /// Linux: RLIMIT_AS, bytes of address space. Windows: the job's
        /// committed-memory limit. macOS: the child allocator's cap on live
        /// heap bytes (items.id=838).
        pub memory_bytes: u64,
        /// RLIMIT_CPU soft limit in seconds (the hard limit is 2 s later), or
        /// the job's per-process user-time limit on Windows.
        pub cpu_secs: u64,
        /// Wall clock for the whole exchange: spawn, stdin, parse, stdout, exit.
        pub wall: Duration,
        /// Largest accepted extracted text, bytes. More is a failure, never a
        /// truncation.
        pub max_output: usize,
    }

    impl ParseLimits {
        /// items.id=837 (Jason, 2026-10-30). Measured on the release binary: the
        /// loader alone needs ~705 MiB of address space with libcef mapped, the
        /// largest legitimate files tried (a 103 MB PDF, a 40 MiB-XML DOCX) peak
        /// at 958 MiB and 1.49 GiB, and the hostile fixtures abort in under a
        /// second at 2 GiB.
        pub const MEMORY_BYTES: u64 = 2 * 1024 * 1024 * 1024;
        /// 16 MiB of text is about 8,000 dense pages; a book is 1-3 MiB.
        pub const MAX_OUTPUT: usize = 16 * 1024 * 1024;

        /// The limits ingest uses, with the caller's wall clock (ingest owns
        /// EXTRACTION_TIMEOUT, which has to stay under the writer gate's drain
        /// ceiling).
        pub fn production(wall: Duration) -> Self {
            Self {
                memory_bytes: Self::MEMORY_BYTES,
                cpu_secs: wall.as_secs().max(1),
                wall,
                max_output: Self::MAX_OUTPUT,
            }
        }
    }

    /// What to run. Production runs this very executable in parse mode; tests
    /// substitute other programs to exercise the kill, wait and cap paths.
    #[derive(Debug, Clone)]
    pub struct ParseCommand {
        pub program: PathBuf,
        pub args: Vec<OsString>,
    }

    impl ParseCommand {
        /// This executable in parse mode for `kind`. On Linux `/proc/self/exe`
        /// rather than `current_exe()`: it still works after an update
        /// replaced the file on disk (current_exe would then carry a
        /// " (deleted)" suffix). Elsewhere `current_exe()`; if it fails the
        /// empty path fails to spawn, and the file is refused.
        #[cfg(target_os = "linux")]
        pub fn this_executable(kind: DocumentKind) -> Self {
            Self::executable(PathBuf::from("/proc/self/exe"), kind)
        }

        #[cfg(not(target_os = "linux"))]
        pub fn this_executable(kind: DocumentKind) -> Self {
            Self::executable(std::env::current_exe().unwrap_or_default(), kind)
        }

        /// The given executable in parse mode for `kind`.
        pub fn executable(program: PathBuf, kind: DocumentKind) -> Self {
            Self {
                program,
                args: vec![PARSE_ARG.into(), kind.as_arg().into()],
            }
        }
    }

    /// Why a child produced no text. Content-free: none of this carries a
    /// path or any of the document.
    #[derive(Debug, Error, PartialEq, Eq)]
    pub enum ParseFailure {
        #[error("the parser process could not be started: {0}")]
        Spawn(String),
        #[error("the parser process failed: {0}")]
        Io(String),
        #[error("the parser did not finish in time")]
        Timeout,
        #[error("the extracted text is larger than the cap")]
        Oversize,
        #[error("the parser could not read the document (exit {0})")]
        Exit(i32),
        #[error("the parser was killed by signal {0}")]
        Signal(i32),
        #[error("the extracted text is not valid UTF-8")]
        NotUtf8,
        /// A limit could not be set (items.id=838): the child was killed
        /// before it ran, and the file is refused.
        #[error("the parser's limits could not be set: {0}")]
        Limit(String),
    }

    /// The exit status and stdout of a finished child as text or a failure.
    pub fn interpret(status: ExitStatus, stdout: Vec<u8>) -> Result<String, ParseFailure> {
        #[cfg(unix)]
        if let Some(signal) = status.signal() {
            return Err(ParseFailure::Signal(signal));
        }
        match status.code() {
            Some(code) if code == EXIT_OK => {
                String::from_utf8(stdout).map_err(|_| ParseFailure::NotUtf8)
            }
            Some(code) => Err(ParseFailure::Exit(code)),
            None => Err(ParseFailure::Io("no exit status".to_owned())),
        }
    }

    /// Owns the child; whatever way the exchange ends, including the future
    /// being dropped (a cancelled command), the child's process group is killed.
    /// `Child::id` is None once the child was reaped, which is exactly when
    /// signalling its group id would no longer be safe.
    struct ChildGuard {
        child: Child,
        /// Windows: the child's job. Dropping it kills the child
        /// (JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE).
        #[cfg(windows)]
        job: crate::doc_parse_windows::ParseJob,
    }

    impl ChildGuard {
        #[cfg(windows)]
        fn kill_group(&self) {
            self.job.terminate();
        }

        #[cfg(unix)]
        fn kill_group(&self) {
            if let Some(pid) = self.child.id() {
                // SAFETY: killpg only sends a signal. The child is its own
                // group leader (process_group(0)) and has not been reaped (id()
                // is Some), so the group id cannot belong to anything else.
                unsafe {
                    libc::killpg(pid as libc::pid_t, libc::SIGKILL);
                }
            }
        }
    }

    impl Drop for ChildGuard {
        fn drop(&mut self) {
            self.kill_group();
            // kill_on_drop(true) queues the zombie with tokio's reaper.
        }
    }

    /// Runs the child, feeds it `bytes` and returns its text, or why there is
    /// none. Always leaves no running process and no zombie behind.
    pub async fn extract_in_child(
        command: &ParseCommand,
        bytes: &[u8],
        limits: ParseLimits,
    ) -> Result<String, ParseFailure> {
        let mut cmd = Command::new(&command.program);
        cmd.args(&command.args)
            // The macOS child's memory cap; ignored elsewhere (items.id=838).
            .arg(MEMORY_CAP_ARG)
            .arg(limits.memory_bytes.to_string())
            // Nothing from the app's environment, secrets included, except what
            // the loader needs (loader_environment).
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        for (name, value) in loader_environment() {
            cmd.env(name, value);
        }
        let mut guard = spawn_limited(cmd, &limits)?;
        let stdin = guard.child.stdin.take();
        let stdout = guard.child.stdout.take();
        let (Some(stdin), Some(stdout)) = (stdin, stdout) else {
            return Err(ParseFailure::Io("child pipes missing".to_owned()));
        };

        let exchange = async {
            let feed = async move {
                let mut stdin = stdin;
                // A child that exits early closes the pipe: not an error here,
                // its exit status says what happened.
                let _ = stdin.write_all(bytes).await;
                let _ = stdin.shutdown().await;
            };
            let drain = read_capped(stdout, limits.max_output);
            let ((), text) = tokio::join!(feed, drain);
            let text = text?;
            let status = guard
                .child
                .wait()
                .await
                .map_err(|e| ParseFailure::Io(e.to_string()))?;
            interpret(status, text)
        };
        let result = tokio::time::timeout(limits.wall, exchange)
            .await
            .unwrap_or(Err(ParseFailure::Timeout));

        if result.is_err() {
            // Not reaped on these paths unless the exchange got to wait(), in
            // which case id() is None and there is nothing to signal.
            guard.kill_group();
            let _ = tokio::time::timeout(Duration::from_secs(2), guard.child.wait()).await;
        }
        result
    }

    /// The variables the dynamic loader needs, from the app's environment:
    /// Linux LD_LIBRARY_PATH (cargo's test runs find libcef through it, CI
    /// finds sqlcipher), macOS its DYLD_ counterparts, Windows SystemRoot.
    fn loader_environment() -> Vec<(&'static str, OsString)> {
        #[cfg(target_os = "linux")]
        const NAMES: &[&str] = &["LD_LIBRARY_PATH"];
        #[cfg(target_os = "macos")]
        const NAMES: &[&str] = &["DYLD_LIBRARY_PATH", "DYLD_FALLBACK_LIBRARY_PATH"];
        #[cfg(windows)]
        const NAMES: &[&str] = &["SystemRoot"];
        NAMES
            .iter()
            .filter_map(|n| std::env::var_os(n).map(|v| (*n, v)))
            .collect()
    }

    /// Unix: the limits are set in the child between fork and exec; a limit
    /// that cannot be set fails the exec, and so the spawn.
    #[cfg(unix)]
    fn spawn_limited(mut cmd: Command, limits: &ParseLimits) -> Result<ChildGuard, ParseFailure> {
        cmd.current_dir("/").process_group(0);
        let (memory, cpu) = (limits.memory_bytes, limits.cpu_secs);
        // SAFETY: the closure runs between fork and exec and only calls
        // async-signal-safe functions (setrlimit, close_range, fcntl,
        // getrlimit); it does not allocate.
        unsafe {
            cmd.pre_exec(move || apply_child_limits(memory, cpu));
        }
        let child = cmd
            .spawn()
            .map_err(|e| ParseFailure::Spawn(e.to_string()))?;
        Ok(ChildGuard { child })
    }

    /// Windows (items.id=838): the job first, then the child created
    /// suspended, put into the job, and only then resumed. Any failure kills
    /// the child before it runs.
    #[cfg(windows)]
    fn spawn_limited(mut cmd: Command, limits: &ParseLimits) -> Result<ChildGuard, ParseFailure> {
        use crate::doc_parse_windows::{self as win, ParseJob};
        let job = ParseJob::new(limits.memory_bytes, limits.cpu_secs)
            .map_err(|e| ParseFailure::Limit(e.to_string()))?;
        if let Some(root) = std::env::var_os("SystemRoot") {
            cmd.current_dir(root);
        }
        cmd.creation_flags(win::CREATE_SUSPENDED | win::CREATE_NO_WINDOW);
        let child = cmd
            .spawn()
            .map_err(|e| ParseFailure::Spawn(e.to_string()))?;
        // The guard owns the job from here: an early return kills the child.
        let guard = ChildGuard { child, job };
        let (Some(handle), Some(pid)) = (guard.child.raw_handle(), guard.child.id()) else {
            return Err(ParseFailure::Limit("the child has no handle".to_owned()));
        };
        // SAFETY: the handle is the child's own, open while the guard holds it.
        unsafe { guard.job.assign(handle) }.map_err(|e| ParseFailure::Limit(e.to_string()))?;
        win::resume(pid).map_err(|e| ParseFailure::Limit(e.to_string()))?;
        Ok(guard)
    }

    /// Reads all of `reader`, failing as soon as more than `cap` bytes arrive.
    async fn read_capped<R: tokio::io::AsyncRead + Unpin>(
        reader: R,
        cap: usize,
    ) -> Result<Vec<u8>, ParseFailure> {
        let mut buf = Vec::new();
        reader
            .take(cap as u64 + 1)
            .read_to_end(&mut buf)
            .await
            .map_err(|e| ParseFailure::Io(e.to_string()))?;
        if buf.len() > cap {
            return Err(ParseFailure::Oversize);
        }
        Ok(buf)
    }

    #[cfg(target_os = "linux")]
    const CLOSE_RANGE_CLOEXEC: libc::c_uint = 1 << 2;
    /// Descriptors the fallback loop walks at most.
    #[cfg(unix)]
    const FD_FALLBACK_CEILING: libc::rlim_t = 1 << 20;

    /// Runs in the child between fork and exec. macOS does not enforce
    /// RLIMIT_AS, so there the memory cap is the child's allocator
    /// (doc_parse_alloc.rs), armed from MEMORY_CAP_ARG.
    #[cfg(unix)]
    fn apply_child_limits(memory_bytes: u64, cpu_secs: u64) -> io::Result<()> {
        #[cfg(target_os = "linux")]
        set_limit(libc::RLIMIT_AS as libc::c_int, memory_bytes, memory_bytes)?;
        #[cfg(not(target_os = "linux"))]
        let _ = memory_bytes;
        set_limit(libc::RLIMIT_CPU as libc::c_int, cpu_secs, cpu_secs + 2)?;
        // A crashed or memory-killed child must not leave a core file holding
        // the document (CI allows cores up to 2 GiB).
        set_limit(libc::RLIMIT_CORE as libc::c_int, 0, 0)?;
        mark_fds_close_on_exec();
        Ok(())
    }

    #[cfg(unix)]
    fn set_limit(resource: libc::c_int, soft: u64, hard: u64) -> io::Result<()> {
        let limit = libc::rlimit {
            rlim_cur: soft as libc::rlim_t,
            rlim_max: hard as libc::rlim_t,
        };
        // SAFETY: setrlimit reads one initialized struct.
        if unsafe { libc::setrlimit(resource as _, &limit) } == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    /// Marks every descriptor above stderr close-on-exec, so nothing the app has
    /// open (a database, a socket) reaches the child. It MARKS and does not
    /// close: std reports an exec failure to the parent through a private
    /// close-on-exec pipe, and closing that pipe here would turn a spawn error
    /// into a child that dies with SIGABRT.
    #[cfg(unix)]
    fn mark_fds_close_on_exec() {
        // SAFETY: plain syscalls on integers; no memory is shared.
        unsafe {
            #[cfg(target_os = "linux")]
            {
                let done = libc::syscall(
                    libc::SYS_close_range,
                    3 as libc::c_uint,
                    libc::c_uint::MAX,
                    CLOSE_RANGE_CLOEXEC,
                );
                if done == 0 {
                    return;
                }
            }
            // ENOSYS before Linux 5.9, EINVAL on 5.9-5.10 (no CLOEXEC flag);
            // macOS has no close_range.
            let mut nofile = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            if libc::getrlimit(libc::RLIMIT_NOFILE, &mut nofile) != 0 {
                nofile.rlim_cur = 1024;
            }
            let top = nofile.rlim_cur.min(FD_FALLBACK_CEILING) as libc::c_int;
            for fd in 3..top {
                libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            }
        }
    }

    #[cfg(all(test, unix))]
    mod tests {
        use super::*;
        use std::os::unix::process::ExitStatusExt;

        #[test]
        fn exit_zero_with_utf8_is_text() {
            assert_eq!(
                interpret(ExitStatus::from_raw(0), b"hello".to_vec()),
                Ok("hello".to_owned())
            );
            assert_eq!(
                interpret(ExitStatus::from_raw(0), Vec::new()),
                Ok(String::new())
            );
        }

        #[test]
        fn exit_zero_with_other_bytes_is_not_utf8() {
            assert_eq!(
                interpret(ExitStatus::from_raw(0), vec![0xff, 0xfe]),
                Err(ParseFailure::NotUtf8)
            );
        }

        #[test]
        fn a_nonzero_exit_is_a_failure_and_ignores_stdout() {
            // wait status 2 << 8 is "exited with code 2"
            assert_eq!(
                interpret(ExitStatus::from_raw(2 << 8), b"partial".to_vec()),
                Err(ParseFailure::Exit(2))
            );
        }

        #[test]
        fn a_signal_is_reported_as_one() {
            assert_eq!(
                interpret(ExitStatus::from_raw(libc::SIGABRT), Vec::new()),
                Err(ParseFailure::Signal(libc::SIGABRT))
            );
        }

        #[test]
        fn production_limits_follow_the_wall_clock_and_the_decided_caps() {
            let l = ParseLimits::production(Duration::from_secs(20));
            assert_eq!(l.memory_bytes, 2 * 1024 * 1024 * 1024);
            assert_eq!(l.max_output, 16 * 1024 * 1024);
            assert_eq!(l.cpu_secs, 20);
            assert_eq!(l.wall, Duration::from_secs(20));
        }
    }
}

#[cfg(test)]
mod readable_text_tests {
    use super::has_no_readable_text;

    #[test]
    fn what_counts_as_no_text() {
        for none in [
            "",
            " \n\n\t ",
            "\u{c}\u{0}\u{ad}\u{200b}\u{feff}\u{fffd}",
            "\n\n3",
            "- 3 -",
            "\n\n123",
            "1234567891011121314",
            // A first page without a number.
            "23456",
            "- 1 -- 2 -",
            "[1] | [2]",
            "......",
        ] {
            assert!(has_no_readable_text(none), "{none:?}");
        }
        for some in [
            "Hi",
            "a",
            "да",
            "中",
            "Page 3",
            "12.50",
            "1250 3400",
            "20261226",
            "100%",
            "$5",
            "12 40 7",
            "10:30",
        ] {
            assert!(!has_no_readable_text(some), "{some:?}");
        }
    }
}

#[cfg(test)]
mod cap_arg_tests {
    use super::*;
    use std::ffi::OsString;

    fn rest(args: &[&str]) -> impl Iterator<Item = OsString> {
        args.iter()
            .map(OsString::from)
            .collect::<Vec<_>>()
            .into_iter()
    }

    /// items.id=838: the macOS child arms its cap from exactly this pair, and
    /// refuses anything else.
    #[test]
    fn the_cap_is_read_only_from_exactly_the_flag_and_a_positive_number() {
        assert_eq!(
            memory_cap_from(rest(&[MEMORY_CAP_ARG, "2147483648"])),
            Some(2_147_483_648)
        );
        for bad in [
            &[][..],
            &[MEMORY_CAP_ARG][..],
            &[MEMORY_CAP_ARG, "0"][..],
            &[MEMORY_CAP_ARG, "-1"][..],
            &[MEMORY_CAP_ARG, "2GiB"][..],
            &["--other", "5"][..],
            &[MEMORY_CAP_ARG, "5", "extra"][..],
        ] {
            assert_eq!(memory_cap_from(rest(bad)), None, "{bad:?}");
        }
    }

    #[test]
    fn without_a_cap_only_macos_refuses() {
        assert_eq!(arm_memory_cap(None), !cfg!(target_os = "macos"));
    }
}
