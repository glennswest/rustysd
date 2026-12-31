# systemd-tmpfiles

Packages name the directories, files and links that they want to be there in files of
tmpfiles.d(5). `/run` is empty after each boot, so Fedora's `httpd` and `mysql-server` have
their directories there only from these lines.

- **At boot:** `systemd-tmpfiles-setup.service` is built into rustysd. It runs
  `systemd-tmpfiles --create --remove --boot` after `local-fs.target` and before
  `sysinit.target`, so before every ordinary service. A file with that name takes its place.
- **After an installation:** `systemd-tmpfiles --create`, which stormdnf runs by itself. The
  directories are there before the first start of the new service.

A line that is wrong or cannot be done costs only itself. The log names it with file and line,
and the unit does not fail, as on Fedora. By hand the exit status is systemd's: 65 for a wrong
line, 73 for one that could not be done, 1 if nothing was tried.

## Commands and options

`--create`, `--remove`, `--boot`, `--graceful`, `--prefix=`, `--exclude-prefix=`, `-E`, `--root=`,
`--replace=`, and configuration files as arguments (a path, a name, or `-`).

`--clean`, `--purge`, `--user`, `--image`, `--dry-run` and `--cat-config` are refused as unknown.
**Nothing is removed by its age**: the column is read and not used (#6).

## Lines

| Lines | |
|---|---|
| `d` `D` `f` `f+` `w` `w+` `e` `p` `p+` `L` `L+` `L?` `c` `c+` `b` `b+` `C` `C+` `r` `R` `z` `Z` | as in tmpfiles.d(5) |
| `v` `q` `Q` | a directory; no subvolume of btrfs and no quota |
| `x` `X` | read; they are for cleaning |
| `t` `T` `h` `H` `a` `A` | **not applied**: extended attributes, file attributes and ACLs. The log names each line |

The signs `!` `-` `=` `~` `^`, `:` and `~` before a mode, and the specifiers are as in the manual.
`$` is read; it is for `--purge`.

## Links

This runs as root where others may write. As with systemd, a directory or a link of a user
leads only to what is that user's too. rustysd holds to that for the whole rest of the path, so
a link in `/tmp` does not lead to `/etc` either. The last part of a path is never followed, but
by `w`. A file with a second name is refused if `fs.protected_hardlinks` is off.

## Checks

`tests/tmpfiles.rs` runs the program on roots of its own. In the boot test Fedora's
`systemd-tmpfiles` and ours get the same start and the same lines (`test/boot/tmpfiles/`), and
have to leave the same files, owners, modes and exit statuses.
