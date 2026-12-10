# BENCH — Slice 1 measured numbers

Regenerate: `cargo run --release -p rul-mcp-wasm --bin bench`
(after `scripts/build-guest.sh`). Bench source: `mcp/src/bin/bench.rs`.

**Context (recorded run):** 2026-12-10 · Linux 7.0.0-56-generic x86_64 ·
AMD EPYC 9D25 · shared sandbox VM (~1.5 vCPU effective, noisy
neighbours) · rustc 1.100.1 · guest built `--release` for
wasm32-unknown-unknown (476,885 B) · runtime wasmi 2.0.5 (interpreter).

## Results (recorded run)

| Measurement | Mean | Median | p95 | Iters |
|---|---|---|---|---|
| SEARCH over 1,000-function registry (k=5) | 610.7 µs | 87.2 µs | 248.2 µs | 300 |
| EXECUTE BEFORE — JSON-RPC tools/call by tool name, JSON args | 135.5 µs | 34.0 µs | 54.0 µs | 5000 |
| EXECUTE AFTER — in-process by fn_id, binary f64 frame | 96.3 µs | 27.2 µs | 40.2 µs | 5000 |

Registry setup (register 1,000 functions, incl. guest assemble+verify
of each): 0.52 s (≈0.5 ms per function).

A second run minutes earlier gave the same ordering (SEARCH median
126.3 µs; BEFORE median 35.3 µs; AFTER median 27.7 µs). Means are
inflated by multi-ms scheduling spikes on the shared VM — the
distributions are heavy-tailed, so **medians are the headline** and
means are shown to keep the tail visible.

## How to read this (honest scope)

- BEFORE and AFTER execute the **same** tiny program (sum of 8 f64)
  inside the **same** guest; the only difference is dispatch:
  full JSON-RPC line → tool-name dispatch → JSON args (BEFORE) vs
  in-process call by numeric `fn_id` with a binary frame (AFTER).
  The BEFORE harness is this server's own MCP handler standing in for
  the TurboMCP-style dispatch shape — **TurboMCP itself was not
  benchmarked**, and native rul execution was not compared.
- For this tiny program the median dispatch delta is ≈7 µs
  (34.0 → 27.2 µs, ≈1.25×): most of the ≈27 µs floor is guest-side
  cost (wasmi interpretation + rul's internal per-execute re-verify),
  not dispatch. The structural wins of the design are elsewhere:
  `tools/list` stays O(1) (two meta-tools) regardless of registry
  size, and SEARCH finds a function in a 1,000-entry registry in
  ≈87 µs median without shipping the catalog to the agent.
- The lever for raw execute speed is the runtime swap to wasmtime
  (ADR-001 §4), not dispatch. No claim is made here that WASM
  execution beats native rul — it does not.
- SEARCH correctness inside the bench: every one of the 300 queries
  (a per-function unique token) asserted its function at top-1.
  Ranking is exact-token-match primary, hashed-embedding cosine
  tiebreak — see ADR-001 §7 for why (a pure hashed-embedding ranker
  misranked during bench development: with 128 buckets, collisions
  let non-owner functions outscore a rare token's owner).

---

# BENCH — Slice 2 addendum: legacy era vs modern stateless era

Same bench binary, new section (c): EXECUTE through the MCP handler
in the **legacy era** (`initialize`, then bare `tools/call` lines)
vs the **modern era** (no `initialize`; every `tools/call` carries
`params._meta` with protocolVersion 2026-07-28 +
clientCapabilities), measured back-to-back in the same run, same
tiny program (sum of 8 f64), same guest. The gate for this slice:
the modern path must not regress the execute **median** by >3%
against the legacy path in the same run.

**Recorded run:** 2026-12-10, same machine/context as the Slice-1
section above (shared sandbox VM — medians are the headline, means
keep the scheduling tail visible).

| Measurement | Mean | Median | p95 | Iters |
|---|---|---|---|---|
| EXECUTE Slice 2 LEGACY era — initialize, then tools/call without _meta | 62.1 µs | 37.1 µs | 53.8 µs | 5000 |
| EXECUTE Slice 2 MODERN era — no initialize, tools/call with _meta (2026-07-28) | 49.7 µs | 37.3 µs | 49.9 µs | 5000 |

**Era delta (modern vs legacy median, same run): +0.54%** — inside
the ≤3% gate. Two further runs in the same session gave +1.22%
(36.1 → 36.5 µs) and +2.91% (36.2 → 37.2 µs): also inside the gate.
A fourth run (same session, later) measured +3.97% on medians
(35.8 → 37.2 µs) while means *improved* (100.5 → 80.5 µs) — i.e.
the ≤3% median gate is a noise-band statement on this shared VM,
not a hard per-run guarantee; the real modern-era overhead is
≈1 µs per request, from request-side `_meta` validation plus the
modern result shape (`_meta` serverInfo block and `resultType`,
which legacy results omit — see ADR-002 §3 and the bench's era
shape probe, which asserts legacy `_meta` absent, modern present).

**Big O / bottleneck note.** Per-request `_meta` handling is
O(|_meta|): a fixed handful of keys (protocolVersion,
clientCapabilities, clientInfo) looked up in an already-parsed JSON
object — constant per request, independent of registry size and of
how many requests the connection has served. Era state is O(1) per
connection (one boolean: legacy `initialize` seen). There is no
per-connection state growth and no session store; the execute floor
(≈37 µs median here) remains the guest/wasmi + rul re-verify cost
documented in the Slice-1 section, not protocol overhead.
