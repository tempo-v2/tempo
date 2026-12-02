#!/bin/sh
set -eu
cd "$(dirname "$0")/.."
cargo test --locked --workspace
npm --prefix ui ci
node --test ui/opening_explorer.test.js
npm --prefix ui run build
