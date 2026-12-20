//! items.id=636: ids that become folder names under the data root.
//!
//! A user_id, persona_id, group_id or share id arrives from the webview and is
//! used as a folder name under the data root. Every path builder that joins one
//! goes through this module, which refuses any id that is not
//! `[A-Za-z0-9_-]{1,64}`. That blocks `..`, `/`, `\`, NUL, an absolute path and
//! an over-long id, before any `create_dir_all` or `create_if_missing(true)`.
//!
//! Strict UUID checks stay at the IPC boundary (items.id=638): test fixtures and
//! older data use ids such as `persona-lib-test`.
//!
//! `check_db_path` is a second line of defence for openers that are handed a
//! finished path: it refuses any path with a `..` or `.` part or a NUL, and,
//! for a path under the data root, re-checks the id folders of the known layout.

use std::path::{Component, Path, PathBuf};

/// The longest id accepted as a folder name.
pub const MAX_SEGMENT_LEN: usize = 64;

/// What kind of id was refused. Shown to the user in plain words.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SegmentKind {
    Account,
    Persona,
    Group,
    Share,
    Focus,
    Topic,
    Document,
    /// `check_db_path` found a `..`, `.` or NUL part in a finished path.
    Path,
}

impl std::fmt::Display for SegmentKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            SegmentKind::Account => "account",
            SegmentKind::Persona => "persona",
            SegmentKind::Group => "group",
            SegmentKind::Share => "shared persona",
            SegmentKind::Focus => "focus",
            SegmentKind::Topic => "topic",
            SegmentKind::Document => "document",
            SegmentKind::Path => "item",
        })
    }
}

/// An id that cannot be used as a folder name. The id itself is never echoed:
/// it came from outside and may hold control characters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error(
    "Quiet Rabbit can't store data for this {kind}, because its ID has \
     characters that can't be used in a file name."
)]
pub struct UnsafePathSegment {
    pub kind: SegmentKind,
}

/// True when `value` is 1 to 64 characters of `A-Z`, `a-z`, `0-9`, `_` or `-`.
pub fn is_safe_segment(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_SEGMENT_LEN
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Returns `value` if it is a safe folder name, the typed refusal otherwise.
pub fn check(kind: SegmentKind, value: &str) -> Result<&str, UnsafePathSegment> {
    if is_safe_segment(value) {
        Ok(value)
    } else {
        Err(UnsafePathSegment { kind })
    }
}

/// Looser check for ids the finding does not name (output, focus and topic
/// ids), which can arrive from an import and so may predate the strict rule:
/// refuses only what could leave the folder or break the path (empty, `.`,
/// `..`, a `/` or `\\`, a NUL or other control character, over 255 bytes),
/// and, on every OS, what Windows would read as something other than a plain
/// folder name (items.id=1030 R42-4): a `:` (`C:evil` joined to a base path
/// replaces it; `name:stream` is an alternate data stream), the other
/// characters Windows forbids in a file name (`<>"|?*`), a trailing dot or
/// space (Windows drops them, so `a.` is the folder `a` and `...` collapses),
/// and the reserved device names (CON, PRN, AUX, NUL, COM0-9, LPT0-9 and the
/// superscript-digit forms, with or without an extension). The same id gets
/// the same answer on Linux, Windows and macOS, so an id that travels through
/// an import stays usable everywhere.
pub fn check_loose(kind: SegmentKind, value: &str) -> Result<&str, UnsafePathSegment> {
    let bad = value.is_empty()
        || value == "."
        || value == ".."
        || value.len() > 255
        || value.chars().any(|c| {
            matches!(c, '/' | '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*') || c.is_control()
        })
        || value.ends_with('.')
        || value.ends_with(' ')
        || is_windows_device_name(value);
    if bad {
        Err(UnsafePathSegment { kind })
    } else {
        Ok(value)
    }
}

/// True when Windows reads `value` as a device (CON, PRN, AUX, NUL, COM0-9,
/// LPT0-9, COM and LPT with a superscript 1, 2 or 3), in any case, whatever
/// follows the first dot, and with trailing spaces before it ignored.
fn is_windows_device_name(value: &str) -> bool {
    let stem = value.split('.').next().unwrap_or("").trim_end_matches(' ');
    let upper = stem.to_ascii_uppercase();
    if matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return true;
    }
    let (Some(prefix), Some(last)) = (upper.get(..3), upper.chars().nth(3)) else {
        return false;
    };
    upper.chars().count() == 4
        && matches!(prefix, "COM" | "LPT")
        && (last.is_ascii_digit() || matches!(last, '\u{b9}' | '\u{b2}' | '\u{b3}'))
}

