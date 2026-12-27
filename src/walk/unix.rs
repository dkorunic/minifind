// SPDX-FileCopyrightText: 2022 Dinko Korunic <dinko.korunic@gmail.com>
// SPDX-License-Identifier: MIT

//! Unix leaf I/O for the walker: getdents-based directory listing via rustix.
//!
//! Children are opened and stat'd *relative to their parent directory fd*
//! ([`DirFd`]), which the walker shares down the queue as `Arc<DirFd>`. That
//! same fd is also iterated on Linux, by exactly one worker: `openat`/`statat`
//! lookups never touch the directory offset, so siblings resolving names
//! through the fd cannot disturb the iteration, and no second open is needed.

use crate::filetype::EntryType;
use crate::meta::{self, Meta};
use rustix::fs::{self, AtFlags, FileType as RFileType, Mode, OFlags, CWD};
use rustix::io::Errno;
use std::ffi::{OsStr, OsString};
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

/// A shareable open-directory anchor: one fd, refcounted by the walker via
/// `Arc` so children can `openat`/`statat` relative to it.
pub(crate) type DirFd = OwnedFd;

/// Test seam: makes every parent-relative open fail with `EMFILE`, to exercise
/// the walker's retry deterministically.
#[cfg(test)]
pub(crate) static FORCE_FD_EXHAUSTION: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Whether `err` means the process or system ran out of file descriptors — a
/// transient condition the walker retries rather than reports.
pub(crate) fn fd_exhausted(err: &io::Error) -> bool {
    matches!(Errno::from_io_error(err), Some(Errno::MFILE | Errno::NFILE))
}

fn dir_flags(follow: bool) -> OFlags {
    let mut flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    if !follow {
        // O_NOFOLLOW makes a swapped-to-symlink leaf fail closed
        // (ELOOP/ENOTDIR) rather than redirecting the walk.
        flags |= OFlags::NOFOLLOW;
    }
    flags
}

/// `(dev, ino)` of `path`, following symlinks (used to seed roots).
///
/// `dev_t`/`ino_t` width and signedness vary per Unix (`dev_t` is `i32` on
/// macOS, `u64` on Linux), so the widening is sign-extending there. That is
/// harmless: the pair is an opaque identity token, only ever compared for
/// equality (same-filesystem and symlink-loop checks), and sign extension is
/// injective — distinct `dev_t`s stay distinct.
#[allow(clippy::cast_sign_loss)]
pub(crate) fn path_id(path: &Path) -> io::Result<(u64, u64)> {
    let st = fs::statat(CWD, path, AtFlags::empty())?;
    Ok((st.st_dev as u64, st.st_ino as u64))
}

/// Opens a directory by absolute path: a command-line root, or a child whose
/// parent fd was given up under fd exhaustion. `follow` resolves a final
/// symlink; real subdirectories use `O_NOFOLLOW`.
pub(crate) fn open_path(path: &Path, follow: bool) -> io::Result<DirFd> {
    Ok(fs::openat(CWD, path, dir_flags(follow), Mode::empty())?)
}

/// Opens a child directory relative to its parent's fd — closing the
/// intermediate-component swap window an absolute reopen leaves open.
pub(crate) fn open_child(
    parent: &DirFd,
    leaf: &OsStr,
    follow: bool,
) -> io::Result<DirFd> {
    #[cfg(test)]
    if FORCE_FD_EXHAUSTION.load(std::sync::atomic::Ordering::Relaxed) {
        return Err(Errno::MFILE.into());
    }
    Ok(fs::openat(parent, leaf, dir_flags(follow), Mode::empty())?)
}

/// `(dev, ino)` of a child, relative to its parent's fd; needs no new fd.
#[allow(clippy::cast_sign_loss)]
pub(crate) fn id_at(
    dir: &DirFd,
    name: &OsStr,
    follow: bool,
) -> io::Result<(u64, u64)> {
    let st = fs::statat(dir, name, stat_flags(follow))?;
    Ok((st.st_dev as u64, st.st_ino as u64))
}

/// `(dev, ino)` of an open directory (for same-fs and loop checks). Widening
/// is an identity token, as in [`path_id`].
#[allow(clippy::cast_sign_loss)]
pub(crate) fn dir_id(fd: &DirFd) -> io::Result<(u64, u64)> {
    let st = fs::fstat(fd)?;
    Ok((st.st_dev as u64, st.st_ino as u64))
}

