//! The kernel's log, `/dev/kmsg`.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;

#[derive(Debug, PartialEq, Eq)]
pub struct Record {
    pub facility: u8,
    pub level: u8,
    pub sequence: u64,
    /// Microseconds since the start of the machine.
    pub time: u64,
    pub text: String,
    /// What the kernel says about the device: `SUBSYSTEM` and `DEVICE`.
    pub device: Vec<(String, String)>,
}

/// `6,1234,5678901,-;text` and then lines with a space that name the device.
pub fn parse(record: &str) -> Option<Record> {
    let (head, body) = record.split_once(';')?;
    let mut fields = head.split(',');
    let number: u32 = fields.next()?.parse().ok()?;
    let sequence = fields.next()?.parse().ok()?;
    let time = fields.next()?.parse().ok()?;
    let mut lines = body.lines();
    let line = lines.next().unwrap_or("");
    let device = lines
        .filter_map(|line| line.strip_prefix(' ')?.split_once('='))
        .map(|(name, value)| (name.to_string(), unescape(value)))
        .collect();
    Some(Record {
        facility: u8::try_from(number >> 3).unwrap_or(1),
        level: (number & 7) as u8,
        sequence,
        time,
        text: unescape(line),
        device,
    })
}

/// The kernel writes bytes that are not printable as `\x1b`.
fn unescape(text: &str) -> String {
    if text.contains("\\x") {
        // The same escapes as in names of units, where `-` means `/`.
        text.split('-')
            .map(crate::names::unescape)
            .collect::<Vec<_>>()
            .join("-")
    } else {
        text.to_string()
    }
}

pub struct Reader {
    file: File,
}

impl Reader {
    pub fn open() -> io::Result<Reader> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open("/dev/kmsg")?;
        Ok(Reader { file })
    }

    pub fn fd(&self) -> i32 {
        self.file.as_raw_fd()
    }

    /// The next record. None: there is no more now.
    pub fn take(&mut self) -> Option<Record> {
        let mut buffer = vec![0u8; 16 * 1024];
        // Records that were overwritten (EPIPE) or are broken are passed over,
        // and the bound keeps a kernel that always errs from holding us here.
        for _ in 0..64 {
            match crate::sys::read(self.file.as_raw_fd(), &mut buffer) {
                Ok(0) => return None,
                Ok(count) => {
                    let bytes = buffer.get(..count).unwrap_or_default();
                    if let Some(record) = parse(&String::from_utf8_lossy(bytes)) {
                        return Some(record);
                    }
                }
                Err(error) if error.raw_os_error() == Some(libc::EPIPE) => {}
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => return None,
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_of_the_kernel() {
        let record = parse("4,1234,5678901,-;eth0: link \\x41-up\n SUBSYSTEM=net\n").unwrap();
        assert_eq!(
            record,
            Record {
                facility: 0,
                level: 4,
                sequence: 1234,
                time: 5_678_901,
                text: "eth0: link A-up".into(),
                device: vec![("SUBSYSTEM".into(), "net".into())],
            }
        );
        assert_eq!(parse("30,1,2,-,caller=T1;x").unwrap().facility, 3);
        assert_eq!(parse("6,1,2;").unwrap().text, "");
        for bad in ["", "x;y", "6;y", "6,1;y", "6,1,2,-"] {
            assert_eq!(parse(bad), None, "{bad}");
        }
    }
}
