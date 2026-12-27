//! systemd's journal file format, as `journal-def.h` and
//! <https://systemd.io/JOURNAL_FILE_FORMAT/> have it: where things are in a file,
//! the hashes, and the compression of long fields.
//!
//! A file is a header and then objects, each at a multiple of eight. A field of a
//! message (`NAME=value`) is a DATA object that is there once, and a message is an
//! ENTRY object with the places of its fields.

use std::io::Read;

pub const SIGNATURE: &[u8; 8] = b"LPKSHHRH";
pub const HEADER_SIZE: u64 = 272;

/// The places in the header.
pub mod header {
    pub const COMPATIBLE: usize = 8;
    pub const INCOMPATIBLE: usize = 12;
    pub const STATE: usize = 16;
    pub const FILE_ID: usize = 24;
    pub const MACHINE_ID: usize = 40;
    pub const TAIL_BOOT_ID: usize = 56;
    pub const SEQNUM_ID: usize = 72;
    pub const HEADER_SIZE: usize = 88;
    pub const ARENA_SIZE: usize = 96;
    pub const DATA_TABLE: usize = 104;
    pub const DATA_TABLE_SIZE: usize = 112;
    pub const FIELD_TABLE: usize = 120;
    pub const FIELD_TABLE_SIZE: usize = 128;
    pub const TAIL_OBJECT: usize = 136;
    pub const OBJECTS: usize = 144;
    pub const ENTRIES: usize = 152;
    pub const TAIL_SEQNUM: usize = 160;
    pub const HEAD_SEQNUM: usize = 168;
    pub const ENTRY_ARRAY: usize = 176;
    pub const HEAD_REALTIME: usize = 184;
    pub const TAIL_REALTIME: usize = 192;
    pub const TAIL_MONOTONIC: usize = 200;
    pub const DATA: usize = 208;
    pub const FIELDS: usize = 216;
    pub const ENTRY_ARRAYS: usize = 232;
    pub const DATA_DEPTH: usize = 240;
    pub const FIELD_DEPTH: usize = 248;
    /// These two have 32 bits.
    pub const TAIL_ARRAY: usize = 256;
    pub const TAIL_ARRAY_USED: usize = 260;
    pub const TAIL_ENTRY: usize = 264;
}

pub const COMPATIBLE_TAIL_BOOT_ID: u32 = 1 << 1;
pub const XZ: u32 = 1 << 0;
pub const LZ4: u32 = 1 << 1;
pub const KEYED_HASH: u32 = 1 << 2;
pub const ZSTD: u32 = 1 << 3;
/// Places in arrays have 32 bits, so a file is smaller than 4 GiB.
pub const COMPACT: u32 = 1 << 4;
pub const KNOWN: u32 = XZ | LZ4 | KEYED_HASH | ZSTD | COMPACT;

pub const OFFLINE: u8 = 0;
pub const ONLINE: u8 = 1;
pub const ARCHIVED: u8 = 2;

pub const DATA: u8 = 1;
pub const FIELD: u8 = 2;
pub const ENTRY: u8 = 3;
pub const DATA_HASH_TABLE: u8 = 4;
pub const FIELD_HASH_TABLE: u8 = 5;
pub const ENTRY_ARRAY: u8 = 6;

/// Every object starts with its kind, its flags and its size.
pub const OBJECT_HEADER: u64 = 16;
/// The places in a DATA object. FIELD has the hash and the next one there too.
pub const DATA_HASH: u64 = 16;
pub const DATA_NEXT: u64 = 24;
pub const DATA_NEXT_FIELD: u64 = 32;
pub const DATA_ENTRY: u64 = 40;
pub const DATA_ARRAY: u64 = 48;
pub const DATA_ENTRIES: u64 = 56;
pub const DATA_TAIL_ARRAY: u64 = 64;
pub const DATA_PAYLOAD: u64 = 64;
pub const DATA_PAYLOAD_COMPACT: u64 = 72;
pub const FIELD_HEAD: u64 = 32;
pub const FIELD_PAYLOAD: u64 = 40;
pub const ENTRY_ITEMS: u64 = 64;
pub const ARRAY_NEXT: u64 = 16;
pub const ARRAY_ITEMS: u64 = 24;
/// A place in a hash table: the first and the last object of a chain.
pub const BUCKET: u64 = 16;

