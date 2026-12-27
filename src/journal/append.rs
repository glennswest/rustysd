//! Writes one journal file. What a message needs is there before the header counts the
//! message, so a program that reads at the same time sees whole messages.
//!
//! It writes with `pwrite`, not through a map: a full disk is an error here, and
//! would be a `SIGBUS` there.

use super::format::{self, header, Id};
use super::Message;
use crate::sys;
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::Path;

/// A file is no smaller than this, as with systemd.
pub const SMALLEST: u64 = 512 * 1024;
/// Room is taken from the disk in pieces of this size.
const STEP: u64 = 1024 * 1024;
const FIELD_BUCKETS: u64 = 1023;
/// Fields that come again and again are found here, without a look into the file.
const KNOWN: usize = 2048;
const KNOWN_LENGTH: usize = 256;

/// What a new file gets.
#[derive(Clone, Debug)]
pub struct Shape {
    pub machine: Id,
    /// The files of one row have one of these, and count their messages together.
    pub seqnum_id: Option<Id>,
    /// The size that it may have.
    pub largest: u64,
    /// What stays free on the disk.
    pub keep_free: u64,
    /// Fields from this length on are compressed.
    pub compress: Option<u64>,
}

pub struct Appender {
    file: File,
    header: Vec<u8>,
    /// Where the next object goes.
    end: u64,
    /// The size of the file.
    size: u64,
    shape: Shape,
    known: HashMap<Vec<u8>, u64>,
}

/// A row of places of messages: one for the file, and one for each field.
struct Chain {
    /// The first array.
    first: u64,
    /// How many messages the arrays have.
    count: u64,
    last: u64,
    used: u64,
    room: u64,
}

fn full(text: &str) -> io::Error {
    io::Error::new(io::ErrorKind::StorageFull, text)
}

fn damaged(text: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, text)
}

