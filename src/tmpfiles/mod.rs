//! `systemd-tmpfiles`: the directories, files and links that packages want to be
//! there, from tmpfiles.d(5). `/run` is empty after each boot, and Fedora's httpd and
//! mysqld start only if theirs are there.

mod apply;
mod at;
mod clean;
pub mod line;

use crate::clock;
use line::{Item, Line, Reader};
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

/// The first directory that has a file of a name counts.
const PLACES: [&str; 4] = [
    "/etc/tmpfiles.d",
    "/run/tmpfiles.d",
    "/usr/local/lib/tmpfiles.d",
    "/usr/lib/tmpfiles.d",
];

const HELP: &str = "\
systemd-tmpfiles COMMAND [OPTIONS...] [CONFIGURATION FILE...]

Create and remove files and directories as tmpfiles.d says.

Commands:
      --create               Create and adjust files and directories
      --remove               Remove files and directories marked for removal
      --clean                Remove what is older than its line says
      --help, --version

Options:
      --boot                 Also the lines that are only safe at boot
      --graceful             Quietly ignore unknown users or groups
      --prefix=PATH          Only lines with this prefix
      --exclude-prefix=PATH  Not the lines with this prefix
  -E                         Not the lines for /dev, /proc, /run and /sys
      --root=PATH            Work on the system below this directory
      --replace=PATH         Read the files that are named in the place of PATH

A configuration file is a path, a name in one of the directories of tmpfiles.d, or -
for the standard input. Without one, all of these directories are read.
";

/// Exit statuses, as those of sysexits.h that systemd uses.
const FAILED: u8 = 1;
const BAD_LINES: u8 = 65;
const NOT_DONE: u8 = 73;

#[derive(Debug, Default)]
struct Options {
    create: bool,
    remove: bool,
    clean: bool,
    boot: bool,
    graceful: bool,
    prefixes: Vec<PathBuf>,
    excluded: Vec<PathBuf>,
    root: Option<PathBuf>,
    replace: Option<PathBuf>,
    files: Vec<String>,
    print: Option<String>,
}

fn options(args: &[String]) -> Result<Options, String> {
    let mut options = Options::default();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let (name, value) = match arg.split_once('=') {
            Some((name, value)) if name.starts_with("--") => (name, Some(value)),
            _ => (arg.as_str(), None),
        };
        let mut path = || {
            let value = value.or_else(|| args.next().map(String::as_str));
            let value = value.ok_or_else(|| format!("Option '{name}' needs a value."))?;
            let path = PathBuf::from(value);
            match path.is_absolute() {
                true => Ok(path),
                false => Err(format!("Path '{value}' of '{name}' is not absolute.")),
            }
        };
        match name {
            "--prefix" => options.prefixes.push(path()?),
            "--exclude-prefix" => options.excluded.push(path()?),
            "--root" => options.root = Some(path()?),
            "--replace" => options.replace = Some(path()?),
            _ if value.is_some() => return Err(format!("Unknown option '{arg}'; see --help.")),
            "--create" => options.create = true,
            "--remove" => options.remove = true,
            "--clean" => options.clean = true,
            "--boot" => options.boot = true,
            "--graceful" => options.graceful = true,
            "-E" => {
                let places = ["/dev", "/proc", "/run", "/sys"];
                options.excluded.extend(places.map(PathBuf::from));
            }
            "--no-pager" => {}
            "--help" | "-h" => options.print = Some(HELP.to_string()),
            "--version" => {
                let text = format!("systemd-tmpfiles (rustysd {})\n", env!("CARGO_PKG_VERSION"));
                options.print = Some(text);
            }
            _ if arg.starts_with('-') && arg != "-" => {
                return Err(format!("Unknown option '{arg}'; see --help."));
            }
            _ => options.files.push(arg.clone()),
        }
    }
    if options.print.is_none() && !options.create && !options.remove && !options.clean {
        let text = "You need to specify at least one of --clean, --create, --remove.";
        return Err(text.to_string());
    }
    if options.replace.is_some() && options.files.is_empty() {
        return Err(
            "When --replace= is given, some configuration items must be named.".to_string(),
        );
    }
    Ok(options)
}

/// A file to read, by the path that messages show. None is the standard input.
type Source = Option<PathBuf>;

fn below(root: &Path, path: &Path) -> PathBuf {
    root.join(path.strip_prefix("/").unwrap_or(path))
}

