//! Broken input must never end the program. The input comes from good text that
//! is damaged at random, always in the same way, so a failure can be repeated.
//! `RUSTYSD_FUZZ_ROUNDS` sets how long to try.

use rustysd::calendar::Calendar;
use rustysd::config::UnitConfig;
use rustysd::control::{Reply, Request};
use rustysd::journal::{native, Config, Entry};
use rustysd::{
    ini, install, journalctl, kmsg, names, specifiers, syslog, timespan, unitfile, words,
};
use std::path::Path;

struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, limit: usize) -> usize {
        (self.next() % limit.max(1) as u64) as usize
    }
}

/// Pieces that have a meaning somewhere.
const PIECES: &[&str] = &[
    "=",
    "\n",
    "\\\n",
    "[",
    "]",
    "[Service]",
    "[Unit]",
    "%",
    "%i",
    "%Z",
    "$",
    "${",
    "}",
    "$$",
    "\"",
    "'",
    "\\x",
    "\\u12",
    "\\777",
    ";",
    " ; ",
    "#",
    "@",
    "@.",
    ".service",
    "-",
    "--",
    "~",
    "..",
    "/",
    "//",
    "*",
    ",",
    ":",
    "0",
    "-1",
    "99999999999999999999",
    "18446744073709551615",
    "infinity",
    "é",
    "\u{0}",
    "\u{10ffff}",
    "\t",
    "<6>",
    "<",
    "{",
    "}",
    "null",
    "Exec",
    "Condition",
    "=|!",
    "\r\n",
    " ",
];

