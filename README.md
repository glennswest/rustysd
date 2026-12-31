# rustysd

A service manager that reads systemd's unit files unchanged. One static program, with
`systemctl`, `journalctl`, `systemd-tmpfiles` and `systemd-analyze` in it, for x86-64 and aarch64.

It is the service manager of StormCOS Lite. PID 1 is another, smaller program that
starts it ([docs/pid1.md](docs/pid1.md)).

```console
# systemctl enable --now sshd.socket
# systemctl status sshd.socket
# journalctl -u 'sshd@*' -f
```

## What it does

- **Services** of the types `simple`, `exec`, `forking`, `oneshot`, `notify`,
  `notify-reload` and `idle`, with dependencies, order, restarts, limits, conditions, users,
  capabilities, environment, watchdog and control groups.
- **Socket activation**, with `Accept=yes` too: Fedora's own `sshd.socket` works as it is.
- **Timers**: `OnCalendar`, `OnBootSec`, `OnUnitActiveSec` and the others, `Persistent`.
- **The journal**, in systemd's files and with its protocol: Fedora's `journalctl` reads it, and
  ours reads Fedora's. `journald.conf`, and a log server over the network
  ([docs/journal.md](docs/journal.md)).
- **`systemctl`** for what people type, with systemd's output and exit statuses.
- **`systemd-tmpfiles`**, at boot, each day and by hand: the directories in `/run` that packages
  name in `tmpfiles.d` ([docs/tmpfiles.md](docs/tmpfiles.md)).
- **`systemd-analyze`**: `blame`, `critical-chain`, `verify` and more ([docs/analyze.md](docs/analyze.md)).
- **The progress of the boot** for a boot screen ([docs/protocols.md](docs/protocols.md)).

[docs/options.md](docs/options.md) has every setting that is applied, and every one that
is not. The second list matters: **sandboxing (`ProtectSystem`, `PrivateTmp`,
`SystemCallFilter` and so on) is not applied**, and the log names each unit that asks for it.

There is no D-Bus interface. rustysd does not mount file systems (#5), and
`hostnamectl`, `timedatectl` and
`localectl` are in stormshell's package `stormshell-timedatectl`.

## Install

On StormCOS Lite it is the package `rustysd` of forge's channel `baseos`.

Elsewhere, unpack an archive of a release into `/usr/bin`: `rustysd` and the links `systemctl`,
`journalctl`, `systemd-tmpfiles`, `systemd-analyze` and `rsdctl` (another name of `systemctl`). Not on a system that runs systemd: the names are the same.

To look at a unit file without starting anything: `rustysd --check=NAME.service`.

## Build

```console
$ deploy/check.sh          # tests, static binaries, boot in QEMU
$ deploy/build.sh          # only the binaries and the RPM, in tmp/out
```

## Publish

`lite-init` of StormCOS Lite requires the package `rustysd`. Each commit that Lite is to take goes
to `dev` of `baseos` after its build has passed:

```console
$ SC_BUILD_OUT=tmp/out/rustysd.rpm SC_BUILD_OUT_TO=tmp/rustysd.rpm sc-build --wait
$ deploy/publish-rpm.sh tmp/rustysd.rpm
```

The upload needs this project's own token for the channel. The package provides `systemd` without a
version, which Fedora's packages with a unit require.

## More

[Design](docs/design.md) · [audit of the code we forked](docs/audit.md) ·
[changes](CHANGELOG.md)

A fork of [KillingSpark/rustysd](https://github.com/KillingSpark/rustysd) by Moritz
Borcherding. The engine was rewritten in 0.2.0. MIT, see [LICENSE](LICENSE).
