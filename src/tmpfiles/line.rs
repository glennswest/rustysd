//! One line of tmpfiles.d(5) as values.

use crate::specifiers::{self, Names};
use crate::{timespan, users, words};
use std::path::{Component, Path, PathBuf};

/// Where the lines without a source or target of their own have it.
const FACTORY: &str = "/usr/share/factory";

/// A value, and whether it is only for what the line makes: it has a colon.
pub type Value<T> = Option<(T, bool)>;

/// The times of a file that say how old it is.
pub const USE: u8 = 1;
pub const BIRTH: u8 = 2;
pub const CHANGE: u8 = 4;
pub const MODIFY: u8 = 8;

/// When `--clean` removes what is in a directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Age {
    pub span: u64,
    /// `~`: what is right in the directory stays.
    pub keep_first: bool,
    /// The times that count for files, and for directories.
    pub files: u8,
    pub directories: u8,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    /// `v`, `q` and `Q` are `d`: only btrfs has subvolumes.
    pub kind: char,
    pub path: PathBuf,
    pub mode: Value<u32>,
    /// The mode takes away only: it has a tilde.
    pub mask: bool,
    pub user: Value<u32>,
    pub group: Value<u32>,
    pub age: Option<Age>,
    pub argument: Vec<u8>,
    pub device: u64,
    /// `+`
    pub force: bool,
    /// `-`
    pub may_fail: bool,
    /// `=`
    pub replace: bool,
    /// `?`
    pub if_target: bool,
    /// File and line, for messages.
    pub origin: String,
}

impl Item {
    /// Lines that take a pattern, and that change what is there.
    pub fn is_pattern(&self) -> bool {
        "wexXrRzZ".contains(self.kind)
    }

    /// Of these, one path has one.
    pub fn owns(&self) -> bool {
        !"zZ".contains(self.kind)
    }

    pub fn is_compatible(&self, other: &Item) -> bool {
        let same = |item: &Item| {
            (
                item.mode,
                item.mask,
                item.user,
                item.group,
                item.age.clone(),
                item.argument.clone(),
                item.device,
            )
        };
        // Several lines may add to one file.
        let both_add = [self, other]
            .iter()
            .all(|item| item.kind == 'w' && item.force);
        !self.owns() || !other.owns() || both_add || same(self) == same(other)
    }
}

pub enum Line {
    Item(Item),
    /// Not for this run, and why if somebody may want to know.
    Skip(Option<String>),
}

/// What the lines are read for.
pub struct Reader<'a> {
    pub root: &'a Path,
    pub boot: bool,
    /// An unknown user is no error.
    pub graceful: bool,
}

/// The first field, and what comes after it. None if a quote is not closed or an
/// escape is unknown.
fn field(text: &str) -> Option<(String, &str)> {
    let text = text.trim_start();
    let (mut quote, mut escaped, mut end) = (None, false, text.len());
    for (at, c) in text.char_indices() {
        match (c, quote) {
            _ if escaped => escaped = false,
            ('\\', _) => escaped = true,
            (c, Some(q)) if c == q => quote = None,
            ('"' | '\'', None) => quote = Some(c),
            (c, None) if c.is_whitespace() => {
                end = at;
                break;
            }
            _ => {}
        }
    }
    let (word, rest) = text.split_at_checked(end)?;
    let word = words::split(word)?.into_iter().next().unwrap_or_default();
    Some((word, rest))
}

/// `%m` and the others of tmpfiles.d(5). The inner None: this system has no such value.
fn expand(text: &str, root: &Path) -> Result<Option<String>, String> {
    let names = Names {
        unit: "",
        path: "",
        runtime: Path::new("/run"),
    };
    let mut out = String::new();
    let mut rest = text;
    while let Some((before, after)) = rest.split_once('%') {
        out.push_str(before);
        let mut chars = after.chars();
        let unknown = || format!("Unknown specifier in '{text}'.");
        let letter = chars.next().ok_or_else(unknown)?;
        rest = chars.as_str();
        let value = if let Some(key) = specifiers::os_key(letter) {
            specifiers::os_release(root, key)
        } else if letter == 'm' {
            std::fs::read_to_string(root.join("etc/machine-id"))
                .unwrap_or_default()
                .trim()
                .to_string()
        } else if "abCgGhHlLStTuUvV%".contains(letter) {
            specifiers::expand(&format!("%{letter}"), &names).ok_or_else(unknown)?
        } else {
            return Err(unknown());
        };
        // Without its machine ID, the path of the journal would be that of all of them.
        if value.is_empty() && matches!(letter, 'm' | 'b') {
            return Ok(None);
        }
        out.push_str(&value);
    }
    out.push_str(rest);
    Ok(Some(out))
}

