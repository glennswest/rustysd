#!/usr/bin/env bash
# Build the static musl binaries and pack them for a release, into tmp/out:
#
#   bin/<arch>/rustysd
#   rustysd-v<version>-<arch>-linux-musl.tar.gz    with the links to it
#   rustysd.rpm                for forge's channel baseos, x86_64 alone (build-rpm.sh)
#   SHA256SUMS                 of the archives and of the binaries in them
#
# Paths, owners and times are fixed, so that a commit and a compiler give one hash.
set -euo pipefail
umask 022
cd "$(dirname "$0")/.."
root=$PWD
out=$root/tmp/out
rm -rf "$out"
mkdir -p "$out"

version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -1)
SOURCE_DATE_EPOCH=$(git log -1 --format=%ct)
export SOURCE_DATE_EPOCH
target_dir=${CARGO_TARGET_DIR:-$root/target}
sysroot=$(rustc --print sysroot)
host=$(rustc -vV | sed -n 's/^host: //p')
# The toolchain's own linker does for both architectures.
linker=$sysroot/lib/rustlib/$host/bin/rust-lld
[[ -x $linker ]] || { echo "no rust-lld at $linker" >&2; exit 1; }
rustc --version

for arch in x86_64 aarch64; do
  target=$arch-unknown-linux-musl
  rustup target add "$target"
  RUSTFLAGS="-C target-feature=+crt-static -C linker=$linker -C linker-flavor=ld.lld \
    --remap-path-prefix=$root=/src --remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}=/cargo" \
    cargo build --locked --release --target "$target"
  binary=$out/bin/$arch/rustysd
  install -D -m 755 "$target_dir/$target/release/rustysd" "$binary"
  if readelf -lW "$binary" | grep -q INTERP; then
    echo "$binary is not static" >&2
    exit 1
  fi

  name=rustysd-v$version-$arch-linux-musl
  stage=$(mktemp -d)
  install -m 755 "$binary" "$stage/rustysd"
  ln -s rustysd "$stage/systemctl"
  ln -s rustysd "$stage/journalctl"
  ln -s rustysd "$stage/systemd-tmpfiles"
  ln -s rustysd "$stage/systemd-analyze"
  ln -s rustysd "$stage/rsdctl"
  install -m 644 README.md LICENSE docs/pid1.md docs/options.md docs/protocols.md docs/journal.md docs/tmpfiles.md docs/analyze.md "$stage/"
  tar -C "$stage" --sort=name --owner=0 --group=0 --numeric-owner --mtime="@$SOURCE_DATE_EPOCH" \
    -cf - README.md LICENSE pid1.md options.md protocols.md journal.md tmpfiles.md analyze.md rustysd systemctl journalctl systemd-tmpfiles systemd-analyze rsdctl | gzip -n -9 >"$out/$name.tar.gz"
  rm -r "$stage"
done
(cd "$out" && sha256sum ./*.tar.gz bin/*/rustysd | sed 's, \./, ,' | tee SHA256SUMS)
deploy/build-rpm.sh "$out/bin/x86_64/rustysd" "$out/rustysd.rpm"
ls -l "$out"/bin/*/
