//! Finding unit files: the search path, links, drop-ins, `.wants` directories,
//! and what of it is enabled.

use crate::{builtin, names};
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// The directories of unit files, the most important first.
#[derive(Clone, Debug)]
pub struct Paths {
    pub directories: Vec<PathBuf>,
}

/// Where `systemctl enable` makes its links.
pub const CONFIG: &str = "/etc/systemd/system";
const SYSTEM: [&str; 5] = [
    CONFIG,
    "/run/systemd/system",
    "/usr/local/lib/systemd/system",
    "/usr/lib/systemd/system",
    "/lib/systemd/system",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Found {
    /// The name after links are followed, and the file.
    File {
        name: String,
        path: PathBuf,
    },
    BuiltIn {
        name: String,
    },
    Masked {
        name: String,
        path: PathBuf,
    },
    Missing {
        name: String,
    },
}

/// A file is no larger than this.
const LARGEST: u64 = 1024 * 1024;

/// A unit file or drop-in as text; bytes that are no UTF-8 are replaced.
pub fn read(path: &Path) -> io::Result<String> {
    let meta = fs::metadata(path)?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Not a regular file",
        ));
    }
    if meta.len() > LARGEST {
        return Err(io::Error::from_raw_os_error(libc::EFBIG));
    }
    Ok(String::from_utf8_lossy(&fs::read(path)?).into_owned())
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

