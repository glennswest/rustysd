use super::*;
use std::fs::OpenOptions;
use std::os::unix::fs::FileExt;
use std::process::Command;

fn directory() -> PathBuf {
    std::env::temp_dir().join(format!("rsd-{}", sys::random_id()))
}

/// A log that is kept in `base`, whether that is there or not.
fn config() -> Config {
    Config {
        storage: conf::Storage::Persistent,
        ..Config::default()
    }
}

fn writer(base: &Path, boot: &str) -> Writer {
    Writer::new(vec![base.to_path_buf()], base, boot, config())
}

fn record(message: &str) -> Record {
    Record {
        level: 6,
        unit: "a.service".into(),
        transport: "stdout",
        message: message.into(),
        ..Record::now()
    }
}

fn reader(base: &Path) -> Reader {
    Reader::new(&all(base), Query::default())
}

fn all(base: &Path) -> Vec<PathBuf> {
    directories(&[base.to_path_buf()], None)
}

fn messages(reader: impl Iterator<Item = Entry>) -> Vec<String> {
    reader.filter_map(|entry| entry.text("MESSAGE")).collect()
}

fn journal_files(base: &Path) -> Vec<PathBuf> {
    all(base).iter().flat_map(|path| files_in(path)).collect()
}

/// What systemd's journalctl of this machine says, if there is one.
fn fedoras(args: &[&str], files: &[PathBuf]) -> Option<String> {
    let mut command = Command::new("/usr/bin/journalctl");
    command.args(args).env("TZ", "UTC");
    for file in files {
        command.arg("--file").arg(file);
    }
    let output = match command.output() {
        Ok(output) => output,
        Err(error) => {
            // The boot test has it in any case, and does the same there.
            eprintln!("no journalctl of systemd here: {error}");
            return None;
        }
    };
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    let error = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(output.status.success(), "{args:?}: {text}{error}");
    // What it verifies stands among the errors.
    Some(if args == ["--verify"] { error } else { text })
}

