# Examples: function packs + demo client

New to rul-mcp-wasm? Run the demo first — it starts the real
server with the example pack loaded and prints the **whole
conversation** (discover → search → execute) in both protocol
eras:

```sh
scripts/build-guest.sh
cargo build --release -p rul-mcp-wasm
python3 examples/demo_client.py
```

It ends with `DEMO VERDICT: PASS` when every result matches the
client's own native computation exactly. The demo is a gate, not
a screenshot: CI runs it on every push (the `dogfood` job), and
`tools/verify.sh` runs it locally.

## Function packs

A **function pack** is a JSON file of rul programs with metadata,
loaded at startup:

```sh
cargo run --release -p rul-mcp-wasm -- \
    --guest target/wasm32-unknown-unknown/release/rul_mcp_guest.wasm \
    --pack examples/analytics-pack.json
```

`--pack` is repeatable (packs load in command-line order, after
the three built-in samples). It works in stdio, HTTP and
binary-lane modes. Loading is all-or-nothing at the operator
level: a pack that cannot be read, parsed or admitted **aborts
startup** — the server never silently serves half a pack.

`--pack` cannot be combined with `--registry-file`: pack
registrations would be written into the registry snapshot and
then registered *again* from the pack on the next start,
duplicating every function under new fn_ids. The combination is
refused at startup; pick one (packs for a fixed, file-defined
function set; a registry file for a mutable, persisted one).

### Pack format (version 1)

```json
{
  "format": 1,
  "name": "analytics-basics",
  "description": "what this pack is for",
  "functions": [
    {
      "name": "mean_values",
      "description": "Arithmetic mean of a window of eight values",
      "tags": ["mean", "average"],
      "source": "cap 0x0\narena 0 len=8 lane=f64x8\n..."
    }
  ]
}
```

Rules, all enforced by `parse_pack` in `mcp/src/lib.rs` (and
pinned by `mcp/tests/examples_pack.rs`):

- `format` must be the integer `1`; `name` must be non-empty;
  `functions` must be a non-empty array.
- Each function needs a non-empty `name`, a `description`, and a
  non-empty `source` (the `.rls` program text). `tags` is an
  optional array of strings (used by SEARCH).
- Function names must be unique inside one pack.
- A pack is **not trusted**: every program goes through the
  guest's normal admission path (assemble → CAP_NONE gate →
  verify-once) exactly like a `functions.register` call, so a bad
  program fails startup naming the function.

Loading a pack of *n* functions costs O(n × admission) once at
startup and O(1) per function at execute time beyond the
program's own work; pack functions are ordinary registry entries
after that.

## The analytics-basics pack

`analytics-pack.json` ships 9 functions. Every one treats its
arena as one **window** of 8 f64 values (the rolling-window
statistics are per-window: call again with the next window):

| Function | Frame | Result |
|---|---|---|
| `mean_values` | 8 values | arithmetic mean |
| `variance_values` | 8 values | population variance |
| `stddev_values` | 8 values | population standard deviation |
| `min_value` / `max_value` | 8 values | window extrema |
| `value_range` | 8 values | max − min |
| `sum_of_squares` | 8 values | Σ v² |
| `count_above_thresholds` | 8 values + 8 thresholds | count of positions where value > its threshold |
| `count_token_matches` | 8 token ids + 8 target ids | count of positions where token == its target (a text-token occurrence counter over token-id columns) |

Every result is asserted **bit-exactly** against the native rul
engine in `mcp/tests/examples_pack.rs`, plus closed-form answers
for the demo window `[4, 8, 15, 16, 23, 42, 4, 8]`
(mean 15, variance 141.75, …).

### Honest limits — why there is no median/percentile function

The issue asked for "percentiles via sorting networks **where
the kernel allows**". It does not allow it today, probed
2026-12-11 for this issue:

- The rul opcode set (vendor/rul `bytecode.rs`) has **no lane
  permutation / shuffle** operation, and a sorting network is
  exactly a fixed permutation network — there is no way to move
  lane *i* next to lane *j* inside one CAP_NONE program.
- `Gather` exists but requires a verified proof index
  (`proof_idx > 0`); `ArenaSlice` likewise works through proofs.
  Neither is expressible in the plain text programs packs and
  registration accept, and the sandbox invariant (issue #4) keeps
  it that way.
- A second probe finding shaped the counters above: a scalar
  second arena (`len=1 lane=f64x1`) feeding a vector comparison
  is **rejected by the verifier**, so thresholds/targets are
  per-position arenas of 8 — which is strictly more general
  (every position gets its own threshold/target).

So the pack ships the empirical-CDF building block instead
(`count_above_thresholds` / 8 is the fraction above a threshold)
and no fake percentile. If upstream rul grows a permute op, a
median function becomes a pack-only addition.
