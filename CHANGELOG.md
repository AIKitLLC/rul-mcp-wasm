# Changelog

All notable changes to rul-mcp-wasm. Format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/); versions
follow [SemVer](https://semver.org/). The version in this file must
match `SERVER_VERSION` in `mcp/src/lib.rs` and `server.json` —
`tools/release_check.py` is the gate that enforces it.

## [Unreleased]

### Changed

- **Rul engine refresh (`e63c76b5` → `8cbb4f44`, `v1.3.4`).** Refreshed
  vendored `vendor/rul` to the official `rul-lang/rul` `v1.3.4` release
  (`8cbb4f446a695b0d4310beebbb5e6b20b84698a2`), picking up fused
  `>=`/`<=`/`<` predicates (`#132`), faster `stdlib/json_tape.rul` hot
  paths (`#146`) and zoned/unzoned conditional sums that are bit-identical
  (`#154`). An unzoned conditional sum over more than 1,024 elements can
  differ from `v1.3.3` where summation order matters.

- **Rul engine refresh (`bd5af990` → `e63c76b5`, `v1.3.3`).** Refreshed
  vendored `vendor/rul` to official upstream `rul-lang/rul` `main`
  (`e63c76b5af0c539a3f598c9ca81a812d28ad1fe4`), picking up `#114`–`#128`
  including Gap E `TileDecodeProvider` (`#115`), decompile numeric output fix
  (`#117`), `rul-mcp` protocol negotiation / `server/discover` (`#121`),
  `SysConnect` `-EINPROGRESS` (`#120`), x86_64 bulk u8 copy trap parity
  (`#126`), and verifier inherited-lease write check (`#127`).

- **Rul engine refresh (`1ea5e162` → `bd5af990`).** Refreshed vendored
  `vendor/rul` to latest upstream `rul-lang/rul` `main`
  (`bd5af9906d32abcb6c21cfef3bcbdf03f9902278`), picking up multi-column
  NaN-aware `ArenaZoneMap` pruning (PR #99), segmented group-by over
  sorted keys with `-0.0`/NaN polish (`stdlib/group_by.rul`, PR #101/#105;
  17 embedded stdlib modules), pair-emitting hash join + constant-set
  membership (PR #107/#113), opt-in per-tile Bloom filters for `CmpEq`
  pruning (PR #108), transpiler import/export name preservation (PR #110),
  and OpenSSL TLS error-queue draining.

### Fixed

- **JSON-RPC 2.0 conformance & `functions.search` `k` validation (issue #25).**
  Requests without an `id` member are now treated as JSON-RPC 2.0 §4.1
  notifications (no response line; HTTP 202); missing or non-`"2.0"`
  `jsonrpc` and missing/non-string `method` now return `-32600 Invalid Request`;
  `functions.search` strictly validates `k` as an integer `>= 1` per its
  inputSchema (`-32602` on `0`, negative, float, string, bool, or `null`).
- **Batch snapshot isolation under concurrent mutations (issue #26).**
  Added `Host::batch_snapshot()` (`RegistryBatchGuard`) so
  `functions.execute_batch` holds the registry read lock for the entire
  batch, guaranteeing every item observes the exact start-snapshot
  `registry_version` even under concurrent HTTP `--enable-register`
  registrations/unregistrations.

## [0.1.0] — pending publication

First public release. Publication (git tag `v0.1.0` + GitHub Release
with prebuilt artifacts and SHA-256 checksums, built by
`.github/workflows/release.yml` via `tools/package_release.sh`) is
prepared in-repo and awaits the owner's GO to tag and publish.

### Added

- **Core server (Slices 1–3).** MCP server exposing rul through two
  meta-tools — `functions.search` (SEARCH) and `functions.execute`
  (EXECUTE) — where rul programs run inside a WebAssembly guest under
  wasmtime, not natively. Vendored rul pinned at
  `1ea5e16257e304383fa7b3463037b6bde48da723` (`rul 1.3.1` GA, upstream
  `main` / tag `v1.3.1`; see `vendor/PROVENANCE.md`). Architecture:
  ADR-001 (standalone repo), ADR-003 (wasmtime runtime swap).
- **Dual-era protocol (Slice 2, ADR-002).** Modern stateless revision
  2026-07-28 (`server/discover`, per-request `_meta`, `serverInfo` in
  result `_meta`, `ttlMs`/`cacheScope` hints) and legacy revision
  2025-06-18 (`initialize` flow), selected from the first request.
- **CI (issue #1).** GitHub Actions: fmt, clippy `-D warnings`, tests,
  and the wasm32 guest build.
- **Adversarial robustness (issue #2).** Line cap, UTF-8 survival,
  `-32600` on malformed requests, `fn_id` range checks, non-finite
  result handling at the MCP layer.
- **Fuel & memory limits (issue #3).** Runaway programs trap cleanly
  on a named trap surface; the server survives and keeps serving.
- **Sandbox invariant (issue #4).** Guest module imports stay empty;
  CAP_NONE fuzz on the register path against a native oracle.
- **Runtime registration (issue #5, ADR-004).** Opt-in
  `functions.register` / `functions.unregister` (`--enable-register`),
  monotonic never-reused `fn_id`s.
- **Registry persistence (issue #6, ADR-005).** `--registry-file`
  snapshot on every mutation (temp + fsync + rename, `kill -9` safe),
  re-verified restore on startup.
- **Precompile cache (issue #7, ADR-006).** wasmtime precompile cache
  keyed by guest hash + runtime version + target; corrupt/stale
  entries fall back to a full compile.
- **Binary turbo lane (issue #8, ADR-007).** Length-prefixed frames
  over TCP loopback for EXECUTE — no JSON in the hot path.
- **Batch execute (issue #9).** `functions.execute_batch`: many calls,
  one round-trip, per-item outcomes, snapshot `registry_version`,
  capped at 64 calls.
- **Streamable HTTP transport (issue #10, ADR-008).** POST-only
  stateless `/mcp`, shared handler with the stdio lane.
- **HTTP auth (issue #11, ADR-009).** OAuth 2.1 resource server:
  HS256 JWT validation, RFC 9728 protected-resource metadata,
  RFC 8707 audience, RFC 9207 issuer, scope-gated tools.
- **Frame v2 (issue #12, ADR-010).** Multiple named arenas in, typed
  scalar|column results out on the binary lane; SEARCH arena/result
  schema.
- **Head-to-head bench (issue #13).** Measured comparison against the
  real TurboMCP-WASM (turbomcp 3.7.3) at 1k/100k arena sizes;
  see `docs/BENCH.md`.
- **SEARCH quality harness (issue #15).** 805 labelled queries over a
  1,000-function registry; baseline recall@1/@5 = 1.0000, locked as a
  gate test before any ranking change.
- **Concurrent EXECUTE (issue #16, ADR-011).** Guest instance pool —
  N guests, shared registry `RwLock`, replicated admission,
  thread-safe Host API, threaded HTTP/binary transports.
- **Rul v1.3.1 GA & true verify-once execution (issue #14, PR #23).**
  Refreshed vendored rul to official upstream `v1.3.1` GA
  (`1ea5e16257e304383fa7b3463037b6bde48da723`), adopted
  `Arc<VerifiedProgram>` in `guest_register` / `guest_execute`
  (`verify_ns == 0` on execute with O(1) handle clone for trap
  survival), budgeted guest instantiation inside `REGISTER_FUEL`, and
  standardized `.rul` terminology across the workspace.
- **Gate-as-tooling.** `tools/verify.sh` (one-command gate),
  `tools/dogfood.py` (the real server driven over stdio as an MCP
  client, exact-equality vs native), `tools/bench_gate.py` (medians
  vs `docs/bench-baseline.json`), `tools/release_check.py` and
  `tools/package_release.sh` (issues #17/#18).

### Known limitations

- Prebuilt artifacts are linux/x86_64 only (the CI matrix makes other
  targets cheap to add later).