/// The most that a compressed field may become.
const LARGEST: usize = 64 * 1024 * 1024;

pub type Id = [u8; 16];

pub fn hex(id: &Id) -> String {
    id.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// 32 hexadecimal digits.
pub fn unhex(text: &str) -> Option<Id> {
    if text.len() != 32 || !text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    u128::from_str_radix(text, 16).ok().map(u128::to_be_bytes)
}

/// Zero if it is not there, which no place in a file is.
pub fn le32(bytes: &[u8], at: usize) -> u32 {
    let mut number = [0; 4];
    if let Some(part) = bytes.get(at..at.saturating_add(4)) {
        number.copy_from_slice(part);
    }
    u32::from_le_bytes(number)
}

pub fn le64(bytes: &[u8], at: usize) -> u64 {
    let mut number = [0; 8];
    if let Some(part) = bytes.get(at..at.saturating_add(8)) {
        number.copy_from_slice(part);
    }
    u64::from_le_bytes(number)
}

pub fn id(bytes: &[u8], at: usize) -> Id {
    let mut id = [0; 16];
    if let Some(part) = bytes.get(at..at.saturating_add(16)) {
        id.copy_from_slice(part);
    }
    id
}

pub fn put(bytes: &mut [u8], at: usize, value: &[u8]) {
    if let Some(part) = bytes.get_mut(at..at.saturating_add(value.len())) {
        part.copy_from_slice(value);
    }
}

pub fn aligned(size: u64) -> u64 {
    size.saturating_add(7) & !7
}

/// SipHash-2-4, with the ID of the file as its key.
pub fn siphash(data: &[u8], key: &Id) -> u64 {
    let (k0, k1) = (le64(key, 0), le64(key, 8));
    let mut a = k0 ^ 0x736f_6d65_7073_6575;
    let mut b = k1 ^ 0x646f_7261_6e64_6f6d;
    let mut c = k0 ^ 0x6c79_6765_6e65_7261;
    let mut d = k1 ^ 0x7465_6462_7974_6573;
    let mut rounds = |word: u64, count: usize, end: u64| {
        c ^= end;
        d ^= word;
        for _ in 0..count {
            a = a.wrapping_add(b);
            b = b.rotate_left(13) ^ a;
            a = a.rotate_left(32);
            c = c.wrapping_add(d);
            d = d.rotate_left(16) ^ c;
            a = a.wrapping_add(d);
            d = d.rotate_left(21) ^ a;
            c = c.wrapping_add(b);
            b = b.rotate_left(17) ^ c;
            c = c.rotate_left(32);
        }
        a ^= word;
        a ^ b ^ c ^ d
    };
    let mut words = data.chunks_exact(8);
    for word in &mut words {
        rounds(le64(word, 0), 2, 0);
    }
    let mut last = [0; 8];
    put(&mut last, 0, words.remainder());
    let length = (data.len() as u64 & 0xff) << 56;
    rounds(u64::from_le_bytes(last) | length, 2, 0);
    rounds(0, 4, 0xff)
}

/// Bob Jenkins' `hashlittle2`, which files without a key have.
pub fn jenkins(data: &[u8]) -> u64 {
    let start = 0xdead_beef_u32.wrapping_add(data.len() as u32);
    let (mut a, mut b, mut c) = (start, start, start);
    let blocks = data.len().saturating_sub(1) / 12;
    for (index, block) in data.chunks(12).enumerate() {
        let mut full = [0; 12];
        put(&mut full, 0, block);
        a = a.wrapping_add(le32(&full, 0));
        b = b.wrapping_add(le32(&full, 4));
        c = c.wrapping_add(le32(&full, 8));
        if index < blocks {
            a = a.wrapping_sub(c) ^ c.rotate_left(4);
            c = c.wrapping_add(b);
            b = b.wrapping_sub(a) ^ a.rotate_left(6);
            a = a.wrapping_add(c);
            c = c.wrapping_sub(b) ^ b.rotate_left(8);
            b = b.wrapping_add(a);
            a = a.wrapping_sub(c) ^ c.rotate_left(16);
            c = c.wrapping_add(b);
            b = b.wrapping_sub(a) ^ a.rotate_left(19);
            a = a.wrapping_add(c);
            c = c.wrapping_sub(b) ^ b.rotate_left(4);
            b = b.wrapping_add(a);
        } else {
            c = (c ^ b).wrapping_sub(b.rotate_left(14));
            a = (a ^ c).wrapping_sub(c.rotate_left(11));
            b = (b ^ a).wrapping_sub(a.rotate_left(25));
            c = (c ^ b).wrapping_sub(b.rotate_left(16));
            a = (a ^ c).wrapping_sub(c.rotate_left(4));
            b = (b ^ a).wrapping_sub(a.rotate_left(14));
            c = (c ^ b).wrapping_sub(b.rotate_left(24));
        }
    }
    u64::from(c) << 32 | u64::from(b)
}

/// The rest of a length that does not fit in the four bits of the token.
fn put_length(out: &mut Vec<u8>, length: usize) {
    if let Some(mut rest) = length.checked_sub(15) {
        while rest >= 255 {
            out.push(255);
            rest -= 255;
        }
        out.push(rest as u8);
    }
}

/// Bytes as they are, and then a copy of what was `distance` before.
fn put_sequence(out: &mut Vec<u8>, literals: &[u8], copy: Option<(usize, usize)>) {
    let extra = copy.map_or(0, |(_, length)| length - 4);
    out.push((literals.len().min(15) << 4 | extra.min(15)) as u8);
    put_length(out, literals.len());
    out.extend_from_slice(literals);
    if let Some((distance, _)) = copy {
        out.extend((distance as u16).to_le_bytes());
        put_length(out, extra);
    }
}

/// An LZ4 block.
fn lz4(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len() / 2);
    // Where four bytes with this hash were last, counted from one.
    let mut places = vec![0usize; 1 << 12];
    let mut done = 0;
    let mut at = 0;
    // The last five bytes are literals, and no copy starts in the last twelve.
    let last_start = input.len().saturating_sub(12);
    let last_end = input.len().saturating_sub(5);
    while at < last_start {
        let word = le32(input, at);
        let slot = (word.wrapping_mul(2_654_435_761) >> 20) as usize;
        let found = places
            .get_mut(slot)
            .and_then(|place| std::mem::replace(place, at + 1).checked_sub(1))
            .filter(|before| at - before <= 0xffff && le32(input, *before) == word);
        let Some(before) = found else {
            at += 1;
            continue;
        };
        let mut length = 4;
        while at + length < last_end && input.get(before + length) == input.get(at + length) {
            length += 1;
        }
        let literals = input.get(done..at).unwrap_or_default();
        put_sequence(&mut out, literals, Some((at - before, length)));
        at += length;
        done = at;
    }
    put_sequence(&mut out, input.get(done..).unwrap_or_default(), None);
    out
}

