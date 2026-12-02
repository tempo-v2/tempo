#!/bin/sh
set -eu
cd "$(dirname "$0")/.."
cargo test --locked --workspace
npm --prefix ui ci
npm --prefix ui run build
