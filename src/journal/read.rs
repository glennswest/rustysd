//! Reads journal files: ours, and those of systemd in all the forms that it had.
//! Nothing that a file says is trusted: a damaged one costs what is damaged.

use super::format::{self, header, Id};
use super::Message;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::{DirEntryExt, FileExt};
use std::path::{Path, PathBuf};
use std::rc::Rc;

/// Files are read, and kept for a while, in pieces of this size.
const PAGE: u64 = 64 * 1024;
const PAGES: usize = 64;
/// Short fields that are kept as they are.
const FIELDS: usize = 4096;
const SHORT: usize = 256;
/// No object is larger than this.
const LARGEST: u64 = 64 * 1024 * 1024;

/// A message with its place in the log.
#[derive(Clone, Debug, Default)]
pub struct Entry {
    pub seqnum: u64,
    pub seqnum_id: Id,
    /// When it was stored: microseconds since 1970, and since the start of the machine.
    pub realtime: u64,
    pub monotonic: u64,
    pub boot: Id,
    pub check: u64,
    /// `NAME=value`
    pub fields: Vec<Rc<Vec<u8>>>,
}

impl Entry {
    /// The names and values. A name may come more than once.
    pub fn pairs(&self) -> impl Iterator<Item = (&str, &[u8])> {
        self.fields.iter().filter_map(|field| {
            let end = field.iter().position(|byte| *byte == b'=')?;
            let name = std::str::from_utf8(field.get(..end)?).ok()?;
            Some((name, field.get(end + 1..)?))
        })
    }

    pub fn values<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a [u8]> {
        self.pairs()
            .filter(move |(known, _)| *known == name)
            .map(|(_, value)| value)
    }

    pub fn text(&self, name: &str) -> Option<String> {
        self.values(name)
            .next()
            .map(|value| String::from_utf8_lossy(value).into_owned())
    }

    fn number(&self, name: &str) -> Option<u64> {
        self.text(name)?.trim().parse().ok()
    }

    pub fn level(&self) -> Option<u8> {
        self.number("PRIORITY")
            .and_then(|level| u8::try_from(level).ok())
            .filter(|level| *level < 8)
    }

    /// The times to show: those of the sender, if it said them.
    pub fn times(&self) -> (u64, u64) {
        let source = self
            .number("_SOURCE_BOOTTIME_TIMESTAMP")
            .or_else(|| self.number("_SOURCE_MONOTONIC_TIMESTAMP"));
        // With one of the two, the other is as much earlier.
        match (self.number("_SOURCE_REALTIME_TIMESTAMP"), source) {
            (Some(realtime), Some(monotonic)) => (realtime, monotonic),
            (Some(realtime), None) => {
                let before = self.realtime.saturating_sub(realtime);
                (realtime, self.monotonic.saturating_sub(before))
            }
            (None, Some(monotonic)) => {
                let before = self.monotonic.saturating_sub(monotonic);
                (self.realtime.saturating_sub(before), monotonic)
            }
            (None, None) => (self.realtime, self.monotonic),
        }
    }

    /// Whether `test` is true for the unit that said this, or that it is about. Only
    /// the manager and root are believed when they name another unit.
    pub fn concerns(&self, test: &dyn Fn(&str) -> bool) -> bool {
        let is = |name: &str, wanted: &[&str]| {
            self.values(name)
                .any(|value| wanted.iter().any(|wanted| wanted.as_bytes() == value))
        };
        self.pairs().any(|(name, value)| {
            let believed = match name {
                "_SYSTEMD_UNIT" => true,
                "UNIT" => is("_PID", &["1"]) || is("_TRANSPORT", &["driver"]),
                "OBJECT_SYSTEMD_UNIT" | "COREDUMP_UNIT" => is("_UID", &["0"]),
                _ => false,
            };
            believed && test(&String::from_utf8_lossy(value))
        })
    }

    /// systemd's name for this place in the log.
    pub fn cursor(&self) -> String {
        format!(
            "s={};i={:x};b={};m={:x};t={:x};x={:x}",
            format::hex(&self.seqnum_id),
            self.seqnum,
            format::hex(&self.boot),
            self.monotonic,
            self.realtime,
            self.check
        )
    }

