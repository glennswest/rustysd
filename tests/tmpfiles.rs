//! `systemd-tmpfiles` as a program, on roots of its own. What only root can do, and the
//! same work done by Fedora's, is in test/boot.

use std::fs::{self, File, FileTimes, Permissions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{symlink, FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

struct Root(PathBuf);

impl Drop for Root {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl Root {
    fn new(lines: &str) -> Root {
        let root = Root(std::env::temp_dir().join(format!("t{}", rustysd::sys::random_id())));
        fs::create_dir_all(root.at("run")).unwrap();
        fs::set_permissions(root.at("run"), Permissions::from_mode(0o755)).unwrap();
        root.write("usr/lib/tmpfiles.d/m.conf", lines);
        root
    }

    fn at(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }

    fn write(&self, name: &str, text: &str) {
        fs::create_dir_all(self.at(name).parent().unwrap()).unwrap();
        fs::write(self.at(name), text).unwrap();
    }

    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.at(name)).unwrap()
    }

    fn mode(&self, name: &str) -> u32 {
        fs::symlink_metadata(self.at(name)).unwrap().mode() & 0o7777
    }

    /// Exit status and messages, with the standard input.
    fn run(&self, args: &[&str], input: &str) -> (i32, String) {
        let mut command = Command::new(env!("CARGO_BIN_EXE_rustysd"));
        command
            .arg("systemd-tmpfiles")
            .arg(format!("--root={}", self.0.display()))
            .args(args)
            .stdin(Stdio::piped())
            .stderr(Stdio::piped());
        // As a service may be started; it must not show in the modes.
        unsafe {
            command.pre_exec(|| {
                libc::umask(0o077);
                Ok(())
            });
        }
        let mut child = command.spawn().unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        let text = String::from_utf8(output.stderr).unwrap();
        (output.status.code().unwrap(), text)
    }

    fn create(&self) {
        assert_eq!(self.run(&["--create"], ""), (0, String::new()));
    }
}

fn lock(file: &File) -> i32 {
    unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH) }
}

#[test]
fn directories_files_and_links() {
    let root = Root::new(
        "# a comment\n\nf /run/web/log 0640 - - - first\nd /run/web 0710\nd /run/a/b/c 0700\n\
         L /run/link - - - - web/log\np /run/pipe 0600\nf+ /run/new - - - - fresh\n",
    );
    root.write("run/new", "an older and longer text");
    root.create();
    // The line of a directory comes before those in it, wherever it stands.
    assert_eq!(
        (root.mode("run/web"), root.mode("run/web/log")),
        (0o710, 0o640)
    );
    assert_eq!((root.mode("run/a"), root.mode("run/a/b")), (0o755, 0o755));
    assert_eq!(root.mode("run/a/b/c"), 0o700);
    assert_eq!(root.read("run/link"), "first");
    assert_eq!(root.read("run/new"), "fresh");
    let pipe = fs::metadata(root.at("run/pipe")).unwrap();
    assert!(pipe.file_type().is_fifo());
    assert_eq!(root.mode("run/pipe"), 0o600);

    // Again: content stays, and modes come back.
    root.write("run/web/log", "more");
    fs::set_permissions(root.at("run/web/log"), Permissions::from_mode(0o600)).unwrap();
    fs::set_permissions(root.at("run/web"), Permissions::from_mode(0o700)).unwrap();
    root.create();
    assert_eq!(root.read("run/web/log"), "more");
    assert_eq!(
        (root.mode("run/web"), root.mode("run/web/log")),
        (0o710, 0o640)
    );
}

#[test]
fn files_of_the_same_name_and_lines_for_the_same_path() {
    let root = Root::new("d /run/m 0701\n");
    root.write("usr/lib/tmpfiles.d/a.conf", "d /run/masked\n");
    root.write("usr/lib/tmpfiles.d/b.conf", "d /run/replaced\n");
    root.write("etc/tmpfiles.d/b.conf", "d /run/instead\n");
    root.write("usr/lib/tmpfiles.d/readme", "d /run/readme\n");
    symlink("/dev/null", root.at("etc/tmpfiles.d/a.conf")).unwrap();
    root.create();
    assert!(root.at("run/instead").is_dir());
    for name in ["run/masked", "run/replaced", "run/readme"] {
        assert!(!root.at(name).exists(), "{name}");
    }
    // The first line for a path counts.
    root.write("usr/lib/tmpfiles.d/z.conf", "d /run/m 0777\n");
    let (code, text) = root.run(&["--create"], "");
    assert_eq!((code, root.mode("run/m")), (0, 0o701));
    assert!(
        text.contains("z.conf:1: Duplicate line for path \"/run/m\""),
        "{text}"
    );
}

