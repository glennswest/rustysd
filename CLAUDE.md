# rustysd: project context

The service manager of StormCOS Lite: it reads systemd unit files unchanged and
comes with `systemctl` and `journalctl`. PID 1 is another program
(stormcos-lite#44); it starts rustysd and starts it again if it ends.

Our fork of KillingSpark/rustysd (MIT). The owner controls merges from upstream.

## Version

- Current: **0.2.0**, not released.
- Version locations: `Cargo.toml` and the `rustysd` entry in `Cargo.lock`.

## Build and test

`sc-build` on a fresh build VM, after `git push`. A plain `sc-build` runs
`deploy/check.sh`: stub sweep, fmt, tests, clippy, the static binaries for x86_64
and aarch64 with the RPM (`deploy/build.sh`), the test of the RPM (`test/package.sh`), and the boot test (`test/boot/run.sh`).
This machine has no cargo and no rpmbuild.

A commit that Lite is to take is published after its build passed: `deploy/publish-rpm.sh` (README, Publish).

## Architecture

One static program: `rustysd`, `systemctl` (also `rsdctl`), `journalctl`, `systemd-tmpfiles`, `systemd-analyze`.

- The manager is **one thread** around `poll(2)`. No locks, so no deadlocks, and
  it is safe to run code between `fork` and `exec`. Never start a thread in it.
- **No panics:** clippy refuses `unwrap`, `expect`, indexing and string slices
  outside tests. A bad unit is a unit that is not loaded, never the end of a boot.
- Nothing blocks: every wait is a state with a deadline in the loop.

See [docs/design.md](docs/design.md).

## Work plan

#1 (P1, owner 2026-12-23), all in 0.2.0:

- [x] Audit of the code we forked ([docs/audit.md](docs/audit.md)). Its faults are in
      the design, so the engine is replaced; the names, licence and history stay.
- [x] 1. Hardening: parser, every option tested, damaged input, no panics, static musl builds.
- [x] 2. Socket activation and `sd_notify`, proven with Fedora's own sshd units.
- [x] 3. Timers.
- [x] 4. Logging and `journalctl`.
- [x] 5. `systemctl`.
- [x] 6. Boot status on a socket and in a file (stormcos-lite#43).
- [x] Boot test in QEMU: login, network, cloud-init, SSH by socket activation, stormdnf.
- [x] The boot of a real Lite image with c0ab0fa, StormKernel and Linux, in QEMU and on skboot1
      (stormcos-lite, `docs/evidence/services-44`): services, rustysd killed, `reboot`, the status socket.
- [x] Decided 2026-12-24: every user may read the status, as on Fedora; only root changes something.
      #1 closes on that boot, and the rest are issues of their own.

Left on Lite, not ours: SSH by socket activation (stormshell-admin#69, stormcos-lite#44).

- [ ] #10: a restarted rustysd ends what the earlier one left and waits for it, also without
      `/proc/PID/environ`. In master; open until the run on StormKernel (stormcos-lite#44) passes.

- [x] #7: the RPM `rustysd` in forge's `baseos`, `dev` (`deploy/rustysd.spec`, `build-rpm.sh`, `publish-rpm.sh`).
      6a0f202 (sc-build 4e3ce2f2c4) uploaded 2026-12-30; `lite-init` resolves from the channel alone.
      Again for each commit that Lite is to take.

Next, each when it is handed over (absent where there is no mark):

- [ ] #2: sandboxing. #3: `.path` units.
- [x] #4: systemd's journal: protocol, files, `journald.conf`, forwarding, a log server
      ([docs/journal.md](docs/journal.md)), checked against Fedora's journald and `journalctl` 258 in
      the boot test. Lite makes `/var/log/journal` at install (stormcos-lite#80).
- [ ] #5: `.mount`, `.automount`, `.swap`, network file systems. Lite's PID 1 mounts `/etc/fstab`;
      who does it in the end is to be settled there.
- [x] #11: the power button (`src/power.rs`), checked in the boot test with QEMU's ACPI button on Linux.
      The press on real hardware with StormKernel is stormkernel#1184 and stormcos-lite#74.
- [x] #6 (P1, master 2026-12-31), `tmpfiles.d` first, for the owner's proof of httpd and mysql (stormcos-lite#68):
  - [x] in source: `systemd-tmpfiles --create --remove` and the built-in `systemd-tmpfiles-setup.service` ([docs/tmpfiles.md](docs/tmpfiles.md))
  - [x] built and booted here, the same as Fedora's command: 0f44e87, sc-build ec6d60311f
  - [x] mysql-server and httpd answer after a restart on Lite (stormcos-lite sc-build-b5e1886624, ae5974c), both kernels.
        On StormKernel httpd needs `Mutex fcntl:/run/httpd default` until stormkernel#1142 is done; not ours
  - [x] in forge's `baseos` `dev`: 0f44e87, uploaded 2026-12-31. `lite-init` requires its `Provides: systemd-tmpfiles`: keep it
  - [x] in source: `--clean` with its timer, `systemd-analyze` ([docs/analyze.md](docs/analyze.md)), `rsdctl`
  - [x] that built and booted here, the same as Fedora's commands (0f44e87)
  - Not here: `hostnamectl`, `timedatectl`, `localectl` are stormshell's (stormshell#27), and Lite installs them

## Lessons

- Fedora's `systemd-tmpfiles --root=DIR` runs here as an ordinary user: ask it before guessing what it does.
- A build waits about an hour in the line and the compiler stops at the first phase with errors: let one
  build go on after a failure (fmt's diff, clippy, tests, boot) and read all of it.
- `journalctl` colours its output on a serial console: compare it with that of another through `| cat`.
- systemd 258 shows a kernel message with the time at which it was stored, ours with the kernel's own.
- StormKernel has no `/proc/PID/environ` (at e67ca85f), so `INVOCATION_ID` finds nothing there.
- A killed process loses its memory, and so its `environ`, before it closes its files.
  Wait for the PID, not for a search that comes back empty.
- `gh` without `-R glennswest/rustysd` asks the upstream repository here.
- Read an issue's comments again before saying that it is done: they grow while you work.
- A Rust `Command` hands on the signal mask of its parent. A PID 1 that waits for blocked
  signals starts rustysd with `SIGCHLD` blocked; rustysd clears the mask itself.
- musl's `SIGRTMIN` is 35, everybody else's is 34. Use `sys::RTMIN`.
- Between `fork` and `reset_signals` a child has our handlers. Fork with `sys::fork`,
  which blocks signals, or a stop is lost there.
- `/proc/PID/environ` is empty for a moment in `execve` and at the end of a process.
- The tests run as an ordinary user. What needs root is checked in `test/boot/`.
- A build job has umask 077: scripts that make a root or an archive set their own.
