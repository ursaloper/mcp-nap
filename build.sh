#!/usr/bin/env bash
# Builds a static bin/mcp-nap in Docker, Rust itself is not needed.
set -euo pipefail
cd "$(dirname "$0")"
mkdir -p bin
docker run --rm --user "$(id -u):$(id -g)" -v "$PWD:/src" -w /src \
  -e CARGO_HOME=/tmp/cargo -e CARGO_TARGET_DIR=/tmp/target \
  rust:alpine sh -c 'cargo build --release --locked && cp /tmp/target/release/mcp-nap bin/'
