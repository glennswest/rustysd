# Changelog

## [Unreleased]

### 2026-12-31
- **feat:** `systemd-tmpfiles --create` and `--remove`, and `systemd-tmpfiles-setup.service` before the services of each boot: the directories in `/run` that Fedora's `httpd` and `mysql-server` need are there after a restart ([docs/tmpfiles.md](docs/tmpfiles.md)) (#6).
- **feat:** `systemd-tmpfiles --clean`, and `systemd-tmpfiles-clean.timer` that runs it each day (#6).
- **feat:** `systemd-analyze`: `time`, `blame`, `critical-chain`, `verify`, `calendar`, `timestamp`, `timespan`, `exit-status`, `unit-paths` ([docs/analyze.md](docs/analyze.md)) (#6).
- **feat:** `rsdctl` is another name of `systemctl` (#6).

### 2026-12-29
- **build:** `deploy/build.sh` makes the RPM `rustysd` for x86_64 too, and `deploy/publish-rpm.sh` uploads it to forge's channel `baseos`, where `lite-init` requires it. The recipe was stormcos-lite's (#7).

### 2026-12-27
- **feat:** The power button shuts the machine down cleanly: rustysd watches `KEY_POWER` in `/dev/input` and asks PID 1 as `systemctl poweroff` does. `HandlePowerKey=` of `logind.conf` can be `poweroff`, `reboot`, `halt` or `ignore` ([docs/pid1.md](docs/pid1.md)) (#11).

### 2026-12-26
- **feat:** The log is systemd's journal, in `/var/log/journal` or `/run/log/journal`: Fedora's `journalctl` reads our files, and ours reads Fedora's ([docs/journal.md](docs/journal.md)) (#4).
- **feat:** `sd_journal_send` and `sd_journal_print`: the native protocol at `/run/systemd/journal/socket`, with the fields that a program sends (#4).
- **feat:** `journald.conf` with its drop-ins: places, limits, rotation, rate limit, levels and forwarding (#4).
- **feat:** The log goes to a log server by RFC 5424 with `X-SyslogServer=` or `stormpump.syslog=`, the boot from its first line. Without them nothing leaves the machine (#4).
- **feat:** `journalctl`: `-o verbose` and `export`, `--vacuum-size`, `--vacuum-files`, `--vacuum-time`, `--rotate`, `--flush`, `--sync`, `-D`, `--file`, `-m`, `-F`, cursors, and every field as `FIELD=VALUE` (#4).
- **breaking:** The lines of JSON in `/var/log/rustysd` are not read any more, and not removed. The log is kept over a reboot only if `/var/log/journal` is there, as on Fedora (#4).

### 2026-12-25
- **fix:** Without control groups, a rustysd that is started again finds the services of the old one without `/proc/PID/environ` too, which StormKernel does not have, and waits for their end. Their sockets were still taken (#10).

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
