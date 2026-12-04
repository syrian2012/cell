#!/usr/bin/env bash
# Build the release tarball for the current Cargo.toml version.
#   scripts/package-release.sh            # expects target/release/cell (run `cargo build --release --locked` first)
# Output: dist/cell-<version>-x86_64-linux-el9.tar.gz and dist/SHA256SUMS
set -euo pipefail
cd "$(dirname "$0")/.."

ver=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
[ -n "$ver" ] || { echo "cannot read version from Cargo.toml" >&2; exit 1; }
[ -x target/release/cell ] || { echo "target/release/cell not found: run cargo build --release --locked" >&2; exit 1; }
[ "$(target/release/cell --version)" = "cell $ver" ] || { echo "binary version does not match Cargo.toml ($ver)" >&2; exit 1; }

name="cell-$ver-x86_64-linux-el9"
rm -rf dist && mkdir -p "dist/$name/bench"
install -m 0755 target/release/cell builder/cell-build.sh "dist/$name/"
cp LICENSE README.md CHANGELOG.md "dist/$name/"
cp bench/Cellfile bench/cells.yaml bench/nginx.conf bench/Dockerfile bench/start.sh "dist/$name/bench/"
cp -r bench/app "dist/$name/bench/"
tar --owner=0 --group=0 --numeric-owner -C dist -czf "dist/$name.tar.gz" "$name"
rm -rf "dist/$name"
(cd dist && sha256sum "$name.tar.gz" > SHA256SUMS && cat SHA256SUMS)
