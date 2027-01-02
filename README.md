# rul-mcp-wasm

> **Onboard via your AI agent:** Feed [`https://github-atlas.com/onboard.md`](https://github-atlas.com/onboard.md) into Claude Code, Codex, Cursor, or ChatGPT (or view [`rul-mcp-wasm` on Change Atlas](https://github-atlas.com/AIKitLLC/rul-mcp-wasm?utm_source=github)) — it routes you to the right WASM/MCP tool or graph.

A compact Rust library + MCP server that exposes **rul** through MCP
with two primitives — **SEARCH** and **EXECUTE** — where rul programs
run **inside a WebAssembly guest** under a real WASM runtime, not
natively.

```
  agent ── MCP stdio JSON-RPC ──► mcp/  (2 meta-tools only)
  agent ── fn_id + f64 frame ───► host/ (registry, SEARCH index, fuel/memory limits)
                                     │ wasmtime (JIT)
                                     ▼
                                  guest/ (rul engine compiled to wasm32:
                                          assemble → CAP_NONE gate → verify → execute)
```

## Live Hosted MCP `2026-07-28` Showcase

[![Change Atlas](https://github-atlas.com/badge/AIKitLLC/rul-sqlite.svg?style=freshness)](https://github-atlas.com/agents.html?utm_source=github)

See this stateless dual-era MCP pattern running in production on **[Change Atlas (`github-atlas.com`)](https://github-atlas.com/agents.html?utm_source=github)** — zero token required, `server/discover` + `tools/list` + `tools/call` across `115+` public repositories, `463`-repo OSS Ecosystem Compare ([`/compare.html`](https://github-atlas.com/compare.html?utm_source=github)), and Agent Coding Q&A ([`/qa.html`](https://github-atlas.com/qa.html?utm_source=github)). Client configs & verifier: [`AIKitLLC/github-atlas`](https://github.com/AIKitLLC/github-atlas).

## Why a standalone repo (not a plugin inside rul-lang)

- The rul kernel is **0-dependency** by discipline; a WASM runtime +
  MCP server is a host-layer concern and a large dependency.
- rul's FFI is **import-only** — no callback registration — so an
  in-language plugin model has no mechanism to build on.
- Upstream rul's own MCP only compiles/traces programs on synthetic
  arenas; it has no function registry over caller data and no SEARCH.

New here? [docs/TUTORIAL.md](docs/TUTORIAL.md) walks the whole
path step by step — build, demo, your first hand-written pack.
Full reasoning and the Slice-1 architecture baseline:
[docs/ADR-001.md](docs/ADR-001.md).
Measured dispatch/search numbers: [docs/BENCH.md](docs/BENCH.md).
Protocol eras and the stateless upgrade (Slice 2):
[docs/ADR-002.md](docs/ADR-002.md).
Runtime swap to wasmtime + the vendored, pinned rul dependency
(Slice 3): [docs/ADR-003.md](docs/ADR-003.md).

## The three primitives

- **SEARCH** — `functions.search(query, k)` returns the nearest-k
  registered functions `[{fn_id, name, description, score}]` from a
  deterministic two-signal lexical index (exact token match primary,
  lexical-hashing embedding cosine tiebreak) over names, descriptions,
  tags and program source. Agents never swallow a `tools/list` of
  every function: `tools/list` returns only the meta-tools (SEARCH
  and EXECUTE/EXECUTE_BATCH always; REGISTER/UNREGISTER when opted in).
- **EXECUTE** — `functions.execute(fn_id, inputs: [f64])` runs the
  function inside the WASM guest over a flat f64 frame (arena columns
  concatenated; arena lengths are fixed per program) and returns its
  single scalar result plus the registry version.
- **EXECUTE_BATCH** (issue #9) — `functions.execute_batch(calls:
  [{fn_id, inputs}])` runs many EXECUTEs in one round-trip and
  returns `{results, registry_version}`: one entry per call, in
  request order, each `{fn_id, result}` or `{fn_id, error}` — one
  bad item never fails the whole batch. All items run against the
  registry snapshot at batch start, and `registry_version` (that
  snapshot) is reported once. A batch is capped at 64 calls
  (`MAX_BATCH_CALLS`); running one costs O(total frame elements).

Registration goes through one admission path, host or client: the
guest assembles the `.rul` source, rejects anything that is not
**CAP_NONE** (or carries FFI imports), verifies and L1-tile-plans it
**once** via `VerifiedProgram::verify`, and caches the immutable
`Arc<VerifiedProgram>` under the assigned `fn_id` (`verify_ns == 0`
on execute).
The server binary pre-registers three sample functions
(`sum_values`, `weighted_sum`, `clamp_sum`) at startup.

- **EXAMPLES** (issue #19) — `examples/` ships a real function
  pack (`analytics-pack.json`: 9 window-analytics programs —
  mean/variance/stddev/extrema, threshold and token counters) in
  a documented pack format, loaded at startup with
  `--pack examples/analytics-pack.json`, plus a demo client that
  prints the whole discover → search → execute conversation in
  both eras: `python3 examples/demo_client.py`. See
  [examples/README.md](examples/README.md) — including the honest
  note on why there is no median/percentile function (the kernel
  has no lane-permutation op for a sorting network).

- **REGISTER** (opt-in, issue #5 / [docs/ADR-004.md](docs/ADR-004.md)) —
  `functions.register(name, description, tags, source)` and
  `functions.unregister(fn_id)` are exposed only when the server is
  started with `--enable-register`; by default they are absent from
  `tools/list` and not callable, so a publicly reachable deployment
  stays read/execute-only. `registry_version` bumps on every
  successful register and unregister; `fn_id`s are monotonic and
  never reused, so an unregistered id fails EXECUTE with
  `unknown fn_id` forever.

- **PERSISTENCE** (opt-in, issue #6 / [docs/ADR-005.md](docs/ADR-005.md)) —
  with `--registry-file <path>` the registry survives restarts:
  every register/unregister rewrites a JSON snapshot atomically
  (temp file + fsync + rename), so `kill -9` never tears it, and on
  startup the snapshot is restored with every program re-verified
  in the guest under its original `fn_id`. A corrupt snapshot aborts
  startup instead of silently serving an empty registry. Without
  the flag the registry is in-memory only.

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

The repo is **self-contained**: the rul library is vendored under
`vendor/rul`, pinned at upstream Rul v1.3.4 commit
`8cbb4f446a695b0d4310beebbb5e6b20b84698a2` (tag `v1.3.4`, including
upstream `wasm32-unknown-unknown` library support, `.rul` + `.rl`
standardization, and the immutable `VerifiedProgram` verify-once
handle; see `vendor/PROVENANCE.md` and ADR-003 §2). No checkout
outside this tree is needed.
Prerequisite: a Rust toolchain with the `wasm32-unknown-unknown`
target installed.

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
| `host/` | wasmtime runtime wrapper, function registry, lexical SEARCH index, EXECUTE dispatch, fuel + memory limits |
| `mcp/` | stdio JSON-RPC MCP server (`functions.search`, `functions.execute`, `functions.execute_batch`, opt-in `functions.register`/`functions.unregister`) + bench binary |
| `vendor/rul/` | the rul library, vendored + pinned (see `vendor/PROVENANCE.md`) |
| `docs/ADR-001.md` | architecture decisions and tradeoffs |
| `docs/ADR-002.md` | dual-era protocol decisions (stateless 2026-07-28 + legacy) |
| `docs/ADR-003.md` | Slice 3: wasmtime swap + vendored/pinned rul dependency |
| `docs/ADR-004.md` | issue #5: runtime registration over MCP, opt-in and off by default |
| `docs/BENCH.md` | measured Slice-1 numbers + Slice-2 era addendum + Slice-3 runtime-swap addendum (regenerated by the bench) |

## Honest limits (Slice 1)

- WASM execute is **slower than native rul** — the win targeted here
  is dispatch overhead (vs JSON/by-name MCP dispatch) plus sandboxing
  and portability, not beating the native engine.
- The rul dependency is vendored and pinned (Slice 3, ADR-003);
  tracking a newer upstream rev is a deliberate re-vendor following
  `vendor/PROVENANCE.md`, not an automatic update.
- Registration over MCP is opt-in (`--enable-register`, ADR-004);
  registry persistence is likewise opt-in (`--registry-file`,
  ADR-005) and off by default.

## More from AI Kit

- [Game & Product Design Skills](https://aikitllc.github.io/game-product-design-skills/) — searchable game design, economy, UX and polish catalogs your AI coding agent can query before it builds. Install: `npx skills add AIKitLLC/game-product-design-skills`.