/// None if it is damaged or does not have this size.
fn unlz4(input: &[u8], size: usize) -> Option<Vec<u8>> {
    let mut input = input.iter().copied();
    let mut out = Vec::with_capacity(size.min(LARGEST));
    let length = |input: &mut dyn Iterator<Item = u8>, short: u8| -> Option<usize> {
        let mut length = usize::from(short);
        if short == 15 {
            loop {
                let more = input.next()?;
                length = length.checked_add(usize::from(more))?;
                if more != 255 {
                    break;
                }
            }
        }
        (length <= size).then_some(length)
    };
    while let Some(token) = input.next() {
        for _ in 0..length(&mut input, token >> 4)? {
            out.push(input.next()?);
        }
        let Some(low) = input.next() else {
            break;
        };
        let distance = usize::from(u16::from_le_bytes([low, input.next()?]));
        let count = length(&mut input, token & 15)? + 4;
        let start = out.len().checked_sub(distance).filter(|_| distance > 0)?;
        if out.len() + count > size {
            return None;
        }
        for index in start..start + count {
            out.push(*out.get(index)?);
        }
    }
    (out.len() == size).then_some(out)
}

/// A field as LZ4 has it in a journal, or None if that is not shorter.
pub fn compress(payload: &[u8]) -> Option<Vec<u8>> {
    let mut out = (payload.len() as u64).to_le_bytes().to_vec();
    out.extend(lz4(payload));
    (out.len() < payload.len()).then_some(out)
}

