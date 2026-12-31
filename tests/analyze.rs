//! `systemd-analyze verify` as a program.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

struct Place(PathBuf);

impl Drop for Place {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl Place {
    fn new(files: &[(&str, &str)]) -> Place {
        let place = Place(std::env::temp_dir().join(format!("a{}", rustysd::sys::random_id())));
        fs::create_dir_all(&place.0).unwrap();
        for (name, text) in files {
            fs::write(place.0.join(name), text).unwrap();
        }
        place
    }

    fn verify(&self, args: &[&str]) -> (i32, String) {
        let output = Command::new(env!("CARGO_BIN_EXE_rustysd"))
            .args(["systemd-analyze", "verify"])
            .args(args)
            .env("RUSTYSD_UNIT_PATH", &self.0)
            .output()
            .unwrap();
        let text = String::from_utf8(output.stderr).unwrap();
        (output.status.code().unwrap(), text)
    }
}

/// The answers are those of systemd 258 to the same files.
#[test]
fn what_verify_says() {
    let place = Place::new(&[
        (
            "ok.service",
            "[Service]\nExecStart=/bin/sh\nExecStop=-/no/such\n",
        ),
        (
            "warn.service",
            "[Unit]\nBogus=1\n[Service]\nExecStart=/bin/sh\n",
        ),
        (
            "req.service",
            "[Unit]\nRequires=warn.service\nWants=gone.service\n[Service]\nExecStart=sh\n",
        ),
        (
            "bad.service",
            "[Unit]\nRequires=gone.service\n[Service]\nExecStart=/no/such\n",
        ),
        (
            "two.service",
            "[Service]\nExecStart=/bin/sh\nExecStart=/bin/sh\n",
        ),
        ("t@.service", "[Service]\nExecStart=/bin/sh %i\n"),
        ("lone.socket", "[Socket]\nListenStream=1\n"),
    ]);
    assert_eq!(place.verify(&["ok", "t@.service"]), (0, String::new()));
    let unknown = "warn.service:2: Unknown key 'Bogus' in section [Unit], ignoring.\n";
    for name in ["warn.service", "req.service"] {
        let (code, text) = place.verify(&[name]);
        assert!(
            code == 0 && text.ends_with(unknown),
            "{name}: {code} {text}"
        );
        assert_eq!(
            place.verify(&["--recursive-errors=yes", name]).0,
            1,
            "{name}"
        );
    }
    assert_eq!(place.verify(&["--recursive-errors=one", "warn"]).0, 1);
    assert_eq!(place.verify(&["--recursive-errors=one", "req"]).0, 0);
    let file = place.0.join("bad.service");
    let wanted = "bad.service: Failed to create bad.service/start: Unit gone.service not found.\n\
                  bad.service: Command /no/such is not executable: No such file or directory\n";
    assert_eq!(
        place.verify(&[file.to_str().unwrap()]),
        (1, wanted.to_string())
    );
    let (code, text) = place.verify(&["two"]);
    assert!(
        code == 1 && text.ends_with("Unit two.service has a bad unit file setting.\n"),
        "{text}"
    );
    let wanted = "lone.socket: service lone.service not loaded, socket cannot be started.\n";
    assert_eq!(place.verify(&["lone.socket"]), (1, wanted.to_string()));
    assert_eq!(
        place.verify(&["none"]),
        (1, "Unit none.service not found.\n".to_string())
    );
}
