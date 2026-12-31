//! Files by the open directory that they are in. This runs as root in places where
//! others may write, so no name is looked up twice, and no link of somebody else's
//! leads out of its place.

use crate::names;
use crate::sys::{self, cvt};
use std::collections::VecDeque;
use std::ffi::{CStr, CString, OsStr, OsString};
use std::fs::File;
use std::io::{self, ErrorKind};
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

const DIRECTORY: i32 = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW;
/// So many links are followed on the way to one file.
const MOST_LINKS: usize = 40;

/// What `stat` says of a name, without following it.
#[derive(Clone, Copy, Debug)]
pub struct About {
    pub mode: u32,
    pub uid: u32,
    pub device: u64,
}

impl About {
    pub fn is(&self, kind: libc::mode_t) -> bool {
        self.mode & libc::S_IFMT as u32 == kind as u32
    }
}

pub fn name(text: &OsStr) -> io::Result<CString> {
    CString::new(text.as_bytes()).map_err(|_| io::Error::from(ErrorKind::InvalidInput))
}

pub fn open(directory: &File, name: &CStr, flags: i32, mode: u32) -> io::Result<File> {
    let flags = flags | libc::O_CLOEXEC;
    let fd = cvt(unsafe {
        libc::openat(
            directory.as_raw_fd(),
            name.as_ptr(),
            flags,
            mode as libc::c_uint,
        )
    })?;
    Ok(unsafe { File::from_raw_fd(fd) })
}

pub fn open_directory(directory: &File, name: &CStr) -> io::Result<File> {
    open(directory, name, DIRECTORY, 0)
}

/// Without a mark that it was read, where that is allowed: that is for the owner.
pub fn open_quietly(directory: &File, name: &CStr) -> io::Result<File> {
    match open(directory, name, DIRECTORY | libc::O_NOATIME, 0) {
        Err(error) if error.kind() == ErrorKind::PermissionDenied => {
            open_directory(directory, name)
        }
        other => other,
    }
}

/// The error of `open_directory` for a name that is something else.
pub fn is_no_directory(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(libc::ENOTDIR | libc::ELOOP))
}