/// Invokes `f` with the raw name and resolved type of each entry (excluding
/// `.`/`..`), stopping early when `f` returns `false`. The name borrows the
/// read buffer, so rejected entries cost no allocation. Must be called at most
/// once per `fd`, as it consumes the directory offset.
///
/// `DT_UNKNOWN` is resolved with a `statat` relative to the directory fd
/// (cheaper and TOCTOU-consistent with the anchored open); an entry whose type
/// cannot be resolved is skipped.
pub(crate) fn for_each_entry(
    fd: &DirFd,
    mut f: impl FnMut(&OsStr, EntryType) -> bool,
) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    let mut buf: Vec<u8> = Vec::with_capacity(32 * 1024);
    #[cfg(target_os = "linux")]
    let mut dir = fs::RawDir::new(fd, buf.spare_capacity_mut());
    // Reopens the directory. Iterating a dup of the shared fd instead saves a
    // syscall but made macOS walks 60% slower (measured).
    #[cfg(not(target_os = "linux"))]
    let mut dir = fs::Dir::read_from(fd)?;

    // RawDir lends its entries, so it is no Iterator for a `for` loop
    #[allow(clippy::while_let_on_iterator)]
    while let Some(entry) = dir.next() {
        let entry = entry?;
        let bytes = entry.file_name().to_bytes();
        if bytes == b"." || bytes == b".." {
            continue;
        }
        let name = OsStr::from_bytes(bytes);
        let ty = match map_type(entry.file_type()) {
            Some(t) => t,
            None => match type_at(fd, name, false) {
                Ok(t) => t,
                Err(_) => continue,
            },
        };
        if !f(name, ty) {
            break;
        }
    }
    Ok(())
}

/// Fetches the metadata fields named by `mask` for a child, relative to its
/// parent dir fd. On Linux a `statx` with a minimal field mask; on other Unix
/// a `statat` (full `stat`, mask ignored). `follow` resolves a final symlink.
pub(crate) fn stat_at(
    dir: &DirFd,
    name: &OsStr,
    follow: bool,
    mask: u32,
) -> io::Result<Meta> {
    do_stat(dir, name, follow, mask)
}

/// Like [`stat_at`] but for a command-line root, addressed by absolute path.
pub(crate) fn stat_root(
    path: &Path,
    follow: bool,
    mask: u32,
) -> io::Result<Meta> {
    do_stat(CWD, path, follow, mask)
}

#[cfg(target_os = "linux")]
fn do_stat(
    dirfd: impl rustix::fd::AsFd,
    path: impl rustix::path::Arg,
    follow: bool,
    mask: u32,
) -> io::Result<Meta> {
    let flags = stat_flags(follow);
    let sx = fs::statx(dirfd, path, flags, to_statx_flags(mask))?;
    Ok(Meta {
        size: sx.stx_size,
        mtime: (sx.stx_mtime.tv_sec, sx.stx_mtime.tv_nsec),
        ctime: (sx.stx_ctime.tv_sec, sx.stx_ctime.tv_nsec),
        atime: (sx.stx_atime.tv_sec, sx.stx_atime.tv_nsec),
        mode: u32::from(sx.stx_mode),
        uid: sx.stx_uid,
        gid: sx.stx_gid,
        nlink: u64::from(sx.stx_nlink),
        ino: sx.stx_ino,
    })
}

#[cfg(target_os = "linux")]
fn to_statx_flags(mask: u32) -> rustix::fs::StatxFlags {
    use rustix::fs::StatxFlags as S;
    let pairs = [
        (meta::mask::SIZE, S::SIZE),
        (meta::mask::MTIME, S::MTIME),
        (meta::mask::CTIME, S::CTIME),
        (meta::mask::ATIME, S::ATIME),
        (meta::mask::MODE, S::MODE),
        (meta::mask::UID, S::UID),
        (meta::mask::GID, S::GID),
        (meta::mask::NLINK, S::NLINK),
        (meta::mask::INO, S::INO),
    ];
    pairs.iter().fold(S::empty(), |acc, &(bit, flag)| {
        if mask & bit != 0 {
            acc | flag
        } else {
            acc
        }
    })
}

#[cfg(all(unix, not(target_os = "linux")))]
fn do_stat(
    dirfd: impl rustix::fd::AsFd,
    path: impl rustix::path::Arg,
    follow: bool,
    _mask: u32,
) -> io::Result<Meta> {
    let st = fs::statat(dirfd, path, stat_flags(follow))?;
    #[cfg(not(target_os = "netbsd"))]
    let nsec = [st.st_mtime_nsec, st.st_ctime_nsec, st.st_atime_nsec];
    #[cfg(target_os = "netbsd")]
    let nsec = [st.st_mtimensec, st.st_ctimensec, st.st_atimensec];
    // always below 1e9
    let [mns, cns, ans] = nsec.map(|n| u32::try_from(n).unwrap_or(0));
    Ok(Meta {
        // off_t is signed but stat never reports a negative size
        size: u64::try_from(st.st_size).unwrap_or(0),
        mtime: (st.st_mtime as i64, mns),
        ctime: (st.st_ctime as i64, cns),
        atime: (st.st_atime as i64, ans),
        mode: u32::from(st.st_mode),
        uid: st.st_uid,
        gid: st.st_gid,
        nlink: u64::from(st.st_nlink),
        ino: st.st_ino as u64,
    })
}

