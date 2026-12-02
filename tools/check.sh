#!/bin/sh
set -eu
cd "$(dirname "$0")/.."
cargo check --locked --workspace --tests
