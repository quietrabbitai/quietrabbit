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
//! The chosen folder must exist, and this module never creates it. Choosing it
//! leaves `quietrabbit/folder.marker` in it, and every use requires the marker:
//! a folder that is gone (an unplugged disk, a share not mounted) or an empty
//! mount point standing where it was is `Paused`, nothing is created there,
//! and the next sweep that finds it carries on. The device number was not used:
//! it changes when a network or removable volume is mounted again.
//!
//! The chosen folder may not be, be inside, or contain the app's data root,
//! checked at every use, so a link changed later does not get through. Unix
//! compares device and inode up both ancestries (letter case, links); Windows
//! compares canonical paths. A bind mount of a folder INSIDE the data root is
//! not seen.
//!
//! Only `is_symlink()` refuses on Windows, never every reparse point: cloud
//! placeholder files are reparse points and must keep working.

use std::path::{Path, PathBuf};

use crate::persistence::path_segment::{self, SegmentKind, UnsafePathSegment};

/// The largest update file that is written or read.
pub const MAX_SHARE_FILE_BYTES: usize = 4 * 1024 * 1024;

const LEVELS: [&str; 2] = ["quietrabbit", "persona-shares"];
const UPDATE_NAME: &str = "update.qrshare";
const MARKER_NAME: &str = "folder.marker";
const MARKER_TEXT: &[u8] =
    b"Quiet Rabbit uses this file to tell that this folder is there. Please leave it in place.\n";
const TEMP_PREFIX: &str = ".update.";
const TEMP_SUFFIX: &str = ".tmp";
/// A temp file of ours older than this was left by a stop, not by a writer.
const STALE_TEMP_AGE: std::time::Duration = std::time::Duration::from_secs(60 * 60);

#[derive(Debug, thiserror::Error)]
pub enum ShareFolderError {
    #[error("Choose a folder that already exists.")]
    NoFolder,
    #[error("This folder is inside Quiet Rabbit's own data folder. Choose a different folder.")]
    InsideData,
    #[error("This folder contains Quiet Rabbit's own data folder. Choose a different folder.")]
    ContainsData,
    #[error(
        "This share is paused because its folder can't be found. It continues by itself when \
         the folder is back. If you can see the folder, choose it again."
    )]
    Paused,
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

/// Checks a folder the user has just chosen and marks it.
pub async fn prepare_folder(folder: &str) -> Result<(), ShareFolderError> {
    let (folder, data) = places(folder);
    blocking(move || os::prepare(&folder, &data)).await
}

/// Whether the chosen folder can be used now; `Paused` when it is not there.
pub async fn check_folder(folder: &str) -> Result<(), ShareFolderError> {
    let (folder, data) = places(folder);
    blocking(move || os::check(&folder, &data)).await
}

/// The update waiting for this share, or None when there is none.
pub async fn read_update(
    folder: &str,
    share_id: &str,
) -> Result<Option<Vec<u8>>, ShareFolderError> {
    let (folder, data) = places(folder);
    let share_id = share_id.to_owned();
    blocking(move || {
        path_segment::check(SegmentKind::Share, &share_id)?;
        os::read(&folder, &data, &share_id, || {}, || {})
    })
    .await
}

/// Replaces this share's update.
pub async fn write_update(
    folder: &str,
    share_id: &str,
    bytes: Vec<u8>,
) -> Result<(), ShareFolderError> {
    let (folder, data) = places(folder);
    let share_id = share_id.to_owned();
    blocking(move || {
        path_segment::check(SegmentKind::Share, &share_id)?;
        if bytes.len() > MAX_SHARE_FILE_BYTES {
            return Err(ShareFolderError::TooLargeToSend);
        }
        os::write(&folder, &data, &share_id, &bytes, || {})
    })
    .await
}