fn data_root() -> PathBuf {
    crate::persistence::migrations::get_data_root()
}

/// `<data root>/users/{user_id}`.
pub fn user_dir(user_id: &str) -> Result<PathBuf, UnsafePathSegment> {
    let user_id = check(SegmentKind::Account, user_id)?;
    Ok(data_root().join("users").join(user_id))
}

/// `<data root>/users/{user_id}/personas/{persona_id}`.
pub fn persona_dir(user_id: &str, persona_id: &str) -> Result<PathBuf, UnsafePathSegment> {
    let user = user_dir(user_id)?;
    let persona_id = check(SegmentKind::Persona, persona_id)?;
    Ok(user.join("personas").join(persona_id))
}

/// `<data root>/groups/{persona_id}/{group_id}`.
pub fn group_dir(persona_id: &str, group_id: &str) -> Result<PathBuf, UnsafePathSegment> {
    let persona_id = check(SegmentKind::Persona, persona_id)?;
    let group_id = check(SegmentKind::Group, group_id)?;
    Ok(data_root().join("groups").join(persona_id).join(group_id))
}

/// `<data root>/users/{user_id}/persona_view_shares/{share_id}`.
pub fn view_share_dir(user_id: &str, share_id: &str) -> Result<PathBuf, UnsafePathSegment> {
    let user = user_dir(user_id)?;
    let share_id = check(SegmentKind::Share, share_id)?;
    Ok(user.join("persona_view_shares").join(share_id))
}