/// All files of the directories, in the order of their names. `instead` takes the place
/// of one of them, or comes where it would be.
fn all(root: &Path, instead: Option<(&Path, Vec<Source>)>) -> Vec<Source> {
    let mut found: BTreeMap<String, Vec<Source>> = BTreeMap::new();
    let mut add = |path: PathBuf, sources: Option<Vec<Source>>| {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        if name.ends_with(".conf") && !name.starts_with('.') {
            found
                .entry(name.into_owned())
                .or_insert_with(|| sources.unwrap_or_else(|| vec![Some(path)]));
        }
    };
    let mut instead = instead;
    for place in PLACES.map(Path::new) {
        if let Some((path, sources)) = instead.take_if(|(path, _)| path.parent() == Some(place)) {
            add(path.to_path_buf(), Some(sources));
        }
        for entry in fs::read_dir(below(root, place))
            .into_iter()
            .flatten()
            .flatten()
        {
            add(place.join(entry.file_name()), None);
        }
    }
    found.into_values().flatten().collect()
}

fn named(root: &Path, name: &str) -> Source {
    if name == "-" {
        return None;
    }
    let path = Path::new(name);
    if name.contains('/') {
        return Some(path.to_path_buf());
    }
    PLACES
        .iter()
        .map(|place| Path::new(place).join(name))
        .find(|path| below(root, path).exists())
        .or_else(|| Some(path.to_path_buf()))
}