/// None if it is damaged, too large, or XZ, which systemd wrote until 2020.
pub fn decompress(flags: u8, bytes: &[u8]) -> Option<Vec<u8>> {
    match u32::from(flags) {
        0 => Some(bytes.to_vec()),
        2 => {
            let size = usize::try_from(le64(bytes, 0)).ok()?;
            if size > LARGEST {
                return None;
            }
            unlz4(bytes.get(8..)?, size)
        }
        4 => {
            let mut out = Vec::new();
            ruzstd::decoding::StreamingDecoder::new(bytes)
                .ok()?
                .take(LARGEST as u64 + 1)
                .read_to_end(&mut out)
                .ok()?;
            (out.len() <= LARGEST).then_some(out)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_of_their_authors() {
        let key: Id = std::array::from_fn(|index| index as u8);
        let data: Vec<u8> = (0..15).collect();
        assert_eq!(siphash(&data, &key), 0xa129_ca61_49be_45e5);
        assert_eq!(siphash(b"", &key), 0x726f_db47_dd0e_0e31);
        assert_eq!(jenkins(b""), 0xdead_beef_dead_beef);
        let text = b"Four score and seven years ago";
        assert_eq!(jenkins(text), 0x1777_0551_ce72_26e6);
    }

    #[test]
    fn ids() {
        let text = "0123456789abcdef0123456789abcdef";
        assert_eq!(hex(&unhex(text).unwrap()), text);
        for bad in ["", "+123456789abcdef0123456789abcdef", "0123"] {
            assert_eq!(unhex(bad), None);
        }
    }

    #[test]
    fn what_is_compressed_comes_back() {
        let words: String = (0..3000).map(|n| format!("word{} ", n % 97)).collect();
        for text in [words.as_str(), &"x".repeat(100_000), &"ab".repeat(300)] {
            let short = compress(text.as_bytes()).unwrap();
            assert!(short.len() < text.len() / 2);
            assert_eq!(decompress(2, &short).unwrap(), text.as_bytes());
        }
        let mut number = 1u64;
        let mut noise = || {
            number = number
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            (number >> 33) as u8
        };
        let bytes: Vec<u8> = (0..5000).map(|_| noise()).collect();
        assert_eq!(compress(&bytes), None);
        for size in 0..40 {
            let bytes = vec![b'a'; size];
            assert_eq!(unlz4(&lz4(&bytes), size).unwrap(), bytes);
        }
    }

    #[test]
    fn damaged_compression_is_refused() {
        let short = compress("damage ".repeat(200).as_bytes()).unwrap();
        for index in 0..short.len() {
            for flip in [1, 0x80, 0xff] {
                let mut bad = short.clone();
                bad[index] ^= flip;
                let _ = decompress(2, &bad);
            }
            assert_eq!(decompress(2, &short[..index]), None);
        }
        assert_eq!(decompress(4, b"nonsense"), None);
        assert_eq!(decompress(1, b"xz"), None);
    }
}
