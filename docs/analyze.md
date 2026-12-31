# systemd-analyze

The commands that people and scripts use, with systemd 258's output and exit status.

| Command | |
|---|---|
| `time` (the default) | how long the start took |
| `blame` | the units by the time that they needed |
| `critical-chain [UNIT...]`, `--fuzz=` | what each unit waited for last |
| `verify FILE\|UNIT...`, `--recursive-errors=` | what is wrong with unit files |
| `calendar`, `--iterations=`, `--base-time=`; `timestamp`; `timespan`; `exit-status`; `unit-paths` | as in the manual |

The others (`plot`, `dot`, `dump`, `security`, `cat-config`, `condition` and so on) are refused as unknown.

## What differs from Fedora

- **`time`** says `(kernel and init)` for all that came before rustysd, as PID 1 is a program of
  its own. After rustysd was started again, that is the time until then.
- **`critical-chain`** ends with status 1 for a unit that is not loaded; Fedora's prints nothing.
- **`verify`** also names each setting that rustysd does not apply, and does not look for the
  manual pages in `Documentation=`.

`rustysd --check=NAME` prints the problems of one file only; `verify` looks at what the unit needs
and at its programs too.

## hostnamectl, timedatectl, localectl

They are not rustysd's. The package `stormshell-timedatectl` has them (stormshell#27), and Lite installs it.
