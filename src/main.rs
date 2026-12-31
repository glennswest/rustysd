//! One program with four names: `rustysd`, `systemctl`, `journalctl` and
//! `systemd-tmpfiles`. `rustysd systemctl ...` does the same as the link `systemctl`.

use std::process::ExitCode;

const COMMANDS: [&str; 3] = ["systemctl", "journalctl", "systemd-tmpfiles"];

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
        "systemctl" => rustysd::systemctl::main(&args),
        "journalctl" => rustysd::journalctl::main(&args),
        "systemd-tmpfiles" => rustysd::tmpfiles::main(&args),
        _ => rustysd::server::main(&args),
    };
    ExitCode::from(code)
}
