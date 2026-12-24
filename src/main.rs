//! One program with three names: `rustysd`, `systemctl` and `journalctl`.
//! `rustysd systemctl ...` does the same as the link `systemctl`.

use std::process::ExitCode;

fn main() -> ExitCode {
    let mut args: Vec<String> = std::env::args_os()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    if args.is_empty() {
        args.push("rustysd".to_string());
    }
    let program = args.remove(0);
    let mut name = program.rsplit('/').next().unwrap_or("").to_string();
    if matches!(
        args.first().map(String::as_str),
        Some("systemctl" | "journalctl")
    ) && name != "systemctl"
        && name != "journalctl"
    {
        name = args.remove(0);
    }
    let code = match name.as_str() {
        "systemctl" => rustysd::systemctl::main(&args),
        "journalctl" => rustysd::journalctl::main(&args),
        _ => rustysd::server::main(&args),
    };
    ExitCode::from(code)
}