/// The names in a directory, sorted.
fn list(directory: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(directory)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

enum Entry {
    File(PathBuf),
    Masked(PathBuf),
    Alias(String),
}

impl Paths {
    /// The system's directories below `root`.
    pub fn system(root: &Path) -> Paths {
        let below = |path: &&str| root.join(path.trim_start_matches('/'));
        let mut directories: Vec<PathBuf> = SYSTEM.iter().map(below).collect();
        // /lib is a link to /usr/lib on most systems.
        let last = directories.last().and_then(|path| path.canonicalize().ok());
        let same = |path: &PathBuf| last.is_some() && path.canonicalize().ok() == last;
        if directories.iter().rev().skip(1).any(same) {
            directories.pop();
        }
        Paths { directories }
    }

    fn entry(&self, name: &str) -> Option<Entry> {
        for directory in &self.directories {
            let path = directory.join(name);
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                let Ok(target) = fs::read_link(&path) else {
                    continue;
                };
                if target == Path::new("/dev/null") {
                    return Some(Entry::Masked(path));
                }
                let other = file_name(&target);
                if other != name && names::is_valid(&other) {
                    return Some(Entry::Alias(other));
                }
                if fs::metadata(&path).is_ok_and(|meta| meta.is_file()) {
                    return Some(Entry::File(path));
                }
                continue;
            }
            if meta.is_file() {
                if meta.len() == 0 {
                    return Some(Entry::Masked(path));
                }
                return Some(Entry::File(path));
            }
        }
        None
    }

    /// The file of a unit. An instance has its own file or that of its template.
    pub fn find(&self, name: &str) -> Found {
        let mut name = name.to_string();
        for _ in 0..10 {
            let template = names::template(&name).filter(|template| *template != name);
            let entry = self
                .entry(&name)
                .or_else(|| template.and_then(|template| self.entry(&template)));
            match entry {
                Some(Entry::File(path)) => return Found::File { name, path },
                Some(Entry::Masked(path)) => return Found::Masked { name, path },
                Some(Entry::Alias(other)) => {
                    let instance = names::instance(&name).filter(|i| !i.is_empty());
                    let next = match instance {
                        Some(instance) if names::is_template(&other) => {
                            names::with_instance(&other, instance)
                        }
                        _ => other,
                    };
                    if next == name {
                        break;
                    }
                    name = next;
                }
                None => {
                    if let Some(other) = builtin::alias(&name) {
                        name = other.to_string();
                        continue;
                    }
                    if builtin::text(&name).is_some() {
                        return Found::BuiltIn { name };
                    }
                    break;
                }
            }
        }
        Found::Missing { name }
    }

    /// The names whose directories add to a unit: `a-b@i.service`,
    /// `a-b@.service`, `a-.service` and `service`.
    fn directory_names(name: &str) -> Vec<String> {
        let kind = names::kind(name);
        let mut list = vec![name.to_string()];
        if let Some(template) = names::template(name).filter(|template| template != name) {
            list.push(template);
        }
        let mut prefix = names::prefix(name);
        while let Some((shorter, _)) = prefix.trim_end_matches('-').rsplit_once('-') {
            if shorter.is_empty() {
                break;
            }
            list.push(format!("{shorter}-.{kind}"));
            prefix = shorter;
        }
        list.push(kind.to_string());
        list
    }

    /// The drop-ins of a unit in the order of their file names. Of two with the
    /// same name, the one of the more important directory counts.
    pub fn drop_ins(&self, name: &str) -> Vec<PathBuf> {
        let mut found: BTreeMap<String, PathBuf> = BTreeMap::new();
        for directory in &self.directories {
            for each in Self::directory_names(name) {
                let directory = directory.join(format!("{each}.d"));
                for file in list(&directory) {
                    if file.ends_with(".conf") {
                        let path = directory.join(&file);
                        found.entry(file).or_insert(path);
                    }
                }
            }
        }
        found
            .into_values()
            .filter(|path| fs::metadata(path).is_ok_and(|meta| meta.is_file()))
            .collect()
    }

    /// The units that links in `NAME.wants` or `NAME.requires` add.
    pub fn linked(&self, name: &str, kind: &str) -> Vec<String> {
        let mut found = Vec::new();
        let template = names::template(name).filter(|template| template != name);
        for directory in &self.directories {
            for each in [Some(name), template.as_deref()].into_iter().flatten() {
                for link in list(&directory.join(format!("{each}.{kind}"))) {
                    if names::is_valid(&link) && !found.contains(&link) {
                        found.push(link);
                    }
                }
            }
        }
        found
    }

    /// Every unit file, with its path. Templates are among them.
    pub fn all(&self) -> BTreeMap<String, PathBuf> {
        let mut found = BTreeMap::new();
        for directory in &self.directories {
            for name in list(directory) {
                if names::is_valid(&name) {
                    let path = directory.join(&name);
                    if fs::symlink_metadata(&path).is_ok_and(|meta| !meta.is_dir()) {
                        found.entry(name).or_insert(path);
                    }
                }
            }
        }
        for name in builtin::names() {
            found
                .entry(name.to_string())
                .or_insert_with(|| PathBuf::from(builtin::PATH));
        }
        found
    }

    /// The links that enable a unit: from `.wants` and `.requires`, and its aliases.
    pub fn links_to(&self, name: &str) -> Vec<PathBuf> {
        let template = names::template(name).filter(|template| template != name);
        let is_link = |path: &Path| {
            fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink())
        };
        let mut found = Vec::new();
        for directory in &self.directories {
            for entry in list(directory) {
                let path = directory.join(&entry);
                if entry.ends_with(".wants") || entry.ends_with(".requires") {
                    for link in list(&path) {
                        let hit = link == name
                            || names::is_template(name)
                                && names::template(&link).as_deref() == Some(name);
                        if hit && is_link(&path.join(&link)) {
                            found.push(path.join(&link));
                        }
                    }
                } else if entry != name && is_link(&path) {
                    let target = fs::read_link(&path).map(|target| file_name(&target));
                    if target.is_ok_and(|t| t == name || Some(&t) == template.as_ref()) {
                        found.push(path);
                    }
                }
            }
        }
        found
    }

    /// `enabled`, `disabled`, `static`, `masked`, `alias`, `indirect`, `linked`
    /// or `not-found`, as `systemctl is-enabled` says it.
    pub fn state(&self, name: &str) -> &'static str {
        let path = match self.find(name) {
            Found::Masked { .. } => return "masked",
            Found::Missing { .. } => return "not-found",
            Found::BuiltIn { .. } => return "static",
            Found::File { name: real, .. } if real != name => {
                // The link is what enabled it.
                return if builtin::alias(name).is_some() {
                    "static"
                } else {
                    "alias"
                };
            }
            Found::File { path, .. } => path,
        };
        let config = self.directories.first();
        let (mut enabled, mut runtime) = (false, false);
        for link in self.links_to(name) {
            if link.starts_with("/run/") {
                runtime = true;
            } else if config.is_some_and(|config| link.starts_with(config)) {
                enabled = true;
            }
        }
        if enabled {
            return "enabled";
        }
        if runtime {
            return "enabled-runtime";
        }
        let text = read(&path).unwrap_or_default();
        let install = crate::ini::parse(&text)
            .entries
            .into_iter()
            .filter(|entry| entry.section == "Install")
            .collect::<Vec<_>>();
        let has = |key: &str| install.iter().any(|e| e.key == key && !e.value.is_empty());
        if has("WantedBy") || has("RequiredBy") || has("Alias") {
            "disabled"
        } else if has("Also") {
            "indirect"
        } else {
            "static"
        }
    }
}

