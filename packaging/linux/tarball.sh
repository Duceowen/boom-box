#!/bin/sh
# Copyright (C) 2026 Boom-Box contributors
# SPDX-License-Identifier: GPL-3.0-or-later

# Build a release tarball. Run from anywhere.
set -eu
cd "$(dirname "$0")/../.."
cargo build --release -p boombox-app
stage=dist/boombox
rm -rf "$stage"
mkdir -p "$stage"
cp target/release/boombox "$stage/boombox"
cp packaging/boombox.desktop "$stage/boombox.desktop"
cp README.md "$stage/README.md"
cp docs/CONTENT_GUIDELINES.md "$stage/CONTENT_GUIDELINES.md"
tar -C dist -czf dist/boombox-linux-x86_64.tar.gz boombox
echo "wrote dist/boombox-linux-x86_64.tar.gz"