/// The chosen folder and the data root it must stay apart from.
fn places(folder: &str) -> (PathBuf, PathBuf) {
    let data: &Path = &crate::providers::utils::get_data_root();
    (PathBuf::from(folder), data.to_path_buf())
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
        is_temp_name, read_capped, temp_name, ShareFolderError, LEVELS, MARKER_NAME, MARKER_TEXT,
        MAX_SHARE_FILE_BYTES, STALE_TEMP_AGE, UPDATE_NAME,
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

    /// Device and inode of `dir` and of every directory above it, asked from
    /// the handle, so no path is resolved twice.
    fn lineage(dir: &OwnedFd) -> Result<Vec<(u64, u64)>, ShareFolderError> {
        let mut seen: Vec<(u64, u64)> = Vec::new();
        let mut up = String::from(".");
        for _ in 0..256 {
            let st = fs::statat(dir, up.as_str(), AtFlags::empty()).map_err(io)?;
            // The fields' types differ between Linux and macOS.
            #[allow(clippy::unnecessary_cast)]
            let id = (st.st_dev as u64, st.st_ino as u64);
            if seen.last() == Some(&id) {
                break;
            }
            seen.push(id);
            up.push_str("/..");
        }
        Ok(seen)
    }

    fn outside_data_root(folder: &OwnedFd, data: &Path) -> Result<(), ShareFolderError> {
        let data = fs::open(data, DIRECTORY, Mode::empty()).map_err(io)?;
        let (folder, data) = (lineage(folder)?, lineage(&data)?);
        if folder.contains(&data[0]) {
            return Err(ShareFolderError::InsideData);
        }
        if data.contains(&folder[0]) {
            return Err(ShareFolderError::ContainsData);
        }
        Ok(())
    }

    /// The chosen folder, held open. It may be a link: the user chose it.
    fn chosen(
        folder: &Path,
        data: &Path,
        missing: ShareFolderError,
    ) -> Result<OwnedFd, ShareFolderError> {
        let dir = match fs::open(folder, DIRECTORY, Mode::empty()) {
            Ok(dir) => dir,
            // Gone, or a network or user-space mount that lost its server.
            Err(Errno::NOENT | Errno::NOTDIR | Errno::NOTCONN | Errno::STALE | Errno::NODEV) => {
                return Err(missing)
            }
            Err(e) => return Err(io(e)),
        };
        outside_data_root(&dir, data)?;
        Ok(dir)
    }

    /// The first level of a chosen folder that still carries its marker.
    fn marked(folder: &Path, data: &Path) -> Result<OwnedFd, ShareFolderError> {
        let root = chosen(folder, data, ShareFolderError::Paused)?;
        let top = child(&root, LEVELS[0], false)?.ok_or(ShareFolderError::Paused)?;
        match fs::statat(&top, MARKER_NAME, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(st) if FileType::from_raw_mode(st.st_mode) == FileType::RegularFile => Ok(top),
            Ok(_) => Err(refusal(&top, MARKER_NAME)),
            Err(Errno::NOENT) => Err(ShareFolderError::Paused),
            Err(e) => Err(io(e)),
        }
    }

    pub(super) fn check(folder: &Path, data: &Path) -> Result<(), ShareFolderError> {
        marked(folder, data).map(drop)
    }

    pub(super) fn prepare(folder: &Path, data: &Path) -> Result<(), ShareFolderError> {
        let root = chosen(folder, data, ShareFolderError::NoFolder)?;
        let top = child(&root, LEVELS[0], true)?.ok_or(ShareFolderError::NoFolder)?;
        // Read first: a marker that is there needs no write, so a folder the
        // user can only read can still be chosen by someone who only reads.
        match open_marker(&top, OFlags::RDONLY) {
            Ok(Some(st)) if st > 0 => return Ok(()),
            Ok(_) => {}
            Err(e) => return Err(e),
        }
        let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::NOFOLLOW;
        let flags = flags | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC;
        let marker = match fs::openat(&top, MARKER_NAME, flags, Mode::from_raw_mode(0o666)) {
            Ok(marker) => marker,
            Err(Errno::LOOP) => return Err(ShareFolderError::Link),
            Err(Errno::ISDIR | Errno::NXIO) => return Err(ShareFolderError::NotOrdinary),
            Err(e) => return Err(io(e)),
        };
        let st = fs::fstat(&marker).map_err(io)?;
        if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
            return Err(ShareFolderError::NotOrdinary);
        }
        if st.st_size == 0 {
            let mut marker = std::fs::File::from(marker);
            marker.write_all(MARKER_TEXT)?;
            marker.sync_all()?;
        }
        fs::fsync(&top).map_err(io)
    }

    /// The size of the marker that is there, opened with `access`; None when
    /// there is none.
    fn open_marker(top: &OwnedFd, access: OFlags) -> Result<Option<i64>, ShareFolderError> {
        let flags = access | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC;
        let marker = match fs::openat(top, MARKER_NAME, flags, Mode::empty()) {
            Ok(marker) => marker,
            Err(Errno::NOENT) => return Ok(None),
            Err(Errno::LOOP) => return Err(ShareFolderError::Link),
            Err(Errno::NXIO) => return Err(ShareFolderError::NotOrdinary),
            Err(e) => return Err(io(e)),
        };
        let st = fs::fstat(&marker).map_err(io)?;
        if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
            return Err(ShareFolderError::NotOrdinary);
        }
        // st_size's type differs between platforms.
        #[allow(clippy::unnecessary_cast)]
        Ok(Some(st.st_size as i64))
    }

    /// The share's own directory, held open. None when a level is missing and
    /// `create` is false. The marked level itself is never created here.
    fn share_dir(
        folder: &Path,
        data: &Path,
        share_id: &str,
        create: bool,
    ) -> Result<Option<OwnedFd>, ShareFolderError> {
        let mut dir = marked(folder, data)?;
        for name in [LEVELS[1], share_id] {
            match child(&dir, name, create)? {
                Some(next) => dir = next,
                None => return Ok(None),
            }
        }
        Ok(Some(dir))
    }

    pub(super) fn read(
        folder: &Path,
        data: &Path,
        share_id: &str,
        opened: impl FnOnce(),
        found: impl FnOnce(),
    ) -> Result<Option<Vec<u8>>, ShareFolderError> {
        let Some(dir) = share_dir(folder, data, share_id, false)? else {
            return Ok(None);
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
        data: &Path,
        share_id: &str,
        bytes: &[u8],
        opened: impl FnOnce(),
    ) -> Result<(), ShareFolderError> {
        let dir = share_dir(folder, data, share_id, true)?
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
        is_temp_name, read_capped, temp_name, ShareFolderError, LEVELS, MARKER_NAME, MARKER_TEXT,
        MAX_SHARE_FILE_BYTES, STALE_TEMP_AGE, UPDATE_NAME,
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

    fn outside_data_root(folder: &Path, data: &Path) -> Result<(), ShareFolderError> {
        let (folder, data) = (folder.canonicalize()?, data.canonicalize()?);
        if folder.starts_with(&data) {
            return Err(ShareFolderError::InsideData);
        }
        if data.starts_with(&folder) {
            return Err(ShareFolderError::ContainsData);
        }
        Ok(())
    }

    /// ERROR_NOT_READY, ERROR_BAD_NETPATH, ERROR_BAD_NET_NAME: an empty drive
    /// or a share that is not there.
    const GONE: [i32; 3] = [21, 53, 67];

    /// The chosen folder's identity. It may be a link: the user chose it.
    fn chosen(
        folder: &Path,
        data: &Path,
        missing: ShareFolderError,
    ) -> Result<Identity, ShareFolderError> {
        let identity = match directory(folder, true) {
            Ok(identity) => identity,
            Err(ShareFolderError::Io(e))
                if e.kind() == std::io::ErrorKind::NotFound
                    || e.raw_os_error().is_some_and(|c| GONE.contains(&c)) =>
            {
                return Err(missing)
            }
            Err(ShareFolderError::NotOrdinary) => return Err(missing),
            Err(e) => return Err(e),
        };
        outside_data_root(folder, data)?;
        Ok(identity)
    }

    /// The first level of a chosen folder that still carries its marker, and
    /// the identities down to it.
    fn marked(folder: &Path, data: &Path) -> Result<(PathBuf, Vec<Identity>), ShareFolderError> {
        let root = chosen(folder, data, ShareFolderError::Paused)?;
        let top = folder.join(LEVELS[0]);
        let gone = |e: ShareFolderError| match e {
            ShareFolderError::Io(e) if e.kind() == std::io::ErrorKind::NotFound => {
                ShareFolderError::Paused
            }
            e => e,
        };
        let seen = vec![root, directory(&top, false).map_err(gone)?];
        let marker = open(&top.join(MARKER_NAME), FILE_FLAG_OPEN_REPARSE_POINT)
            .map_err(|e| gone(e.into()))?;
        let kind = marker.metadata()?.file_type();
        if kind.is_symlink() {
            return Err(ShareFolderError::Link);
        }
        if !kind.is_file() {
            return Err(ShareFolderError::NotOrdinary);
        }
        Ok((top, seen))
    }

    pub(super) fn check(folder: &Path, data: &Path) -> Result<(), ShareFolderError> {
        marked(folder, data).map(drop)
    }

    pub(super) fn prepare(folder: &Path, data: &Path) -> Result<(), ShareFolderError> {
        chosen(folder, data, ShareFolderError::NoFolder)?;
        let top = folder.join(LEVELS[0]);
        match std::fs::create_dir(&top) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
        directory(&top, false)?;
        // Read first, as on unix: a marker that is there needs no write.
        match open(&top.join(MARKER_NAME), FILE_FLAG_OPEN_REPARSE_POINT) {
            Ok(marker) => {
                let meta = marker.metadata()?;
                if meta.file_type().is_symlink() {
                    return Err(ShareFolderError::Link);
                }
                if !meta.file_type().is_file() {
                    return Err(ShareFolderError::NotOrdinary);
                }
                if meta.len() > 0 {
                    return Ok(());
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        let mut marker = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(top.join(MARKER_NAME))?;
        let meta = marker.metadata()?;
        if meta.file_type().is_symlink() {
            return Err(ShareFolderError::Link);
        }
        if meta.len() == 0 {
            marker.write_all(MARKER_TEXT)?;
            marker.sync_all()?;
        }
        Ok(())
    }

    /// The share's directory and the identity of every level down to it. The
    /// marked level itself is never created here.
    fn walk(
        folder: &Path,
        data: &Path,
        share_id: &str,
        create: bool,
    ) -> Result<(PathBuf, Vec<Identity>), ShareFolderError> {
        let (mut path, mut seen) = marked(folder, data)?;
        for name in [LEVELS[1], share_id] {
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

    fn unchanged(folder: &Path, data: &Path, share_id: &str, before: &[Identity]) -> bool {
        walk(folder, data, share_id, false).is_ok_and(|(_, after)| after == before)
    }

    pub(super) fn read(
        folder: &Path,
        data: &Path,
        share_id: &str,
        opened: impl FnOnce(),
        found: impl FnOnce(),
    ) -> Result<Option<Vec<u8>>, ShareFolderError> {
        let (dir, before) = match walk(folder, data, share_id, false) {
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
        if !unchanged(folder, data, share_id, &before) {
            return Err(ShareFolderError::Changed);
        }
        Ok(Some(bytes))
    }

    pub(super) fn write(
        folder: &Path,
        data: &Path,
        share_id: &str,
        bytes: &[u8],
        opened: impl FnOnce(),
    ) -> Result<(), ShareFolderError> {
        let (dir, before) = walk(folder, data, share_id, true)?;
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
        if !unchanged(folder, data, share_id, &before) {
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