    pub fn to_message(&self) -> Message {
        Message {
            realtime: self.realtime,
            monotonic: self.monotonic,
            boot: self.boot,
            fields: self.fields.iter().map(|field| field.to_vec()).collect(),
        }
    }
}

/// The names of the fields that `Entry::concerns` looks at.
const UNIT_FIELDS: [&str; 4] = [
    "_SYSTEMD_UNIT",
    "UNIT",
    "OBJECT_SYSTEMD_UNIT",
    "COREDUMP_UNIT",
];

/// An ENTRY object.
#[derive(Clone, Debug)]
struct Head {
    seqnum: u64,
    realtime: u64,
    monotonic: u64,
    boot: Id,
    check: u64,
    items: Vec<u64>,
}

/// One file.
struct JournalFile {
    file: File,
    header: Vec<u8>,
    compact: bool,
    pages: HashMap<u64, Vec<u8>>,
    /// The places of the messages that are known.
    entries: Vec<u64>,
    /// The array that comes next or grows, and how much of it is known.
    array: u64,
    used: u64,
    fields: HashMap<u64, Rc<Vec<u8>>>,
}

impl JournalFile {
    fn open(path: &Path) -> io::Result<JournalFile> {
        let mut new = JournalFile {
            file: File::open(path)?,
            header: Vec::new(),
            compact: false,
            pages: HashMap::new(),
            entries: Vec::new(),
            array: 0,
            used: 0,
            fields: HashMap::new(),
        };
        new.read_header()?;
        let flags = format::le32(&new.header, header::INCOMPATIBLE);
        if !new.header.starts_with(format::SIGNATURE) || flags & !format::KNOWN != 0 {
            let text = "not a journal file, or of an unknown kind";
            return Err(io::Error::new(io::ErrorKind::InvalidData, text));
        }
        new.compact = flags & format::COMPACT != 0;
        Ok(new)
    }

    /// Old files have a shorter header, and what is missing is zero.
    fn read_header(&mut self) -> io::Result<()> {
        let mut header = vec![0; format::HEADER_SIZE as usize];
        // Up to the place of the first array, which every version has.
        let least = header::HEAD_REALTIME + 24;
        if let Err(error) = self.file.read_exact_at(&mut header, 0) {
            let start = header.get_mut(..least).ok_or(error)?;
            self.file.read_exact_at(start, 0)?;
        }
        let size = usize::try_from(format::le64(&header, header::HEADER_SIZE)).unwrap_or(0);
        if let Some(beyond) = header.get_mut(size.max(least)..) {
            beyond.fill(0);
        }
        self.header = header;
        Ok(())
    }

    fn number(&self, at: usize) -> u64 {
        format::le64(&self.header, at)
    }

    fn id(&self) -> Id {
        format::id(&self.header, header::FILE_ID)
    }

    fn is_archived(&self) -> bool {
        self.header.get(header::STATE) == Some(&format::ARCHIVED)
    }

    fn read(&mut self, at: u64, length: u64) -> Option<Vec<u8>> {
        let size = usize::try_from(length).ok().filter(|_| length <= LARGEST)?;
        if length > PAGE {
            let mut bytes = vec![0; size];
            self.file.read_exact_at(&mut bytes, at).ok()?;
            return Some(bytes);
        }
        let end = at.checked_add(length)?;
        let mut bytes = Vec::with_capacity(size);
        let mut from = at;
        while from < end {
            let number = from / PAGE;
            let start = usize::try_from(from % PAGE).ok()?;
            let count = usize::try_from((end - from).min(PAGE - from % PAGE)).ok()?;
            bytes.extend_from_slice(self.page(number)?.get(start..start + count)?);
            from += count as u64;
        }
        Some(bytes)
    }

