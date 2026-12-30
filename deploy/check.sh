#!/usr/bin/env bash
# What a plain `sc-build` runs: the source checks, the release binaries, the
# RPM, and a boot of the x86_64 one.
set -euo pipefail
cd "$(dirname "$0")/.."

deploy/check-stubs.sh
cargo fmt --all --check
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
deploy/build.sh
test/package.sh tmp/out/rustysd.rpm tmp/out/bin/x86_64/rustysd
test/boot/run.sh tmp/out/bin/x86_64/rustysd
