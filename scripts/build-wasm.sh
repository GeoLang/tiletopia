#!/usr/bin/env bash
set -euo pipefail
crates=$(cd "$(dirname "$0")/../crates" && pwd)
export CFLAGS_wasm32_unknown_unknown="-include $crates/tiletopia-wasm/include/meshopt_math.h"
export CARGO_PROFILE_RELEASE_LTO=fat CARGO_PROFILE_RELEASE_CODEGEN_UNITS=1 CARGO_PROFILE_RELEASE_PANIC=abort
for name in tiletopia-wasm tiletopia-scan-wasm; do
  wasm-pack build "$crates/$name" --target web --release
done
