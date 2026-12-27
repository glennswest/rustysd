# The journal

rustysd does the work of `systemd-journald`: there is no other log daemon beside it.

## Where it is

| Directory | When |
|---|---|
| `/var/log/journal/MACHINE-ID/` | if `/var/log/journal` is there, or with `Storage=persistent` |
| `/run/log/journal/MACHINE-ID/` | if not, and until `/var` can be written |

**The log is kept over a reboot only if `/var/log/journal` exists**, as on Fedora, where the
package makes it. An image that is to keep its log needs that directory, and
`/etc/machine-id`. Without the second, each boot has an ID of its own, and `journalctl` shows
only the logs of this one (`-m` shows all).

When `local-fs.target` is reached, or with `journalctl --flush`, what is in `/run` moves to
`/var`.

`system.journal` is the file that is written. `system@...journal` is one that is done, and
`system@...journal~` one that was not closed because rustysd or the machine ended suddenly;
what is good in it is read. Root and the group `systemd-journal` may read them.

The logs of rustysd before 2026-12-26, lines of JSON in `/var/log/rustysd`, are not read any
more and not removed.

## The format

[systemd's](https://systemd.io/JOURNAL_FILE_FORMAT/), as systemd 252 and later write it:
keyed hashes and the compact form, with long fields compressed by LZ4. `journalctl` reads
files with and without these, and with zstd. **Not read:** fields compressed with XZ, which
systemd wrote until 2020.

## What comes in

| From | `_TRANSPORT` |
|---|---|
| stdout and stderr of services | `stdout` |
| `/dev/log` | `syslog` |
| `/run/systemd/journal/socket`: `sd_journal_send`, `sd_journal_print`, `logger --journald` | `journal`, with all fields that the program sends |
| `/dev/kmsg` | `kernel`, with the time at which the kernel said it |
| rustysd | `driver` |

A message has the trusted fields of journald: `_PID`, `_UID`, `_GID`, `_COMM`, `_EXE`,
`_CMDLINE`, `_CAP_EFFECTIVE`, `_SYSTEMD_CGROUP`, `_SYSTEMD_SLICE`, `_SYSTEMD_UNIT`,
`_SYSTEMD_INVOCATION_ID`, `_BOOT_ID`, `_MACHINE_ID`, `_HOSTNAME` and `_RUNTIME_SCOPE`.
A message of rustysd about a unit names it in `UNIT` and `OBJECT_SYSTEMD_UNIT`.

A message of the native protocol that is too large for a datagram comes as a file, which has
to be in memory (`memfd`, `/dev/shm`), and 16 MiB at most.

**Absent:** `/run/systemd/journal/stdout` (`systemd-cat`, `sd_journal_stream_fd`), the audit
log, and `MESSAGE_ID` in the messages of rustysd.

## journald.conf

Read as systemd reads it: `journald.conf` in `/etc/systemd`, `/run/systemd`,
`/usr/local/lib/systemd` or `/usr/lib/systemd`, the first one, and then `journald.conf.d/*.conf`
of all four. It is read at the start of rustysd.

| Setting | Default |
|---|---|
| `Storage` | `auto` |
| `Compress` | `yes`: from 512 bytes on |
| `SystemMaxUse`, `RuntimeMaxUse` | 10 % of the file system, at most 4 GiB |
| `SystemKeepFree`, `RuntimeKeepFree` | 15 % of the file system, at most 4 GiB |
| `SystemMaxFileSize`, `RuntimeMaxFileSize` | an eighth of `MaxUse`, at most 128 MiB |
| `SystemMaxFiles`, `RuntimeMaxFiles` | 100 |
| `MaxRetentionSec`, `MaxFileSec` | never, a month |
| `SyncIntervalSec` | 5 min; 1 s after a message of `crit` or worse |
| `RateLimitIntervalSec`, `RateLimitBurst` | 10,000 messages of a unit in 30 s; the log has the number of the others |
| `ForwardToSyslog` | `no`: to `/run/systemd/journal/syslog` |
| `ForwardToKMsg` | not set: `warning` and worse, and all of rustysd (`--forward=`) |
| `ForwardToConsole`, `TTYPath` | `no`, `/dev/console` |
| `ForwardToWall` | `yes`: to the console and every pseudo-terminal |
| `MaxLevelStore`, `MaxLevelSyslog` | `debug` |
| `MaxLevelKMsg`, `MaxLevelConsole`, `MaxLevelWall` | `notice`, `info`, `emerg` |
| `LineMax` | 48K |
| `ReadKMsg` | `yes` |
| `X-SyslogServer` | none; rustysd's own, below |

**Read and not applied**, and named in the log: `Seal`, `SplitMode` (all is in
`system.journal`), `Audit`, `ForwardToSocket`, `MaxLevelSocket`.

The parameters `systemd.journald.forward_to_*=` and `systemd.journald.max_level_*=` of the
kernel's command line work too.

The oldest files go first, and the file that is written stays. So the log cannot fill the
disk: with less free than `KeepFree`, old files go until the log has 2 % of the file system,
or 16 MiB.

## A log server

`X-SyslogServer=HOST[:PORT]` in `journald.conf`, or `stormpump.syslog=HOST[:PORT]` on the
kernel's command line, as the machines of a StormCOS cluster have it. **Without it nothing
leaves the machine.** The port is 514 if none is given; the group of mcastsyslog is
`239.255.42.1:5514`.

Each line is a datagram of RFC 5424 over UDP: neither encrypted nor confirmed. Messages up to
`MaxLevelSyslog` go there, also the kernel's. Up to 4 MiB wait until the network is up, so the
server gets the boot from its first line. If it is more, the oldest are lost there, and the
server is told how many.

## journalctl

`journalctl --help` has the options. Besides those that show messages: `--vacuum-size`,
`--vacuum-files`, `--vacuum-time`, `--rotate`, `--flush`, `--sync`, `--disk-usage`,
`-D DIR`, `--file=PATH`, `-m`, `-F FIELD`, `--cursor`, `--after-cursor`.

For a message of the kernel, `journalctl` shows when the kernel said it, as `dmesg` does.
That of systemd 258 shows when it was stored. Both times are in the file.

Fedora's `journalctl` reads our files too, but `--rotate`, `--flush` and `--sync` of it ask
journald, which is not there.
