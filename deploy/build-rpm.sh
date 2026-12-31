#!/usr/bin/env bash
# Pack a static x86_64 rustysd as the RPM for forge's channel `baseos` (#7):
#
#   deploy/build-rpm.sh BINARY OUT.rpm
#
# deploy/build.sh runs it. It is not signed: the channel signs what it serves. The
# release has the time and the commit, so a later commit's package is newer, and
# a commit and a compiler give one hash. deploy/publish-rpm.sh uploads it.
set -euo pipefail
umask 022
(($# == 2)) || { sed -n '2,8s/^# \{0,1\}//p' "$0" >&2; exit 2; }
binary=$(realpath "$1")
out=$(realpath -m "$2")
cd "$(dirname "$0")/.."
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -1)
commit=$(git rev-parse HEAD)
SOURCE_DATE_EPOCH=$(git log -1 --format=%ct)
export SOURCE_DATE_EPOCH
release=$(date -u -d "@$SOURCE_DATE_EPOCH" +%Y%m%d%H%M%S).g${commit:0:12}

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
stage=$work/stage
install -D -m 755 "$binary" "$stage/usr/bin/rustysd"
ln -s rustysd "$stage/usr/bin/systemctl"
ln -s rustysd "$stage/usr/bin/journalctl"
ln -s rustysd "$stage/usr/bin/systemd-tmpfiles"
ln -s rustysd "$stage/usr/bin/systemd-analyze"
ln -s rustysd "$stage/usr/bin/rsdctl"
install -D -m 644 LICENSE "$stage/usr/share/licenses/rustysd/LICENSE"
rpmbuild -bb --quiet --target x86_64 --define "_topdir $work/top" --define "_buildhost rustysd.invalid" \
  --define "use_source_date_epoch_as_buildtime 1" --define "build_mtime_policy clamp_to_source_date_epoch" \
  --define "VERSION $version" --define "RELEASE $release" --define "COMMIT $commit" --define "STAGE $stage" \
  deploy/rustysd.spec
install -D -m 644 "$work/top/RPMS/x86_64/rustysd-$version-$release.x86_64.rpm" "$out"
rpm -qp --nosignature --qf '%{NEVRA} %{VCS}\n' "$out"
sha256sum "$out"
