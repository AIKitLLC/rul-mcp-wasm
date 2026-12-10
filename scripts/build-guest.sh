#!/bin/sh
# Build the rul guest module for wasm32-unknown-unknown (release).
# Output: target/wasm32-unknown-unknown/release/rul_mcp_guest.wasm
set -e
cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$PATH"
cargo build -p rul-mcp-guest --release --target wasm32-unknown-unknown
ls -la target/wasm32-unknown-unknown/release/rul_mcp_guest.wasm
