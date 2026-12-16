#!/usr/bin/env bash
set -euo pipefail
crate=$(cd "$(dirname "$0")/../crates/tiletopia-wasm" && pwd)
export CFLAGS_wasm32_unknown_unknown="-include $crate/include/meshopt_math.h"
export CARGO_PROFILE_RELEASE_LTO=fat CARGO_PROFILE_RELEASE_CODEGEN_UNITS=1 CARGO_PROFILE_RELEASE_PANIC=abort
wasm-pack build "$crate" --target web --release
