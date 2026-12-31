# Design

rustysd starts what systemd's unit files say, watches it, keeps its log, and answers
`systemctl` and `journalctl`. It is one static program with several names.
`systemd-tmpfiles` works by itself; `systemd-analyze` asks the manager only for its times.

```mermaid
flowchart LR
  init[PID 1] -->|starts, SIGTERM| loop
  files[(unit files)] --> loop
  subgraph rustysd
    loop[poll loop] --> manager[units and jobs]
    manager --> service[state of a service]
  end
  service -->|fork, exec| processes
  processes -->|pipes, notify, SIGCHLD| loop
  programs -->|/dev/log, sd_journal_send| loop
  loop -->|RFC 5424| server[log server]
  loop --> log[(journal)]
  systemctl <-->|control socket| loop
  loop --> screen[boot screen]
  journalctl --> log
```

## Rules

**One thread.** Everything happens in one loop around `poll(2)` (`src/server.rs`). There
are no locks, so there is no deadlock, and code may run between `fork` and `exec`.

**Nothing waits.** Each wait is a state and a deadline. A service is a machine of phases
(`src/service.rs`); a client that does not read is let go; the console is written to
without blocking.

**No panics.** The compiler refuses what can panic, outside tests. What comes from outside
(unit files, messages, questions, the clock) is damaged on purpose in `tests/fuzz.rs`.

**A crash is survivable.** PID 1 starts rustysd again. The new one ends the processes that
the old one left, and starts the units again. An SSH session that is open ends with it.

## Modules

| Module | What it does |
|---|---|
| `ini`, `words`, `specifiers`, `names` | the syntax of unit files |
| `timespan`, `calendar`, `clock` | times, `OnCalendar` |
| `unitfile`, `builtin`, `install` | where units are, links of `enable` |
| `config`, `conditions` | a unit as values |
| `manager` | units, jobs, order, dependencies, sockets, timers |
| `service`, `exec`, `cgroup`, `sockets`, `timers` | what is done for them |
| `syslog`, `kmsg`, `journal::native` | messages in |
| `journal` | the files: `format`, `append` (writes one), `read`, `write` (which there are), `conf` (journald.conf) |
| `forward` | messages out: syslog, the console, terminals, a log server |
| `power` | the power button |
| `boot_status` | the progress of the boot |
| `control`, `client`, `systemctl`, `journalctl` | the commands |
| `server` | the loop |
| `tmpfiles` | `systemd-tmpfiles` ([tmpfiles.md](tmpfiles.md)): `line` (one line), `at` (files by their open directory), `apply`, `clean` |
| `analyze` | `systemd-analyze` ([analyze.md](analyze.md)) |

## Jobs

`systemctl start x` makes a job for `x` and for each unit that it wants or requires and
that is not up. A job runs when every unit that it is ordered after has no job. A failed
job fails the jobs that require it. A stop goes to the units that require the unit, and
in the reverse order.

If jobs wait for each other in a circle, one order of the circle is not waited for, and
the log names it. systemd removes a unit instead, which at a boot can be the login.

## Processes

With cgroup v2 at `/sys/fs/cgroup`, each unit has a group, as with systemd, and a stop
ends all that is in it. Without it, the processes of a unit are its children, their
sessions, and those that have its `INVOCATION_ID`. `/run/rustysd/invocations` has the PID
and the start time of each, so a rustysd that is started after a crash ends what the old one
left, and waits up to 1 s until it is gone and its sockets are free. The failure of a start is reported over a pipe with the
step and the error, and the exit status is systemd's (203 for `EXEC`).

StormKernel lacks some of Linux. rustysd does not need `signalfd`, `timerfd`, `epoll`,
`pidfd`, `inotify` or `/proc/PID/environ`, listens on IPv4 where there is no IPv6, and says in the log what is
not there.

## The log

The log is systemd's: the same files at the same places, so Fedora's `journalctl` reads
what rustysd wrote, and the reverse. [journal.md](journal.md) has all of it.

stdout and stderr of services, `/dev/log`, the native protocol of journald and `/dev/kmsg`
come in. Warnings and worse go out to `/dev/kmsg`, so a serial console has them.

One file is written with `pwrite`, not through a map as journald does it: a full disk is an
error then, and not a `SIGBUS`. What a message needs is in the file before the header counts
the message, so readers need no lock.

What could wait has a process of its own: `fdatasync`, and the question for the address of
the log server.

## Checks

`deploy/check.sh` has all: the tests in the modules, every setting (`tests/options.rs`),
damaged input (`tests/fuzz.rs`), the real program with units of its own
(`tests/manager.rs`), and a boot in QEMU with Fedora's own sshd units, a console login,
tinycloudinit and stormdnf (`test/boot/`), where Fedora's `systemd-tmpfiles` and ours do the same work. In both, systemd's own `journalctl --verify` checks
our journal files, and in QEMU ours reads what systemd's journald wrote.