    fn page(&mut self, number: u64) -> Option<&[u8]> {
        if !self.pages.contains_key(&number) {
            let mut bytes = vec![0; PAGE as usize];
            let mut count = 0;
            while let Some(rest) = bytes.get_mut(count..).filter(|rest| !rest.is_empty()) {
                match self.file.read_at(rest, number * PAGE + count as u64) {
                    Ok(0) => break,
                    Ok(more) => count += more,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => return None,
                }
            }
            bytes.truncate(count);
            if self.pages.len() >= PAGES {
                self.pages.clear();
            }
            self.pages.insert(number, bytes);
        }
        self.pages.get(&number).map(Vec::as_slice)
    }

    /// The size of an object, if it is there and of this kind.
    fn object(&mut self, at: u64, kind: u8) -> Option<(u64, u8)> {
        // The oldest header has 208 bytes.
        if at < 208 || !at.is_multiple_of(8) {
            return None;
        }
        let bytes = self.read(at, format::OBJECT_HEADER)?;
        let size = format::le64(&bytes, 8);
        let good = bytes.first() == Some(&kind) && (16..=LARGEST).contains(&size);
        good.then_some((size, bytes.get(1).copied().unwrap_or(0)))
    }

    /// Look what has come since the last time.
    fn refresh(&mut self) {
        if self.is_archived() && !self.entries.is_empty() {
            return;
        }
        if self.read_header().is_err() {
            return;
        }
        // Pages may be older than the number of messages in the header.
        self.pages.clear();
        let wanted = usize::try_from(self.number(header::ENTRIES)).unwrap_or(0);
        if self.array == 0 {
            self.array = self.number(header::ENTRY_ARRAY);
        }
        let width: u64 = if self.compact { 4 } else { 8 };
        while self.entries.len() < wanted {
            let Some((size, _)) = self.object(self.array, format::ENTRY_ARRAY) else {
                break;
            };
            let room = size.saturating_sub(format::ARRAY_ITEMS) / width;
            if self.used < room {
                let count = (room - self.used).min((wanted - self.entries.len()) as u64);
                let at = self.array + format::ARRAY_ITEMS + self.used * width;
                let Some(bytes) = self.read(at, count * width) else {
                    break;
                };
                for item in bytes.chunks_exact(width as usize) {
                    let place = self.item(item);
                    if place == 0 {
                        return;
                    }
                    self.entries.push(place);
                    self.used += 1;
                }
                continue;
            }
            let Some(next) = self.read(self.array + format::ARRAY_NEXT, 8) else {
                break;
            };
            let next = format::le64(&next, 0);
            // Arrays only go forward; anything else would have no end.
            if next <= self.array {
                break;
            }
            (self.array, self.used) = (next, 0);
        }
    }

    fn item(&self, bytes: &[u8]) -> u64 {
        if self.compact {
            u64::from(format::le32(bytes, 0))
        } else {
            format::le64(bytes, 0)
        }
    }

    fn head(&mut self, index: usize) -> Option<Head> {
        let at = *self.entries.get(index)?;
        let (size, _) = self.object(at, format::ENTRY)?;
        let bytes = self.read(at, size)?;
        let width = if self.compact { 4 } else { 16 };
        let items = bytes.get(format::ENTRY_ITEMS as usize..)?;
        Some(Head {
            seqnum: format::le64(&bytes, 16),
            realtime: format::le64(&bytes, 24),
            monotonic: format::le64(&bytes, 32),
            boot: format::id(&bytes, 40),
            check: format::le64(&bytes, 56),
            items: items
                .chunks_exact(width)
                .map(|item| self.item(item))
                .collect(),
        })
    }

    fn field(&mut self, at: u64) -> Option<Rc<Vec<u8>>> {
        if let Some(known) = self.fields.get(&at) {
            return Some(Rc::clone(known));
        }
        let (size, flags) = self.object(at, format::DATA)?;
        let start = if self.compact {
            format::DATA_PAYLOAD_COMPACT
        } else {
            format::DATA_PAYLOAD
        };
        let bytes = self.read(at + start, size.checked_sub(start)?)?;
        let field = Rc::new(format::decompress(flags & 7, &bytes)?);
        if field.len() <= SHORT {
            if self.fields.len() >= FIELDS {
                self.fields.clear();
            }
            self.fields.insert(at, Rc::clone(&field));
        }
        Some(field)
    }

