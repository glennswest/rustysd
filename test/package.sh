#!/usr/bin/env bash
# Look at the RPM of deploy/build-rpm.sh: `test/package.sh RPM BINARY`. It has
# what StormCOS Lite needs from it, with the very program that was tested, and
# the same commit gives the same bytes again.
set -euo pipefail
rpm=$(realpath "$1")
binary=$(realpath "$2")
cd "$(dirname "$0")/.."
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

same() { # what, wanted, found
  [[ $2 == "$3" ]] || { printf 'package test: %s\nwanted:\n%s\nfound:\n%s\n' "$1" "$2" "$3" >&2; exit 1; }
}
query() { rpm -qp --nosignature "$@" "$rpm"; }
commit=$(git rev-parse HEAD)
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -1)
stamp=$(date -u -d "@$(git log -1 --format=%ct)" +%Y%m%d%H%M%S)
same name "rustysd-$version-$stamp.g${commit:0:12}.x86_64 git:rustysd#$commit" "$(query --qf '%{NVRA} %{VCS}')"
same files "/usr/bin/journalctl lrwxrwxrwx root root rustysd
/usr/bin/rsdctl lrwxrwxrwx root root rustysd
/usr/bin/rustysd -rwxr-xr-x root root -
/usr/bin/systemctl lrwxrwxrwx root root rustysd
/usr/bin/systemd-analyze lrwxrwxrwx root root rustysd
/usr/bin/systemd-tmpfiles lrwxrwxrwx root root rustysd
/usr/share/licenses/rustysd drwxr-xr-x root root -
/usr/share/licenses/rustysd/LICENSE -rw-r--r-- root root -" \
  "$(query --qf '[%{FILENAMES} %{FILEMODES:perms} %{FILEUSERNAME} %{FILEGROUPNAME} %{FILELINKTOS}\n]' | sed 's/ $/ -/' | LC_ALL=C sort)"
same requires lite-filesystem "$(query --requires | grep -v '^rpmlib(')"
same provides "rustysd = $version-$stamp.g${commit:0:12}
rustysd(x86-64) = $version-$stamp.g${commit:0:12}
systemd
systemd-tmpfiles" "$(query --provides | LC_ALL=C sort)"
same scripts '' "$(query --scripts)"

mkdir "$work/root"
rpm2cpio "$rpm" | (cd "$work/root" && cpio -id --quiet)
cmp "$binary" "$work/root/usr/bin/rustysd"
for name in systemctl rsdctl journalctl systemd-tmpfiles systemd-analyze; do
  "$work/root/usr/bin/$name" --version >/dev/null || { echo "package test: $name does not run" >&2; exit 1; }
done

deploy/build-rpm.sh "$binary" "$work/again.rpm" >/dev/null
cmp "$rpm" "$work/again.rpm"
echo "== the package is as it should be: $(query) =="
