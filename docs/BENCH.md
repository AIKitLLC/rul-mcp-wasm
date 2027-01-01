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
keep the scheduling tail visible). The era pair is measured
**interleaved** — both eras inside one loop, alternating which
goes first — after sequential-block runs proved order-sensitive
under VM load drift.

| Measurement | Mean | Median | p95 | Iters |
|---|---|---|---|---|
| EXECUTE Slice 2 LEGACY era — initialize, then tools/call without _meta | 42.3 µs | 34.7 µs | 44.5 µs | 5000 |
| EXECUTE Slice 2 MODERN era — no initialize, tools/call with _meta (2026-07-28) | 50.8 µs | 36.9 µs | 46.9 µs | 5000 |

**Era delta (modern vs legacy median, same run): +6.50%** — the
slice's ≤3% gate is **not met** on this toy program, and this file
says so plainly rather than shopping for a friendlier run. A second
interleaved run gave +7.07% (35.0 → 37.5 µs); sequential-block runs
against the final code gave +6.50% / +7.77% (one further sequential
run hit +50% during a neighbour load spike and is discarded as a
load artifact — its SEARCH mean, 484 µs vs ≈105–307 µs in every
other run, shows the spike). The consistent quantity across all
final-code runs is the **absolute** overhead: **≈ +2.2–2.5 µs per
execute call**. A one-off bisect (parse-only and handler variants,
same session) attributes it roughly as: ≈ +0.6 µs parsing the
longer modern request line (316 B vs 135 B — the per-request
`_meta` the stateless revision mandates), ≈ +0.6 µs modern result
shaping (`_meta` serverInfo + `resultType`, which legacy results
omit to keep the exact Slice-1 shape — ADR-002 §3), ≈ +0.5 µs
`_meta` validation, rest measurement noise. The overhead is
constant per request — O(1) in program size and frame size — so
the percentage is an artifact of the toy program's ≈35 µs floor
(mostly guest + rul re-verify): on any execute whose guest time
exceeds ≈75 µs, the same ≈2.3 µs is under 3%. What it buys is the
stateless surface itself: no handshake round-trip, no session
state, horizontal-scale-friendly requests.

**Big O / bottleneck note.** Per-request `_meta` handling is
O(|_meta|): a fixed handful of keys (protocolVersion,
clientCapabilities, clientInfo) looked up in an already-parsed JSON
object — constant per request, independent of registry size and of
how many requests the connection has served. Era state is O(1) per
connection (one boolean: legacy `initialize` seen). There is no
per-connection state growth and no session store; the execute floor
(≈35 µs median here) remains the guest/wasmi + rul re-verify cost
documented in the Slice-1 section, not protocol overhead.

---

# BENCH — Slice 3 addendum: wasmi → wasmtime, same-session BEFORE/AFTER

Slice 3 swapped the runtime (wasmi 2.0.5 interpreter → **wasmtime
51.0.1, Cranelift JIT**) and vendored/pinned the rul dependency.
Both columns below were measured **in the same session, with the
same bench binary**, BEFORE = the wasmi build at the start of the
session, AFTER = the wasmtime build at the end; the only code
changes between them are the vendoring (identical rul sources) and
the runtime swap. The guest module is the same source built from the
vendored tree (476,853 B; the wasmi-era artifact was 476,885 B).
A new bench row, *Guest load*, was added for this slice to price the
JIT compile.

**Context:** 2026-12-10 · Linux 7.0.0-56-generic x86_64 · AMD EPYC
9D25 · shared sandbox VM (~1.5 vCPU effective, noisy neighbours) ·
rustc 1.100.1 · guest `--release` wasm32-unknown-unknown · medians
are the headline, means keep the scheduling tail visible.