    /// All values that a name has in this file, with their places.
    fn values(&mut self, name: &str) -> Vec<(u64, Rc<Vec<u8>>)> {
        let mut found = Vec::new();
        let keyed = format::le32(&self.header, header::INCOMPATIBLE) & format::KEYED_HASH != 0;
        let hash = if keyed {
            format::siphash(name.as_bytes(), &self.id())
        } else {
            format::jenkins(name.as_bytes())
        };
        let buckets = self.number(header::FIELD_TABLE_SIZE) / format::BUCKET;
        if buckets == 0 {
            return found;
        }
        let bucket = self
            .number(header::FIELD_TABLE)
            .saturating_add(hash % buckets * format::BUCKET);
        let place = |bytes: Option<Vec<u8>>| bytes.map_or(0, |bytes| format::le64(&bytes, 0));
        let mut field = place(self.read(bucket, 8));
        let mut data = 0;
        while field != 0 {
            let Some((size, _)) = self.object(field, format::FIELD) else {
                break;
            };
            let length = size.saturating_sub(format::FIELD_PAYLOAD);
            if self.read(field + format::FIELD_PAYLOAD, length).as_deref() == Some(name.as_bytes())
            {
                data = place(self.read(field + format::FIELD_HEAD, 8));
                break;
            }
            let next = place(self.read(field + format::DATA_NEXT, 8));
            if next <= field {
                break;
            }
            field = next;
        }
        // The newest is first, so this row goes back.
        while data != 0 {
            if let Some(value) = self.field(data) {
                found.push((data, value));
            }
            let next = place(self.read(data.saturating_add(format::DATA_NEXT_FIELD), 8));
            if next >= data {
                break;
            }
            data = next;
        }
        found
    }
}

/// The part of `NAME=value` after the first `=`.
fn value_of(field: &[u8]) -> &[u8] {
    let start = field.iter().position(|byte| *byte == b'=');
    start
        .and_then(|start| field.get(start + 1..))
        .unwrap_or_default()
}

/// Whether a unit is one of those that are asked for.
pub type UnitTest = Box<dyn Fn(&str) -> bool>;

/// Which files, and which messages are worth a look. Files that have none of them are
/// passed over without being read.
#[derive(Default)]
pub struct Query {
    pub boot: Option<Id>,
    pub since: Option<u64>,
    pub until: Option<u64>,
    /// For the unit, as `Entry::concerns` has it.
    pub unit: Option<UnitTest>,
    /// The newest first.
    pub reverse: bool,
}

/// Where a message stands among those of other files.
#[derive(Clone, Copy)]
struct Key {
    seqnum_id: Id,
    seqnum: u64,
    realtime: u64,
    /// The time within a boot, if the message itself was read.
    boot: Option<(Id, u64)>,
}

impl Key {
    fn is_before(&self, other: &Key) -> bool {
        if self.seqnum_id == other.seqnum_id && self.seqnum != other.seqnum {
            return self.seqnum < other.seqnum;
        }
        if let (Some((boot, time)), Some((other_boot, other_time))) = (self.boot, other.boot) {
            // The clock may have been set within a boot.
            if boot == other_boot && time != other_time {
                return time < other_time;
            }
        }
        self.realtime < other.realtime
    }
}

/// A file, and how far it was read.
struct Source {
    file: JournalFile,
    /// Its messages are known. Before that there is only the header.
    is_loaded: bool,
    /// How many were read, from the start or from the end.
    done: usize,
    next: Option<(Key, Head)>,
    /// Places of the fields that a message must have one of.
    wanted: Option<HashSet<u64>>,
}

