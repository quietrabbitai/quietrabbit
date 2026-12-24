//! items.id=1038: the persona-share folder, which other programs and other
//! people can write. Both persona sync engines read and write
//! `<folder>/quietrabbit/persona-shares/<share_id>/update.qrshare` through this
//! module and nowhere else.
//!
//! Unix: the chosen folder is opened once and every level below it is opened
//! from its parent's HANDLE, refusing a link. The temp file, the rename and the
//! read all go through the last handle, so swapping a directory while this runs
//! changes nothing. A file is opened first and judged by its handle (ordinary
//! file, size) before a byte is used, never by its path. The chosen folder
//! itself may be a link: the user chose it.
//!
//! Windows: the same levels are checked, and each directory's identity (volume
//! and file number) is taken before the work and compared after it. A change
//! throws the result away and reports it. STILL OPEN there: a directory swapped
//! and swapped back between the two looks is not seen, and a write already made
//! through a swapped directory stays where it landed.
//!
//! Only `is_symlink()` refuses on Windows, never every reparse point: cloud
//! placeholder files are reparse points and must keep working.

use std::path::PathBuf;

use crate::persistence::path_segment::{self, SegmentKind, UnsafePathSegment};

/// The largest update file that is written or read.
pub const MAX_SHARE_FILE_BYTES: usize = 4 * 1024 * 1024;

const LEVELS: [&str; 2] = ["quietrabbit", "persona-shares"];
const UPDATE_NAME: &str = "update.qrshare";
const TEMP_PREFIX: &str = ".update.";
const TEMP_SUFFIX: &str = ".tmp";
/// A temp file of ours older than this was left by a stop, not by a writer.
const STALE_TEMP_AGE: std::time::Duration = std::time::Duration::from_secs(60 * 60);

#[derive(Debug, thiserror::Error)]
pub enum ShareFolderError {
    #[error(
        "This share folder has a link where a file or folder should be, so nothing was \
         read or written."
    )]
    Link,
    #[error("The shared file isn't an ordinary file, so it wasn't read.")]
    NotOrdinary,
    #[error("An update for this share was too large, so it wasn't applied.")]
    TooLargeToRead,
    #[error("This share is too large to send.")]
    TooLargeToSend,
    #[cfg(windows)]
    #[error("The share folder changed while it was being used, so nothing was taken from it.")]
    Changed,
    #[error(transparent)]
    ShareId(#[from] UnsafePathSegment),
    #[error("The share folder couldn't be used: {0}")]
    Io(#[from] std::io::Error),
}

/// The update waiting for this share, or None when there is none.
pub async fn read_update(
    folder: &str,
    share_id: &str,
) -> Result<Option<Vec<u8>>, ShareFolderError> {
    let folder = PathBuf::from(folder);
    let share_id = share_id.to_owned();
    blocking(move || {
        path_segment::check(SegmentKind::Share, &share_id)?;
        os::read(&folder, &share_id, || {}, || {})
    })
    .await
}

/// Replaces this share's update. The chosen folder must already exist.
pub async fn write_update(
    folder: &str,
    share_id: &str,
    bytes: Vec<u8>,
) -> Result<(), ShareFolderError> {
    let folder = PathBuf::from(folder);
    let share_id = share_id.to_owned();
    blocking(move || {
        path_segment::check(SegmentKind::Share, &share_id)?;
        if bytes.len() > MAX_SHARE_FILE_BYTES {
            return Err(ShareFolderError::TooLargeToSend);
        }
        os::write(&folder, &share_id, &bytes, || {})
    })
    .await
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, ShareFolderError> + Send + 'static,
) -> Result<T, ShareFolderError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|e| ShareFolderError::Io(std::io::Error::other(e)))?
}

fn temp_name() -> Result<String, ShareFolderError> {
    let mut random = [0u8; 8];
    getrandom::fill(&mut random).map_err(|e| std::io::Error::other(e.to_string()))?;
    let hex: String = random.iter().map(|b| format!("{b:02x}")).collect();
    Ok(format!("{TEMP_PREFIX}{hex}{TEMP_SUFFIX}"))
}

