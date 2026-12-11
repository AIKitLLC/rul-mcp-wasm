# TUTORIAL — rul-mcp-wasm from zero to your own function pack

A hands-on walkthrough for a newcomer. You will build the WASM
guest, build and run the MCP server, watch a demo client drive it,
talk to it yourself over stdio, and finish by writing **your own
function pack**. Every command below was executed in order when
this tutorial was written, and the core path is re-run by
`tools/tutorial_smoke.py` in CI — if a step here rots, CI goes
red (see the last section).

Time: ~15 minutes, most of it waiting for the first build.

## Step 0 — Prerequisites

You need:

- A Rust toolchain (`rustc`/`cargo`) with the
  `wasm32-unknown-unknown` target.
- `python3` (only for the demo/smoke clients; the server itself
  is pure Rust).

```sh
rustup target add wasm32-unknown-unknown
rustup target list --installed   # must list wasm32-unknown-unknown
python3 --version
```

Get the code (the repo is self-contained — the rul library is
vendored under `vendor/rul`, no second checkout is needed):

```sh
git clone https://github.com/AIKitLLC/rul-mcp-wasm
cd rul-mcp-wasm
```

Every command below runs from the repository root.

## Step 1 — Build the guest module

The guest is the rul engine compiled to WebAssembly; it is what
actually executes your functions, sandboxed. Build it first —
the host and the tests load this exact file:

```sh
scripts/build-guest.sh
```

Expected tail of the output:

```
    Finished `release` profile [optimized] target(s) in …
-rwxrwx--- 1 … target/wasm32-unknown-unknown/release/rul_mcp_guest.wasm
```