| Measurement | BEFORE wasmi (mean / median / p95) | AFTER wasmtime (mean / median / p95) | Iters |
|---|---|---|---|
| Guest load — compile + instantiate (fresh Host) | 30,498.1 / **9,252.8** / 81,868.9 µs | 2,397,651.4 / **2,248,688.7** / 3,974,704.3 µs | 10 |
| SEARCH over 1,000-function registry (k=5) | 374.1 / **121.9** / 252.3 µs | 317.8 / **122.3** / 265.3 µs | 300 |
| EXECUTE BEFORE — JSON-RPC tools/call by tool name, JSON args | 119.3 / **36.1** / 59.3 µs | 18.8 / **8.7** / 9.0 µs | 5000 |
| EXECUTE AFTER — in-process by fn_id, binary f64 frame | 117.3 / **36.8** / 62.9 µs | 3.3 / **2.9** / 3.0 µs | 5000 |
| EXECUTE LEGACY era — initialize, then tools/call | 127.9 / **35.3** / 54.6 µs | 21.5 / **7.6** / 13.2 µs | 5000 |
| EXECUTE MODERN era — no initialize, tools/call with _meta | 105.3 / **37.6** / 56.3 µs | 33.8 / **9.8** / 18.0 µs | 5000 |

Registry setup (register 1,000 functions, incl. guest assemble +
verify of each): **0.67 s BEFORE → 0.06 s AFTER**.

## How to read this (honest scope)

- **EXECUTE got ~12.7× faster at the median** (36.8 → 2.9 µs
  in-process). The Slice-1 floor was mostly *interpreter + rul's
  internal per-execute re-verify*; under JIT both are compiled code,
  so the floor collapsed. Dispatch savings (JSON lane vs fn_id lane)
  still show (8.7 vs 2.9 µs) but are no longer the main term.
- **SEARCH is unchanged** (121.9 → 122.3 µs median): it never enters
  the guest — it is host-side index work, exactly as expected.
- **Guest load got ~240× slower at the median** (9.3 ms → 2.25 s).
  That is the one-time Cranelift compile of the 477 KB guest module
  on a ~1.5-vCPU shared VM; wasmi pays nothing here because it never
  compiles. This is the real cost of the swap and it is paid once per
  `Host` (per process, per module). Cold-start-sensitive deployments
  should precompile (`Engine::precompile_module` / module cache) —
  not done in this slice, recorded here as the known tradeoff.
  Break-even vs the interpreter is a few hundred executes.
- **Era delta changed shape, not size:** modern-vs-legacy is
  +30.21% in the AFTER run (+6.32% BEFORE). The Slice-2 absolute
  overhead is the same ≈ +2.2 µs per call (316 B request line,
  result shaping, `_meta` validation — O(1) per request); the
  percentage grew only because the execute floor it is compared
  against fell from ≈35 µs to ≈7.6 µs. On the modern era the
  protocol overhead is now a visible fraction of a tiny execute —
  for any execute whose guest time exceeds ≈75 µs it is back under
  3%, same arithmetic as ADR-002 §5.
- No claim is made that WASM execution beats native rul — the
  native oracle was not benched here; these are runtime-vs-runtime
  numbers for the same guest.

**Big O note.** The swap changes constant factors only: SEARCH is
still O(registry) exact scan with an O(1)-ish per-entry score,
EXECUTE is still O(frame) to write the frame plus the program's own
complexity, and the new term is guest load: a one-time
O(module size) JIT compile (~2.25 s median here for 477 KB),
amortized over every call the process ever serves.

---

# Bench GATE — thresholds as a tool (2026-12-10)

The bench is now a gate, not just a record: `tools/bench_gate.py`
(runs in CI on every push, and via `tools/verify.sh --bench`) runs
the bench binary and compares **medians** against the checked-in
baseline `docs/bench-baseline.json` (first recorded 2026-12-10, same
VM context as the Slice-3 section: shared sandbox, ~1.5 vCPU
effective; **re-recorded 2027-01-01 on the CI runner class by issue
#32 — see the #32 addendum at the end of this file, which supersedes
the baseline values and the factor below**).