fn is_temp_name(name: &str) -> bool {
    name.starts_with(TEMP_PREFIX) && name.ends_with(TEMP_SUFFIX)
}

fn read_capped(file: std::fs::File) -> Result<Vec<u8>, ShareFolderError> {
    use std::io::Read;
    let mut bytes = Vec::new();
    file.take(MAX_SHARE_FILE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_SHARE_FILE_BYTES {
        return Err(ShareFolderError::TooLargeToRead);
    }
    Ok(bytes)
}

/// `opened` runs once the directories are held, `found` once the update file
/// is open and not yet judged: the tests swap things there.
#[cfg(unix)]
mod os {
    use std::io::Write;
    use std::os::fd::OwnedFd;
    use std::path::Path;

    use rustix::fs::{self, AtFlags, FileType, Mode, OFlags};
    use rustix::io::Errno;

    use super::{
        is_temp_name, read_capped, temp_name, ShareFolderError, LEVELS, MAX_SHARE_FILE_BYTES,
        STALE_TEMP_AGE, UPDATE_NAME,
    };

    const DIRECTORY: OFlags = OFlags::RDONLY
        .union(OFlags::DIRECTORY)
        .union(OFlags::CLOEXEC);

    fn io(e: Errno) -> ShareFolderError {
        ShareFolderError::Io(e.into())
    }

    /// Why an open refused to follow or enter `name`. For the message only.
    fn refusal(parent: &OwnedFd, name: &str) -> ShareFolderError {
        match fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(st) if FileType::from_raw_mode(st.st_mode) == FileType::Symlink => {
                ShareFolderError::Link
            }
            _ => ShareFolderError::NotOrdinary,
        }
    }

    fn child(
        parent: &OwnedFd,
        name: &str,
        create: bool,
    ) -> Result<Option<OwnedFd>, ShareFolderError> {
        if create {
            match fs::mkdirat(parent, name, Mode::from_raw_mode(0o777)) {
                Ok(()) => fs::fsync(parent).map_err(io)?,
                Err(Errno::EXIST) => {}
                Err(e) => return Err(io(e)),
            }
        }
        match fs::openat(parent, name, DIRECTORY | OFlags::NOFOLLOW, Mode::empty()) {
            Ok(dir) => Ok(Some(dir)),
            Err(Errno::NOENT) => Ok(None),
            Err(Errno::LOOP | Errno::NOTDIR) => Err(refusal(parent, name)),
            Err(e) => Err(io(e)),
        }
    }

    /// The share's own directory, held open. None when a level is missing and
    /// `create` is false.
    fn share_dir(
        folder: &Path,
        share_id: &str,
        create: bool,
    ) -> Result<Option<OwnedFd>, ShareFolderError> {
        let mut dir = fs::open(folder, DIRECTORY, Mode::empty()).map_err(io)?;
        for name in LEVELS.into_iter().chain([share_id]) {
            match child(&dir, name, create)? {
                Some(next) => dir = next,
                None => return Ok(None),
            }
        }
        Ok(Some(dir))
    }

    pub(super) fn read(
        folder: &Path,
        share_id: &str,
        opened: impl FnOnce(),
        found: impl FnOnce(),
    ) -> Result<Option<Vec<u8>>, ShareFolderError> {
        let dir = match share_dir(folder, share_id, false) {
            Ok(Some(dir)) => dir,
            Ok(None) => return Ok(None),
            Err(ShareFolderError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(None)
            }
            Err(e) => return Err(e),
        };
        opened();
        // NONBLOCK: opening a FIFO with no writer must not wait for one.
        let flags =
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC;
        let file = match fs::openat(&dir, UPDATE_NAME, flags, Mode::empty()) {
            Ok(file) => file,
            Err(Errno::NOENT) => return Ok(None),
            Err(Errno::LOOP) => return Err(ShareFolderError::Link),
            // A socket.
            Err(Errno::NXIO) => return Err(ShareFolderError::NotOrdinary),
            Err(e) => return Err(io(e)),
        };
        found();
        let st = fs::fstat(&file).map_err(io)?;
        if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
            return Err(ShareFolderError::NotOrdinary);
        }
        if u64::try_from(st.st_size).map_or(true, |size| size > MAX_SHARE_FILE_BYTES as u64) {
            return Err(ShareFolderError::TooLargeToRead);
        }
        read_capped(std::fs::File::from(file)).map(Some)
    }

    pub(super) fn write(
        folder: &Path,
        share_id: &str,
        bytes: &[u8],
        opened: impl FnOnce(),
    ) -> Result<(), ShareFolderError> {
        let dir = share_dir(folder, share_id, true)?
            .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotFound))?;
        opened();
        remove_stale_temps(&dir);
        let temp = temp_name()?;
        let flags =
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let file = fs::openat(&dir, &temp, flags, Mode::from_raw_mode(0o666)).map_err(io)?;
        let result = (|| {
            let mut file = std::fs::File::from(file);
            file.write_all(bytes)?;
            file.sync_all()?;
            // Replaces a link at the destination, never follows it.
            fs::renameat(&dir, &temp, &dir, UPDATE_NAME).map_err(io)?;
            fs::fsync(&dir).map_err(io)
        })();
        if result.is_err() {
            let _ = fs::unlinkat(&dir, &temp, AtFlags::empty());
        }
        result
    }

    /// Best effort, our own temp names only.
    fn remove_stale_temps(dir: &OwnedFd) {
        let Ok(entries) = fs::Dir::read_from(dir) else {
            return;
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        for entry in entries.flatten() {
            let Ok(name) = entry.file_name().to_str() else {
                continue;
            };
            if !is_temp_name(name) {
                continue;
            }
            let Ok(st) = fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) else {
                continue;
            };
            // The field's type differs between Linux and macOS.
            #[allow(clippy::unnecessary_cast)]
            let modified = st.st_mtime as i64;
            let old = u64::try_from(modified)
                .is_ok_and(|m| now.saturating_sub(m) > STALE_TEMP_AGE.as_secs());
            if old && FileType::from_raw_mode(st.st_mode) == FileType::RegularFile {
                let _ = fs::unlinkat(dir, name, AtFlags::empty());
            }
        }
    }
}

