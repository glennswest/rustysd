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
and aarch64 (`deploy/build.sh`), and the boot test (`test/boot/run.sh`).
This machine has no cargo.

## Architecture

One static program with three names: `rustysd`, `systemctl`, `journalctl`.

- The manager is **one thread** around `poll(2)`. No locks, so no deadlocks, and
  it is safe to run code between `fork` and `exec`. Never start a thread in it.
- **No panics:** clippy refuses `unwrap`, `expect`, indexing and string slices
  outside tests. A bad unit is a unit that is not loaded, never the end of a boot.
- Nothing blocks: every wait is a state with a deadline in the loop.

See [docs/design.md](docs/design.md).

## Work plan

In progress #1 (P1, owner 2026-12-23), on `wip/1-service-manager` until it passes:

- [x] Audit of the code we forked ([docs/audit.md](docs/audit.md)). Its faults are in
      the design, so the engine is replaced; the names, licence and history stay.
- [ ] 1. Hardening: parser, every option tested, fuzz test, no panics, static musl builds.
- [ ] 2. Socket activation and `sd_notify`, proven with Fedora's own sshd units.
- [ ] 3. Timers.
- [ ] 4. Logging and `journalctl`.
- [ ] 5. `systemctl`.
- [ ] 6. Boot status on a socket (stormcos-lite#43).
- [ ] Boot test in QEMU: logins, network, cloud-init, SSH by socket activation, stormdnf.
- [ ] One build and one test round; then merge to `master`.