(The `.wasm` is ~0.5 MB. On repeat starts the host caches the
compiled module — a warm guest load measured **2.31 ms**;
see [BENCH.md](BENCH.md), issue #7 addendum.)

## Step 2 — Build the MCP server

```sh
cargo build --release -p rul-mcp-wasm
```

This produces `target/release/rul-mcp-wasm` — one binary that
speaks MCP over stdio (and, with flags, over HTTP or a binary
TCP lane; this tutorial uses stdio).

## Step 3 — Run the demo client

Before typing any protocol yourself, watch the intended
conversation. The demo starts the real server with the example
pack loaded and drives it in **both** protocol eras, asserting
every result bit-exactly against its own native computation:

```sh
python3 examples/demo_client.py
```

It prints the full request/response conversation and ends with:

```
DEMO VERDICT: PASS
```

What to notice in the output: `tools/list` returns only four
meta-tools (`functions.search`, `functions.execute`,
`functions.execute_batch`, `functions.stats`) — never one tool
per function. Discovery is `functions.search`, execution is
`functions.execute` by numeric `fn_id`.

## Step 4 — Talk to the server yourself (stdio, modern era)

Start the server with the example pack
(`examples/analytics-pack.json`, 9 window-analytics functions):

```sh
target/release/rul-mcp-wasm \
    --guest target/wasm32-unknown-unknown/release/rul_mcp_guest.wasm \
    --pack examples/analytics-pack.json
```

On stderr you will see:

```
rul-mcp-wasm: loaded pack `analytics-basics` (9 functions) from examples/analytics-pack.json
```

The server speaks newline-delimited JSON-RPC on stdin/stdout.
The modern era (2026-07-28) is stateless: no handshake, every
request carries `params._meta` with the protocol version. For a
copy-paste session, run this instead (it feeds four requests to
a fresh server and exits):

```sh
printf '%s\n' \
  '{"jsonrpc":"2.0","id":1,"method":"server/discover","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{}}}}' \
  '{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{}}}}' \
  '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{}},"name":"functions.search","arguments":{"query":"mean average window","k":3}}}' \
  '{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{}},"name":"functions.execute","arguments":{"fn_id":3,"inputs":[4,8,15,16,23,42,4,8]}}}' \
  | target/release/rul-mcp-wasm \
      --guest target/wasm32-unknown-unknown/release/rul_mcp_guest.wasm \
      --pack examples/analytics-pack.json
```

Reading the four responses:

1. `server/discover` → `supportedVersions:
   ["2026-07-28", "2025-06-18"]`, `serverInfo:
   {"name":"rul-mcp-wasm","version":"0.1.0"}`.
2. `tools/list` → exactly the four meta-tools named in Step 3.
3. `functions.search` for `"mean average window"` → top-1 is
   `mean_values` with **`fn_id` 3**. (fn_ids 0–2 are the
   built-in samples; pack functions follow in pack order.)
4. `functions.execute` with that `fn_id` and the window
   `[4,8,15,16,23,42,4,8]` →

   ```json
   {"fn_id":3,"registry_version":12,"result":15.0}
   ```

   15.0 is the exact mean of the window, and
   `registry_version` 12 = 3 built-ins + 9 pack functions.

That is the whole pattern: **search → take the `fn_id` →
execute with a flat f64 frame** (arena columns concatenated;
each program's arena lengths are fixed).

## Step 5 — Write your own function pack

A pack is one JSON file (format version 1, full rules in
[../examples/README.md](../examples/README.md)). Save this as
`my-pack.json` in the repository root — it adds one function,
`rms_values` (root mean square of an 8-value window):

```json
{
  "format": 1,
  "name": "my-first-pack",
  "description": "My first hand-written rul function pack",
  "functions": [
    {
      "name": "rms_values",
      "description": "Root mean square of a window of eight values",
      "tags": ["rms", "root mean square", "analytics", "window"],
      "source": "cap 0x0\narena 0 len=8 lane=f64x8\nnode $v = ArenaInput f64x8 a=0\nnode $sq = Mul f64x8 a=$v b=$v\nnode $ss = ReduceSum f64x1 a=$sq\nnode $n = ConstF64 f64x1 const=8.0\nnode $ms = Div f64x1 a=$ss b=$n\nnode $r = Sqrt f64x1 a=$ms\noutput $r\n"
    }
  ]
}
```

The `source` is a rul program in the text format every pack and
registration uses. Line by line:

- `cap 0x0` — no capabilities beyond pure compute (the sandbox
  only admits CAP_NONE programs).
- `arena 0 len=8 lane=f64x8` — input arena 0: eight f64 lanes.
- `$v = ArenaInput` loads the window; `$sq = Mul $v $v` squares
  each lane; `$ss = ReduceSum` adds the squares; `$ms` divides
  by the window length 8; `$r = Sqrt` takes the root; `output`
  returns that single scalar.

Load it (same pattern as Step 4, with `--pack my-pack.json`)
and search + execute exactly as before. With only this pack,
`rms_values` gets `fn_id` 3 and `registry_version` becomes 4.
Searching `"root mean square"` returns `rms_values` at top-1,
and executing it on the same window gives:

```json
{"fn_id":3,"registry_version":4,"result":19.150718002205558}
```

Check it natively — the result must match bit-for-bit:

```sh
python3 -c 'import math; print(math.sqrt(sum(v*v for v in [4,8,15,16,23,42,4,8])/8))'
# 19.150718002205558
```

Rules worth knowing before you grow the pack (all enforced at
load time; a pack that fails any of them **aborts startup**
naming the offending function — the server never serves half a
pack):

- `format` must be `1`; names must be unique inside the pack.
- Every program goes through the guest's normal admission path
  (assemble → CAP_NONE gate → verify-once), exactly like a
  runtime `functions.register` call.
- Arena lengths are fixed per program; a two-arena function
  takes its frame as arena 0's columns followed by arena 1's.
- `--pack` cannot be combined with `--registry-file` (the
  combination is refused at startup; see examples/README.md).

## Step 6 — Where the performance evidence lives

All measured numbers live in [docs/BENCH.md](BENCH.md) —
same-session medians, exact-equality asserted on every timed
call. The
headline comparison (issue #13) drove the real **TurboMCP**
(`turbomcp` 3.7.3) and this server on identical workloads
(sum of N ones):

| Workload | Ours — fn_id lane | Ours — JSON lane | TurboMCP `call_tool` |
|---|---|---|---|
| N=8 | 3.3 µs | 8.8 µs | **1.4 µs** |
| N=1000 | **6.3 µs** | 59.7 µs | 115.0 µs |
| N=100000 | **336.8 µs** | 5,100.3 µs | 19,814.4 µs |

Read it honestly, the way BENCH.md itself insists:

- **TurboMCP wins at toy size N=8** (1.4 µs vs our 3.3 µs):
  a native call behind thin dispatch beats any guest crossing.
- At realistic sizes ours wins, but mostly **structurally**:
  the binary frame copies O(N) f64s while JSON lanes pay for
  text-encoding and cloning the argument array (our own JSON
  lane costs 5.1 ms at N=100000, ~15× the guest execution).
  No claim is made that WASM execution beats native rul — it
  does not; the wins are dispatch shape, sandboxing and
  portability.
- SEARCH over a 1,000-function registry measured 87 µs median
  in the same run, and the recall harness (issue #15) records
  recall@1 = recall@5 = 1.0000 on its labelled query set.

To reproduce the bench yourself (takes a few minutes):

```sh
cargo run --release -p rul-mcp-wasm --bin bench
```

## Next steps

- [PROTOCOL.md](PROTOCOL.md) — every endpoint with its Big O,
  the frame formats, and `functions.stats` observability.
- [../examples/README.md](../examples/README.md) — the pack
  format in full, and the honest note on why the example pack
  has no median/percentile (the kernel has no lane-permutation
  op for a sorting network).
- Runtime registration (`--enable-register`, ADR-004),
  registry persistence (`--registry-file`, ADR-005), the
  binary lane (ADR-007), Streamable HTTP (ADR-008) and OAuth
  2.1 (ADR-009) are covered in the README and the ADRs.
- [PROCESS.md](PROCESS.md) — how changes are made here:
  probe first, gate = tool, independent verify before close.

## This tutorial is a gate, not a screenshot

`tools/tutorial_smoke.py` extracts the Step 5 pack from this
file verbatim, starts the real server with both packs, and
asserts the search/execute results above bit-exactly. It runs
in `tools/verify.sh` and in the CI `dogfood` job, so if any
step of this tutorial stops working, the build goes red:

```sh
python3 tools/tutorial_smoke.py
# TUTORIAL SMOKE VERDICT: PASS
```