#[cfg(windows)]
mod os {
    use std::fs::{File, OpenOptions};
    use std::io::Write;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use std::path::{Path, PathBuf};

    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT,
    };

    use super::{
        is_temp_name, read_capped, temp_name, ShareFolderError, LEVELS, MAX_SHARE_FILE_BYTES,
        STALE_TEMP_AGE, UPDATE_NAME,
    };

    type Identity = (u32, u64);

    fn identity(file: &File) -> Result<Identity, ShareFolderError> {
        // SAFETY: the struct is plain integers, valid when zeroed, and the
        // handle is open for as long as `file` is borrowed.
        let info = unsafe {
            let mut info: BY_HANDLE_FILE_INFORMATION = std::mem::zeroed();
            if GetFileInformationByHandle(file.as_raw_handle() as _, &mut info) == 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            info
        };
        let number = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
        Ok((info.dwVolumeSerialNumber, number))
    }

    fn open(path: &Path, flags: u32) -> std::io::Result<File> {
        OpenOptions::new().read(true).custom_flags(flags).open(path)
    }

    /// One directory, opened and judged by its handle. The chosen folder is
    /// followed if it is a link; a level below it is not.
    fn directory(path: &Path, follow: bool) -> Result<Identity, ShareFolderError> {
        let mut flags = FILE_FLAG_BACKUP_SEMANTICS;
        if !follow {
            flags |= FILE_FLAG_OPEN_REPARSE_POINT;
        }
        let dir = open(path, flags)?;
        let kind = dir.metadata()?.file_type();
        if kind.is_symlink() {
            return Err(ShareFolderError::Link);
        }
        if !kind.is_dir() {
            return Err(ShareFolderError::NotOrdinary);
        }
        identity(&dir)
    }

    /// The share's directory and the identity of every level down to it.
    fn walk(
        folder: &Path,
        share_id: &str,
        create: bool,
    ) -> Result<(PathBuf, Vec<Identity>), ShareFolderError> {
        let mut path = folder.to_path_buf();
        let mut seen = vec![directory(&path, true)?];
        for name in LEVELS.into_iter().chain([share_id]) {
            path.push(name);
            if create {
                match std::fs::create_dir(&path) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(e.into()),
                }
            }
            seen.push(directory(&path, false)?);
        }
        Ok((path, seen))
    }

    fn unchanged(folder: &Path, share_id: &str, before: &[Identity]) -> bool {
        walk(folder, share_id, false).is_ok_and(|(_, after)| after == before)
    }

    pub(super) fn read(
        folder: &Path,
        share_id: &str,
        opened: impl FnOnce(),
        found: impl FnOnce(),
    ) -> Result<Option<Vec<u8>>, ShareFolderError> {
        let (dir, before) = match walk(folder, share_id, false) {
            Ok(walked) => walked,
            Err(ShareFolderError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(None)
            }
            Err(e) => return Err(e),
        };
        opened();
        let path = dir.join(UPDATE_NAME);
        // Looked at without following first, then opened normally so a cloud
        // placeholder is filled in; both handles must name one file.
        let looked = match open(&path, FILE_FLAG_OPEN_REPARSE_POINT) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        if looked.metadata()?.file_type().is_symlink() {
            return Err(ShareFolderError::Link);
        }
        let file = File::open(&path)?;
        found();
        if identity(&looked)? != identity(&file)? {
            return Err(ShareFolderError::Changed);
        }
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(ShareFolderError::NotOrdinary);
        }
        if meta.len() > MAX_SHARE_FILE_BYTES as u64 {
            return Err(ShareFolderError::TooLargeToRead);
        }
        let bytes = read_capped(file)?;
        if !unchanged(folder, share_id, &before) {
            return Err(ShareFolderError::Changed);
        }
        Ok(Some(bytes))
    }

    pub(super) fn write(
        folder: &Path,
        share_id: &str,
        bytes: &[u8],
        opened: impl FnOnce(),
    ) -> Result<(), ShareFolderError> {
        let (dir, before) = walk(folder, share_id, true)?;
        opened();
        remove_stale_temps(&dir);
        let temp = dir.join(temp_name()?);
        let target = dir.join(UPDATE_NAME);
        let result = (|| {
            // create_new does not follow a link at the name.
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temp)?;
            file.write_all(bytes)?;
            file.sync_all()?;
            drop(file);
            // NET-11: the rename fails while a reader holds the old file open.
            let mut tries = 1;
            while let Err(e) = std::fs::rename(&temp, &target) {
                if tries == 3 {
                    return Err(e.into());
                }
                tries += 1;
                std::thread::sleep(std::time::Duration::from_secs(1));
            }
            Ok(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&temp);
        }
        if !unchanged(folder, share_id, &before) {
            return Err(ShareFolderError::Changed);
        }
        result
    }

    /// Best effort, our own temp names only.
    fn remove_stale_temps(dir: &Path) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            if !entry.file_name().to_str().is_some_and(is_temp_name) {
                continue;
            }
            // DirEntry::metadata does not follow links.
            let old = entry.metadata().is_ok_and(|m| {
                m.is_file()
                    && m.modified()
                        .ok()
                        .and_then(|t| t.elapsed().ok())
                        .is_some_and(|age| age > STALE_TEMP_AGE)
            });
            if old {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

#[cfg(all(test, unix))]
#[path = "untrusted_folder_io_tests.rs"]
mod tests;