#[test]
fn a_bad_line_costs_only_itself() {
    let root = Root::new("d /run/one\nnonsense\nd /run/two - nobody-here\nd /run/three\n");
    let (code, text) = root.run(&["--create"], "");
    assert_eq!(code, 65, "{text}");
    assert!(
        text.contains("/usr/lib/tmpfiles.d/m.conf:2: Syntax error."),
        "{text}"
    );
    assert!(
        text.contains(":3: Failed to resolve user 'nobody-here'."),
        "{text}"
    );
    assert!(root.at("run/one").is_dir() && root.at("run/three").is_dir());
    assert!(!root.at("run/two").exists());
    root.write("usr/lib/tmpfiles.d/m.conf", "d /run/two - nobody-here\n");
    assert_eq!(root.run(&["--create", "--graceful"], "").0, 0);

    // One that cannot be done has another status, and with a minus none.
    root.write("run/file", "");
    root.write("usr/lib/tmpfiles.d/m.conf", "d /run/file\nd /run/four\n");
    let (code, text) = root.run(&["--create"], "");
    assert_eq!(code, 73, "{text}");
    assert!(
        text.contains("/run/file: exists and is not a directory"),
        "{text}"
    );
    assert!(root.at("run/four").is_dir());
    root.write("usr/lib/tmpfiles.d/m.conf", "d- /run/file\n");
    assert_eq!(root.run(&["--create"], "").0, 0);
}

#[test]
fn removing_and_what_is_only_for_the_boot() {
    let lines = "D! /run/x 0755\nR /run/tree\nr /run/lock-*\nd /run/keep\n";
    let root = Root::new(lines);
    root.write("run/x/old/file", "");
    root.write("run/tree/a/b", "");
    root.write("run/lock-1", "");
    root.write("run/keep/file", "");
    symlink("../keep", root.at("run/tree/link")).unwrap();
    root.create();
    assert!(root.at("run/x/old/file").exists() && root.at("run/tree").exists());
    assert_eq!(root.run(&["--remove"], "").0, 0);
    assert!(root.at("run/x/old/file").exists());
    assert!(!root.at("run/tree").exists() && !root.at("run/lock-1").exists());
    assert_eq!(root.run(&["--create", "--remove", "--boot"], "").0, 0);
    assert_eq!(fs::read_dir(root.at("run/x")).unwrap().count(), 0);
    // A link in a tree is removed, and not what it leads to.
    assert!(root.at("run/keep/file").exists());
    // As in systemd, what is locked, marked with the sticky bit or has a line stays.
    root.write("usr/lib/tmpfiles.d/m.conf", "R /run/x\nd /run/x/line\n");
    for name in ["line/f", "sub/f", "sub/locked", "sticky"] {
        root.write(&format!("run/x/{name}"), "");
    }
    fs::set_permissions(root.at("run/x/sticky"), Permissions::from_mode(0o1644)).unwrap();
    let locked = File::open(root.at("run/x/sub/locked")).unwrap();
    assert_eq!(lock(&locked), 0);
    assert_eq!(root.run(&["--remove"], ""), (0, String::new()));
    let there = |name: &str| root.at(&format!("run/x/{name}")).exists();
    assert!(there("line/f") && there("sticky") && there("sub/locked"));
    assert!(!there("sub/f"));
    // Never everything.
    root.write("usr/lib/tmpfiles.d/m.conf", "R /\nr /\n");
    assert_eq!(root.run(&["--remove"], "").0, 73);
    assert!(root.at("run/keep/file").exists());
}

#[test]
fn a_link_does_not_lead_out_of_the_root() {
    let root = Root::new("d /run/a/new\nd /run/up/new\nf /run/secret 0666\n");
    for name in ["target", "secret"] {
        root.write(&format!("{name}/file"), "");
    }
    symlink("/target", root.at("run/a")).unwrap();
    symlink("../../../../../../target/up", root.at("run/up")).unwrap();
    symlink("../secret/file", root.at("run/secret")).unwrap();
    fs::set_permissions(root.at("secret/file"), Permissions::from_mode(0o600)).unwrap();
    let (code, text) = root.run(&["--create"], "");
    assert!(
        root.at("target/new").is_dir() && root.at("target/up/new").is_dir(),
        "{text}"
    );
    // The last part is never followed.
    assert_eq!((code, root.mode("secret/file")), (73, 0o600), "{text}");
    symlink("loop", root.at("run/loop")).unwrap();
    root.write("usr/lib/tmpfiles.d/m.conf", "d /run/loop/x\n");
    assert_eq!(root.run(&["--create"], "").0, 73);
}

#[test]
fn which_files_and_which_paths() {
    let root = Root::new("d /run/m\nd /run/n/x\nd /srv/m\n");
    root.write("usr/lib/tmpfiles.d/k.conf", "d /run/k\n");
    let there = |list: &str| {
        for name in ["run/m", "run/n", "run/k", "srv/m", "run/in"] {
            assert_eq!(root.at(name).exists(), list.contains(name), "{name}");
        }
    };
    assert_eq!(root.run(&["--create", "k.conf"], "").0, 0);
    there("run/k");
    assert_eq!(root.run(&["--create", "-"], "d /run/in\n").0, 0);
    there("run/k run/in");
    let args = ["--create", "--prefix=/run", "--exclude-prefix", "/run/n"];
    assert_eq!(root.run(&args, "").0, 0);
    there("run/k run/in run/m");
    assert_eq!(root.run(&["--create", "-E"], "").0, 0);
    there("run/k run/in run/m srv/m");
    // As the scripts of packages do it: the file is not there yet.
    let args = ["--create", "--replace=/usr/lib/tmpfiles.d/m.conf", "-"];
    fs::remove_dir(root.at("run/k")).unwrap();
    fs::remove_dir(root.at("run/m")).unwrap();
    assert_eq!(root.run(&args, "d /run/n\n").0, 0);
    there("run/k run/in run/n srv/m");
    assert_eq!(root.run(&["--create", "none.conf"], "").0, 1);
    for args in [
        &[][..],
        &["--purge"],
        &["--create", "--prefix=run"],
        &["--create", "--no"],
    ] {
        let (code, text) = root.run(args, "");
        assert!(code == 1 && !text.is_empty(), "{args:?}: {text}");
    }
}

