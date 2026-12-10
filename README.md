# rul-mcp-wasm

A compact Rust library + MCP server that exposes **rul** through MCP
with two primitives — **SEARCH** and **EXECUTE** — where rul programs
run **inside a WebAssembly guest** under a real WASM runtime, not
natively.

```
  agent ── MCP stdio JSON-RPC ──► mcp/  (2 meta-tools only)
  agent ── fn_id + f64 frame ───► host/ (registry, SEARCH index, fuel/memory limits)
                                     │ wasmi
                                     ▼
                                  guest/ (rul engine compiled to wasm32:
                                          assemble → CAP_NONE gate → verify → execute)
```

## Why a standalone repo (not a plugin inside rul-lang)

- The rul kernel is **0-dependency** by discipline; a WASM runtime +
  MCP server is a host-layer concern and a large dependency.
- rul's FFI is **import-only** — no callback registration — so an
  in-language plugin model has no mechanism to build on.
- Upstream rul's own MCP only compiles/traces programs on synthetic
  arenas; it has no function registry over caller data and no SEARCH.

Full reasoning, the runtime tradeoff (wasmi now, wasmtime swap path)
and the verify-once caveat: [docs/ADR-001.md](docs/ADR-001.md).
Measured dispatch/search numbers: [docs/BENCH.md](docs/BENCH.md).
Protocol eras and the stateless upgrade (Slice 2):
[docs/ADR-002.md](docs/ADR-002.md).

## The two primitives

- **SEARCH** — `functions.search(query, k)` returns the nearest-k
  registered functions `[{fn_id, name, description, score}]` from a
  deterministic two-signal lexical index (exact token match primary,
  lexical-hashing embedding cosine tiebreak) over names, descriptions,
  tags and program source. Agents never swallow a `tools/list` of
  every function: `tools/list` returns exactly these two meta-tools.
- **EXECUTE** — `functions.execute(fn_id, inputs: [f64])` runs the
  function inside the WASM guest over a flat f64 frame (arena columns
  concatenated; arena lengths are fixed per program) and returns its
  single scalar result plus the registry version.

Registration is a host-library operation (`Host::register_function`):
the guest assembles the `.rls` source, rejects anything that is not
**CAP_NONE** (or carries FFI imports), verifies it with rul's
`verify_program` **once**, and caches it under the assigned `fn_id`.
The Slice-1 server binary pre-registers three sample functions
(`sum_values`, `weighted_sum`, `clamp_sum`) at startup.

## Protocol: dual-era MCP (Slice 2)

The server speaks two eras of MCP over stdio; the era is picked
from the first request (full rules: [docs/ADR-002.md](docs/ADR-002.md)).

- **Modern — revision 2026-07-28, stateless.** No handshake and no
  session. Every request carries `params._meta` with
  `io.modelcontextprotocol/protocolVersion` and
  `io.modelcontextprotocol/clientCapabilities`; results carry the
  server identity in `_meta`, and `tools/list` adds
  `ttlMs` / `cacheScope` cache hints. `ping` no longer exists
  (modern callers get `-32601`); an unsupported declared version
  gets `-32022` with the supported versions in the error data.
- **Legacy — revision 2025-06-18.** The classic
  `initialize` → `notifications/initialized` → `tools/list` /
  `tools/call` flow, unchanged for older clients; `ping` works
  after `initialize`.

Modern flow (discover-first; `_meta` abbreviated):

```
→ {"jsonrpc":"2.0","id":1,"method":"server/discover","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{}}}}
← {"jsonrpc":"2.0","id":1,"result":{"supportedVersions":["2026-07-28","2025-06-18"],"capabilities":{"tools":{}},"serverInfo":{"name":"rul-mcp-wasm","version":"0.1.0"},…}}
→ {"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"_meta":{…as above…},"name":"functions.execute","arguments":{"fn_id":1,"inputs":[1,2,3,4,5,6,7,8,0.5,1.0,1.5,2.0,0.5,1.0,1.5,2.0]}}}
← {"jsonrpc":"2.0","id":2,"result":{"content":[{"type":"text","text":"{\"fn_id\":1,\"result\":50.0,\"registry_version\":3}"}],…}}
```

Legacy flow (initialize-first):

```
→ {"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"legacy-client","version":"0"}}}
← {"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"rul-mcp-wasm","version":"0.1.0"},…}}
→ {"jsonrpc":"2.0","method":"notifications/initialized"}
→ {"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"functions.execute","arguments":{"fn_id":1,"inputs":[…]}}}
```

## Build & run

Prerequisite: the AIKitLLC/rul fork checkout at
`~/workspace/rul-upstream/rul-fork` (branch `ci/wasm-verify`, includes
the wasm32 library support of PR #74 — pristine upstream rul does not
compile for wasm32; see ADR-001 §2).

```sh
# 1. Build the guest module (wasm32-unknown-unknown, release)
scripts/build-guest.sh

# 2. Build + test host and MCP server (tests load the guest built in 1)
export PATH="$HOME/.cargo/bin:$PATH"
cargo test

# 3. Run the MCP server over stdio
cargo run --release -p rul-mcp-wasm -- --guest target/wasm32-unknown-unknown/release/rul_mcp_guest.wasm

# 4. Bench (SEARCH over 1,000 functions; EXECUTE JSON-lane vs fn_id/frame lane)
cargo run --release -p rul-mcp-wasm --bin bench
```

## Layout

| Path | What |
|---|---|
| `guest/` | rul compiled to wasm32; C ABI over linear memory (`guest_register` / `guest_execute` / …), program cache by `fn_id` |
| `host/` | wasmi runtime wrapper, function registry, lexical SEARCH index, EXECUTE dispatch, fuel + memory limits |
| `mcp/` | stdio JSON-RPC MCP server (`functions.search`, `functions.execute`) + bench binary |
| `docs/ADR-001.md` | architecture decisions and tradeoffs |
| `docs/ADR-002.md` | dual-era protocol decisions (stateless 2026-07-28 + legacy) |
| `docs/BENCH.md` | measured Slice-1 numbers + Slice-2 era addendum (regenerated by the bench) |

## Honest limits (Slice 1)

- WASM execute is **slower than native rul** — the win targeted here
  is dispatch overhead (vs JSON/by-name MCP dispatch) plus sandboxing
  and portability, not beating the native engine.
- The guest dependency is a path dependency on a local fork checkout;
  pinning it as a versioned git dependency is still future work
  (Slice 2 was the protocol upgrade — see ADR-002).
- Registration over MCP is not exposed yet (host API + startup samples
  only); the two meta-tools are the whole MCP surface by design.
