//! PID 1 of the boot test (run.sh), as docs/pid1.md describes one: it mounts,
//! loads the drivers, starts rustysd and starts it again if it ends, reaps, and
//! ends the machine when it is told to.

use std::ffi::{c_char, c_long, c_ulong, c_void, CString};
use std::fs;
use std::os::fd::AsRawFd;
use std::process::Command;
use std::time::Duration;

extern "C" {
    fn mount(
        source: *const c_char,
        target: *const c_char,
        fstype: *const c_char,
        flags: c_ulong,
        data: *const c_void,
    ) -> i32;
    fn syscall(number: c_long, ...) -> c_long;
    fn waitpid(pid: i32, status: *mut i32, options: i32) -> i32;
    fn kill(pid: i32, signal: i32) -> i32;
    fn reboot(command: i32) -> i32;
    fn sync();
}

const RT_SIGPROCMASK: c_long = 14;
const RT_SIGTIMEDWAIT: c_long = 128;
const FINIT_MODULE: c_long = 313;
const SIGTERM: i32 = 15;
const SIGCHLD: i32 = 17;
/// SIGRTMIN+3, +4 and +5: what `systemctl halt`, `poweroff` and `reboot` send.
const ENDS: [(i32, &str, i32); 3] = [
    (37, "halt", 0xcdef_0123_u32 as i32),
    (38, "poweroff", 0x4321_fedc),
    (39, "reboot", 0x0123_4567),
];

fn mount_fs(fstype: &str, target: &str) {
    let _ = fs::create_dir_all(target);
    let (f, t) = (CString::new(fstype).unwrap(), CString::new(target).unwrap());
    if unsafe { mount(f.as_ptr(), t.as_ptr(), f.as_ptr(), 0, std::ptr::null()) } != 0 {
        println!("init: mount {target}: {}", std::io::Error::last_os_error());
    }
}

fn load_modules() {
    let mut files: Vec<_> = fs::read_dir("/modules").unwrap().flatten().map(|e| e.path()).collect();
    files.sort();
    for path in files {
        let file = fs::File::open(&path).unwrap();
        if unsafe { syscall(FINIT_MODULE, file.as_raw_fd(), c"".as_ptr(), 0) } != 0 {
            println!("init: {}: {}", path.display(), std::io::Error::last_os_error());
        }
    }
}

fn wait_for(what: &str, test: impl Fn() -> bool) {
    for _ in 0..200 {
        if test() {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    println!("init: no {what}");
}

fn start() -> i32 {
    let child = Command::new("/usr/bin/rustysd").env_clear().spawn().unwrap();
    println!("init: rustysd is process {}", child.id());
    child.id() as i32
}

fn main() {
    for (fstype, target) in [
        ("proc", "/proc"),
        ("sysfs", "/sys"),
        ("devtmpfs", "/dev"),
        ("devpts", "/dev/pts"),
        ("tmpfs", "/dev/shm"),
        ("tmpfs", "/run"),
        ("tmpfs", "/tmp"),
        ("cgroup2", "/sys/fs/cgroup"),
    ] {
        mount_fs(fstype, target);
    }
    // This is what the init says on a real system, and rustysd carries on.
    let hardware = "{\"stage\":\"Hardware\",\"state\":\"done\",\"reason\":\"\",\"time\":1}\n";
    fs::write("/run/boot-status", hardware).unwrap();
    load_modules();
    wait_for("seed", || {
        fs::read_to_string("/sys/class/block/sr0/size").is_ok_and(|size| size.trim() != "0")
    });
    wait_for("network card", || {
        fs::read_dir("/sys/class/net").is_ok_and(|cards| {
            cards.flatten().any(|card| {
                let mac = fs::read_to_string(card.path().join("address"));
                mac.is_ok_and(|mac| mac.starts_with("52:54:00"))
            })
        })
    });

    let all = u64::MAX;
    unsafe { syscall(RT_SIGPROCMASK, 0, &all, std::ptr::null::<u64>(), 8usize) };
    let mut manager = start();
    let mut end = None;
    loop {
        let nothing = std::ptr::null::<c_void>();
        let signal = unsafe { syscall(RT_SIGTIMEDWAIT, &all, nothing, nothing, 8usize) } as i32;
        if let Some(asked) = ENDS.iter().find(|(number, ..)| *number == signal) {
            println!("init: {}", asked.1);
            end = Some(asked.2);
            unsafe { kill(manager, SIGTERM) };
        }
        if signal != SIGCHLD {
            continue;
        }
        let mut status = 0;
        loop {
            let pid = unsafe { waitpid(-1, &mut status, 1) };
            if pid <= 0 {
                break;
            }
            if pid != manager {
                continue;
            }
            println!("init: rustysd ended with status {status:#x}");
            if let Some(command) = end {
                std::thread::sleep(Duration::from_millis(500));
                unsafe {
                    sync();
                    reboot(command);
                }
            }
            manager = start();
        }
    }
}