/// None if there is no such name.
pub fn about(directory: &File, name: &CStr) -> io::Result<Option<About>> {
    let mut stat = MaybeUninit::<libc::stat>::zeroed();
    let result = cvt(unsafe {
        libc::fstatat(
            directory.as_raw_fd(),
            name.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    });
    match result {
        Ok(_) => {
            let stat = unsafe { stat.assume_init() };
            Ok(Some(About {
                mode: stat.st_mode as u32,
                uid: stat.st_uid,
                device: stat.st_rdev as u64,
            }))
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

pub fn make_directory(directory: &File, name: &CStr, mode: u32) -> io::Result<()> {
    let mode = mode as libc::mode_t;
    cvt(unsafe { libc::mkdirat(directory.as_raw_fd(), name.as_ptr(), mode) })?;
    Ok(())
}

/// `mode` has the kind of the node too.
pub fn make_node(directory: &File, name: &CStr, mode: u32, device: u64) -> io::Result<()> {
    let (mode, device) = (mode as libc::mode_t, device as libc::dev_t);
    cvt(unsafe { libc::mknodat(directory.as_raw_fd(), name.as_ptr(), mode, device) })?;
    Ok(())
}

pub fn make_link(directory: &File, name: &CStr, target: &CStr) -> io::Result<()> {
    cvt(unsafe { libc::symlinkat(target.as_ptr(), directory.as_raw_fd(), name.as_ptr()) })?;
    Ok(())
}

pub fn read_link(directory: &File, name: &CStr) -> io::Result<PathBuf> {
    let mut buffer = vec![0u8; libc::PATH_MAX as usize];
    let length = unsafe {
        libc::readlinkat(
            directory.as_raw_fd(),
            name.as_ptr(),
            buffer.as_mut_ptr().cast(),
            buffer.len(),
        )
    };
    let length = usize::try_from(length).map_err(|_| io::Error::last_os_error())?;
    buffer.truncate(length);
    Ok(PathBuf::from(OsString::from_vec(buffer)))
}

/// Put a link in the place of what is there, so that the name is never missing.
/// Only a directory is removed first.
pub fn replace_by_link(directory: &File, name: &CStr, target: &CStr) -> io::Result<()> {
    if about(directory, name)?.is_some_and(|about| about.is(libc::S_IFDIR)) {
        remove_tree(directory, name)?;
    }
    let new = sys::cstring(&format!(".#tmpfiles{}", sys::random_id()))?;
    make_link(directory, &new, target)?;
    let fd = directory.as_raw_fd();
    let renamed = cvt(unsafe { libc::renameat(fd, new.as_ptr(), fd, name.as_ptr()) });
    if let Err(error) = renamed {
        // The first error is the one to tell.
        let _ = remove(directory, &new, false);
        return Err(error);
    }
    Ok(())
}

pub fn remove(directory: &File, name: &CStr, is_directory: bool) -> io::Result<()> {
    let flags = if is_directory { libc::AT_REMOVEDIR } else { 0 };
    cvt(unsafe { libc::unlinkat(directory.as_raw_fd(), name.as_ptr(), flags) })?;
    Ok(())
}

/// The names in a directory, sorted.
pub fn list(directory: &File) -> io::Result<Vec<CString>> {
    names_in(open_directory(directory, c".")?)
}

pub fn list_quietly(directory: &File) -> io::Result<Vec<CString>> {
    names_in(open_quietly(directory, c".")?)
}

/// The descriptor is at the start and of no other use: `closedir` closes it.
fn names_in(own: File) -> io::Result<Vec<CString>> {
    let mut names = Vec::new();
    unsafe {
        let stream = libc::fdopendir(own.as_raw_fd());
        if stream.is_null() {
            return Err(io::Error::last_os_error());
        }
        std::mem::forget(own);
        loop {
            let entry = libc::readdir(stream);
            if entry.is_null() {
                break;
            }
            let name = CStr::from_ptr((*entry).d_name.as_ptr());
            if name != c"." && name != c".." {
                names.push(name.to_owned());
            }
        }
        libc::closedir(stream);
    }
    names.sort();
    Ok(names)
}

/// Remove a file, or a directory with all that is in it. What is mounted there stays.
pub fn remove_tree(directory: &File, name: &CStr) -> io::Result<()> {
    match open_directory(directory, name) {
        Ok(inner) => {
            if inner.metadata()?.dev() != directory.metadata()?.dev() {
                return Ok(());
            }
            empty(&inner)?;
            remove(directory, name, true)
        }
        Err(error) if is_no_directory(&error) => remove(directory, name, false),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// Remove what is in a directory.
pub fn empty(directory: &File) -> io::Result<()> {
    list(directory)?
        .iter()
        .try_for_each(|name| remove_tree(directory, name))
}

fn parts(path: &Path) -> impl DoubleEndedIterator<Item = OsString> + '_ {
    path.components().filter_map(|part| match part {
        Component::Normal(name) => Some(name.to_os_string()),
        Component::ParentDir => Some(OsString::from("..")),
        _ => None,
    })
}

/// systemd's rule: from what root owns one may go anywhere, and from what somebody
/// else owns only to what is theirs too.
fn is_safe(from: u32, to: u32) -> io::Result<()> {
    if from == 0 || from == to {
        return Ok(());
    }
    Err(io::Error::other(format!(
        "Unsafe path: a directory or link of user {from} leads to one of user {to}"
    )))
}

/// The directory `path` below `root`. With `make` the directories that are missing are
/// made, and with `replace` also in the place of something else.
pub fn walk(root: &File, path: &Path, make: bool, replace: bool) -> io::Result<File> {
    let mut todo: VecDeque<OsString> = parts(path).collect();
    let mut above = Vec::new();
    let mut here = root.try_clone()?;
    let mut links = 0;
    // Whoever made a link on the way. From there on only what is theirs is safe: anybody
    // can put a link into /tmp, which root owns.
    let mut guide = 0;
    while let Some(part) = todo.pop_front() {
        let owner = here.metadata()?.uid();
        if part == ".." {
            if let Some(up) = above.pop() {
                here = up;
                is_safe(owner, here.metadata()?.uid())?;
                is_safe(guide, here.metadata()?.uid())?;
            }
            continue;
        }
        let part = name(&part)?;
        let made = || {
            match make_directory(&here, &part, 0o755) {
                Err(error) if error.kind() != ErrorKind::AlreadyExists => return Err(error),
                _ => {}
            }
            open_directory(&here, &part)
        };
        let next = match open_directory(&here, &part) {
            Ok(next) => next,
            Err(error) if make && error.kind() == ErrorKind::NotFound => made()?,
            Err(error) if is_no_directory(&error) => {
                let Some(link) = about(&here, &part)? else {
                    return Err(error);
                };
                if link.is(libc::S_IFLNK) {
                    links += 1;
                    if links > MOST_LINKS {
                        return Err(io::Error::from_raw_os_error(libc::ELOOP));
                    }
                    is_safe(owner, link.uid)?;
                    is_safe(guide, link.uid)?;
                    guide = if guide == 0 { link.uid } else { guide };
                    let target = read_link(&here, &part)?;
                    if target.is_absolute() {
                        is_safe(link.uid, root.metadata()?.uid())?;
                        above.clear();
                        here = root.try_clone()?;
                    }
                    parts(&target).rev().for_each(|part| todo.push_front(part));
                    continue;
                }
                if !make || !replace {
                    return Err(error);
                }
                remove(&here, &part, false)?;
                made()?
            }
            Err(error) => return Err(error),
        };
        is_safe(owner, next.metadata()?.uid())?;
        is_safe(guide, next.metadata()?.uid())?;
        above.push(std::mem::replace(&mut here, next));
    }
    Ok(here)
}

/// The directory that has the last part of `path`, and that name. `/` is `.` in itself.
pub fn place(
    root: &File,
    path: &Path,
    make: bool,
    replace: bool,
) -> io::Result<(File, CString)> {
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(last)) => Ok((walk(root, parent, make, replace)?, name(last)?)),
        _ => Ok((root.try_clone()?, c".".to_owned())),
    }
}

/// The way to it, or None if it is not there.
pub fn find(root: &File, path: &Path) -> io::Result<Option<(File, CString)>> {
    match place(root, path, false, false) {
        Ok((directory, name)) => {
            let there = about(&directory, &name)?.is_some();
            Ok(there.then_some((directory, name)))
        }
        Err(error) if error.kind() == ErrorKind::NotFound || is_no_directory(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

/// A name with a dot has to be asked for with one.
fn fits_name(pattern: &str, name: &str) -> bool {
    names::glob(pattern, name) && (pattern.starts_with('.') || !name.starts_with('.'))
}

/// Whether a pattern has this path.
pub fn fits(pattern: &Path, path: &Path) -> bool {
    let (mut pattern, mut path) = (parts(pattern), parts(path));
    loop {
        match (pattern.next(), path.next()) {
            (None, None) => return true,
            (Some(a), Some(b)) if fits_name(&a.to_string_lossy(), &b.to_string_lossy()) => {}
            _ => return false,
        }
    }
}

/// The paths that fit a pattern.
pub fn glob(root: &File, pattern: &Path) -> io::Result<Vec<PathBuf>> {
    let mut found = vec![PathBuf::from("/")];
    for part in parts(pattern) {
        let part = part.to_string_lossy();
        if !part.contains(['*', '?', '[']) {
            found.iter_mut().for_each(|path| path.push(&*part));
            continue;
        }
        let mut next = Vec::new();
        for path in &found {
            let directory = match walk(root, path, false, false) {
                Ok(directory) => directory,
                Err(error) if error.kind() == ErrorKind::NotFound || is_no_directory(&error) => {
                    continue;
                }
                Err(error) => return Err(error),
            };
            for name in list(&directory)? {
                let text = name.to_string_lossy();
                if fits_name(&part, &text) {
                    next.push(path.join(OsStr::from_bytes(name.to_bytes())));
                }
            }
        }
        found = next;
    }
    Ok(found)
}