fn base64(text: &[u8]) -> Option<Vec<u8>> {
    let (mut out, mut bits, mut count) = (Vec::new(), 0u32, 0);
    let text = text.iter().filter(|byte| !byte.is_ascii_whitespace());
    for byte in text.take_while(|byte| **byte != b'=') {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        bits = (bits << 6) | u32::from(value);
        count += 6;
        if count >= 8 {
            count -= 8;
            out.push((bits >> count) as u8);
            bits &= (1 << count) - 1;
        }
    }
    Some(out)
}

/// `10d`, `~1h`, `aAm:2w`. The inner None: never.
fn age(text: &str) -> Option<Option<Age>> {
    let rest = text.strip_prefix('~').unwrap_or(text);
    let (by, span) = match rest.split_once(':') {
        Some((by, span)) if !by.is_empty() => (by, span),
        Some(_) => return None,
        None => ("", rest),
    };
    let (mut files, mut directories) = (0, 0);
    for letter in by.chars() {
        let flag = match letter.to_ascii_lowercase() {
            'a' => USE,
            'b' => BIRTH,
            'c' => CHANGE,
            'm' => MODIFY,
            _ => return None,
        };
        if letter.is_ascii_uppercase() {
            directories |= flag;
        } else {
            files |= flag;
        }
    }
    if files == 0 {
        files = USE | BIRTH | CHANGE | MODIFY;
    }
    // Removing a file in it changes a directory too.
    if directories == 0 {
        directories = USE | BIRTH | MODIFY;
    }
    let age = |span| Age {
        span,
        keep_first: rest.len() < text.len(),
        files,
        directories,
    };
    Some(timespan::parse(span)?.finite().map(age))
}

fn given(text: Option<&String>) -> Option<&str> {
    text.map(String::as_str)
        .filter(|text| !text.is_empty() && *text != "-")
}

fn mode(text: Option<&String>) -> Result<(Value<u32>, bool), String> {
    let Some(text) = given(text) else {
        return Ok((None, false));
    };
    let digits = text.trim_start_matches([':', '~']);
    let signs = text.strip_suffix(digits).unwrap_or_default();
    match u32::from_str_radix(digits, 8) {
        Ok(mode) if mode <= 0o7777 && !digits.starts_with('+') => {
            Ok((Some((mode, signs.contains(':'))), signs.contains('~')))
        }
        _ => Err(format!("Invalid mode '{text}'.")),
    }
}