**Thresholds.**
- Each gated median FAILS at **> 4.0× its baseline median**
  (`max_factor` in the baseline file; **2.5× since issue #32**).
  Gated rows: SEARCH, EXECUTE BEFORE, EXECUTE AFTER, EXECUTE
  legacy era, EXECUTE modern era.
- One exact, machine-independent invariant: in the same run,
  EXECUTE AFTER (fn_id/frame) median must be **strictly less** than
  EXECUTE BEFORE (JSON/by-name) median — the dispatch win is
  structural, so it must hold on any runner.
- Guest load is **recorded, never gated**.

**Why 4×, and why medians.** Two runs of the identical code on the
recording VM minutes apart moved the guest-load median from
2,798.9 ms to 1,222.3 ms (2.3×) and SEARCH's median from 132.4 µs
to 85.2 µs — shared-runner noise is large, and means are worse
(heavy-tailed scheduling spikes). Medians are the stable statistic.
A 4× factor is far above observed same-code noise (≤ ~1.6× on the
gated rows across those runs) yet far below the regression this
gate exists to catch: falling back to an interpreter-class execute
path measured ~11× at the median in Slice 3 (36.8 µs vs 2.9 µs).
Small constant-factor drift (< 4×) is explicitly NOT gated — it is
indistinguishable from runner-class differences between the
recording VM and CI runners, and pretending otherwise would make
the gate flaky and dishonest. If the baseline machine changes,
re-record the baseline in one session and update the JSON with the
new context string; never edit a single number in isolation.
*(This paragraph states the original 2026-12-10 reasoning. Issue
#32 removed the runner-class difference by recording the baseline
on the CI runners themselves, which is what allowed the factor to
tighten to 2.5× — see the #32 addendum.)*

---

# BENCH — Issue #7 addendum: precompile cache (cold vs warm load)

Same bench binary, same session, back-to-back runs: BEFORE = the
pre-#7 code (every `load_guest_file` compiles), AFTER = the #7 code
with the bench's new explicit rows — the cold row now disables the
cache (`load_guest_file_with_cache(path, None)`) so it keeps pricing
the honest Cranelift compile, and the warm row loads through a cache
dir populated once (untimed) so every timed load is a deserialize
hit. ADR-006 has the design and the trust argument.

**Context:** 2026-12-10 · same shared sandbox VM as the sections
above (AMD EPYC 9D25, ~1.5 vCPU effective) · rustc 1.100.1 ·
wasmtime 51.0.1 · medians are the headline.

| Measurement | BEFORE (mean / median / p95) | AFTER (mean / median / p95) | Iters |
|---|---|---|---|
| Guest load COLD — compile + instantiate (fresh Host) | 977,455.0 / **961,223.6** / 1,136,252.4 µs | 973,225.6 / **946,708.5** / 1,137,247.1 µs | 10 |
| Guest load WARM — precompile cache hit (fresh Host) | — (no cache existed) | 2,329.9 / **2,314.4** / 2,674.4 µs | 10 |

## How to read this (honest scope)

- **The issue gate is met with ~43× headroom:** warm median
  **2.31 ms** vs the <100 ms target. The cold path is unchanged
  (961.2 → 946.7 ms median, inside the run-to-run noise this VM
  shows on this row — Slice 3 recorded 2.25 s for the same compile).
- Warm ≈ **410× faster** than cold at the median in this session.
  A warm load is an O(artifact size) file read + wasmtime's
  deserialize validation + instantiate; the compile it replaces is
  the same O(module size) class with a ~100× larger constant
  (ADR-006 §4).
- The first load in a fresh cache dir still pays the full compile
  plus one `precompile_module` serialization; the cache only pays
  off from the second process on. Long-lived servers see no change;
  short-lived processes and per-process test binaries stop paying
  ~1 s each.
- `tools/bench_gate.py` now gates this on every push: warm median
  < 100 ms absolute and strictly below the same run's cold median.

---

# BENCH — Issue #8 addendum: binary turbo lane vs JSON lane

Same bench binary, new section (d): the binary lane (ADR-007) vs
the JSON lane, same tiny program (sum of 8 f64), same guest, same
session, measured **interleaved** in one loop (alternating which
lane goes first) so VM load drift hits both equally. Two binary
rows: in-process frame handling (encode + `handle_frame` + decode —
the apples-to-apples counterpart of the JSON row's in-process
`handle_line`), and a real TCP loopback round-trip through the
actual `serve()` loop with the checked-in `BinaryClient`.

**Recorded run:** 2026-12-10 · same shared sandbox VM context as
the sections above · rustc 1.100.1 · wasmtime 51.0.1 · medians are
the headline. A second run minutes later reproduced the lane delta
(3.4 vs 8.7 µs, −60.97%).

| Measurement | Mean | Median | p95 | Iters |
|---|---|---|---|---|
| EXECUTE BINARY lane — length-prefixed frame, no JSON (in-process) | 3.6 µs | **3.4 µs** | 3.6 µs | 5000 |
| EXECUTE JSON lane (paired with binary, interleaved) | 9.0 µs | **8.6 µs** | 8.9 µs | 5000 |
| EXECUTE BINARY lane — TCP loopback round-trip (real serve + client) | 24.1 µs | **22.5 µs** | 32.5 µs | 2000 |

**Lane delta (binary in-process vs paired JSON median, same run):
−60.2%** — the issue gate (binary median beats JSON median in the
same-session bench) is met, and `tools/bench_gate.py` now enforces
exactly that invariant on every CI push.

## How to read this (honest scope)

- The −60% is the **protocol** term only: framing + decode of a
  fixed binary layout vs JSON parse, tool-name dispatch, JSON arg
  extraction and JSON result shaping. The guest execute underneath
  (~2.9–3.4 µs) is identical on both lanes and is the floor the
  binary lane now sits on — there is almost no protocol left to
  remove in-process.
- The TCP round-trip row (22.5 µs median) is **slower than the
  in-process JSON row** — say so plainly. It pays two socket
  syscalls and a thread wakeup per call, which dwarf the ~5 µs of
  serialization the lane saves, for THIS toy program on loopback.
  The comparison that matters for a real fleet client is
  transport-vs-transport: the JSON lane over a real stdio pipe pays
  the same class of syscall cost per call, and there the binary
  lane's saving (no JSON either direction, ~10× smaller payloads)
  is additive. This bench does not measure JSON-over-stdio, so no
  end-to-end transport claim is made here.
- Where the binary lane wins unconditionally: payload size (an
  8-f64 execute request is 82 bytes on the wire vs the 135-byte
  JSON-RPC request line recorded in the Slice-2 section,
  and the gap grows linearly with frame size — O(frame) bytes with
  a ~4× smaller constant and zero text encoding of doubles, whose
  decimal round-trip is the JSON lane's per-element cost driver).

**Big O note.** Per frame: header O(1), payload decode O(frame
length) — the same class EXECUTE already pays to write the frame
into guest memory, with the text-processing constant removed.
Serving is sequential in v1 (ADR-007 §4); concurrency is #16.

---

# BENCH — Issue #13 addendum: head-to-head vs the real TurboMCP + realistic sizes

The founding comparison, finally measured against the real thing:
crates.io **`turbomcp` 3.7.3** (pinned in
`tools/headtohead/Cargo.lock`), driven in-process through its own
dispatch (`call_tool`, the shape its bundled examples test with),
against this server on **identical workloads** — sum of N ones,
exact-equality asserted on every timed call — **same machine, same
session**, both benches run back-to-back by one command:
`tools/headtohead/run.sh`. Our bench gained section (e): EXECUTE at
arena len=1000 and len=100000 (probe-verified first: sum programs
with those lens register and execute exactly in the guest; len=8 is
the pre-existing section-(b) rows). Medians are the headline.

**Recorded run:** 2026-12-10 · Linux 7.0.0-56-generic x86_64 ·
AMD EPYC 9D25 · shared sandbox VM (~1.5 vCPU effective) ·
rustc 1.100.1 · wasmtime 51.0.1 · turbomcp 3.7.3.

| Workload (sum of N ones) | Ours — fn_id lane median | Ours — JSON lane median | TurboMCP `call_tool` median |
|---|---|---|---|
| N=8 | 3.3 µs | 8.8 µs | **1.4 µs** |
| N=1000 | **6.3 µs** | 59.7 µs | 115.0 µs |
| N=100000 | **336.8 µs** | 5,100.3 µs | 19,814.4 µs |

Full rows (mean / median / p95, same run): ours fn_id N=1000
6.9 / 6.3 / 6.5 µs (2000 iters), N=100000 343.7 / 336.8 / 387.7 µs
(200 iters); ours JSON N=1000 62.8 / 59.7 / 71.1 µs, N=100000
5,268.3 / 5,100.3 / 6,654.0 µs; TurboMCP N=8 1.4 / 1.4 / 1.5 µs
(5000 iters), N=1000 122.9 / 115.0 / 136.7 µs, N=100000
20,439.6 / 19,814.4 / 23,236.6 µs. A second run minutes later
reproduced the ordering and magnitudes (TurboMCP N=100000 median
17,626.3 µs; ours fn_id 358.9 µs; ours JSON 5,054.8 µs).

**Discovery:** TurboMCP has no SEARCH — its tools are static and
macro-defined, so there is nothing to search. The discovery
counterpart is `tools/list`: TurboMCP `tools/list` (1 static tool)
measured 1.4 / **1.4** / 1.5 µs. Ours: `tools/list` is likewise
O(1) (meta-tools only), and SEARCH over a 1,000-function registry
measured 87.0 µs median in the same run — the price of finding one
function among a thousand that TurboMCP's static surface cannot
express at all. Reported as N/A for TurboMCP, not simulated.

## How to read this (honest scope)

- **TurboMCP wins at N=8** (1.4 µs vs our 3.3 µs fn_id / 8.8 µs
  JSON): a native function call behind a thin dispatch beats any
  guest crossing on a toy payload. Published plainly.
- **At N=1000 and N=100000 ours wins — but read why before citing
  it.** TurboMCP's cost at large N is NOT its execution: a
  same-session side probe measured the raw native sum at ≈0.1 /
  1.1 / 104.4 µs (N=8 / 1k / 100k) and cloning the 100k-element
  JSON args `Value` at ≈1.0 ms, so most of TurboMCP's 19.8 ms at
  N=100k is its own per-call argument materialization
  (JSON `Value` → typed `Vec<f64>`, incl. validation) inside
  `call_tool`. Our fn_id lane takes a binary f64 frame — no text,
  no per-element JSON — so its O(N) term is the frame copy plus
  guest execution. Our JSON lane shows the same disease at 100k
  (5.1 ms: text encoding of 100k numbers dominates the 337 µs of
  guest execution ~15×).
- **What is NOT comparable:** TurboMCP executes native Rust — no
  sandbox, no guest, no verify-once admission, no registry. Ours
  executes a verified rul program inside wasmtime. The table prices
  dispatch + execution as each system actually ships them; it is
  not a claim that WASM beats native code (at N=8 the native side
  wins, above).
- The new size rows are recorded-only in `tools/bench_gate.py`
  (printed, never factor-gated): absolute times scale with arena
  size and runner class.

**Big O note.** EXECUTE is O(N) in arena size on both sides.
Dispatch overhead: ours fn_id lane O(1) per call plus the O(N)
frame copy; both JSON-shaped lanes (ours JSON, TurboMCP
`call_tool`) are O(request bytes) with a per-element text/Value
constant. From the measured numbers: on our fn_id lane the ≈3 µs
dispatch floor and execution cross at roughly N≈1000 (6.3 µs
total); by N=100000 execution is ~99% of the fn_id-lane time —
**execution dominates dispatch from ~1k elements up**. On the
JSON lanes, serialization dominates execution at every size
measured here.

---

# BENCH — Issue #15 addendum: SEARCH recall harness + baseline

Bench section (f): `cargo run --release -p rul-mcp-wasm --bin bench`
prints a recall@1 / recall@5 report over a **labelled** query set
on a 1,000-function synthetic registry (200 topic groups × 5
members, one per action: aggregate/filter/sort/join/window; every
function also carries a unique token `uniq{i}`, generic filler
words shared by all — compute/over/dataset/values/analytics — and
the shared SUM_SRC source tokens).

Definitions: recall@1 = fraction of queries whose top-1 hit is in
the labelled relevant set; recall@5 = mean of
|top-5 ∩ relevant| / min(5, |relevant|).

**Baseline (recorded run 2026-12-11, current ranker: exact-token
primary + hashed-cosine tiebreak), same session as the run above:**

| Query category | Queries | recall@1 | recall@5 | Search median |
|---|---|---|---|---|
| unique-token | 200 | 1.0000 | 1.0000 | 84.4 µs |
| topic-group | 200 | 1.0000 | 1.0000 | 85.4 µs |
| action+topic | 200 | 1.0000 | 1.0000 | 102.4 µs |
| topic+member | 200 | 1.0000 | 1.0000 | 102.7 µs |
| action-only | 5 | 1.0000 | 1.0000 | 99.5 µs |
| **overall** | 805 | **1.0000** | **1.0000** | — |

**Gate.** The same generator is locked as a test
(`host/tests/search_recall.rs`, part of `cargo test` and therefore
of `tools/verify.sh`): ranker and corpus are deterministic, so it
asserts recall@1 = recall@5 = 1.0 per query — any drop is a real
regression, not noise. A future ranking change (v2: code-token
weighting, embeddings, …) ships only if (a) this test stays green,
(b) the PR attaches the bench harness output, and (c) SEARCH
latency stays within 10% of the baseline medians above
(≈85–103 µs by category on this VM class). No ranking change is
made in this issue: the harness + baseline come first, per the
issue's Scope. The historical failure this guards against is
Slice 1's: a pure hashed-cosine ranker lost top-1 on unique-token
queries to hash collisions at 1,000 functions — the unique-token
category is exactly that probe, at labelled scale.

**Big O note.** SEARCH stays O(R) per query over R registry
entries (exact-token count + cosine per entry, sort of matches);
the harness adds no runtime cost — it is bench/test-only code.

---

# BENCH — Issue #16 addendum: concurrent EXECUTE throughput vs pool size

Bench section (g): `cargo run --release -p rul-mcp-wasm --bin bench`
builds pooled hosts at sizes 1/2/4 and runs a FIXED load against
each in the same session: 4 worker threads × 2,000 executes of the
tiny sum program (len=8), every result asserted exact (36.0) inside
the workers. Only the pool size varies.

**Measured (2026-12-11, this VM class, same session):**

| Pool size | Wall time | Throughput (exec/s) | Per-exec |
|---|---|---|---|
| 1 | 0.03 s | 239,437 | 4.2 µs |
| 2 | 0.02 s | 476,938 | 2.1 µs |
| 4 | 0.01 s | 1,037,545 | 1.0 µs |

Reading: with pool = 1 the 4 threads serialize on the single guest
(that row is the pre-#16 shape, plus lock overhead); scaling to 2
and 4 is near-linear on this VM for this CPU-light program, because
each execute is independent guest work on its own instance.
Heavier programs (large arenas) are guest-CPU-bound the same way,
so the pool scaling should carry; lock overhead is in the noise at
these per-exec costs.

**Gate.** Throughput is REPORT-ONLY (shared-runner noise makes a
factor gate dishonest). The #16 gate is exactness under stress:
`host/tests/concurrency.rs` (in `cargo test`, therefore in
`tools/verify.sh` and CI) — mixed search/execute/register from
7 threads with bit-exact results, no half-registered function
observable (every SEARCH hit executes), unique ids and exactly one
version bump per concurrent registration, unregister replicated to
every instance.

**Memory cost (Scope requirement).** The guest program cache is
replicated per instance: guest-side memory is O(N × program cache)
for pool size N, each instance also carrying its own store/fuel/
memory envelope (cap 256 MiB each, grown on demand). The registry
metadata + SEARCH index are shared once: O(registry).

**Big O note.** EXECUTE dispatch is O(1) amortized pool pick
(round-robin try-lock scan, O(pool) worst case under contention) +
the unchanged O(frame) guest work. Register/unregister are
O(pool × admission) / O(pool + registry) under the registry write
lock — mutations are rare; the write lock is what makes the
no-half-registered guarantee hold (ADR-011).

---

# BENCH — Issue #32 addendum: baseline re-recorded on the current engine (2027-01-01)

The 2026-12-10 baseline predated the verify-once handle
(`Arc<VerifiedProgram>`, #14/#23/#24) and every engine refresh
since. At `max_factor` 4.0 a gated median had to be 4× slower than
that stale number to fail — and the execute rows had since improved
~7–30×, so in practice a regression of ~10–30× against the current
engine would have passed unnoticed. This addendum re-records the
baseline and tightens the factor. The factor is only ever tightened
here, never loosened.

**Recording method (per the issue's Scope: same runner class CI
uses).** Each new value is the **median of the bench-gate job
medians from 3 GitHub Actions CI runs** of the v1.3.4 code, all run
2027-01-01: runs `53133550070` and `53149906846` (PR #33 head) and
`53150273635` (main, merge commit `2c0430a`). Run count = 3.

**Machine / versions.** GitHub-hosted `ubuntu-latest` runners:
Ubuntu 26.04.1, runner images `ubuntu-26.04` 20261214.36.1 and
20261220.41.1 (Azure centralus / AWS us-west-2 — the hosted pool is
not single-cloud, which is part of the measured spread) ·
rustc 1.101.0 (CI stable) · wasmtime 51.0.1 · rul 1.3.4
(vendor pin `8cbb4f44`).

| Gated row (µs, median) | CI run 53133550070 | CI run 53149906846 | CI run 53150273635 (main) | **New baseline (median of 3)** | Old baseline 2026-12-10 |
|---|---|---|---|---|---|
| search_1000 | 80.5 | 47.7 | 37.1 | **47.7** | 132.4 |
| execute_before_json | 4.4 | 3.8 | 2.9 | **3.8** | 9.3 |
| execute_after_fn_id | 0.7 | 0.5 | 0.4 | **0.5** | 3.3 |
| execute_legacy_era | 3.4 | 3.2 | 2.4 | **3.2** | 8.1 |
| execute_modern_era | 4.9 | 4.4 | 3.2 | **4.4** | 10.3 |
| guest_load (recorded only) | 588,845.6 | 536,645.3 | 465,545.9 | **536,645.3** | 2,798,881.8 |
| guest_load_warm (recorded only) | 1,535.3 | 1,391.4 | 1,240.3 | **1,391.4** | 2,314.4 |

**Spread, and why the factor is 2.5.** Same-code CI spread
(max/min across the 3 runs): search 2.17×, execute_after_fn_id
1.75×, execute_modern_era 1.53×, execute_before_json 1.52×,
execute_legacy_era 1.42×. Against the median-of-3, the worst single
run was 1.69× above it (search). A same-day local run on the old
recording VM (shared sandbox, rustc 1.100.1) gave medians search
85.0 / before 7.1 / after 1.1 / legacy 6.0 / modern 8.2 µs — a
cross-machine ratio of up to ~2.2× vs the CI median-of-3 on the
execute rows, and it passes the new gate on every row. So:

- **2.0× would be flaky**: the local after_fn_id median (1.1 µs)
  already exceeds 2.0 × 0.5, and the worst CI search run sits at
  84% of a 2.0× limit.
- **2.5×** clears the worst observed same-code run by ~1.48×
  headroom (search), clears the cross-machine local run on every
  row, and still fails any regression > 2.5× against the current
  engine — a ~4–12× tighter tripwire on the execute rows than the
  stale 4.0×-of-2026-12-10 gate it replaces.
- The interpreter-class regression this gate was built to catch
  (~11×, Slice 3) still fails by a wide margin.

**Gate sensitivity check (planted slowdown).** With a temporary
baseline whose `execute_after_fn_id` median is lowered to 0.42 µs
— arithmetically identical to that row regressing to 2.62× the new
baseline, just above the 2.5 factor — `tools/bench_gate.py
--baseline <temp>` FAILs on exactly that row; with the checked-in
baseline it PASSes. (The temp baseline is a probe artifact, not
committed.)

**Big O note.** No runtime code changes in this issue: SEARCH stays
O(registry), EXECUTE O(frame) + program cost, guest load a one-time
O(module size) compile. Only the gate's reference numbers, its
factor, and this record changed.