impl Source {
    fn load(&mut self, query: &Query) {
        self.is_loaded = true;
        let before = self.file.entries.len();
        self.file.refresh();
        if self.file.entries.len() == before {
            return;
        }
        self.wanted = None;
        if let Some(test) = &query.unit {
            let mut wanted = HashSet::new();
            for name in UNIT_FIELDS {
                for (place, field) in self.file.values(name) {
                    if test(&String::from_utf8_lossy(value_of(&field))) {
                        wanted.insert(place);
                    }
                }
            }
            self.wanted = Some(wanted);
        }
        if let Some(boot) = query.boot {
            let id = format::hex(&boot);
            let has_it = |(_, field): &(u64, Rc<Vec<u8>>)| value_of(field) == id.as_bytes();
            let boots = self.file.values("_BOOT_ID");
            if !boots.is_empty() && !boots.iter().any(has_it) {
                self.wanted = Some(HashSet::new());
            }
        }
        let too_old = |time| self.file.number(header::TAIL_REALTIME) < time;
        let too_new = |time| self.file.number(header::HEAD_REALTIME) > time;
        if self.wanted.as_ref().is_some_and(HashSet::is_empty)
            || query.since.is_some_and(too_old)
            || query.until.is_some_and(too_new)
        {
            self.done = self.file.entries.len();
        }
    }

    /// The next message that the query can want.
    fn look(&mut self, query: &Query) {
        while self.next.is_none() && self.done < self.file.entries.len() {
            let index = if query.reverse {
                self.file.entries.len() - 1 - self.done
            } else {
                self.done
            };
            self.done += 1;
            let Some(head) = self.file.head(index) else {
                continue;
            };
            let good = query.boot.is_none_or(|boot| boot == head.boot)
                && query.since.is_none_or(|time| head.realtime >= time)
                && query.until.is_none_or(|time| head.realtime <= time)
                && self
                    .wanted
                    .as_ref()
                    .is_none_or(|wanted| head.items.iter().any(|item| wanted.contains(item)));
            if good {
                let key = Key {
                    seqnum_id: format::id(&self.file.header, header::SEQNUM_ID),
                    seqnum: head.seqnum,
                    realtime: head.realtime,
                    boot: Some((head.boot, head.monotonic)),
                };
                self.next = Some((key, head));
            }
        }
    }

    /// Where it goes on, as far as that is known.
    fn key(&self, query: &Query) -> Option<Key> {
        if self.is_loaded {
            return self.next.as_ref().map(|(key, _)| *key);
        }
        let (seqnum, realtime) = if query.reverse {
            (header::TAIL_SEQNUM, header::TAIL_REALTIME)
        } else {
            (header::HEAD_SEQNUM, header::HEAD_REALTIME)
        };
        Some(Key {
            seqnum_id: format::id(&self.file.header, header::SEQNUM_ID),
            seqnum: self.file.number(seqnum),
            realtime: self.file.number(realtime),
            boot: None,
        })
    }
}

/// Journal files in a directory.
pub fn files_in(directory: &Path) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = fs::read_dir(directory)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            name.ends_with(".journal") || name.ends_with(".journal~")
        })
        .collect();
    found.sort();
    found
}

/// Reads the messages of all files of some directories in their order.
pub struct Reader {
    directories: Vec<PathBuf>,
    query: Query,
    sources: Vec<Source>,
    /// Files that were seen, by name and number, and by their ID: a file that is
    /// done gets another name.
    seen: HashSet<(PathBuf, u64)>,
    ids: HashSet<Id>,
    has_looked: bool,
    /// Files that cannot be read, and why.
    pub problems: Vec<(PathBuf, io::Error)>,
}

impl Reader {
    pub fn new(directories: &[PathBuf], query: Query) -> Reader {
        Reader {
            directories: directories.to_vec(),
            query,
            sources: Vec::new(),
            seen: HashSet::new(),
            ids: HashSet::new(),
            has_looked: false,
            problems: Vec::new(),
        }
    }

    /// These files and no others.
    pub fn of_files(paths: &[PathBuf], query: Query) -> Reader {
        let mut reader = Reader::new(&[], query);
        for path in paths {
            reader.add(path);
        }
        reader
    }

    fn add(&mut self, path: &Path) {
        let file = match JournalFile::open(path) {
            Ok(file) => file,
            // It was removed since we saw its name.
            Err(error) if error.kind() == io::ErrorKind::NotFound => return,
            Err(error) => {
                self.problems.push((path.to_path_buf(), error));
                return;
            }
        };
        if !self.ids.insert(file.id()) {
            return;
        }
        self.sources.push(Source {
            file,
            is_loaded: false,
            done: 0,
            next: None,
            wanted: None,
        });
    }