/// The time of the last change of a file, in microseconds since 1970.
pub fn modified(path: &Path) -> u64 {
    fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |time| u64::try_from(time.as_micros()).unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    struct Tree(PathBuf);

    impl Tree {
        fn new() -> Tree {
            let path = std::env::temp_dir().join(format!("rsd-{}", crate::sys::random_id()));
            fs::create_dir_all(path.join("etc")).unwrap();
            fs::create_dir_all(path.join("lib")).unwrap();
            Tree(path)
        }

        fn file(&self, path: &str, text: &str) {
            let path = self.0.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }

        fn link(&self, path: &str, target: &str) {
            let path = self.0.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            symlink(target, path).unwrap();
        }

        fn paths(&self) -> Paths {
            Paths {
                directories: vec![self.0.join("etc"), self.0.join("lib")],
            }
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn the_first_directory_wins_and_links_are_followed() {
        let tree = Tree::new();
        tree.file("lib/a.service", "[Service]\nExecStart=/bin/a\n");
        tree.file("etc/a.service", "[Service]\nExecStart=/bin/b\n");
        tree.link("etc/alias.service", "/usr/lib/systemd/system/a.service");
        tree.link("etc/masked.service", "/dev/null");
        tree.file("lib/masked.service", "[Service]\n");
        tree.file("lib/empty.service", "");
        tree.file("lib/getty@.service", "[Service]\n");
        tree.link("etc/autovt@.service", "getty@.service");
        tree.link("etc/loop1.service", "loop2.service");
        tree.link("etc/loop2.service", "loop1.service");
        tree.link("etc/gone.service", "/nonexistent/gone.service");
        let paths = tree.paths();
        let file = |name: &str, path: &str| Found::File {
            name: name.into(),
            path: tree.0.join(path),
        };
        assert_eq!(paths.find("a.service"), file("a.service", "etc/a.service"));
        assert_eq!(
            paths.find("alias.service"),
            file("a.service", "etc/a.service")
        );
        assert!(matches!(paths.find("masked.service"), Found::Masked { .. }));
        assert!(matches!(paths.find("empty.service"), Found::Masked { .. }));
        assert_eq!(
            paths.find("autovt@tty2.service"),
            file("getty@tty2.service", "lib/getty@.service")
        );
        assert!(matches!(paths.find("loop1.service"), Found::Missing { .. }));
        assert!(matches!(paths.find("gone.service"), Found::Missing { .. }));
        assert_eq!(
            paths.find("default.target"),
            Found::BuiltIn {
                name: "multi-user.target".into()
            }
        );
        assert_eq!(paths.state("masked.service"), "masked");
        assert_eq!(paths.state("nosuch.service"), "not-found");
        assert_eq!(paths.state("alias.service"), "alias");
    }

    #[test]
    fn drop_ins_of_every_level_in_order() {
        let tree = Tree::new();
        tree.file("lib/a-b@i.service.d/50-x.conf", "");
        tree.file("lib/a-b@.service.d/20-x.conf", "");
        tree.file("lib/a-.service.d/30-x.conf", "");
        tree.file("lib/service.d/10-x.conf", "");
        tree.file("etc/a-b@.service.d/50-x.conf", "");
        tree.file("etc/a-b@.service.d/no", "");
        let found: Vec<_> = tree
            .paths()
            .drop_ins("a-b@i.service")
            .into_iter()
            .map(|path| path.strip_prefix(&tree.0).unwrap().display().to_string())
            .collect();
        assert_eq!(
            found,
            [
                "lib/service.d/10-x.conf",
                "lib/a-b@.service.d/20-x.conf",
                "lib/a-.service.d/30-x.conf",
                "etc/a-b@.service.d/50-x.conf",
            ]
        );
    }

    #[test]
    fn wants_directories_and_states() {
        let tree = Tree::new();
        tree.file("lib/a.service", "[Install]\nWantedBy=multi-user.target\n");
        tree.file("lib/b.service", "[Install]\nWantedBy=multi-user.target\n");
        tree.file("lib/c.service", "[Service]\n");
        tree.file("lib/d.service", "[Install]\nAlso=a.service\n");
        tree.file("lib/t@.service", "[Install]\nWantedBy=multi-user.target\n");
        tree.link(
            "etc/multi-user.target.wants/a.service",
            "../../lib/a.service",
        );
        tree.link(
            "etc/multi-user.target.wants/t@x.service",
            "../../lib/t@.service",
        );
        let paths = tree.paths();
        assert_eq!(
            paths.linked("multi-user.target", "wants"),
            ["a.service", "t@x.service"]
        );
        for (name, state) in [
            ("a.service", "enabled"),
            ("b.service", "disabled"),
            ("c.service", "static"),
            ("d.service", "indirect"),
            ("t@x.service", "enabled"),
            ("t@.service", "enabled"),
            ("t@y.service", "disabled"),
            ("sockets.target", "static"),
        ] {
            assert_eq!(paths.state(name), state, "{name}");
        }
        assert!(paths.all().contains_key("a.service"));
        assert!(paths.all().contains_key("basic.target"));
    }

    #[test]
    fn a_device_or_a_huge_file_is_not_read() {
        assert!(read(Path::new("/dev/zero")).is_err());
        assert!(read(Path::new("/nonexistent")).is_err());
    }
}