#[test]
fn copies_and_changes_of_what_is_there() {
    let root = Root::new(
        "C /etc/tree - - - - /usr/share/tree\nC /etc/none\nw /run/there - - - - 42\nw /run/absent - - - - 42\n\
         z /run/z* 0604\nZ /run/deep ~0750\ne /run/e 0701\n",
    );
    root.write("usr/share/tree/a/file", "text");
    fs::set_permissions(
        root.at("usr/share/tree/a/file"),
        Permissions::from_mode(0o640),
    )
    .unwrap();
    symlink("a", root.at("usr/share/tree/link")).unwrap();
    for name in [
        "run/there",
        "run/z1",
        "run/.z2",
        "run/deep/a/plain",
        "run/e/file",
    ] {
        root.write(name, "x");
        fs::set_permissions(root.at(name), Permissions::from_mode(0o600)).unwrap();
    }
    fs::set_permissions(root.at("run/deep/a"), Permissions::from_mode(0o755)).unwrap();
    root.create();
    assert_eq!(root.read("etc/tree/link/file"), "text");
    assert_eq!(root.mode("etc/tree/a/file"), 0o640);
    assert!(!root.at("etc/none").exists() && !root.at("run/absent").exists());
    assert_eq!(root.read("run/there"), "42");
    assert_eq!((root.mode("run/z1"), root.mode("run/.z2")), (0o604, 0o600));
    // The tilde: a file that nobody may start gets no such bit.
    assert_eq!(
        (root.mode("run/deep/a"), root.mode("run/deep/a/plain")),
        (0o750, 0o640)
    );
    assert_eq!(root.mode("run/e"), 0o701);
    // A copy is not made again over what is there.
    root.write("etc/tree/a/file", "mine");
    root.create();
    assert_eq!(root.read("etc/tree/a/file"), "mine");
}

#[test]
fn cleaning_by_age() {
    let root = Root::new(
        "d /run/a - - - mM:1d\nx /run/a/kept*\nX /run/a/only\nd /run/a/line\nd /run/first - - - ~mM:1d\n\
         d /run/young - - - 1d\nd /run/all - - - 0\nd /run/never\nd! /run/boot - - - 0\n",
    );
    let old = SystemTime::now() - Duration::from_secs(3 * 86400);
    let age = |name: &str| {
        let times = FileTimes::new().set_accessed(old).set_modified(old);
        File::open(root.at(name)).unwrap().set_times(times).unwrap();
    };
    for place in ["a", "first", "young", "all", "never", "boot"] {
        for name in [
            "f", "old/f", "new/f", "kept/f", "only/f", "line/f", "locked",
        ] {
            root.write(&format!("run/{place}/{name}"), "");
            age(&format!("run/{place}/{name}"));
        }
        root.write(&format!("run/{place}/new/young"), "");
        for name in ["old", "new", "kept", "only", "line"] {
            age(&format!("run/{place}/{name}"));
        }
        age(&format!("run/{place}"));
    }
    root.write("outside", "");
    symlink("../../outside", root.at("run/all/link")).unwrap();
    let locked = File::open(root.at("run/all/locked")).unwrap();
    assert_eq!(lock(&locked), 0);

    assert_eq!(root.run(&["--clean"], ""), (0, String::new()));
    let there = |place: &str| {
        let mut names = Vec::new();
        for name in [
            "f",
            "old",
            "new/f",
            "new/young",
            "kept/f",
            "only",
            "only/f",
            "line/f",
            "locked",
        ] {
            if root.at(&format!("run/{place}/{name}")).exists() {
                names.push(name);
            }
        }
        names.join(" ")
    };
    // `x` keeps all, `X` only the directory itself, and a line of its own keeps its path.
    assert_eq!(there("a"), "new/young kept/f only line/f");
    assert_eq!(there("first"), "f old new/young only locked");
    // They were changed just now, whatever their other times say.
    let all = "f old new/f new/young kept/f only only/f line/f locked";
    assert_eq!(there("young"), all);
    assert_eq!(there("all"), "locked");
    assert!(root.at("outside").exists() && root.at("run/all").is_dir());
    assert_eq!(
        (there("never"), there("boot")),
        (all.to_string(), all.to_string())
    );
    // Cleaning is no use of a directory.
    let modified = fs::metadata(root.at("run/a")).unwrap().modified().unwrap();
    assert!(modified < SystemTime::now() - Duration::from_secs(86400));
}