impl Reader<'_> {
    fn path(&self, text: &str) -> Result<Option<PathBuf>, String> {
        let Some(text) = expand(text, self.root)? else {
            return Ok(None);
        };
        // The old name of /run.
        let text = match text.strip_prefix("/var/run/") {
            Some(rest) => format!("/run/{rest}"),
            None => text,
        };
        let path = Path::new(&text);
        if !path.is_absolute() {
            return Err(format!("Path '{text}' not absolute."));
        }
        if path.components().any(|part| part == Component::ParentDir) {
            return Err(format!("Path '{text}' has '..' in it."));
        }
        Ok(Some(path.components().collect()))
    }

    /// The bytes that a file gets. None: the line is for a credential that is not there.
    fn content(&self, text: &str, signs: &str) -> Result<Option<Vec<u8>>, String> {
        let bytes = if signs.contains('^') {
            if text.is_empty() || text.contains('/') {
                return Err(format!("Invalid credential name '{text}'."));
            }
            let directory = std::env::var_os("CREDENTIALS_DIRECTORY");
            let read = directory.and_then(|path| std::fs::read(Path::new(&path).join(text)).ok());
            match read {
                Some(bytes) => bytes,
                None => return Ok(None),
            }
        } else if signs.contains('~') {
            text.as_bytes().to_vec()
        } else {
            return self.text(text);
        };
        if !signs.contains('~') {
            return Ok(Some(bytes));
        }
        base64(&bytes)
            .map(Some)
            .ok_or_else(|| "The argument is not Base64.".to_string())
    }

    fn text(&self, text: &str) -> Result<Option<Vec<u8>>, String> {
        let bytes = words::unescape(text).ok_or_else(|| format!("Invalid escape in '{text}'."))?;
        match String::from_utf8(bytes) {
            Ok(text) => Ok(expand(&text, self.root)?.map(String::into_bytes)),
            Err(error) => Ok(Some(error.into_bytes())),
        }
    }

    /// The error is what is wrong with the line.
    pub fn line(&self, text: &str, origin: &str) -> Result<Line, String> {
        let mut fields = Vec::new();
        let mut rest = text.trim();
        while fields.len() < 6 && !rest.is_empty() {
            let (word, after) = field(rest).ok_or("Invalid quotes or escapes.")?;
            fields.push(word);
            rest = after.trim_start();
        }
        let [action, path, ..] = fields.as_slice() else {
            return Err("Syntax error.".to_string());
        };
        let mut signs = action.chars();
        let kind = signs.next().ok_or("Command too short.")?;
        let signs = signs.as_str();
        if let Some(sign) = signs.chars().find(|sign| !"!-+=~^$?".contains(*sign)) {
            return Err(format!("Unknown modifier '{sign}' in command '{action}'."));
        }
        if !"fwdDevqQpLcbCxXrRzZtThHaA".contains(kind) {
            return Err(format!("Unknown command type '{kind}'."));
        }
        if signs.contains(['~', '^']) && !"fw".contains(kind) {
            return Err(format!("'~' and '^' are not for lines of type '{kind}'."));
        }
        if signs.contains('!') && !self.boot {
            return Ok(Line::Skip(None));
        }
        let Some(path) = self.path(path)? else {
            return Ok(Line::Skip(Some(format!("{path} has no value here."))));
        };
        if "tThHaA".contains(kind) {
            let text = format!(
                "{}: rustysd does not apply lines of type '{kind}'.",
                path.display()
            );
            return Ok(Line::Skip(Some(text)));
        }
        let age = match given(fields.get(5)) {
            Some(text) => age(text).ok_or_else(|| format!("Invalid age '{text}'."))?,
            None => None,
        };
        let (mode, mask) = mode(fields.get(2))?;
        let mut item = Item {
            kind: if "vqQ".contains(kind) { 'd' } else { kind },
            path,
            mode,
            mask,
            user: None,
            group: None,
            age,
            argument: Vec::new(),
            device: 0,
            force: signs.contains('+'),
            may_fail: signs.contains('-'),
            replace: signs.contains('='),
            if_target: signs.contains('?'),
            origin: origin.to_string(),
        };
        let argument = if rest == "-" { "" } else { rest };
        match kind {
            'w' if argument.is_empty() => {
                return Err("Write file requires argument.".to_string());
            }
            'f' | 'w' if !argument.is_empty() || signs.contains('^') => {
                match self.content(argument, signs)? {
                    Some(content) => item.argument = content,
                    None => return Ok(Line::Skip(None)),
                }
            }
            'L' | 'C' if argument.is_empty() => {
                item.argument = format!("{FACTORY}{}", item.path.display()).into_bytes();
            }
            'L' | 'C' => {
                let Some(argument) = self.text(argument)? else {
                    return Ok(Line::Skip(None));
                };
                if kind == 'C' && !argument.starts_with(b"/") {
                    return Err("Source path is not absolute.".to_string());
                }
                item.argument = argument;
            }
            'c' | 'b' => {
                let numbers = argument
                    .split_once(':')
                    .and_then(|(major, minor)| Some((major.parse().ok()?, minor.parse().ok()?)));
                let (major, minor) =
                    numbers.ok_or_else(|| format!("Invalid device number '{argument}'."))?;
                item.device = libc::makedev(major, minor);
            }
            _ => {}
        }
        for (at, what) in [(3, "user"), (4, "group")] {
            let Some(text) = given(fields.get(at)) else {
                continue;
            };
            let (name, new) = text
                .strip_prefix(':')
                .map_or((text, false), |name| (name, true));
            let name = expand(name, self.root)?.unwrap_or_default();
            let found = if what == "user" {
                users::user_in(self.root, &name).map(|user| user.uid)
            } else {
                users::group_in(self.root, &name)
            };
            match found {
                Some(id) if what == "user" => item.user = Some((id, new)),
                Some(id) => item.group = Some((id, new)),
                None => {
                    let text = format!("Failed to resolve {what} '{name}'.");
                    if self.graceful {
                        return Ok(Line::Skip(Some(text)));
                    }
                    return Err(text);
                }
            }
        }
        Ok(Line::Item(item))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &str, boot: bool) -> Result<Line, String> {
        let reader = Reader {
            root: Path::new("/nonexistent"),
            boot,
            graceful: false,
        };
        reader.line(text, "x.conf:1")
    }

    fn item(text: &str) -> Item {
        match read(text, true) {
            Ok(Line::Item(item)) => item,
            Ok(Line::Skip(why)) => panic!("{text}: skipped: {why:?}"),
            Err(error) => panic!("{text}: {error}"),
        }
    }

    #[test]
    fn the_fields_of_a_line() {
        let line = item("d /run/mysqld 0755 27 28 -");
        assert_eq!((line.kind, line.path.to_str()), ('d', Some("/run/mysqld")));
        assert_eq!(line.mode, Some((0o755, false)));
        assert_eq!(
            (line.user, line.group),
            (Some((27, false)), Some((28, false)))
        );
        assert_eq!(item("d /run/httpd   710 0 48").mode, Some((0o710, false)));
        let line = item("f+!-  \"/var/run/a b\"\t:~0640 :7 - 10d  two  words\\x20\\n ");
        assert_eq!(line.path.to_str(), Some("/run/a b"));
        assert_eq!((line.mode, line.mask), (Some((0o640, true)), true));
        assert_eq!((line.user, line.group), (Some((7, true)), None));
        assert_eq!(line.argument, b"two  words \n");
        assert!(line.force && line.may_fail && !line.replace);
        assert_eq!(item("Q /srv//x/ - - -").kind, 'd');
        assert_eq!(item("Q /srv//x/ - - -").path.to_str(), Some("/srv/x"));
        assert_eq!(
            item("L /etc/issue").argument,
            b"/usr/share/factory/etc/issue"
        );
        assert_eq!(item("L /a - - - - ../b%%").argument, b"../b%");
        assert_eq!(item("f /a - - - - -").argument, b"");
        assert_eq!(item("f~ /a - - - - aGkKAA==").argument, b"hi\n\0");
        assert_eq!(
            item("c /dev/x 0600 0 0 - 10:200").device,
            libc::makedev(10, 200)
        );
        assert_eq!(
            item("d /var/cache/man 0755 0 0 a:1w").mode,
            Some((0o755, false))
        );
        assert_eq!(item("d %t/x").path.to_str(), Some("/run/x"));
    }

    #[test]
    fn ages() {
        let age = |text: &str| item(&format!("d /x - - - {text}")).age;
        let wanted = |span: u64, keep_first, files, directories| {
            Some(Age {
                span: span * 1_000_000,
                keep_first,
                files,
                directories,
            })
        };
        let every = USE | BIRTH | CHANGE | MODIFY;
        assert_eq!(age("10d"), wanted(864_000, false, every, every - CHANGE));
        assert_eq!(age("0"), wanted(0, false, every, every - CHANGE));
        assert_eq!(age("~aM:1h30s"), wanted(3630, true, USE, MODIFY));
        assert_eq!(
            age("mc:1"),
            wanted(1, false, MODIFY | CHANGE, every - CHANGE)
        );
        assert_eq!((age("-"), age("infinity")), (None, None));
        for text in ["x:1d", ":1d", "a:", "~", "1d:a"] {
            assert!(read(&format!("d /x - - - {text}"), true).is_err(), "{text}");
        }
    }

    #[test]
    fn a_wrong_line_is_an_error() {
        for text in [
            "d",
            "d run/x",
            "d /run/../etc",
            "d /x 0999",
            "d /x 10000",
            "d /x +7",
            "/run/x d",
            "d* /x",
            "k /x",
            "d /x - nobody-here",
            "d /x - - nobody-here",
            "d /x - - - soon",
            "w /x",
            "C /x - - - - a",
            "c /x - - - - 5",
            "d~ /x",
            "f~ /x - - - - *",
            "d \"/x",
            "f /x - - - - \\q",
            "d /%Z",
            "d /x%",
            "f^ /x - - - - a/b",
        ] {
            assert!(read(text, true).is_err(), "{text}");
        }
    }

    #[test]
    fn what_is_left_out() {
        assert!(matches!(read("D! /run/x", false), Ok(Line::Skip(None))));
        assert!(matches!(
            read("f^ /x - - - - no.such", true),
            Ok(Line::Skip(None))
        ));
        // There is no machine ID below that root.
        for text in [
            "d /var/log/journal/%m",
            "a+ /x - - - - u::rwx",
            "h /x - - - - +C",
        ] {
            assert!(
                matches!(read(text, true), Ok(Line::Skip(Some(_)))),
                "{text}"
            );
        }
    }

    #[test]
    fn one_path_has_one_owner() {
        let first = item("d /x 0755");
        assert!(!first.is_compatible(&item("d /x 0700")));
        assert!(first.is_compatible(&item("d+ /x 0755 - - -")));
        assert!(!first.is_compatible(&item("d /x 0755 - - 10d")));
        assert!(first.is_compatible(&item("z /x 0700")));
        let (add, write) = (item("w+ /x - - - - 1"), item("w /x - - - - 1"));
        assert!(add.is_compatible(&item("w+ /x - - - - 2")));
        assert!(!write.is_compatible(&item("w+ /x - - - - 2")));
        assert!(!item("f+ /x - - - - 1").is_compatible(&item("f+ /x - - - - 2")));
        assert!(item("x /tmp/a*").is_compatible(&item("R! /tmp/a*")));
    }
}
