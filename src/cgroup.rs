//! Control groups (version 2): which processes belong to a unit, and its limits.
//! Without them the processes are found by their parents, session and environment.

use crate::sys;
use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

const MOUNT: &str = "/sys/fs/cgroup";
const CONTROLLERS: [&str; 5] = ["memory", "pids", "cpu", "io", "cpuset"];

#[derive(Clone, Debug)]
pub struct Tree {
    /// Where the groups of the units are, and None if there are no groups.
    root: Option<PathBuf>,
}

fn own_path() -> Option<String> {
    let text = fs::read_to_string("/proc/self/cgroup").ok()?;
    text.lines()
        .find_map(|line| line.strip_prefix("0::"))
        .map(|path| path.trim_end_matches(" (deleted)").to_string())
}

/// `a-b.slice` is within `a.slice`.
pub fn slice_path(slice: &str) -> String {
    let stem = slice.strip_suffix(".slice").unwrap_or(slice);
    let mut path = String::new();
    let mut name = String::new();
    for part in stem.split('-').filter(|part| !part.is_empty()) {
        if !name.is_empty() {
            name.push('-');
        }
        name.push_str(part);
        path.push_str(&format!("/{name}.slice"));
    }
    path
}

impl Tree {
    pub fn none() -> Tree {
        Tree { root: None }
    }

    /// Below the group that rustysd is in.
    pub fn own() -> Tree {
        let Some(path) = own_path() else {
            return Tree::none();
        };
        let root = Path::new(MOUNT).join(path.trim_start_matches('/'));
        if !root.join("cgroup.procs").exists() || !root.join("cgroup.controllers").exists() {
            return Tree::none();
        }
        let tree = Tree {
            root: Some(root.clone()),
        };
        // A group with processes of its own cannot give controllers to those in it.
        let scope = root.join("init.scope");
        let moved = fs::create_dir_all(&scope)
            .and_then(|()| fs::write(scope.join("cgroup.procs"), std::process::id().to_string()));
        if moved.is_err() {
            return Tree::none();
        }
        tree
    }

    pub fn exists(&self) -> bool {
        self.root.is_some()
    }

    fn directory(&self, path: &str) -> Option<PathBuf> {
        let root = self.root.as_ref()?;
        (!path.is_empty()).then(|| root.join(path.trim_start_matches('/')))
    }