/// Second line of defence for an opener handed a finished path. Refuses a
/// `..` or `.` part and a NUL anywhere. For a path under the data root it also
/// re-checks the id folders of the known layout: `users/{id}`,
/// `users/{id}/personas/{id}`, `users/{id}/persona_view_shares/{id}` and
/// `groups/{id}/{id}`.
pub fn check_db_path(path: &Path) -> Result<(), UnsafePathSegment> {
    let refused = UnsafePathSegment {
        kind: SegmentKind::Path,
    };
    for component in path.components() {
        match component {
            Component::ParentDir | Component::CurDir => return Err(refused),
            Component::Normal(part) if part.as_encoded_bytes().contains(&0) => return Err(refused),
            _ => {}
        }
    }
    let Some(root) = crate::providers::utils::try_get_data_root() else {
        return Ok(());
    };
    let Ok(rel) = path.strip_prefix(&root) else {
        return Ok(());
    };
    let parts: Vec<&str> = rel
        .components()
        .map(|c| c.as_os_str().to_str().unwrap_or("\u{0}"))
        .collect();
    let seg = |kind, i: usize| match parts.get(i) {
        // The last part is the file itself (personal.db and so on).
        Some(v) if i + 1 < parts.len() => check(kind, v).map(|_| ()),
        _ => Ok(()),
    };
    match parts.first().copied() {
        Some("users") => {
            seg(SegmentKind::Account, 1)?;
            match parts.get(2).copied() {
                Some("personas") => seg(SegmentKind::Persona, 3)?,
                Some("persona_view_shares") => seg(SegmentKind::Share, 3)?,
                _ => {}
            }
        }
        Some("groups") => {
            seg(SegmentKind::Persona, 1)?;
            seg(SegmentKind::Group, 2)?;
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_rule_is_letters_digits_underscore_and_hyphen_up_to_64() {
        for ok in [
            "a",
            "persona-lib-test",
            "p_1",
            "6f1c2a9e-1d2b-4c3d-9e8f-0123456789ab",
            &"Z".repeat(64),
        ] {
            assert!(is_safe_segment(ok), "{ok:?}");
        }
        for bad in [
            "",
            ".",
            "..",
            "a/b",
            "/abs",
            "a\\b",
            "a\0b",
            "a b",
            "a.b",
            "é",
            "a\n",
            &"a".repeat(65),
        ] {
            assert!(!is_safe_segment(bad), "{bad:?}");
        }
    }

    #[test]
    fn the_refusal_never_echoes_the_id() {
        let e = check(SegmentKind::Persona, "../secret\u{7}").unwrap_err();
        let text = e.to_string();
        assert!(!text.contains("secret"));
        assert_eq!(
            text,
            "Quiet Rabbit can't store data for this persona, because its ID has \
             characters that can't be used in a file name."
        );
    }

    #[test]
    fn the_loose_check_refuses_only_what_breaks_the_path() {
        for ok in ["out-1", "a.b", "Ünïcode", "x y"] {
            assert!(check_loose(SegmentKind::Document, ok).is_ok(), "{ok:?}");
        }
        for bad in [
            "",
            ".",
            "..",
            "a/b",
            "a\\b",
            "a\0b",
            "a\nb",
            &"a".repeat(256),
        ] {
            assert!(check_loose(SegmentKind::Document, bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_finished_path_with_dot_dot_or_nul_is_refused() {
        assert!(check_db_path(Path::new("/x/users/u/../y/personal.db")).is_err());
        // components() drops a "." inside a path, which is harmless; a leading
        // one is kept and refused.
        assert!(check_db_path(Path::new("./personal.db")).is_err());
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let nul = std::ffi::OsStr::from_bytes(b"/x/a\0b/personal.db");
            assert!(check_db_path(Path::new(nul)).is_err());
        }
        assert!(check_db_path(Path::new("/x/users/u/personas/p/personal.db")).is_ok());
    }

    /// R42-4 (handoff 7 task 42, inverted here, items.id=1030). The finding's test
    /// showed these ids pass check_loose; on Windows `Path::join("C:evil")`
    /// replaces the base path, and `name:stream` names an alternate data stream.
    /// Fails on the old code, passes once check_loose refuses ':'.
    #[test]
    fn r42_4_check_loose_refuses_a_drive_prefix() {
        for id in ["C:", "C:evil", "c:evil", "focus:stream", "x::$DATA"] {
            assert!(check_loose(SegmentKind::Focus, id).is_err(), "{id}");
        }
    }

    /// Windows file-name rules, checked on every OS (items.id=1030 R42-4): an id
    /// that travels through an import or a data-folder move must name the same
    /// plain folder everywhere. Fixtures are Windows-style ids, run on Linux.
    #[test]
    fn check_loose_refuses_what_windows_would_read_as_something_else() {
        for bad in [
            // A device, not a file, in any folder, with or without an extension.
            "CON",
            "con",
            "Prn",
            "AUX",
            "NUL",
            "nul.txt",
            "COM1",
            "com9.log",
            "LPT1",
            "lpt0",
            "COM\u{b9}",
            "LPT\u{b3}.x",
            "CON .txt",
            "con.",
            // Windows drops trailing dots and spaces: "a." is the folder "a",
            // and "..." would collapse.
            "a.",
            "a ",
            "...",
            "a. .",
            // Not allowed in a Windows file name.
            "a<b",
            "a>b",
            "a\"b",
            "a|b",
            "a?b",
            "a*b",
            // UNC and device-namespace shapes (also caught by '\\' and ':').
            "\\\\server\\share",
            "\\\\?\\C:\\x",
            "C:..\\x",
        ] {
            assert!(check_loose(SegmentKind::Topic, bad).is_err(), "{bad:?}");
        }
        for ok in [
            "CONSOLE",
            "con-1",
            "com10",
            "lpt",
            "nul_x",
            "a.b",
            "x y",
            "Ünïcode",
            "out-1",
            "6f1c2a9e-1d2b-4c3d-9e8f-0123456789ab",
            "writing_assistant",
        ] {
            assert!(check_loose(SegmentKind::Topic, ok).is_ok(), "{ok:?}");
        }
    }

    /// The Windows half of R42-4, inverted: no id check_loose accepts leaves the
    /// folder when joined. Compiled and run only on Windows (not run here).
    #[cfg(windows)]
    #[test]
    fn r42_4_on_windows_a_drive_prefixed_id_is_refused_before_the_join() {
        let base = Path::new(r"D:\data\users\u\personas\p\focuses");
        assert!(check_loose(SegmentKind::Focus, "C:evil").is_err());
        for ok in ["writing_assistant", "a.b", "x y"] {
            let joined = base.join(check_loose(SegmentKind::Focus, ok).unwrap());
            assert!(joined.starts_with(base), "{joined:?}");
        }
    }
}