/// A link to /dev/null, which masks a file, reads as nothing.
fn text_of(root: &Path, source: &Source) -> io::Result<String> {
    let bytes = match source {
        None => {
            let mut bytes = Vec::new();
            io::stdin().read_to_end(&mut bytes)?;
            bytes
        }
        Some(path) if PLACES.iter().any(|place| path.starts_with(place)) => {
            fs::read(below(root, path))?
        }
        // A path that was typed is not below the root.
        Some(path) => fs::read(path)?,
    };
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// The lines for one path.
struct Entry {
    path: PathBuf,
    items: Vec<Item>,
    children: Vec<usize>,
    parent: Option<usize>,
    done: bool,
}

/// All lines, those without patterns first: they make what the others change.
#[derive(Default)]
struct Plan {
    entries: Vec<Entry>,
    /// By path, and whether it is a pattern.
    index: HashMap<(PathBuf, bool), usize>,
}

impl Plan {
    /// False if another line for the path was first.
    fn add(&mut self, item: Item) -> bool {
        let next = self.entries.len();
        let key = (item.path.clone(), item.is_pattern());
        let at = *self.index.entry(key).or_insert(next);
        let Some(entry) = self.entries.get_mut(at) else {
            self.entries.push(Entry {
                path: item.path.clone(),
                items: vec![item],
                children: Vec::new(),
                parent: None,
                done: false,
            });
            return true;
        };
        if !item.force && !entry.items.iter().all(|other| other.is_compatible(&item)) {
            return false;
        }
        entry.items.push(item);
        // What makes the file comes before what changes it.
        entry.items.sort_by_key(|item| (!item.owns(), item.kind));
        true
    }

    /// An `X` without an age has that of the directory around it.
    fn share_ages(&mut self) {
        let mut found = Vec::new();
        for (at, entry) in self.entries.iter().enumerate() {
            if !entry
                .items
                .iter()
                .any(|item| item.kind == 'X' && item.age.is_none())
            {
                continue;
            }
            let age = entry.path.ancestors().find_map(|above| {
                let index = self.index.get(&(above.to_path_buf(), false))?;
                let items = &self.entries.get(*index)?.items;
                items.iter().find(|item| "dD".contains(item.kind))
            });
            if let Some(age) = age.and_then(|item| item.age.clone()) {
                found.push((at, age));
            }
        }
        for (at, age) in found {
            let items = self.entries.get_mut(at).map(|entry| &mut entry.items);
            for item in items.into_iter().flatten() {
                if item.kind == 'X' && item.age.is_none() {
                    item.age = Some(age.clone());
                }
            }
        }
    }

    fn has_line(&self, path: &Path) -> bool {
        self.index.contains_key(&(path.to_path_buf(), false))
            || self
                .index
                .keys()
                .any(|(pattern, is_pattern)| *is_pattern && at::fits(pattern, path))
    }

    /// The nearest directory above that has a line is the parent.
    fn link(&mut self) {
        for at in 0..self.entries.len() {
            let Some(path) = self.entries.get(at).map(|entry| entry.path.clone()) else {
                continue;
            };
            let parent = path.ancestors().skip(1).find_map(|above| {
                let key = |pattern| (above.to_path_buf(), pattern);
                let index = &self.index;
                index.get(&key(false)).or_else(|| index.get(&key(true)))
            });
            let Some(parent) = parent.copied() else {
                continue;
            };
            if let Some(entry) = self.entries.get_mut(at) {
                entry.parent = Some(parent);
            }
            if let Some(entry) = self.entries.get_mut(parent) {
                entry.children.push(at);
            }
        }
    }

    /// The order in which to work: a directory is made before what is in it, and what is
    /// in it is removed before the directory.
    fn order(&mut self, removing: bool) -> Vec<usize> {
        self.entries.iter_mut().for_each(|entry| entry.done = false);
        let is_pattern = |entry: &Entry| entry.items.iter().any(Item::is_pattern);
        let (patterns, plain): (Vec<usize>, Vec<usize>) =
            (0..self.entries.len()).partition(|at| self.entries.get(*at).is_some_and(is_pattern));
        let mut order = Vec::new();
        for at in plain.into_iter().chain(patterns) {
            self.visit(at, removing, &mut order);
        }
        order
    }

    /// As deep as the longest path has parts.
    fn visit(&mut self, at: usize, removing: bool, order: &mut Vec<usize>) {
        let Some(entry) = self.entries.get_mut(at).filter(|entry| !entry.done) else {
            return;
        };
        entry.done = true;
        let first = match removing {
            true => entry.children.clone(),
            false => entry.parent.into_iter().collect(),
        };
        for other in first {
            self.visit(other, removing, order);
        }
        order.push(at);
    }
}

fn is_included(options: &Options, path: &Path) -> bool {
    let within = |list: &[PathBuf]| list.iter().any(|prefix| path.starts_with(prefix));
    !within(&options.excluded) && (options.prefixes.is_empty() || within(&options.prefixes))
}

/// Messages of a unit are in the journal by themselves.
fn say(origin: &str, text: &str) {
    eprintln!("{origin}: {text}");
}

fn take_away(
    options: &Options,
    cleaner: &clean::Cleaner,
    top: &File,
    item: &Item,
) -> io::Result<()> {
    if options.remove {
        apply::remove(top, item)?;
    }
    if options.clean {
        cleaner.clean(top, item)?;
    }
    Ok(())
}

fn run(options: &Options) -> io::Result<u8> {
    let root = options.root.as_deref().unwrap_or(Path::new("/"));
    let top = File::open(root)
        .map_err(|error| io::Error::new(error.kind(), format!("{}: {error}", root.display())))?;
    let named: Vec<Source> = options.files.iter().map(|name| named(root, name)).collect();
    let is_named = !named.is_empty() && options.replace.is_none();
    let sources = match &options.replace {
        Some(path) => all(root, Some((path.as_path(), named))),
        None if named.is_empty() => all(root, None),
        None => named,
    };
    let reader = Reader {
        root,
        boot: options.boot,
        graceful: options.graceful,
    };
    let (mut plan, mut bad, mut failed) = (Plan::default(), false, false);
    for source in &sources {
        let shown = source
            .as_ref()
            .map_or("<stdin>".to_string(), |path| path.display().to_string());
        let text = match text_of(root, source) {
            Ok(text) => text,
            // It was there when the directory was read, or its link leads nowhere.
            Err(error) if !is_named && error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) if is_named => {
                let text = format!("Failed to open '{shown}': {error}");
                return Err(io::Error::new(error.kind(), text));
            }
            Err(error) => {
                say(&shown, &error.to_string());
                failed = true;
                continue;
            }
        };
        for (number, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let origin = format!("{shown}:{}", number + 1);
            match reader.line(line, &origin) {
                Ok(Line::Item(item)) => {
                    let path = item.path.display().to_string();
                    if is_included(options, &item.path) && !plan.add(item) {
                        say(
                            &origin,
                            &format!("Duplicate line for path \"{path}\", ignoring."),
                        );
                    }
                }
                Ok(Line::Skip(None)) => {}
                Ok(Line::Skip(Some(text))) => say(&origin, &format!("Left out: {text}")),
                Err(text) => {
                    say(&origin, &text);
                    bad = true;
                }
            }
        }
    }
    plan.link();
    plan.share_ages();
    let removals = plan.order(true);
    let creations = plan.order(false);
    let has_line = |path: &Path| plan.has_line(path);
    let cleaner = clean::Cleaner::new(root, clock::realtime(), &has_line);
    let takes_away = options.remove || options.clean;
    for (removing, asked, order) in [
        (true, takes_away, removals),
        (false, options.create, creations),
    ] {
        for at in order.into_iter().filter(|_| asked) {
            for item in plan
                .entries
                .get(at)
                .map_or(&[][..], |entry| entry.items.as_slice())
            {
                let result = match removing {
                    true => take_away(options, &cleaner, &top, item),
                    false => apply::create(&top, item, root == Path::new("/")),
                };
                if let Err(error) = result {
                    say(&item.origin, &format!("{}: {error}", item.path.display()));
                    failed |= removing || !item.may_fail;
                }
            }
        }
    }
    Ok(match (bad, failed) {
        (true, _) => BAD_LINES,
        (_, true) => NOT_DONE,
        _ => 0,
    })
}

pub fn main(args: &[String]) -> u8 {
    let options = match options(args) {
        Ok(options) => options,
        Err(text) => {
            eprintln!("{text}");
            return FAILED;
        }
    };
    if let Some(text) = &options.print {
        print!("{text}");
        return 0;
    }
    // The modes of the lines are what the files get.
    unsafe { libc::umask(0o022) };
    match run(&options) {
        Ok(status) => status,
        Err(error) => {
            eprintln!("{error}");
            FAILED
        }
    }
}
