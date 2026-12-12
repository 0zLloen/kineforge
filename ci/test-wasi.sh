#!/bin/sh
# Runs the portable core, simulation, telemetry and analysis tests on
# wasm32-wasip1 under Node's built-in WASI. Extra arguments go to cargo test.
set -eu

root=$(git rev-parse --show-toplevel)
export CARGO_TARGET_WASM32_WASIP1_RUNNER="node --disable-warning=ExperimentalWarning $root/ci/wasi-node.mjs"
exec cargo test -p kf-core -p kf-dirgain -p kf-sim -p kf-telemetry -p kf-analytics --locked --target wasm32-wasip1 "$@"
