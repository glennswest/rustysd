//! One program with six names: `rustysd`, `systemctl`, `rsdctl`, which is the same,
//! `journalctl`, `systemd-tmpfiles` and `systemd-analyze`. `rustysd systemctl ...` does
//! the same as the link `systemctl`.

use std::process::ExitCode;

const COMMANDS: [&str; 5] = [
    "systemctl",
    "rsdctl",
    "journalctl",
    "systemd-tmpfiles",
    "systemd-analyze",
];

fn main() -> ExitCode {
    let mut args: Vec<String> = std::env::args_os()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    if args.is_empty() {
        args.push("rustysd".to_string());
    }
    let program = args.remove(0);
    let mut name = program.rsplit('/').next().unwrap_or("").to_string();
    let is_command = |name: &str| COMMANDS.contains(&name);
    if !is_command(&name) && args.first().is_some_and(|first| is_command(first)) {
        name = args.remove(0);
    }
    let code = match name.as_str() {
        "systemctl" | "rsdctl" => rustysd::systemctl::main(&args),
        "journalctl" => rustysd::journalctl::main(&args),
        "systemd-tmpfiles" => rustysd::tmpfiles::main(&args),
        "systemd-analyze" => rustysd::analyze::main(&args),
        _ => rustysd::server::main(&args),
    };
    ExitCode::from(code)
}