    /// Make the group of a unit. Limits that the kernel does not take are in the
    /// answer: the unit runs without them.
    pub fn create(&self, path: &str, files: &[(&'static str, String)]) -> io::Result<Vec<String>> {
        let Some(directory) = self.directory(path) else {
            let names = files.iter().map(|(file, _)| (*file).to_string());
            return Ok(names.collect());
        };
        fs::create_dir_all(&directory)?;
        let mut above: Vec<&Path> = directory
            .ancestors()
            .skip(1)
            .take_while(|path| {
                self.root
                    .as_ref()
                    .is_some_and(|root| path.starts_with(root))
            })
            .collect();
        above.reverse();
        for parent in above {
            for controller in CONTROLLERS {
                // One at a time: a kernel or container may have only some.
                let _ = fs::write(
                    parent.join("cgroup.subtree_control"),
                    format!("+{controller}"),
                );
            }
        }
        let mut refused = Vec::new();
        for (file, value) in files {
            if fs::write(directory.join(file), value).is_err() {
                refused.push((*file).to_string());
            }
        }
        Ok(refused)
    }

    /// The file where a new process writes `0` to join the group.
    pub fn join_file(&self, path: &str) -> Option<PathBuf> {
        self.directory(path).map(|dir| dir.join("cgroup.procs"))
    }

    pub fn remove(&self, path: &str) {
        if let Some(directory) = self.directory(path) {
            remove_tree(&directory, 0);
        }
    }

    /// The processes of a group and the groups in it.
    pub fn members(&self, path: &str) -> BTreeSet<i32> {
        let mut found = BTreeSet::new();
        if let Some(directory) = self.directory(path) {
            collect(&directory, &mut found, 0);
        }
        found
    }

    pub fn number(&self, path: &str, file: &str) -> Option<u64> {
        let text = fs::read_to_string(self.directory(path)?.join(file)).ok()?;
        text.trim().parse().ok()
    }

    /// Microseconds of processor time.
    pub fn cpu_time(&self, path: &str) -> Option<u64> {
        let text = fs::read_to_string(self.directory(path)?.join("cpu.stat")).ok()?;
        text.lines()
            .find_map(|line| line.strip_prefix("usage_usec "))
            .and_then(|number| number.trim().parse().ok())
    }

    /// Kill what an earlier rustysd left, and remove its groups.
    pub fn clear(&self) -> usize {
        let Some(root) = &self.root else {
            return 0;
        };
        let mut count = 0;
        for entry in fs::read_dir(root).into_iter().flatten().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.ends_with(".slice") {
                continue;
            }
            let path = format!("/{name}");
            for _ in 0..50 {
                let members = self.members(&path);
                if members.is_empty() {
                    break;
                }
                count = count.max(members.len());
                for pid in members {
                    // It may have ended by itself.
                    let _ = sys::kill(pid, libc::SIGKILL);
                }
                while sys::reap().is_some() {}
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            self.remove(&path);
        }
        count
    }
}

const DEEPEST: usize = 32;

fn groups_in(directory: &Path) -> Vec<PathBuf> {
    fs::read_dir(directory)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| entry.path())
        .collect()
}

fn collect(directory: &Path, found: &mut BTreeSet<i32>, depth: usize) {
    let text = fs::read_to_string(directory.join("cgroup.procs")).unwrap_or_default();
    found.extend(text.lines().filter_map(|line| line.parse::<i32>().ok()));
    if depth < DEEPEST {
        for inner in groups_in(directory) {
            collect(&inner, found, depth + 1);
        }
    }
}

/// rmdir(2) refuses a group that still has processes, and that is right.
fn remove_tree(directory: &Path, depth: usize) {
    if depth < DEEPEST {
        for inner in groups_in(directory) {
            remove_tree(&inner, depth + 1);
        }
    }
    let _ = fs::remove_dir(directory);
}

/// State, parent and session of a process.
fn stat(pid: i32) -> Option<(char, i32, i32)> {
    let text = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The name in parentheses can have anything in it.
    let (_, rest) = text.rsplit_once(')')?;
    let mut fields = rest.split_whitespace();
    let state = fields.next()?.chars().next()?;
    let parent = fields.next()?.parse().ok()?;
    let _group = fields.next()?;
    Some((state, parent, fields.next()?.parse().ok()?))
}

/// When a process began, in ticks since the boot. With the PID it names one process.
fn start_time(pid: i32) -> Option<u64> {
    let text = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, rest) = text.rsplit_once(')')?;
    rest.split_whitespace().nth(19)?.parse().ok()
}

/// The line about a process that the next rustysd reads, if this one dies.
pub fn record(pid: i32) -> String {
    format!("{pid} {}\n", start_time(pid).unwrap_or(0))
}

/// The processes of such lines, without those whose PID another one has now. One that
/// has ended stays: its session can have processes.
fn recorded(text: &str) -> Vec<i32> {
    let known = |line: &str| {
        let (pid, start) = line.split_once(' ')?;
        let (pid, start) = (pid.parse::<i32>().ok()?, start.parse::<u64>().ok()?);
        (pid > 1 && start_time(pid).is_none_or(|now| now == start)).then_some(pid)
    };
    text.lines().filter_map(known).collect()
}

/// Whether nothing of a process holds a file any more. Its memory goes first and its
/// files after that, and the first thread can be a zombie while others still end.
fn is_gone(pid: i32) -> bool {
    let threads = || fs::read_dir(format!("/proc/{pid}/task")).map_or(0, Iterator::count);
    !is_alive(pid) && threads() < 2
}

