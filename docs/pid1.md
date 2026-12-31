# What PID 1 does for rustysd

rustysd is not PID 1. A small init is, and this is all that the two ask of each other.
`test/boot/init.rs` is such an init in 200 lines.

## Before it starts rustysd

- Mount `/proc`, `/sys`, `/dev` (devtmpfs), `/dev/pts`, `/run` (tmpfs), the root and what
  else is in the image. rustysd mounts nothing.
- Mount cgroup2 at `/sys/fs/cgroup`. Without it units have no limits, and their processes
  are found in another way ([design.md](design.md)).
- Load the drivers.
- Write its stages of the boot to `/run/boot-status` ([protocols.md](protocols.md)).
  rustysd reads them and goes on from there.

## Start it, and start it again

Run `/usr/bin/rustysd` with no argument. It starts `default.target`, or the unit that
`systemd.unit=` on the kernel's command line names; `single` and `emergency` work too.

If it ends and PID 1 did not ask for that, start it again. The new one ends what the old
one left and starts the units again. Only one can run: a second one ends with status 1.

It does not know what had run before: a `Type=oneshot` unit with `RemainAfterExit=yes` runs
again. One that may run only once in a boot leaves a file in `/run` and has
`ConditionPathExists=!` for it.

rustysd is the reaper of its services' orphans. PID 1 reaps the others, which are there
only after a crash.

PID 1 may have signals blocked to wait for them; rustysd clears the mask it inherits.

## Signals to rustysd

| Signal | What happens |
|---|---|
| `SIGTERM`, `SIGINT` | stops all units in order, and ends with status 0. A unit has 90 s, or its `TimeoutStopSec` |
| `SIGHUP` | reads the unit files again, as `systemctl daemon-reload` |

## Signals to PID 1

`systemctl` sends what it would send to systemd. The numbers are those of glibc, where
`SIGRTMIN` is 34. rustysd sends them too, when the power button is pressed. **musl's `SIGRTMIN` is 35**, so a static init must use the numbers.

| Command | Signal | Number |
|---|---|---|
| `systemctl halt` | `SIGRTMIN+3` | 37 |
| `systemctl poweroff` | `SIGRTMIN+4` | 38 |
| `systemctl reboot` | `SIGRTMIN+5` | 39 |

PID 1 then sends `SIGTERM` to rustysd, waits for its end, unmounts, and calls `reboot(2)`.
If rustysd has no `SIGTERM` after 5 s, `systemctl` says that PID 1 did nothing;
`--force` calls `reboot(2)` itself, and nothing is stopped first.

## The power button

rustysd watches every device in `/dev/input` that has `KEY_POWER`, as systemd-logind does,
and looks every 5 s for new ones. A press sends PID 1 the signal of `systemctl poweroff`,
so PID 1 has nothing of its own to do for it but to load the drivers.

`HandlePowerKey=` in `logind.conf` or `logind.conf.d/*.conf` can be `poweroff` (the default),
`reboot`, `halt` or `ignore`. It is read at the start of rustysd. Another action of systemd
(`suspend`, `lock`) is not supported: the log says so, and the key does nothing. The other
settings of `logind.conf` are not read. `--no-power-key` leaves the devices alone.

## Files

| Path | |
|---|---|
| `/usr/bin/rustysd` | the program; `systemctl`, `rsdctl`, `journalctl`, `systemd-tmpfiles` and `systemd-analyze` are links to it |
| `/etc/systemd/system`, `/run/systemd/system`, `/usr/local/lib/systemd/system`, `/usr/lib/systemd/system` | unit files, the first wins |
| `/etc/tmpfiles.d`, `/run/tmpfiles.d`, `/usr/local/lib/tmpfiles.d`, `/usr/lib/tmpfiles.d` | what is made at boot ([tmpfiles.md](tmpfiles.md)) |
| `/run/rustysd` | its sockets |
| `/run/boot-status`, `/run/boot-status.sock` | the progress of the boot |
| `/var/log/journal`, `/run/log/journal` | the log. It is kept over a reboot only if the first is there ([journal.md](journal.md)) |
| `/etc/machine-id` | names the directory of the log; without it each boot has its own |
| `/dev/log`, `/run/systemd/journal/socket` | messages of programs |
| `/var/lib/systemd/timers` | the last runs of `Persistent` timers |

`/run/systemd/system` is read if it is there, and rustysd does not make it
(`systemctl enable --runtime` does): packages test it to see whether systemd runs.
