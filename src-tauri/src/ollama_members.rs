//! The executable names QR's own sidecar and its runners have, shared by the
//! two ownership modules (`ollama_ownership` on unix, `ollama_job` on Windows).

use std::path::Path;

/// Executable file names QR's own sidecar and runners may have. The bundled
/// binary is `qr-ollama` (decisions.id=863); its runner is
/// `lib/ollama/llama-server` (observed on the pinned 0.40.19 bundle,
/// items.id=984), and the binary also re-runs itself, which `qr-ollama` covers.
/// A plain `ollama` is a user's own and is never signalled.
const MEMBER_EXE_NAMES: &[&str] = &["qr-ollama", "llama-server"];

/// True iff a process whose executable is `exe` is named like QR's sidecar or
/// its runner. On unix this is one condition of the proof that a member of a
/// recorded group may be signalled: `None` (the executable could not be read:
/// permission, timing, a vanished process) is **not provable and never
/// signalled**. On Windows the Job Object is the proof, and a member with
/// another name is only logged.
pub fn member_is_provable(exe: Option<&Path>) -> bool {
    let Some(name) = exe.and_then(Path::file_name).and_then(|n| n.to_str()) else {
        return false;
    };
    let name = if cfg!(windows) {
        name.strip_suffix(".exe").unwrap_or(name)
    } else {
        name
    };
    MEMBER_EXE_NAMES.contains(&name)
}