    /// Look for new files, and for new messages in those that grow.
    fn refresh(&mut self) {
        // From the end back there is nothing new.
        if self.query.reverse && self.has_looked {
            return;
        }
        self.has_looked = true;
        // A file that is done has nothing more to say.
        self.sources.retain(|source| {
            !source.is_loaded || source.next.is_some() || !source.file.is_archived()
        });
        for directory in self.directories.clone() {
            for entry in fs::read_dir(&directory).into_iter().flatten().flatten() {
                let path = entry.path();
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                if !name.ends_with(".journal") && !name.ends_with(".journal~") {
                    continue;
                }
                if self.seen.insert((path.clone(), entry.ino())) {
                    self.add(&path);
                }
            }
        }
        for source in &mut self.sources {
            if source.is_loaded {
                source.load(&self.query);
                source.look(&self.query);
            }
        }
    }

    /// The file with the next message.
    fn choose(&mut self) -> Option<usize> {
        loop {
            let mut best: Option<(usize, Key)> = None;
            for (index, source) in self.sources.iter().enumerate() {
                let Some(key) = source.key(&self.query) else {
                    continue;
                };
                let is_better = best.is_none_or(|(_, best)| {
                    if self.query.reverse {
                        best.is_before(&key)
                    } else {
                        key.is_before(&best)
                    }
                });
                if is_better {
                    best = Some((index, key));
                }
            }
            let (index, _) = best?;
            let source = self.sources.get_mut(index)?;
            if source.is_loaded {
                return Some(index);
            }
            source.load(&self.query);
            source.look(&self.query);
        }
    }

    fn next_head(&mut self) -> Option<(usize, Head)> {
        let index = match self.choose() {
            Some(index) => index,
            None => {
                self.refresh();
                self.choose()?
            }
        };
        let source = self.sources.get_mut(index)?;
        let (_, head) = source.next.take()?;
        source.look(&self.query);
        if source.next.is_none() && source.file.is_archived() {
            // The next look for files drops it; this gives back the memory now.
            source.file.pages = HashMap::new();
            source.file.fields = HashMap::new();
            source.file.entries = Vec::new();
            source.done = 0;
        }
        Some((index, head))
    }

    /// Pass over all that there is now.
    pub fn skip_to_end(&mut self) {
        self.refresh();
        for source in &mut self.sources {
            source.load(&self.query);
            source.done = source.file.entries.len();
            source.next = None;
        }
    }

    /// The boots, with the times of their first and last message; the oldest first.
    pub fn boots(mut self) -> Vec<(Id, u64, u64)> {
        let mut found: Vec<(Id, u64, u64)> = Vec::new();
        while let Some((_, head)) = self.next_head() {
            // It is most often the last one.
            match found.iter_mut().rev().find(|(id, ..)| *id == head.boot) {
                Some((_, first, last)) => {
                    *first = (*first).min(head.realtime);
                    *last = (*last).max(head.realtime);
                }
                None => found.push((head.boot, head.realtime, head.realtime)),
            }
        }
        found
    }

    /// All values of a field.
    pub fn values(mut self, name: &str) -> Vec<Vec<u8>> {
        self.refresh();
        let mut found = std::collections::BTreeSet::new();
        for source in &mut self.sources {
            for (_, field) in source.file.values(name) {
                found.insert(value_of(&field).to_vec());
            }
        }
        found.into_iter().collect()
    }
}

impl Iterator for Reader {
    type Item = Entry;

    /// None: there is no more now. A later call may find more.
    fn next(&mut self) -> Option<Entry> {
        let (index, head) = self.next_head()?;
        let source = self.sources.get_mut(index)?;
        Some(Entry {
            seqnum: head.seqnum,
            seqnum_id: format::id(&source.file.header, header::SEQNUM_ID),
            realtime: head.realtime,
            monotonic: head.monotonic,
            boot: head.boot,
            check: head.check,
            fields: head
                .items
                .iter()
                .filter_map(|item| source.file.field(*item))
                .collect(),
        })
    }
}
