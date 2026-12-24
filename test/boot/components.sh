#!/usr/bin/env bash
# Build the other programs of StormCOS Lite that the boot test starts from unit
# files, at fixed commits: `test/boot/components.sh DIR` puts them in DIR/bin.
set -euo pipefail
TINYCLOUDINIT=24a533d8f0337221784478998537db8aac8d398c # v1.2.0
STORMSHELL=cce227fcd12c8a3bb9e252d7c94bbcbc5b662ea1
STORMDNF=59909b0ed583231ebcbd9fe7da62c789c69f9a60
LITE=561c7745ff83010b06d25d314c954500293f19e3 # it keeps the Cargo.lock of stormdnf

dir=$(realpath -m "$1")
target=x86_64-unknown-linux-musl
sysroot=$(rustc --print sysroot)
linker=$sysroot/lib/rustlib/$(rustc -vV | sed -n 's/^host: //p')/bin/rust-lld
mkdir -p "$dir/bin"
rustup target add "$target"

checkout() { # repository commit
  git clone --quiet --filter=blob:none --no-checkout "https://github.com/glennswest/$1.git" "$dir/$1"
  git -C "$dir/$1" checkout --quiet --detach "$2"
}
static() { # repository program: without C code, so the toolchain's linker does
  (cd "$dir/$1" && CARGO_TARGET_DIR=$dir/target-$1 \
    RUSTFLAGS="-C target-feature=+crt-static -C linker=$linker -C linker-flavor=ld.lld" \
    cargo build --quiet --locked --release --target "$target" --bin "$2")
  install -m 755 "$dir/target-$1/$target/release/$2" "$dir/bin/$2"
}
checkout tinycloudinit "$TINYCLOUDINIT"
static tinycloudinit tinycloudinit
install -m 644 "$dir/tinycloudinit/systemd/tinycloudinit.service" "$dir/bin/"
checkout stormshell "$STORMSHELL"
static stormshell console-login
checkout stormdnf "$STORMDNF"
checkout stormcos-lite "$LITE"
cp "$dir/stormcos-lite/deploy/stormdnf.Cargo.lock" "$dir/stormdnf/Cargo.lock"
(cd "$dir/stormdnf" && CARGO_TERM_QUIET=true CARGO_TARGET_DIR=$dir/target-stormdnf deploy/build-static.sh "$dir/dnf")
install -m 755 "$dir/dnf/stormdnf" "$dir/bin/"
ls -l "$dir/bin"