/// Without control groups: kill what an earlier rustysd left, and wait for its end, as
/// sockets are free only then. `marks` are the invocations with the lines of `record`.
/// The answer is how many there were, and how many are still there.
pub fn end_recorded(marks: &[(String, String)]) -> (usize, usize) {
    let marks: Vec<_> = marks
        .iter()
        .map(|(id, text)| (id, recorded(text)))
        .collect();
    let mut killed = BTreeSet::new();
    for _ in 0..50 {
        let mut found = BTreeSet::new();
        for (id, roots) in &marks {
            found.extend(search(roots, id));
        }
        for pid in &found {
            // It may have ended by itself.
            let _ = sys::kill(*pid, libc::SIGKILL);
        }
        killed.extend(&found);
        while sys::reap().is_some() {}
        if found.is_empty() && killed.iter().all(|pid| is_gone(*pid)) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let left = killed.iter().filter(|pid| !is_gone(**pid)).count();
    (killed.len(), left)
}

pub fn is_alive(pid: i32) -> bool {
    stat(pid).is_some_and(|(state, ..)| state != 'Z' && state != 'X')
}

pub fn parent(pid: i32) -> Option<i32> {
    stat(pid).map(|(_, parent, _)| parent)
}

pub fn command_line(pid: i32) -> String {
    let bytes = fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
    let words: Vec<String> = bytes
        .split(|byte| *byte == 0)
        .filter(|word| !word.is_empty())
        .map(|word| String::from_utf8_lossy(word).into_owned())
        .collect();
    if words.is_empty() {
        format!("[{}]", command_name(pid))
    } else {
        words.join(" ")
    }
}

pub fn command_name(pid: i32) -> String {
    fs::read_to_string(format!("/proc/{pid}/comm"))
        .unwrap_or_default()
        .trim_end()
        .to_string()
}

/// What the kernel knows of a process, as the fields that journald has for it. None if
/// the process is gone.
pub fn fields(pid: i32) -> Option<Vec<Vec<u8>>> {
    use crate::journal::field;
    let status = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let word = |name: &str| {
        let line = status.lines().find_map(|line| line.strip_prefix(name))?;
        line.split_whitespace().next()
    };
    let mut found = Vec::new();
    for (name, key) in [("_UID", "Uid:"), ("_GID", "Gid:")] {
        found.extend(word(key).map(|value| field(name, value)));
    }
    if let Some(set) = word("CapEff:") {
        let set = set.trim_start_matches('0');
        found.push(field(
            "_CAP_EFFECTIVE",
            if set.is_empty() { "0" } else { set },
        ));
    }
    let name = command_name(pid);
    if !name.is_empty() {
        found.push(field("_COMM", name));
    }
    if let Ok(path) = fs::read_link(format!("/proc/{pid}/exe")) {
        let path = path.to_string_lossy().into_owned();
        found.push(field("_EXE", path));
        // As long as systemd has it at most.
        let line: String = command_line(pid).chars().take(4096).collect();
        found.push(field("_CMDLINE", line));
    }
    let groups = fs::read_to_string(format!("/proc/{pid}/cgroup")).unwrap_or_default();
    if let Some(path) = groups.lines().find_map(|line| line.strip_prefix("0::")) {
        found.push(field("_SYSTEMD_CGROUP", path));
        let mut slices = path.split('/').filter(|part| part.ends_with(".slice"));
        if let Some(slice) = slices.next_back() {
            found.push(field("_SYSTEMD_SLICE", slice));
        }
    }
    Some(found)
}

/// Without control groups: the processes that come from `roots`, share their
/// session, or have the invocation in their environment.
pub fn search(roots: &[i32], invocation: &str) -> BTreeSet<i32> {
    let mark = format!("INVOCATION_ID={invocation}");
    let own = std::process::id() as i32;
    let mut all = Vec::new();
    for entry in fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<i32>() else {
            continue;
        };
        if pid == own {
            continue;
        }
        if let Some((state, parent, session)) = stat(pid) {
            if state != 'Z' && state != 'X' {
                all.push((pid, parent, session));
            }
        }
    }
    let mut found: BTreeSet<i32> = BTreeSet::new();
    for (pid, parent, session) in &all {
        let marked = || {
            !invocation.is_empty()
                && environment(*pid, *parent == own)
                    .split(|byte| *byte == 0)
                    .any(|entry| entry == mark.as_bytes())
        };
        if roots.contains(pid) || roots.contains(session) || marked() {
            found.insert(*pid);
        }
    }
    loop {
        let before = found.len();
        for (pid, parent, _) in &all {
            if found.contains(parent) {
                found.insert(*pid);
            }
        }
        if found.len() == before {
            return found;
        }
    }
}