fn damage(random: &mut Random, text: &str) -> String {
    let mut bytes = text.as_bytes().to_vec();
    for _ in 0..=random.below(6) {
        let at = random.below(bytes.len() + 1);
        match random.below(6) {
            0 if at < bytes.len() => bytes[at] = random.next() as u8,
            1 if at < bytes.len() => {
                bytes.remove(at);
            }
            2 => {
                let end = (at + random.below(20)).min(bytes.len());
                bytes.drain(at..end);
            }
            3 => {
                let end = (at + random.below(30)).min(bytes.len());
                let copy = bytes[at..end].to_vec();
                let to = random.below(bytes.len() + 1);
                bytes.splice(to..to, copy);
            }
            4 => bytes.truncate(at),
            _ => {
                let piece = PIECES[random.below(PIECES.len())].bytes();
                bytes.splice(at..at, piece);
            }
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

fn rounds(usual: usize) -> usize {
    std::env::var("RUSTYSD_FUZZ_ROUNDS")
        .ok()
        .and_then(|text| text.parse().ok())
        .unwrap_or(usual)
}

fn fuzz(usual: usize, seeds: &[&str], mut test: impl FnMut(&str)) {
    let mut random = Random(0x9e37_79b9_7f4a_7c15);
    for round in 0..rounds(usual) {
        let text = damage(&mut random, seeds[round % seeds.len()]);
        test(&text);
    }
}

const UNITS: &[&str] = &[
    "[Unit]\nDescription=OpenSSH per-connection server daemon\nWants=sshd-keygen.target\nAfter=sshd-keygen.target\n\n[Service]\nEnvironment=OPTIONS=\nEnvironmentFile=-/etc/sysconfig/sshd\nExecStart=-/usr/sbin/sshd -i $OPTIONS -o \"AuthorizedKeysFile ${CREDENTIALS_DIRECTORY}/keys .ssh/authorized_keys\"\nStandardInput=socket\n",
    "[Unit]\nDescription=Serial Getty on %I\nBindsTo=dev-%i.device\nAfter=dev-%i.device\nConditionPathExists=|!/x\n[Service]\nExecStart=-/sbin/agetty --keep-baud 115200,57600 - ${TERM}\nType=idle\nRestart=always\nStandardInput=tty\nTTYPath=/dev/%I\nTTYReset=yes\nLimitNOFILE=1024:4096\nLimitSTACK=8M\nCPUQuota=20%\nMemoryMax=50%\nCapabilityBoundingSet=~CAP_CHOWN\n[Install]\nWantedBy=getty.target\n",
    "[Socket]\nListenStream=22\nListenStream=[::1]:80\nListenDatagram=/run/x\nAccept=yes\nMaxConnections=5\nTriggerLimitIntervalSec=2s\n",
    "[Timer]\nOnCalendar=Mon..Fri *-*-* 10:00\nOnCalendar=*-02~03\nOnBootSec=15min\nOnUnitActiveSec=1d\nRandomizedDelaySec=1h\nPersistent=true\n",
];

#[test]
fn unit_files() {
    let unit_names = [
        "a.service",
        "a@b\\x2dc.service",
        "a.socket",
        "a.timer",
        "a.target",
        "a.path",
        "@",
        "",
    ];
    let mut number = 0;
    fuzz(60_000, UNITS, |text| {
        number += 1;
        let name = unit_names[number % unit_names.len()];
        let (config, _) = UnitConfig::parse(name, &[("x", text)], Path::new("/nonexistent"));
        let _ = config.trigger();
        for calendar in &config.timer.calendars {
            let _ = calendar.next(1_798_069_161);
        }
        for problem in &config.problems {
            assert!(problem.starts_with("x:"), "{problem}");
        }
    });
}

/// A file can have any bytes, and then it is read from the disk as text.
#[test]
fn files_on_the_disk() {
    let base = std::env::temp_dir().join(format!("rsd-{}", rustysd::sys::random_id()));
    std::fs::create_dir_all(&base).unwrap();
    let paths = unitfile::Paths {
        directories: vec![base.clone()],
    };
    let mut random = Random(7);
    for _ in 0..rounds(2_000) {
        let bytes: Vec<u8> = (0..random.below(400))
            .map(|_| random.next() as u8)
            .collect();
        std::fs::write(base.join("a.service"), bytes).unwrap();
        let _ = UnitConfig::load(&paths, "a.service", &base);
        let _ = paths.state("a.service");
        let mut installer = install::Installer {
            paths: &paths,
            target: base.join("etc"),
            force: false,
            messages: Vec::new(),
        };
        let _ = installer.enable("a.service");
    }
    std::fs::remove_dir_all(base).unwrap();
}

#[test]
fn times() {
    let seeds = [
        "Mon..Fri *-*-* 10:00",
        "*:0/15",
        "*-02~03",
        "Sat *-*~7/1",
        "2027-12-25 1:2:3 UTC",
        "weekly",
        "*-*-1..7,9/2 18:00:00",
        "5min 20s",
        "1.5h",
        "2w 3d",
    ];
    fuzz(20_000, &seeds, |text| {
        let _ = timespan::parse(text);
        if let Some(calendar) = Calendar::parse(text) {
            let _ = calendar.next(1_798_069_161);
            // What is printed is the same event.
            let shown = calendar.to_string();
            assert_eq!(Calendar::parse(&shown), Some(calendar), "{text}: {shown}");
        }
    });
}

#[test]
fn messages() {
    let seeds = [
        "<38>Dec 23 17:39:21 sshd[812]: Accepted publickey",
        "4,1234,5678901,-;eth0: link \\x41\n S=1\n",
        "<13>me: text",
        "MESSAGE=x\nPRIORITY=6\nSYSLOG_IDENTIFIER=a\n_SOURCE_REALTIME_TIMESTAMP=17\nA=\n\nB=1\n",
        "MESSAGE\n\u{5}\0\0\0\0\0\0\0a\nb=c\n_PID=7\nPRIORITY=99\n",
        "{\"verb\":\"start\",\"units\":[\"a\"],\"no_block\":true,\"signal\":15}",
    ];
    fuzz(60_000, &seeds, |text| {
        let _ = syslog::parse(text);
        let _ = kmsg::parse(text);
        let _ = serde_json::from_str::<Request>(text);
        let _ = serde_json::from_str::<Reply>(text);
        let mut messages = native::parse(text.as_bytes());
        // Files may have what no program may say.
        messages.push(text.lines().map(|line| line.as_bytes().to_vec()).collect());
        for fields in messages {
            let entry = Entry {
                fields: fields.into_iter().map(std::rc::Rc::new).collect(),
                ..Entry::default()
            };
            let _ = entry.concerns(&|unit| unit == "a");
            for name in [
                "short",
                "short-iso",
                "short-full",
                "json",
                "verbose",
                "export",
            ] {
                let format = journalctl::Format {
                    name,
                    utc: true,
                    hostname: "h",
                    colors: true,
                };
                let _ = journalctl::format(&entry, &format);
            }
        }
    });
}

#[test]
fn words_and_names() {
    let seeds = [
        "/bin/a \"b c\" 'd' \\x41 $A ${B} $$C ; /bin/b \\;",
        "A=1\nexport B='x y'\nC=\"d\\\ne\"\n",
        "a-b@dev-disk\\x2dby.service",
        "/dev/disk/by-id/x y",
        "s[a-z]*d?.serv[!x]ce",
    ];
    let environment = [("A".to_string(), "x 'y".to_string())].into();
    fuzz(60_000, &seeds, |text| {
        let _ = ini::parse(text);
        if let Some(commands) = words::commands(text) {
            for command in commands {
                let _ = words::expand(&command, &environment);
            }
        }
        let _ = words::environment_file(text);
        let _ = names::unescape(text);
        // Escaping loses only what a path does not need.
        assert_eq!(names::unescape(&names::escape(text)), text.to_string());
        let _ = names::glob(text, "sshd.service");
        let _ = names::glob("s*d*", text);
        let complete = names::complete(text);
        let _ = (
            names::is_valid(&complete),
            names::template(&complete),
            names::path_of(&complete),
        );
        let names = specifiers::Names {
            unit: text,
            path: text,
            runtime: Path::new("/nonexistent"),
        };
        for specifier in ["%n%N%p%P%i%I%j%J%f%y%Y", "%"] {
            assert!(specifiers::expand(specifier, &names).is_some());
        }
        let _ = specifiers::expand(text, &names);
    });
}

#[test]
fn settings_of_the_log() {
    let root = std::env::temp_dir().join(format!("rsd-{}", rustysd::sys::random_id()));
    let path = root.join("etc/systemd/journald.conf");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let seeds = [
        "[Journal]\nStorage=persistent\nCompress=1K\nSystemMaxUse=1.5G\nMaxFileSec=1month\n",
        "[Journal]\nLineMax=48K\nTTYPath=/dev/console\nMaxLevelStore=debug\nRateLimitBurst=9\n",
    ];
    fuzz(3_000, &seeds, |text| {
        std::fs::write(&path, text).unwrap();
        let _ = Config::load(&root, text);
    });
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn lines_of_tmpfiles() {
    use rustysd::tmpfiles::line::{Line, Reader};
    let reader = Reader {
        root: Path::new("/"),
        boot: true,
        graceful: false,
    };
    let seeds = [
        "d /run/mysqld 0755 root root -",
        "f+!-~ \"/var/run/a b\" :~0640 :0 - aAm:10d aGVsbG8K",
        "L? /etc/%m/x\\x20 - - - - ../%b/y\\n",
        "c /dev/x 0600 0 0 - 10:200",
    ];
    fuzz(20_000, &seeds, |text| {
        if let Ok(Line::Item(item)) = reader.line(text, "x") {
            assert!(item.path.is_absolute(), "{text}");
            assert!(!item.path.iter().any(|part| part == ".."), "{text}");
        }
    });
}
