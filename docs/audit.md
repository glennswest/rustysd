# Audit of the code we forked

KillingSpark/rustysd at `b200759`, read in full on 2026-12-23 for #1. It proved that a
service manager for systemd's units can be small. It was not written for production, and
its author says so. These are the faults that count for StormCOS Lite, and what the engine
of 0.2.0 does about each.

## It ends, or hangs, when something is wrong

| Found | Now |
|---|---|
| One unit file with an unknown setting or section ends the load of all units, and `expect("loading unit files")` ends the program | a bad setting costs itself, a bad unit costs itself |
| A file without a section, a bad timeout, environment or command line: panic | the parser returns problems; clippy refuses `unwrap`, `expect`, `panic`, indexing and slices of strings outside tests; `tests/fuzz.rs` |
| A notification that is not UTF-8: panic | read as text with replacement characters |
| Hundreds of `unwrap` over six and more threads that share `RwLock`s: one panic poisons all locks | one thread, no locks |
| The handler of ended processes is a `loop {}` that never leaves after a successful stop | a state machine with a deadline for every wait |
| A directory in a unit directory is read again with the path of its parent, without end | directories have names that mean something (`.d`, `.wants`), and no others are read |
| Waits poll without a pause | `poll(2)` until the next event or deadline |

## It does something else than the unit says

| Found | Now |
|---|---|
| `Environment=` is parsed and never applied | applied, with `EnvironmentFile`, `PassEnvironment` and `UnsetEnvironment` |
| Every value is split at commas, `ExecStart` and `Description` too | systemd's quoting, escapes, `;` and `$` rules |
| A stop is `SIGKILL` at once | `ExecStop`, `KillSignal`, `KillMode`, `TimeoutStopSec`, `FinalKillSignal` |
| A start may take 1 s by default | 90 s, as systemd |
| `Restart` is only `always` or `no` | all seven values, `RestartSec`, and the limit of starts |
| `Accept=yes` is refused, which Fedora's `sshd.socket` has | one instance per connection |
| Units are found by the beginning of their name | exact names, and patterns where systemctl has them |
| `TimeoutSec` loses what it was given | one parser for times, with systemd's units |
| No drop-ins, templates, specifiers, `.wants` directories, links of `enable`, conditions | all of them |

## It is not safe

| Found | Now |
|---|---|
| Everybody may stop units over the control socket | the socket has mode 0600, and the kernel says who asks: only root and rustysd's own user get an answer |
| The helper that starts a program prints its arguments into the output of the service | the child of `fork` prints nothing; it reports a failure over a pipe |
| Between `fork` and `exec` in a program with threads, locks may be held for ever | no threads |
| The check for PID 1 compares with 0 | rustysd is not PID 1, see [pid1.md](pid1.md) |

## It is not there

Timers, a log that can be read, `systemctl`, `journalctl`, `daemon-reload`, `enable`, the
progress of the boot. Writing the log to the disk ends the program.

## What followed

Nearly every module has one of these faults in its core, and the threads and locks are
the base of all of them. So 0.2.0 replaces the engine and keeps the name, the licence, the
history, and the idea. The upstream remote stays; a merge from it is the owner's decision
and would now be a comparison by hand.
