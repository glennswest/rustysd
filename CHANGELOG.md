# Changelog

## [Unreleased]

### 2026-12-24
- **security:** The control socket has mode 0600, and rustysd answers root alone. `systemctl status` needs root too (#1).

### 2026-12-23
- **feat:** A new engine: one thread around `poll(2)`, without locks and without panics. A bad unit file costs only itself ([docs/audit.md](docs/audit.md) has what was wrong with the old one) (#1).
- **feat:** Every common setting of services, sockets, timers and targets, with templates, specifiers, drop-ins, conditions and the links of `systemctl enable` ([docs/options.md](docs/options.md)) (#1).
- **feat:** Socket activation with `Accept=yes`, and `sd_notify` with status, reload and watchdog (#1).
- **feat:** Timers: `OnCalendar`, `OnBootSec`, `OnUnitActiveSec` and the others, `Persistent`, `RandomizedDelaySec` (#1).
- **feat:** A log of services, `/dev/log` and the kernel, and `journalctl` (#1).
- **feat:** `systemctl` with systemd's output and exit statuses (#1).
- **feat:** The progress of the boot on `/run/boot-status.sock` and in `/run/boot-status` (#1).
- **feat:** A contract for PID 1 ([docs/pid1.md](docs/pid1.md)) (#1).
- **build:** `deploy/check.sh` for `sc-build`: tests of every setting, damaged input, the running program, static binaries for x86_64 and aarch64, and a boot in QEMU with Fedora's sshd units (#1).
- **removed:** The code, examples and test units of KillingSpark/rustysd. The history has them (#1).
