//! What the lines of tmpfiles.d do to the file system.

use super::at;
use super::clean::{is_harmless, Cleaner};
use super::line::{Item, Value};
use crate::sys;
use std::ffi::{CStr, CString, OsStr};
use std::fs::{self, File, Metadata, Permissions};
use std::io::{self, ErrorKind, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{fchown, MetadataExt, PermissionsExt};
use std::path::Path;

/// Nothing waits for the other end of a pipe or a terminal.
const PLAIN: i32 = libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY;

fn wrong_type(what: &str) -> io::Error {
    io::Error::new(
        ErrorKind::AlreadyExists,
        format!("exists and is not {what}"),
    )
}

/// The value if it is for this file, which is `new` or was there.
fn wanted(value: Value<u32>, new: bool) -> Option<u32> {
    value.and_then(|(value, only_new)| (new || !only_new).then_some(value))
}

/// An open file whose owner and mode change without a second look at its name.
struct Node {
    file: File,
    /// Opened with `O_PATH`: a device or a pipe, which opening could disturb.
    is_path: bool,
}

impl Node {
    fn open(directory: &File, name: &CStr) -> io::Result<Node> {
        let plain = at::about(directory, name)?
            .is_some_and(|about| about.is(libc::S_IFDIR) || about.is(libc::S_IFREG));
        if plain {
            match at::open(directory, name, libc::O_RDONLY | PLAIN, 0) {
                Ok(file) => {
                    return Ok(Node {
                        file,
                        is_path: false,
                    })
                }
                // Some files of /sys can only be written.
                Err(error) if error.kind() == ErrorKind::PermissionDenied => {}
                Err(error) => return Err(error),
            }
        }
        let file = at::open(directory, name, libc::O_PATH | libc::O_NOFOLLOW, 0)?;
        Ok(Node {
            file,
            is_path: true,
        })
    }

    fn chown(&self, user: Option<u32>, group: Option<u32>) -> io::Result<()> {
        if !self.is_path {
            return fchown(&self.file, user, group);
        }
        sys::cvt(unsafe {
            libc::fchownat(
                self.file.as_raw_fd(),
                c"".as_ptr(),
                user.unwrap_or(u32::MAX),
                group.unwrap_or(u32::MAX),
                libc::AT_EMPTY_PATH,
            )
        })?;
        Ok(())
    }

    fn chmod(&self, mode: u32) -> io::Result<()> {
        let mode = Permissions::from_mode(mode);
        if self.is_path {
            let path = format!("/proc/self/fd/{}", self.file.as_raw_fd());
            return fs::set_permissions(path, mode);
        }
        self.file.set_permissions(mode)
    }
}

/// `~` in front of a mode: it only takes away.
fn masked(mode: u32, about: &Metadata) -> u32 {
    let now = about.mode();
    let mut mode = mode;
    for bits in [0o111, 0o222, 0o444] {
        if now & bits == 0 {
            mode &= !bits;
        }
    }
    if about.is_dir() {
        mode
    } else {
        mode & 0o777
    }
}

/// The kernel does not let people make hard links to files of others.
fn links_are_protected() -> bool {
    fs::read_to_string("/proc/sys/fs/protected_hardlinks").is_ok_and(|text| text.trim() == "1")
}

/// Owner and mode as the line has them. What it does not name stays as it is.
fn settle(directory: &File, name: &CStr, item: &Item, new: bool) -> io::Result<()> {
    if item.mode.is_none() && item.user.is_none() && item.group.is_none() {
        return Ok(());
    }
    let node = Node::open(directory, name)?;
    let about = node.file.metadata()?;
    let now = about.mode() & 0o7777;
    let user = wanted(item.user, new).filter(|user| *user != about.uid());
    let group = wanted(item.group, new).filter(|group| *group != about.gid());
    // A link has no mode.
    let mode = wanted(item.mode, new)
        .filter(|_| !about.file_type().is_symlink())
        .map(|mode| {
            if item.mask {
                masked(mode, &about)
            } else {
                mode
            }
        });
    let owner = user.is_some() || group.is_some();
    if !owner && mode.is_none_or(|mode| mode == now) {
        return Ok(());
    }
    if !about.is_dir() && about.nlink() > 1 && !links_are_protected() {
        return Err(io::Error::other(
            "has a second name, and fs.protected_hardlinks is off",
        ));
    }
    if owner {
        // Nobody gets more than both have, in between.
        if let Some(least) = mode.map(|mode| mode & now).filter(|least| *least != now) {
            node.chmod(least)?;
        }
        node.chown(user, group)?;
    }
    // A change of the owner takes the bits for set-user-ID away.
    mode.map_or(Ok(()), |mode| node.chmod(mode))
}

fn file(root: &File, item: &Item) -> io::Result<()> {
    let (directory, name) = at::place(root, &item.path, true, item.replace)?;
    let mode = item.mode.map_or(0o644, |(mode, _)| mode);
    let flags = libc::O_CREAT | libc::O_EXCL | libc::O_WRONLY | PLAIN;
    let mut made = at::open(&directory, &name, flags, mode);
    if matches!(&made, Err(error) if error.kind() == ErrorKind::AlreadyExists) {
        if at::about(&directory, &name)?.is_some_and(|about| about.is(libc::S_IFREG)) {
            if item.force {
                let mut file = at::open(&directory, &name, libc::O_WRONLY | PLAIN, 0)?;
                if !file.metadata()?.is_file() {
                    return Err(wrong_type("a regular file"));
                }
                file.set_len(0)?;
                file.write_all(&item.argument)?;
            }
            return settle(&directory, &name, item, false);
        }
        if !item.replace {
            return Err(wrong_type("a regular file"));
        }
        at::remove_tree(&directory, &name)?;
        made = at::open(&directory, &name, flags, mode);
    }
    made?.write_all(&item.argument)?;
    settle(&directory, &name, item, true)
}

fn directory(root: &File, item: &Item) -> io::Result<()> {
    let (directory, name) = at::place(root, &item.path, true, item.replace)?;
    let mode = item.mode.map_or(0o755, |(mode, _)| mode);
    match at::make_directory(&directory, &name, mode) {
        Ok(()) => settle(&directory, &name, item, true),
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {
            if at::about(&directory, &name)?.is_some_and(|about| about.is(libc::S_IFDIR)) {
                return settle(&directory, &name, item, false);
            }
            if !item.replace {
                return Err(wrong_type("a directory"));
            }
            at::remove(&directory, &name, false)?;
            at::make_directory(&directory, &name, mode)?;
            settle(&directory, &name, item, true)
        }
        Err(error) => Err(error),
    }
}

/// A pipe or a device.
fn node(root: &File, item: &Item) -> io::Result<()> {
    let kind = match item.kind {
        'c' => libc::S_IFCHR,
        'b' => libc::S_IFBLK,
        _ => libc::S_IFIFO,
    };
    let (directory, name) = at::place(root, &item.path, true, item.replace)?;
    if let Some(about) = at::about(&directory, &name)? {
        if about.is(kind) && (item.kind == 'p' || about.device == item.device) {
            return settle(&directory, &name, item, false);
        }
        if !item.force && !item.replace {
            return Ok(());
        }
        at::remove_tree(&directory, &name)?;
    }
    let mode = item.mode.map_or(0o644, |(mode, _)| mode);
    at::make_node(&directory, &name, kind | mode, item.device)?;
    settle(&directory, &name, item, true)
}

fn link(root: &File, item: &Item) -> io::Result<()> {
    let target = Path::new(OsStr::from_bytes(&item.argument));
    if item.if_target {
        // systemd takes a relative target from the root here.
        if at::find(root, &Path::new("/").join(target))?.is_none() {
            return Ok(());
        }
    }
    let (directory, name) = at::place(root, &item.path, true, item.replace)?;
    let text = at::name(target.as_os_str())?;
    match at::make_link(&directory, &name, &text) {
        Ok(()) => settle(&directory, &name, item, true),
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {
            let is_link =
                at::about(&directory, &name)?.is_some_and(|about| about.is(libc::S_IFLNK));
            if is_link && at::read_link(&directory, &name)? == target {
                return settle(&directory, &name, item, false);
            }
            if !item.force && (is_link || !item.replace) {
                return Ok(());
            }
            at::replace_by_link(&directory, &name, &text)?;
            settle(&directory, &name, item, true)
        }
        Err(error) => Err(error),
    }
}

/// Copy a file or a tree with owners and modes. What is there stays as it is.
fn copy(from: (&File, &CStr), to: (&File, &CStr)) -> io::Result<()> {
    let Some(about) = at::about(from.0, from.1)? else {
        return Ok(());
    };
    let there = at::about(to.0, to.1)?;
    if about.is(libc::S_IFDIR) {
        if there.is_none() {
            at::make_directory(to.0, to.1, 0o700)?;
        } else if there.is_some_and(|there| !there.is(libc::S_IFDIR)) {
            return Ok(());
        }
        let source = at::open_directory(from.0, from.1)?;
        let target = at::open_directory(to.0, to.1)?;
        for name in at::list(&source)? {
            copy((&source, &name), (&target, &name))?;
        }
    } else if there.is_some() {
        return Ok(());
    } else if about.is(libc::S_IFREG) {
        let mut source = at::open(from.0, from.1, libc::O_RDONLY | PLAIN, 0)?;
        let flags = libc::O_CREAT | libc::O_EXCL | libc::O_WRONLY | PLAIN;
        let mut target = at::open(to.0, to.1, flags, 0o600)?;
        io::copy(&mut source, &mut target)?;
    } else if about.is(libc::S_IFLNK) {
        let target = at::read_link(from.0, from.1)?.into_os_string().into_vec();
        let target = CString::new(target).map_err(|_| io::Error::from(ErrorKind::InvalidData))?;
        at::make_link(to.0, to.1, &target)?;
    } else {
        at::make_node(to.0, to.1, (about.mode & !0o777) | 0o600, about.device)?;
    }
    if there.is_some() {
        return Ok(());
    }
    let source = Node::open(from.0, from.1)?.file.metadata()?;
    let node = Node::open(to.0, to.1)?;
    let new = node.file.metadata()?;
    let user = Some(source.uid()).filter(|user| *user != new.uid());
    let group = Some(source.gid()).filter(|group| *group != new.gid());
    if user.is_some() || group.is_some() {
        node.chown(user, group)?;
    }
    if source.file_type().is_symlink() {
        return Ok(());
    }
    node.chmod(source.mode() & 0o7777)
}

fn copy_from(root: &File, item: &Item) -> io::Result<()> {
    let source = Path::new(OsStr::from_bytes(&item.argument));
    let Some((source, source_name)) = at::find(root, source)? else {
        return Ok(());
    };
    let (directory, name) = at::place(root, &item.path, true, item.replace)?;
    let there = at::about(&directory, &name)?;
    if let Some(there) = there {
        let same = at::about(&source, &source_name)?
            .is_some_and(|about| there.is(about.mode & libc::S_IFMT));
        if !same && item.replace {
            at::remove_tree(&directory, &name)?;
        } else if !same {
            return Ok(());
        } else if there.is(libc::S_IFDIR)
            && !item.force
            && !at::list(&at::open_directory(&directory, &name)?)?.is_empty()
        {
            return settle(&directory, &name, item, false);
        }
    }
    copy((&source, &source_name), (&directory, &name))?;
    settle(&directory, &name, item, there.is_none())
}

/// Write to a file that is there, as to those of /proc/sys. A link is followed, but
/// not out of a root that is not the system's.
fn write(directory: &File, name: &CStr, item: &Item, is_system: bool) -> io::Result<()> {
    let mut flags = libc::O_WRONLY | libc::O_NONBLOCK | libc::O_NOCTTY;
    if item.force {
        flags |= libc::O_APPEND;
    }
    if !is_system {
        flags |= libc::O_NOFOLLOW;
    }
    at::open(directory, name, flags, 0)?.write_all(&item.argument)?;
    settle(directory, name, item, false)
}

fn settle_tree(directory: &File, name: &CStr, item: &Item) -> io::Result<()> {
    settle(directory, name, item, false)?;
    let inner = match at::open_directory(directory, name) {
        Err(error) if at::is_no_directory(&error) || error.kind() == ErrorKind::NotFound => {
            return Ok(());
        }
        other => other?,
    };
    for name in at::list(&inner)? {
        match settle_tree(&inner, &name, item) {
            // It went away meanwhile.
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            other => other?,
        }
    }
    Ok(())
}

/// Do `action` to each file that fits the path of the line.
fn each(
    root: &File,
    item: &Item,
    action: impl Fn(&File, &CStr) -> io::Result<()>,
) -> io::Result<()> {
    each_path(root, item, |directory, name, _| action(directory, name))
}

fn each_path(
    root: &File,
    item: &Item,
    action: impl Fn(&File, &CStr, &Path) -> io::Result<()>,
) -> io::Result<()> {
    let mut result = Ok(());
    for path in at::glob(root, &item.path)? {
        let done = match at::find(root, &path) {
            Ok(Some((directory, name))) => action(&directory, &name, &path),
            Ok(None) => Ok(()),
            Err(error) => Err(error),
        };
        if let Err(error) = done {
            let text = format!("{}: {error}", path.display());
            result = Err(io::Error::new(error.kind(), text));
        }
    }
    result
}

/// `--create`
pub fn create(root: &File, item: &Item, is_system: bool) -> io::Result<()> {
    match item.kind {
        'f' => file(root, item),
        'd' | 'D' => directory(root, item),
        'p' | 'c' | 'b' => node(root, item),
        'L' => link(root, item),
        'C' => copy_from(root, item),
        'w' => each(root, item, |directory, name| {
            write(directory, name, item, is_system)
        }),
        'e' => each(root, item, |directory, name| {
            match at::about(directory, name)?.is_some_and(|about| about.is(libc::S_IFDIR)) {
                true => settle(directory, name, item, false),
                false => Ok(()),
            }
        }),
        'z' => each(root, item, |directory, name| {
            settle(directory, name, item, false)
        }),
        'Z' => each(root, item, |directory, name| {
            settle_tree(directory, name, item)
        }),
        _ => Ok(()),
    }
}

/// `--remove`
pub fn remove(root: &File, item: &Item, cleaner: &Cleaner) -> io::Result<()> {
    if !"DrR".contains(item.kind) {
        return Ok(());
    }
    each_path(root, item, |directory, name, path| {
        if name == c"." {
            return Err(io::Error::other("Refusing to remove the root directory"));
        }
        let is_directory = at::about(directory, name)?.is_some_and(|about| about.is(libc::S_IFDIR));
        if item.kind == 'r' || !is_directory {
            return match item.kind {
                'D' => Ok(()),
                _ => at::remove(directory, name, is_directory),
            };
        }
        cleaner.empty(&at::open_quietly(directory, name)?, path)?;
        if item.kind == 'D' {
            return Ok(());
        }
        // Something in it may have had a reason to stay.
        match at::remove(directory, name, true) {
            Err(error) if is_harmless(&error) => Ok(()),
            other => other,
        }
    })
}
