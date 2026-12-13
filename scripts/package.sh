#!/bin/sh
# Builds a release and packs it as dist/relayirc-<version>-<target>.tar.gz.
set -eu
cd "$(dirname "$0")/.."

version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)
target=$(rustc -vV | sed -n 's/^host: //p')
name="relayirc-$version-$target"

cargo build --release --locked -p relayirc-server -p relayirc-client
rm -rf "dist/$name"
mkdir -p "dist/$name"
cp target/release/relayirc-server target/release/relayirc-client "dist/$name/"
cp -R README.md LICENSE docs deploy "dist/$name/"
tar -C dist -czf "dist/$name.tar.gz" "$name"
rm -rf "dist/$name"
echo "dist/$name.tar.gz"
