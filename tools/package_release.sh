#!/bin/sh
# package_release.sh — build the v0.1.0 release artifacts (issue #18).
#
# Produces, under dist/:
#   rul-mcp-wasm-v<VERSION>-linux-x86_64.tar.gz   server binary + guest
#                                                 .wasm + README +
#                                                 CHANGELOG + PROVENANCE
#   rul-mcp-wasm.mcpb                             MCP Bundle (issue #17:
#                                                 the registry package)
#   SHA256SUMS                                    sha256 of both files
#
# PROVENANCE.txt records rustc + wasmtime versions, the git SHA and the
# build platform, per issue #18's scope. Runnable by anyone:
#
#     tools/package_release.sh
#
# Big O: dominated by the release builds it invokes, O(workspace).
set -e
cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$PATH"

VERSION="$(awk -F'"' '/^version/{print $2; exit}' mcp/Cargo.toml)"
[ -n "$VERSION" ] || { echo "cannot read version from mcp/Cargo.toml" >&2; exit 1; }
NAME="rul-mcp-wasm-v${VERSION}-linux-x86_64"
DIST="dist"
STAGE="$DIST/stage"

echo "packaging rul-mcp-wasm v$VERSION (linux/x86_64)"

scripts/build-guest.sh
cargo build --release -p rul-mcp-wasm

rm -rf "$STAGE"
mkdir -p "$STAGE/$NAME" "$STAGE/mcpb/server"
cp target/release/rul-mcp-wasm "$STAGE/$NAME/rul-mcp-wasm"
cp target/wasm32-unknown-unknown/release/rul_mcp_guest.wasm "$STAGE/$NAME/rul_mcp_guest.wasm"
cp README.md CHANGELOG.md "$STAGE/$NAME/"

WASMTIME_VERSION="$(awk '/^name = "wasmtime"$/{f=1} f&&/^version/{gsub(/"/,"",$3); print $3; exit}' Cargo.lock)"
{
    echo "rul-mcp-wasm $VERSION"
    echo "git: $(git rev-parse HEAD)"
    echo "rustc: $(rustc --version)"
    echo "cargo: $(cargo --version)"
    echo "wasmtime: $WASMTIME_VERSION"
    echo "platform: $(uname -srm)"
    echo "built: $(date -u +%Y-%m-%dT%H:%M:%SZ)"
} > "$STAGE/$NAME/PROVENANCE.txt"

tar -czf "$DIST/$NAME.tar.gz" -C "$STAGE" "$NAME"

# MCP Bundle for the registry listing (issue #17): a zip whose
# manifest.json declares the bundled binary as the server entry point.
cp target/release/rul-mcp-wasm "$STAGE/mcpb/server/rul-mcp-wasm"
cp target/wasm32-unknown-unknown/release/rul_mcp_guest.wasm "$STAGE/mcpb/server/rul_mcp_guest.wasm"
cat > "$STAGE/mcpb/manifest.json" <<EOF
{
  "manifest_version": "0.3",
  "name": "rul-mcp-wasm",
  "version": "$VERSION",
  "description": "MCP server running rul programs in a WASM guest: SEARCH and EXECUTE, dual-era MCP.",
  "author": {"name": "AI Kit LLC"},
  "server": {
    "type": "binary",
    "entry_point": "server/rul-mcp-wasm",
    "mcp_config": {
      "command": "\${__dirname}/server/rul-mcp-wasm",
      "args": ["--guest", "\${__dirname}/server/rul_mcp_guest.wasm"],
      "env": {}
    }
  }
}
EOF
(cd "$STAGE/mcpb" && zip -qr "../../rul-mcp-wasm.mcpb" manifest.json server)

(cd "$DIST" && sha256sum "$NAME.tar.gz" rul-mcp-wasm.mcpb > SHA256SUMS)

rm -rf "$STAGE"
echo
echo "artifacts in $DIST/:"
ls -la "$DIST"
cat "$DIST/SHA256SUMS"
