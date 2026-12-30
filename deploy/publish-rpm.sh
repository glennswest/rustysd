#!/usr/bin/env bash
# Upload the RPM of a build that passed to `dev` of forge's channel `baseos` (#7):
#
#   SC_BUILD_OUT=tmp/out/rustysd.rpm SC_BUILD_OUT_TO=tmp/rustysd.rpm sc-build --wait
#   deploy/publish-rpm.sh tmp/rustysd.rpm
#
# The token is this project's own: STORMSTAR_TOKEN_FILE, or the file of that name on
# stormcentral. The same package again changes nothing; other bytes under a
# published name are refused. At the end the channel is asked what it serves.
set -euo pipefail
(($# == 1)) || { sed -n '2,9s/^# \{0,1\}//p' "$0" >&2; exit 2; }
url=${STORMSTAR_URL:-https://stormstar.storm1.g8.lo}
ca=${STORMSTAR_CA:-/etc/stormcentral/forges/forge1/ca.pem}
token=${STORMSTAR_TOKEN_FILE:-/etc/stormcentral/stormstar-forge1/tokens/rustysd}
rpm=$1
[[ -s $token ]] || { echo "no upload token at $token" >&2; exit 1; }

query() { rpm -qp --nosignature --qf "$1" "$rpm"; }
[[ $(query '%{NAME}.%{ARCH}') == rustysd.x86_64 ]] || { echo "$rpm is not rustysd for x86_64" >&2; exit 1; }
commit=$(query '%{VCS}')
commit=${commit#git:rustysd#}
[[ $commit =~ ^[0-9a-f]{40}$ ]] || { echo "$rpm names no commit" >&2; exit 1; }
sha=$(sha256sum "$rpm" | cut -d' ' -f1)

# The token goes through a file descriptor, so that no process list has it.
curl -sS --fail-with-body --cacert "$ca" -H @<(printf 'Authorization: Bearer %s\n' "$(<"$token")") \
  -H 'Content-Type: application/x-rpm' --data-binary "@$rpm" \
  "$url/api/v1/channels/baseos/packages?sha256=$sha&source_repo=glennswest/rustysd&source_commit=$commit"
echo
curl -sS --fail-with-body --cacert "$ca" "$url/api/v1/channels/baseos/packages/dev/x86_64" |
  python3 -c '
import json, sys
sha, commit = sys.argv[1:]
for each in json.load(sys.stdin):
    if (each["name"], each["upload_sha256"], each["source_commit"]) == ("rustysd", sha, commit):
        print("baseos dev serves {name}-{version}-{release}.{arch}, sha256 {sha256}".format(**each))
        break
else:
    sys.exit("baseos dev does not serve the package")
' "$sha" "$commit"