#[test]
fn what_is_written_is_read_and_followed() {
    let base = directory();
    let boot = sys::random_id();
    let mut first = writer(&base, &boot);
    first.write(record("one\ntwo"));
    let mut follow = reader(&base);
    assert_eq!(messages(&mut follow), ["one\ntwo"]);
    first.write(record("three"));
    assert_eq!(messages(&mut follow), ["three"]);
    assert_eq!(messages(&mut follow), Vec::<String>::new());
    // The file is done, and gets another name.
    first.rotate();
    first.write(record("four"));
    assert_eq!(messages(&mut follow), ["four"]);
    assert_eq!(journal_files(&base).len(), 2);
    first.close();
    // A second boot goes on in the same file.
    let mut second = writer(&base, &sys::random_id());
    second.write(record("five"));
    assert_eq!(messages(&mut follow), ["five"]);
    assert_eq!(journal_files(&base).len(), 2);

    assert_eq!(reader(&base).boots().len(), 2);
    let query = |reverse| Query {
        boot: format::unhex(&boot),
        reverse,
        ..Query::default()
    };
    let of_boot = |reverse| messages(Reader::new(&all(&base), query(reverse)));
    assert_eq!(of_boot(false), ["one\ntwo", "three", "four"]);
    assert_eq!(of_boot(true), ["four", "three", "one\ntwo"]);
    let last = tail(&all(&base), &boot, "a.service", 2);
    assert_eq!(messages(last.into_iter()), ["three", "four"]);
    assert!(tail(&all(&base), &boot, "b.service", 1).is_empty());
    let mut end = reader(&base);
    end.skip_to_end();
    assert_eq!(messages(&mut end), Vec::<String>::new());
    second.write(record("six"));
    assert_eq!(messages(&mut end), ["six"]);
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn a_file_that_was_not_closed_is_set_aside() {
    let base = directory();
    let mut first = writer(&base, &sys::random_id());
    first.write(record("one"));
    drop(first);
    let mut second = writer(&base, &sys::random_id());
    second.write(record("two"));
    let names: Vec<String> = journal_files(&base)
        .iter()
        .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names[0], "system.journal");
    assert!(names[1].starts_with("system@") && names[1].ends_with(".journal~"));
    assert_eq!(messages(reader(&base)), ["one", "two"]);
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn the_log_does_not_grow_without_end() {
    let base = directory();
    let mut limited = config();
    limited.system.max_use = Some(3 << 20);
    limited.system.max_file = Some(512 << 10);
    limited.system.keep_free = Some(1);
    limited.compress = None;
    let boot = sys::random_id();
    let mut writer = Writer::new(vec![base.clone()], &base, &boot, limited.clone());
    let long = "x".repeat(2000);
    for number in 0..4000 {
        writer.write(record(&format!("message {number} {long}")));
    }
    let size: u64 = journal_files(&base)
        .iter()
        .map(|path| fs::metadata(path).unwrap().len())
        .sum();
    assert!(size <= 3 << 20, "{size}");
    let found = messages(reader(&base));
    assert!(found.last().unwrap().starts_with("message 3999 "));
    let first = 4000 - found.len();
    assert!(found.len() > 800, "{}", found.len());
    for (index, text) in found.iter().enumerate() {
        assert!(text.starts_with(&format!("message {} ", first + index)));
    }
    let files = journal_files(&base).len();
    let place = all(&base).remove(0);
    assert_eq!(vacuum(&place, None, Some(files - 1), None).len(), 1);
    assert!(vacuum(&place, None, None, Some(0)).is_empty());
    // The file that is written stays, whatever is asked.
    assert_eq!(vacuum(&place, Some(0), None, None).len(), files - 2);
    assert_eq!(journal_files(&base).len(), 1);
    // A message that is larger than a file is lost, and nothing else.
    writer.write(record(&"y".repeat(1 << 20)));
    writer.write(record("after"));
    assert_eq!(messages(reader(&base)).last().unwrap(), "after");
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn the_early_log_moves_to_the_disk() {
    let base = directory();
    fs::create_dir_all(&base).unwrap();
    // A file where the directory should be: it cannot be written yet.
    fs::write(base.join("var"), "").unwrap();
    let list = vec![base.join("var"), base.join("run")];
    let mut writer = Writer::new(list.clone(), &base, &sys::random_id(), config());
    writer.write(record("early"));
    assert!(writer.is_volatile());
    assert!(writer.flush().is_err());
    writer.write(record("still early"));
    fs::remove_file(base.join("var")).unwrap();
    writer.flush().unwrap();
    assert!(!writer.is_volatile());
    writer.write(record("late"));
    assert!(journal_files(&base.join("run")).is_empty());
    let found = messages(Reader::new(&directories(&list, None), Query::default()));
    assert_eq!(found, ["early", "still early", "late"]);
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn where_the_storage_says() {
    let boot = sys::random_id();
    for (storage, is_there, expected) in [
        (conf::Storage::Auto, false, Some("run")),
        (conf::Storage::Auto, true, Some("var")),
        (conf::Storage::Volatile, true, Some("run")),
        (conf::Storage::Persistent, false, Some("var")),
        (conf::Storage::None, true, None),
    ] {
        let base = directory();
        fs::create_dir_all(&base).unwrap();
        if is_there {
            fs::create_dir(base.join("var")).unwrap();
        }
        let list = vec![base.join("var"), base.join("run")];
        let config = Config {
            storage,
            level_store: 6,
            ..Config::default()
        };
        let mut writer = Writer::new(list, &base, &boot, config);
        writer.write(record("one"));
        writer.write(Record {
            level: 7,
            ..record("not stored")
        });
        for name in ["var", "run"] {
            let found = messages(reader(&base.join(name)));
            let wanted: &[&str] = if expected == Some(name) {
                &["one"]
            } else {
                &[]
            };
            assert_eq!(found, wanted, "{storage:?} {name}");
        }
        fs::remove_dir_all(base).unwrap();
    }
}

#[test]
fn nothing_is_lost_before_any_directory_exists() {
    let base = directory();
    fs::write(&base, "").unwrap();
    let mut writer = writer(&base, &sys::random_id());
    writer.write(record("one"));
    fs::remove_file(&base).unwrap();
    writer.write(record("two"));
    assert_eq!(messages(reader(&base)), ["one", "two"]);
    fs::remove_dir_all(base).unwrap();
}

/// Many messages, with fields that come once, always and sometimes.
fn write_many(base: &Path, boot: &str, count: usize, largest: Option<u64>) {
    let mut config = config();
    config.system.max_file = largest;
    let mut writer = Writer::new(vec![base.to_path_buf()], base, boot, config);
    for number in 0..count {
        let mut one = record(&format!("message {number}"));
        one.level = (number % 8) as u8;
        one.unit = format!("u{}.service", number % 3);
        one.pid = number as i32 + 1;
        one.fields
            .push(field("CODE_LINE", (number % 50).to_string()));
        if number % 100 == 0 {
            one.fields.push(field("LONG", "long text ".repeat(500)));
            one.fields.push(field("BINARY", [0, 1, 0xff, b'\n', b'=']));
            // The same field twice, and one name with two values.
            one.fields.push(field("TWICE", "a"));
            one.fields.push(field("TWICE", "a"));
            one.fields.push(field("TWICE", "b"));
        }
        writer.write(one);
        if number == count / 2 {
            writer.rotate();
        }
    }
    writer.close();
}

#[test]
fn fedoras_journalctl_reads_our_files() {
    let base = directory();
    let boot = sys::random_id();
    write_many(&base, &boot, 3000, None);
    let files = journal_files(&base);
    assert_eq!(files.len(), 2);
    for entry in reader(&base).step_by(100) {
        assert_eq!(entry.text("LONG").unwrap().len(), 5000);
        assert_eq!(
            entry.values("BINARY").next().unwrap(),
            [0, 1, 0xff, b'\n', b'=']
        );
        assert_eq!(entry.values("TWICE").count(), 2);
    }
    let Some(verified) = fedoras(&["--verify"], &files) else {
        fs::remove_dir_all(base).unwrap();
        return;
    };
    assert_eq!(verified.matches("PASS: ").count(), 2, "{verified}");
    let mut wanted: Vec<String> = (0..3000).map(|n| format!("message {n}")).collect();
    let lines = |args: &[&str]| -> Vec<String> {
        let text = fedoras(args, &files).unwrap();
        text.lines().map(String::from).collect()
    };
    assert_eq!(lines(&["-o", "cat"]), wanted);
    // By its tables, forward and back.
    let of_unit = lines(&["-o", "cat", "-r", "-u", "u1", "-b", &boot]);
    let mut number = 0;
    wanted.retain(|_| {
        number += 1;
        number % 3 == 2
    });
    wanted.reverse();
    assert_eq!(of_unit, wanted);
    assert_eq!(lines(&["-F", "_SYSTEMD_UNIT"]).len(), 3);
    // Every field of every message, and the place of each, as we read them.
    let theirs = lines(&["-o", "json"]);
    let ours: Vec<Entry> = reader(&base).collect();
    assert_eq!(theirs.len(), ours.len());
    for (line, entry) in theirs.iter().zip(&ours) {
        let value: serde_json::Value = serde_json::from_str(line).unwrap();
        assert_eq!(value["__CURSOR"], entry.cursor());
        assert_eq!(value["_PID"], entry.text("_PID").unwrap());
        assert_eq!(value["CODE_LINE"], entry.text("CODE_LINE").unwrap());
    }
    fs::remove_dir_all(base).unwrap();
}

/// Written by systemd-journald 258 of Fedora 43, for `logger --journald`, a message of
/// syslog that is so long that it is compressed, and `systemd-cat`.
fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/fedora-258.journal")
}

#[test]
fn a_file_of_fedoras_journald() {
    let entries: Vec<Entry> = Reader::of_files(&[fixture()], Query::default()).collect();
    assert_eq!(entries.len(), 7);
    assert_eq!(
        entries[0].cursor(),
        "s=236d3d343ae545c3b8ff2dd424c0e249;i=1;b=0123456789abcdef0123456789abcdef;\
         m=6df27a06307;t=66394b7cd2a1c;x=beb3d2a4b7cf6b4"
    );
    let native = &entries[2];
    assert_eq!(native.text("MESSAGE").unwrap(), "native from logger");
    assert_eq!(native.text("FOO").unwrap(), "bar");
    assert_eq!(native.level(), Some(4));
    assert_eq!(native.times().0, 1_798_340_251_248_646);
    // This one is compressed with zstd.
    let long: String = (1..=400).map(|n| format!(" word{n}")).collect();
    assert_eq!(entries[3].text("MESSAGE").unwrap(), format!("x{long}"));
    assert_eq!(entries[6].text("MESSAGE").unwrap(), "Journal stopped");

    let of = |query: Query| messages(Reader::of_files(&[fixture()], query));
    let unit = |name: &'static str| Query {
        unit: Some(Box::new(move |unit: &str| unit == name)),
        ..Query::default()
    };
    // The process of `logger` was gone before journald could see its unit.
    assert_eq!(of(unit("stormcentral.service")).len(), 6);
    assert!(of(unit("other.service")).is_empty());
    let other_boot = Query {
        boot: Some([1; 16]),
        ..Query::default()
    };
    assert!(of(other_boot).is_empty());
    let since = Query {
        since: Some(entries[4].realtime),
        reverse: true,
        ..Query::default()
    };
    assert_eq!(of(since), ["Journal stopped", "two", "one"]);
    let values = Reader::of_files(&[fixture()], Query::default()).values("_TRANSPORT");
    assert_eq!(values, [&b"driver"[..], b"journal", b"stdout", b"syslog"]);
}

#[test]
fn a_damaged_file_costs_what_is_damaged() {
    let base = directory();
    write_many(&base, &sys::random_id(), 60, Some(append::SMALLEST));
    // The first half is archived, so that nothing is behind it.
    let good = fs::read(journal_files(&base).pop().unwrap()).unwrap();
    let path = base.join("damaged.journal");
    let mut number = 7u64;
    for round in 0..1500 {
        let mut bad = good.clone();
        for _ in 0..=round % 5 {
            number = number
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            // Most of the file is empty; the header and the objects are of interest.
            let area = if round % 3 == 0 { 272 } else { bad.len() };
            let at = (number >> 20) as usize % area;
            bad[at] = (number >> 50) as u8;
        }
        if round % 7 == 0 {
            bad.truncate((number >> 15) as usize % good.len());
        }
        fs::write(&path, &bad).unwrap();
        for reverse in [false, true] {
            let query = Query {
                reverse,
                unit: (round % 2 == 0).then(|| {
                    let test: Box<dyn Fn(&str) -> bool> = Box::new(|name| name.starts_with('u'));
                    test
                }),
                ..Query::default()
            };
            let count = Reader::of_files(std::slice::from_ref(&path), query).count();
            assert!(count <= good.len() / 8);
        }
        // Writing to it is refused, or goes well, or says what is wrong.
        let shape = append::Shape {
            machine: machine_id(&base),
            seqnum_id: None,
            largest: 1 << 20,
            keep_free: 0,
            compress: None,
        };
        let file = OpenOptions::new().write(true).open(&path).unwrap();
        // Closed, as far as the header says it.
        file.write_all_at(&[format::OFFLINE], format::header::STATE as u64)
            .unwrap();
        if let Ok(mut file) = append::Appender::open(&path, shape) {
            let boot = format::unhex(&sys::random_id()).unwrap();
            let _ = file.append(&record("after the damage").into_message(boot), 1000);
        }
    }
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn what_is_shown_of_the_time() {
    let mut entry = Entry {
        realtime: 1_000_000,
        monotonic: 500_000,
        ..Entry::default()
    };
    assert_eq!(entry.times(), (1_000_000, 500_000));
    let mut add = |name: &str, value: &str| {
        entry.fields.push(std::rc::Rc::new(field(name, value)));
        entry.times()
    };
    // The kernel said it 0.3 s before it was stored.
    assert_eq!(
        add("_SOURCE_MONOTONIC_TIMESTAMP", "200000"),
        (700_000, 200_000)
    );
    assert_eq!(add("_SOURCE_REALTIME_TIMESTAMP", "999"), (999, 200_000));
}

#[test]
fn whose_word_counts() {
    let entry = |fields: &[(&str, &str)]| Entry {
        fields: fields
            .iter()
            .map(|(name, value)| std::rc::Rc::new(field(name, value)))
            .collect(),
        ..Entry::default()
    };
    let about = |fields: &[(&str, &str)]| entry(fields).concerns(&|unit| unit == "a.service");
    assert!(about(&[("_SYSTEMD_UNIT", "a.service")]));
    assert!(about(&[("UNIT", "a.service"), ("_TRANSPORT", "driver")]));
    assert!(about(&[
        ("OBJECT_SYSTEMD_UNIT", "a.service"),
        ("_UID", "0")
    ]));
    assert!(!about(&[
        ("OBJECT_SYSTEMD_UNIT", "a.service"),
        ("_UID", "7")
    ]));
    assert!(!about(&[("UNIT", "a.service"), ("_TRANSPORT", "journal")]));
}
