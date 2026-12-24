# Protocols

## The progress of the boot

For a boot screen (stormcos-lite#43, stormdesk#82). It is on the socket
`/run/boot-status.sock` and in the file `/run/boot-status`, as lines of JSON.

**A stage.** The stages are `Hardware`, `Storage`, `Network`, `System services` and
`Desktop`. The state is `waiting`, `working`, `done` or `failed`. `reason` says in one
sentence why a stage failed, and `time` is microseconds since the start of the machine.

```json
{"stage":"Network","state":"failed","reason":"no DHCP answer on eth0","time":8123456}
```

**A unit**, on the socket only:

```json
{"unit":"sshd.socket","description":"OpenSSH Server Socket","stage":"System services","active":"active","sub":"listening","result":"success","status":"","time":5123456}
```

A reader of the socket gets all stages and units first, and then each change. A reader
that lets 1 MiB wait is let go. The file has one line per stage and is replaced as a whole.

**Who writes.** PID 1 writes the file while it is alone, one line per stage, with `stage`
and `state`; `/run` has to go along over `switch_root`. rustysd reads the file when it
starts and goes on from there. A stage without units of its own is done when rustysd
runs, if it has not failed. `Desktop` is there only if the boot has units for it.

**Which stage a unit is in:** `X-BootStage=` of the unit if it has one. If not, `Storage`
if it is ordered before or wanted by `local-fs.target` or `swap.target`, `Network` for
`network.target` and `network-online.target`, `Desktop` for `graphical.target`,
and `System services` for the others.

**The reason** is the last `STATUS=` that the service sent with `sd_notify`, or the last
line that it printed. So a service explains itself by printing one good sentence last.

After the boot a stage changes only between `done` and `failed`: a service that is
restarted does not take it back to `working`.

The console gets one line per change: `Network: working`, `Network: done`,
`Network failed: no DHCP answer on eth0`.

## The control socket

`/run/rustysd/control.sock`, between the `systemctl` and the rustysd of one version. Other
programs should run `systemctl`. The question is one line of JSON, and so is the answer:

```json
{"verb":"restart","units":["sshd.service"]}
{"error":"","status":0,"units":[],"jobs":[{"unit":"sshd.service","result":"done"}],"manager":{...}}
```

`src/control.rs` has the fields. The answer to a change comes when its jobs are finished,
or at once with `"no_block":true`. The socket has mode 0600,
and rustysd answers only root and the user that it runs as. The kernel says who asks
(`SO_PEERCRED`). So `systemctl status` needs root, which it does not with systemd.

## The log

`journalctl -o json` has the names of systemd's fields, and is the way to read the log
from a program. In the files, a record is a line with short names (`src/journal.rs`).