fn stat_flags(follow: bool) -> AtFlags {
    if follow {
        AtFlags::empty()
    } else {
        AtFlags::SYMLINK_NOFOLLOW
    }
}

/// `faccessat` for `-readable`/`-writable`/`-executable`. Checks the *real*
/// uid/gid (no `AT_EACCESS`), like find's `access(2)`-based predicates.
pub(crate) fn access_at(dir: &DirFd, name: &OsStr, mode: u8) -> bool {
    do_access(dir, name, mode)
}

pub(crate) fn access_root(path: &Path, mode: u8) -> bool {
    do_access(CWD, path, mode)
}

fn do_access(
    dirfd: impl rustix::fd::AsFd,
    path: impl rustix::path::Arg,
    mode: u8,
) -> bool {
    use rustix::fs::Access;
    let mut acc = Access::empty();
    if mode & meta::access::READ != 0 {
        acc |= Access::READ_OK;
    }
    if mode & meta::access::WRITE != 0 {
        acc |= Access::WRITE_OK;
    }
    if mode & meta::access::EXEC != 0 {
        acc |= Access::EXEC_OK;
    }
    fs::accessat(dirfd, path, acc, AtFlags::empty()).is_ok()
}

/// Reads a symlink's target (for `-lname`), relative to the parent dir fd.
pub(crate) fn readlink_at(dir: &DirFd, name: &OsStr) -> Option<OsString> {
    do_readlink(dir, name)
}

pub(crate) fn readlink_root(path: &Path) -> Option<OsString> {
    do_readlink(CWD, path)
}

fn do_readlink(
    dirfd: impl rustix::fd::AsFd,
    path: impl rustix::path::Arg,
) -> Option<OsString> {
    let target = fs::readlinkat(dirfd, path, Vec::new()).ok()?;
    Some(OsStr::from_bytes(target.to_bytes()).to_owned())
}

/// An entry's type via a `statat` relative to its directory fd; `follow`
/// yields the type of a symlink's target.
pub(crate) fn type_at(
    dir: &DirFd,
    name: &OsStr,
    follow: bool,
) -> io::Result<EntryType> {
    let st = fs::statat(dir, name, stat_flags(follow))?;
    map_type(RFileType::from_raw_mode(st.st_mode))
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidData))
}

fn map_type(ft: RFileType) -> Option<EntryType> {
    match ft {
        RFileType::RegularFile => Some(EntryType::File),
        RFileType::Directory => Some(EntryType::Dir),
        RFileType::Symlink => Some(EntryType::Symlink),
        RFileType::BlockDevice => Some(EntryType::BlockDevice),
        RFileType::CharacterDevice => Some(EntryType::CharDevice),
        RFileType::Fifo => Some(EntryType::Fifo),
        RFileType::Socket => Some(EntryType::Socket),
        RFileType::Unknown => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use tempfile::TempDir;

    // Locks the fd-sharing invariant: a sibling stat through the very fd being
    // iterated must not perturb the iteration.
    #[test]
    fn concurrent_statat_does_not_perturb_iteration() {
        let tmp = TempDir::new().unwrap();
        for i in 0..5000 {
            std::fs::write(tmp.path().join(format!("f{i}")), b"x").unwrap();
        }
        let dir = Arc::new(open_path(tmp.path(), false).unwrap());

        let stop = Arc::new(AtomicBool::new(false));
        let hammer = {
            let dir = Arc::clone(&dir);
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    // statat against the shared description; must not touch
                    // the directory-stream position.
                    let _ = fs::statat(&*dir, "f0", AtFlags::SYMLINK_NOFOLLOW);
                }
            })
        };

        let mut names = Vec::new();
        for_each_entry(&dir, |name, _ty| {
            names.push(name.to_owned());
            true
        })
        .unwrap();

        stop.store(true, Ordering::Relaxed);
        hammer.join().unwrap();

        names.sort();
        assert_eq!(names.len(), 5000, "iteration set must be unperturbed");
    }
}