/// The environment of a process. For a moment in execve(2) there is none, and that
/// would lose an orphan of a service, so for our own children it is read again.
fn environment(pid: i32, is_child: bool) -> Vec<u8> {
    let read = || fs::read(format!("/proc/{pid}/environ")).unwrap_or_default();
    let mut bytes = read();
    for _ in 0..5 {
        if !bytes.is_empty() || !is_child {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
        bytes = read();
    }
    bytes
}

/// The unit that a process belongs to by its control group.
pub fn unit_of(pid: i32) -> Option<String> {
    let text = fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
    let path = text.lines().find_map(|line| line.strip_prefix("0::"))?;
    path.split('/')
        .rev()
        .find(|part| part.ends_with(".service"))
        .map(String::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slices_are_nested() {
        assert_eq!(slice_path("system.slice"), "/system.slice");
        assert_eq!(slice_path("a-b-c.slice"), "/a.slice/a-b.slice/a-b-c.slice");
        assert_eq!(slice_path("-.slice"), "");
    }

    #[test]
    fn processes_are_found_without_groups() {
        let id = sys::random_id();
        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .env("INVOCATION_ID", &id)
            .spawn()
            .unwrap();
        let pid = child.id() as i32;
        // Until exec is done the child has the environment of this test.
        let mut found = BTreeSet::new();
        for _ in 0..200 {
            found = search(&[], &id);
            if !found.is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(found, BTreeSet::from([pid]));
        assert!(search(&[pid], "").contains(&pid));
        assert_eq!(parent(pid), Some(std::process::id() as i32));
        assert_eq!(command_line(pid), "sleep 60");
        assert_eq!(command_name(pid), "sleep");
        assert!(is_alive(pid));
        let fields = fields(pid).unwrap();
        for wanted in ["_COMM=sleep".to_string(), "_CMDLINE=sleep 60".to_string()] {
            assert!(fields.contains(&wanted.into_bytes()));
        }
        assert!(fields.iter().any(|field| field.starts_with(b"_UID=")));
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(!is_alive(pid));
        assert_eq!(super::fields(pid), None);
    }

    #[test]
    fn a_recorded_process_is_not_another_with_its_pid() {
        let mut child = std::process::Command::new("sleep")
            .arg("100")
            .spawn()
            .unwrap();
        let pid = child.id() as i32;
        let line = record(pid);
        assert_eq!(recorded(&format!("a.service\n{line}")), [pid]);
        assert!(recorded(&format!("{pid} 1\n")).is_empty());
        assert!(recorded("1 0\n-5 0\nx y\n7\n").is_empty());
        assert!(!is_gone(pid));
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(is_gone(pid));
        assert_eq!(recorded(&line), [pid]);
    }

    #[test]
    fn a_tree_that_does_not_exist_does_nothing() {
        let tree = Tree::none();
        assert!(!tree.exists());
        assert!(tree.members("/system.slice/a.service").is_empty());
        let files = [("memory.max", "1".to_string())];
        assert_eq!(tree.create("/x", &files).unwrap(), ["memory.max"]);
        assert_eq!(tree.join_file("/x"), None);
        assert_eq!(tree.clear(), 0);
    }
}