impl Appender {
    pub fn create(path: &Path, shape: Shape) -> io::Result<Appender> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o640)
            .open(path)?;
        let id = format::unhex(&sys::random_id()).unwrap_or_default();
        let largest = shape
            .largest
            .clamp(SMALLEST, u64::from(u32::MAX) & !(STEP - 1));
        let shape = Shape { largest, ..shape };
        let mut header = vec![0; format::HEADER_SIZE as usize];
        format::put(&mut header, 0, format::SIGNATURE);
        let compatible = format::COMPATIBLE_TAIL_BOOT_ID;
        format::put(&mut header, header::COMPATIBLE, &compatible.to_le_bytes());
        let mut flags = format::KEYED_HASH | format::COMPACT;
        if shape.compress.is_some() {
            flags |= format::LZ4;
        }
        format::put(&mut header, header::INCOMPATIBLE, &flags.to_le_bytes());
        format::put(&mut header, header::STATE, &[format::ONLINE]);
        format::put(&mut header, header::FILE_ID, &id);
        format::put(&mut header, header::MACHINE_ID, &shape.machine);
        let seqnum_id = shape.seqnum_id.unwrap_or(id);
        format::put(&mut header, header::SEQNUM_ID, &seqnum_id);
        let mut new = Appender {
            file,
            header,
            end: format::HEADER_SIZE,
            size: 0,
            shape,
            known: HashMap::new(),
        };
        new.set(header::HEADER_SIZE, format::HEADER_SIZE);
        // As systemd counts: a field of 768 bytes on average, and room for a third more.
        let buckets = (largest * 4 / 768 / 3).max(2047);
        for (kind, buckets, at, size_at) in [
            (
                format::FIELD_HASH_TABLE,
                FIELD_BUCKETS,
                header::FIELD_TABLE,
                header::FIELD_TABLE_SIZE,
            ),
            (
                format::DATA_HASH_TABLE,
                buckets,
                header::DATA_TABLE,
                header::DATA_TABLE_SIZE,
            ),
        ] {
            let size = buckets * format::BUCKET;
            let place = new.object(kind, 0, &[], size)?;
            new.set(at, place + format::OBJECT_HEADER);
            new.set(size_at, size);
        }
        new.write_header()?;
        Ok(new)
    }

    /// Go on with a file that was closed as it should be.
    pub fn open(path: &Path, shape: Shape) -> io::Result<Appender> {
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        let size = file.metadata()?.len();
        let mut header = vec![0; format::HEADER_SIZE as usize];
        file.read_exact_at(&mut header, 0)?;
        let number = |at: usize| format::le64(&header, at);
        let flags = format::le32(&header, header::INCOMPATIBLE);
        let ours = format::KEYED_HASH | format::COMPACT;
        let good = header.starts_with(format::SIGNATURE)
            && flags & ours == ours
            && flags & !format::KNOWN == 0
            && header.get(header::STATE) == Some(&format::OFFLINE)
            && number(header::HEADER_SIZE) == format::HEADER_SIZE
            && number(header::ARENA_SIZE).checked_add(format::HEADER_SIZE) == Some(size)
            && format::id(&header, header::MACHINE_ID) == shape.machine
            && number(header::DATA_TABLE_SIZE) >= format::BUCKET
            && number(header::FIELD_TABLE_SIZE) >= format::BUCKET;
        if !good {
            return Err(damaged("not closed, damaged, or of another kind"));
        }
        let tail = number(header::TAIL_OBJECT);
        let mut object = [0; format::OBJECT_HEADER as usize];
        file.read_exact_at(&mut object, tail)?;
        let end = tail
            .checked_add(format::le64(&object, 8))
            .map(format::aligned)
            .filter(|end| *end <= size && *end > tail)
            .ok_or_else(|| damaged("the last object is damaged"))?;
        let compress = shape.compress.filter(|_| flags & format::LZ4 != 0);
        let largest = shape.largest.max(size).max(SMALLEST);
        let mut old = Appender {
            file,
            header,
            end,
            size,
            shape: Shape {
                largest,
                compress,
                ..shape
            },
            known: HashMap::new(),
        };
        format::put(&mut old.header, header::STATE, &[format::ONLINE]);
        old.write_header()?;
        Ok(old)
    }

    fn get(&self, at: usize) -> u64 {
        format::le64(&self.header, at)
    }

    fn set(&mut self, at: usize, value: u64) {
        format::put(&mut self.header, at, &value.to_le_bytes());
    }

    fn write_header(&self) -> io::Result<()> {
        self.file.write_all_at(&self.header, 0)
    }

    fn read<const SIZE: usize>(&self, at: u64) -> io::Result<[u8; SIZE]> {
        let mut bytes = [0; SIZE];
        self.file.read_exact_at(&mut bytes, at)?;
        Ok(bytes)
    }

    fn write_number(&self, at: u64, value: u64) -> io::Result<()> {
        self.file.write_all_at(&value.to_le_bytes(), at)
    }

    pub fn seqnum_id(&self) -> Id {
        format::id(&self.header, header::SEQNUM_ID)
    }

    pub fn seqnum(&self) -> u64 {
        self.get(header::TAIL_SEQNUM)
    }

    pub fn entries(&self) -> u64 {
        self.get(header::ENTRIES)
    }

    /// The times of the first and of the last message.
    pub fn times(&self) -> (u64, u64) {
        (
            self.get(header::HEAD_REALTIME),
            self.get(header::TAIL_REALTIME),
        )
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    pub fn largest(&self) -> u64 {
        self.shape.largest
    }

    pub fn descriptor(&self) -> i32 {
        self.file.as_raw_fd()
    }

    /// `system@ID-SEQNUM-TIME.journal`, for a file that is done.
    pub fn archive_name(&self) -> String {
        format!(
            "system@{}-{:016x}-{:016x}.journal",
            format::hex(&self.seqnum_id()),
            self.get(header::HEAD_SEQNUM),
            self.get(header::HEAD_REALTIME)
        )
    }

    /// Whether the table of fields is so full that a new file is better.
    pub fn is_crowded(&self) -> bool {
        let buckets = self.get(header::DATA_TABLE_SIZE) / format::BUCKET;
        self.get(header::DATA) > buckets / 4 * 3
    }

    /// Have the file reach to `end`.
    fn reserve(&mut self, end: u64) -> io::Result<()> {
        if end <= self.size {
            return Ok(());
        }
        if end > self.shape.largest {
            return Err(full("the file has its size"));
        }
        let size = end
            .div_ceil(STEP)
            .saturating_mul(STEP)
            .clamp(SMALLEST, self.shape.largest);
        if size > SMALLEST && self.shape.keep_free > 0 {
            let more = size - self.size;
            if let Some((_, free)) = sys::disk_space(self.file.as_raw_fd()) {
                if free < self.shape.keep_free.saturating_add(more) {
                    return Err(full("the rest of the disk is kept free"));
                }
            }
        }
        sys::allocate(self.file.as_raw_fd(), self.size, size)?;
        self.size = size;
        self.set(header::ARENA_SIZE, size - format::HEADER_SIZE);
        Ok(())
    }

    /// A new object: what it starts with, and zeros up to `size`.
    fn object(&mut self, kind: u8, flags: u8, start: &[u8], size: u64) -> io::Result<u64> {
        let place = self.end;
        let size = size + format::OBJECT_HEADER;
        let end = format::aligned(place + size);
        self.reserve(end)?;
        let mut bytes = Vec::with_capacity(start.len() + 16);
        bytes.extend([kind, flags, 0, 0, 0, 0, 0, 0]);
        bytes.extend(size.to_le_bytes());
        bytes.extend_from_slice(start);
        self.file.write_all_at(&bytes, place)?;
        self.end = end;
        self.set(header::TAIL_OBJECT, place);
        self.count(header::OBJECTS);
        Ok(place)
    }

    fn count(&mut self, at: usize) {
        self.set(at, self.get(at).saturating_add(1));
    }

    /// Look for a field or a name in its table. Its place, or the length of the chain.
    fn find(
        &self,
        table: usize,
        hash: u64,
        payload: &[u8],
        start: u64,
    ) -> io::Result<Result<u64, u64>> {
        let mut place = format::le64(&self.read::<8>(self.bucket(table, hash))?, 0);
        let mut depth = 0;
        while place != 0 {
            let object: [u8; 32] = self.read(place)?;
            let next = format::le64(&object, format::DATA_NEXT as usize);
            if format::le64(&object, format::DATA_HASH as usize) == hash {
                let size = format::le64(&object, 8).saturating_sub(start);
                let flags = object.get(1).copied().unwrap_or(0);
                if size <= payload.len() as u64 {
                    let mut bytes = vec![0; usize::try_from(size).unwrap_or(0)];
                    self.file.read_exact_at(&mut bytes, place + start)?;
                    if format::decompress(flags, &bytes).as_deref() == Some(payload) {
                        return Ok(Ok(place));
                    }
                }
            }
            // A chain goes forward; anything else is damage, and would have no end.
            if next != 0 && next <= place {
                return Err(damaged("a chain goes back"));
            }
            place = next;
            depth += 1;
        }
        Ok(Err(depth))
    }

    fn bucket(&self, table: usize, hash: u64) -> u64 {
        // The size stands behind the place.
        let buckets = (self.get(table + 8) / format::BUCKET).max(1);
        self.get(table)
            .saturating_add(hash % buckets * format::BUCKET)
    }

    /// Put a new object at the end of its chain.
    fn chain(&mut self, table: usize, hash: u64, place: u64) -> io::Result<()> {
        let bucket = self.bucket(table, hash);
        let last = format::le64(&self.read::<8>(bucket + 8)?, 0);
        let before = if last == 0 {
            bucket
        } else if last >= place {
            return Err(damaged("a chain ends outside"));
        } else {
            last + format::DATA_NEXT
        };
        self.write_number(before, place)?;
        self.write_number(bucket + 8, place)
    }

    fn deepest(&mut self, at: usize, depth: u64) {
        self.set(at, self.get(at).max(depth));
    }

    /// The place of the object of a field, which is made if it is new.
    fn data(&mut self, payload: &[u8]) -> io::Result<u64> {
        if let Some(place) = self.known.get(payload) {
            return Ok(*place);
        }
        let key = format::id(&self.header, header::FILE_ID);
        let hash = format::siphash(payload, &key);
        let start = format::DATA_PAYLOAD_COMPACT;
        let place = match self.find(header::DATA_TABLE, hash, payload, start)? {
            Ok(place) => place,
            Err(depth) => {
                let place = self.new_data(payload, hash, &key)?;
                self.deepest(header::DATA_DEPTH, depth);
                place
            }
        };
        if payload.len() <= KNOWN_LENGTH {
            if self.known.len() >= KNOWN {
                self.known.clear();
            }
            self.known.insert(payload.to_vec(), place);
        }
        Ok(place)
    }

    fn new_data(&mut self, payload: &[u8], hash: u64, key: &Id) -> io::Result<u64> {
        let long = |least: &u64| payload.len() as u64 >= *least;
        let short = self
            .shape
            .compress
            .filter(long)
            .and_then(|_| format::compress(payload));
        let (flags, stored) = match &short {
            Some(short) => (2, short.as_slice()),
            None => (0, payload),
        };
        let start = (format::DATA_PAYLOAD_COMPACT - format::OBJECT_HEADER) as usize;
        let mut bytes = vec![0; start];
        format::put(&mut bytes, 0, &hash.to_le_bytes());
        bytes.extend_from_slice(stored);
        let place = self.object(format::DATA, flags, &bytes, bytes.len() as u64)?;
        self.chain(header::DATA_TABLE, hash, place)?;
        self.count(header::DATA);

        let name = payload.split(|byte| *byte == b'=').next().unwrap_or(&[]);
        let hash = format::siphash(name, key);
        let field = match self.find(header::FIELD_TABLE, hash, name, format::FIELD_PAYLOAD)? {
            Ok(field) => field,
            Err(depth) => {
                let start = (format::FIELD_PAYLOAD - format::OBJECT_HEADER) as usize;
                let mut bytes = vec![0; start];
                format::put(&mut bytes, 0, &hash.to_le_bytes());
                bytes.extend_from_slice(name);
                let field = self.object(format::FIELD, 0, &bytes, bytes.len() as u64)?;
                self.chain(header::FIELD_TABLE, hash, field)?;
                self.count(header::FIELDS);
                self.deepest(header::FIELD_DEPTH, depth);
                field
            }
        };
        let head = format::le64(&self.read::<8>(field + format::FIELD_HEAD)?, 0);
        self.write_number(place + format::DATA_NEXT_FIELD, head)?;
        self.write_number(field + format::FIELD_HEAD, place)?;
        Ok(place)
    }

    /// The row of a field, or None if it has no message yet.
    fn chain_of(&self, data: u64) -> io::Result<Option<Chain>> {
        // The first message stands in the object itself, and the others in arrays.
        let bytes: [u8; 32] = self.read(data + format::DATA_ENTRY)?;
        let Some(count) = format::le64(&bytes, 16).checked_sub(1) else {
            return Ok(None);
        };
        let first = format::le64(&bytes, 8);
        let last = u64::from(format::le32(&bytes, 24));
        let used = u64::from(format::le32(&bytes, 28));
        self.chain_with(first, count, last, used).map(Some)
    }

    fn chain_with(&self, first: u64, count: u64, last: u64, used: u64) -> io::Result<Chain> {
        let mut room = 0;
        if last != 0 {
            let object: [u8; 16] = self.read(last)?;
            room = format::le64(&object, 8).saturating_sub(format::ARRAY_ITEMS) / 4;
        }
        Ok(Chain {
            first,
            count,
            last,
            used,
            room,
        })
    }

    /// Add a message to a row. The caller stores what has changed in it.
    fn link(&mut self, chain: &mut Chain, entry: u64) -> io::Result<()> {
        let item = (entry as u32).to_le_bytes();
        if let Some(room) = chain.new_room() {
            let mut start = [0; 12];
            format::put(&mut start, 8, &item);
            let size = array_size(room) - format::OBJECT_HEADER;
            let array = self.object(format::ENTRY_ARRAY, 0, &start, size)?;
            self.count(header::ENTRY_ARRAYS);
            if chain.last == 0 {
                chain.first = array;
            } else {
                self.write_number(chain.last + format::ARRAY_NEXT, array)?;
            }
            (chain.last, chain.used, chain.room) = (array, 1, room);
        } else {
            let at = chain.last + format::ARRAY_ITEMS + 4 * chain.used;
            self.file.write_all_at(&item, at)?;
            chain.used += 1;
        }
        chain.count = chain.count.saturating_add(1);
        Ok(())
    }

    /// Store a message. With the error `StorageFull` it is not in the file, and a new
    /// file may have room for it; after any other error this file is not to be used.
    pub fn append(&mut self, message: &Message, seqnum: u64) -> io::Result<()> {
        let mut items = Vec::with_capacity(message.fields.len());
        let mut check = 0;
        for field in &message.fields {
            let place = self.data(field)?;
            if !items.contains(&place) {
                items.push(place);
                check ^= format::jenkins(field);
            }
        }
        items.sort_unstable();

        // All that can be too large for the file is known before anything points to it.
        let mut rows = Vec::with_capacity(items.len());
        for item in &items {
            rows.push(self.chain_of(*item)?);
        }
        let mut all = self.chain_with(
            self.get(header::ENTRY_ARRAY),
            self.entries(),
            u64::from(format::le32(&self.header, header::TAIL_ARRAY)),
            u64::from(format::le32(&self.header, header::TAIL_ARRAY_USED)),
        )?;
        let entry_size = format::ENTRY_ITEMS + 4 * items.len() as u64;
        let arrays: u64 = rows
            .iter()
            .flatten()
            .chain([&all])
            .filter_map(Chain::new_room)
            .map(|room| format::aligned(array_size(room)))
            .fold(0, u64::saturating_add);
        let end = self.end + format::aligned(entry_size);
        self.reserve(end.saturating_add(arrays))?;

        // Within one boot the time only goes forward.
        let mut monotonic = message.monotonic;
        if self.entries() > 0 && format::id(&self.header, header::TAIL_BOOT_ID) == message.boot {
            monotonic = monotonic.max(self.get(header::TAIL_MONOTONIC));
        }
        let mut bytes = Vec::with_capacity(entry_size as usize);
        for number in [seqnum, message.realtime, monotonic] {
            bytes.extend(number.to_le_bytes());
        }
        bytes.extend(message.boot);
        bytes.extend(check.to_le_bytes());
        for item in &items {
            bytes.extend((*item as u32).to_le_bytes());
        }
        let entry = self.object(format::ENTRY, 0, &bytes, bytes.len() as u64)?;

        self.link(&mut all, entry)?;
        for (item, row) in items.iter().zip(rows) {
            match row {
                None => {
                    self.write_number(item + format::DATA_ENTRY, entry)?;
                    self.write_number(item + format::DATA_ENTRIES, 1)?;
                }
                Some(mut row) => {
                    self.link(&mut row, entry)?;
                    let mut bytes = [0; 24];
                    format::put(&mut bytes, 0, &row.first.to_le_bytes());
                    format::put(&mut bytes, 8, &row.count.saturating_add(1).to_le_bytes());
                    format::put(&mut bytes, 16, &(row.last as u32).to_le_bytes());
                    format::put(&mut bytes, 20, &(row.used as u32).to_le_bytes());
                    self.file.write_all_at(&bytes, item + format::DATA_ARRAY)?;
                }
            }
        }

        self.set(header::ENTRY_ARRAY, all.first);
        let last = (all.last as u32).to_le_bytes();
        format::put(&mut self.header, header::TAIL_ARRAY, &last);
        let used = (all.used as u32).to_le_bytes();
        format::put(&mut self.header, header::TAIL_ARRAY_USED, &used);
        if self.entries() == 0 {
            self.set(header::HEAD_SEQNUM, seqnum);
            self.set(header::HEAD_REALTIME, message.realtime);
        }
        self.set(header::ENTRIES, all.count);
        self.set(header::TAIL_SEQNUM, seqnum);
        self.set(header::TAIL_REALTIME, message.realtime);
        self.set(header::TAIL_MONOTONIC, monotonic);
        self.set(header::TAIL_ENTRY, entry);
        format::put(&mut self.header, header::TAIL_BOOT_ID, &message.boot);
        self.write_header()
    }

    /// Nobody writes to it now, and it can be opened again.
    pub fn close(mut self) -> io::Result<()> {
        format::put(&mut self.header, header::STATE, &[format::OFFLINE]);
        self.write_header()
    }

    /// It is done for ever, and gives back the room that it does not need.
    pub fn archive(mut self) -> io::Result<()> {
        format::put(&mut self.header, header::STATE, &[format::ARCHIVED]);
        self.set(header::ARENA_SIZE, self.end - format::HEADER_SIZE);
        self.write_header()?;
        self.file.set_len(self.end)
    }
}

impl Chain {
    /// The room of the array that the next message needs, if the last one is full.
    fn new_room(&self) -> Option<u64> {
        if self.last != 0 && self.used < self.room {
            return None;
        }
        let room = if self.count > self.room {
            self.count.saturating_add(1).saturating_mul(2)
        } else {
            self.room.saturating_mul(2)
        };
        Some(room.max(4))
    }
}

/// With its header.
fn array_size(room: u64) -> u64 {
    room.saturating_mul(4).saturating_add(format::ARRAY_ITEMS)
}
