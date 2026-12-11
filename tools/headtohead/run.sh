#!/usr/bin/env bash
# Issue #13 gate-as-tool: reproduce the head-to-head with ONE command.
# Builds and runs BOTH benches back-to-back in one session on this
# machine — ours (mcp/src/bin/bench.rs, incl. section (e) realistic
# sizes) and the real TurboMCP harness in this directory — and prints
# both tables. Recorded numbers live in docs/BENCH.md.
#
# Big O: O(bench iterations) by design; the 100k rows dominate.
set -eu
cd "$(dirname "$0")/../.."
export PATH="$HOME/.cargo/bin:$PATH"

if [ ! -f target/wasm32-unknown-unknown/release/rul_mcp_guest.wasm ]; then
    scripts/build-guest.sh
fi

echo "=== ours: rul-mcp-wasm bench (release) ==="
cargo run --release -p rul-mcp-wasm --bin bench

echo
echo "=== theirs: TurboMCP (crates.io turbomcp) head-to-head harness ==="
cargo run --release --manifest-path tools/headtohead/Cargo.toml
