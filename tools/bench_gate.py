#!/usr/bin/env python3
"""Bench gate: run the real bench binary and compare its medians
against the checked-in baseline (docs/bench-baseline.json).

Gate rules (see docs/BENCH.md for the reasoning):
  * The gated statistic is the MEDIAN of each row. Means on shared
    runners are heavy-tailed (multi-ms scheduling spikes) and would
    make the gate flaky; medians are stable across runs.
  * A gated median FAILS when it exceeds baseline_median * max_factor
    (checked into the baseline file; currently 2.5, tightened from
    4.0 by issue #32 on 2027-01-01 when the baseline was re-recorded
    on the CI runner class itself). The factor is deliberately wide:
    absolute times differ between machines, so this gate exists to
    catch LARGE regressions (e.g. an accidental fall back to an
    interpreter-class execute path, ~11x at the median) — not to
    police small constant drift. The 2.5 value is set from measured
    spread, not taste: across the 3 recording runs the worst
    same-code max/min was 2.17x (search_1000); see docs/BENCH.md,
    issue #32 addendum.
  * One machine-independent invariant is gated exactly:
    execute-after (fn_id/frame) median < execute-before (JSON) median
    in the same run.
  * Guest load is reported but never gated: it is a one-time
    O(module size) JIT compile dominated by runner class.

Usage: python3 tools/bench_gate.py [--baseline docs/bench-baseline.json]
Runs `cargo run --release -p rul-mcp-wasm --bin bench` itself.
Exit 0 = PASS, 1 = FAIL.
"""

import argparse
import json
import re
import subprocess
import sys

ROW_KEYS = {
    "SEARCH over 1,000-function registry (k=5)": "search_1000",
    "EXECUTE BEFORE — JSON-RPC tools/call by tool name, JSON args": "execute_before_json",
    "EXECUTE AFTER — in-process by fn_id, binary f64 frame": "execute_after_fn_id",
    "EXECUTE Slice 2 LEGACY era — initialize, then tools/call without _meta": "execute_legacy_era",
    "EXECUTE Slice 2 MODERN era — no initialize, tools/call with _meta (2026-07-28)": "execute_modern_era",
    "Guest load — compile + instantiate module (fresh Host)": "guest_load",
    "Guest load WARM — precompile cache hit (fresh Host)": "guest_load_warm",
    "EXECUTE BINARY lane — length-prefixed frame, no JSON (in-process)": "execute_binary_lane",
    "EXECUTE JSON lane (paired with binary, interleaved)": "execute_json_paired",
    "EXECUTE BINARY lane — TCP loopback round-trip (real serve + client)": "execute_binary_tcp",
    # Issue #13: realistic-size rows are RECORDED-ONLY (printed, never
    # factor-gated): their absolute times scale with arena size and
    # runner class; the head-to-head record lives in docs/BENCH.md.
    "EXECUTE size=1000 — in-process by fn_id, binary f64 frame": "execute_size_1000_fn_id",
    "EXECUTE size=1000 — JSON-RPC tools/call by tool name, JSON args": "execute_size_1000_json",
    "EXECUTE size=100000 — in-process by fn_id, binary f64 frame": "execute_size_100000_fn_id",
    "EXECUTE size=100000 — JSON-RPC tools/call by tool name, JSON args": "execute_size_100000_json",
}

ROW_RE = re.compile(r"^\| (.+?) \| ([\d.]+) µs \| ([\d.]+) µs \| ([\d.]+) µs \| (\d+) \|$")


def parse_bench(text):
    medians = {}
    for line in text.splitlines():
        m = ROW_RE.match(line.strip())
        if not m:
            continue
        label, _mean, median, _p95, _iters = m.groups()
        key = ROW_KEYS.get(label)
        if key:
            medians[key] = float(median)
    return medians


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--baseline", default="docs/bench-baseline.json")
    args = ap.parse_args()

    with open(args.baseline) as f:
        baseline = json.load(f)
    factor = float(baseline["max_factor"])
    base = baseline["medians_us"]

    proc = subprocess.run(
        ["cargo", "run", "--release", "-p", "rul-mcp-wasm", "--bin", "bench"],
        capture_output=True,
        text=True,
    )
    if proc.returncode != 0:
        print(proc.stdout)
        print(proc.stderr, file=sys.stderr)
        print("\nBENCH GATE VERDICT: FAIL (bench binary did not run)")
        return 1
    print(proc.stdout)
    medians = parse_bench(proc.stdout)

    failures = []
    print("--- bench gate vs baseline (medians, µs) ---")
    for key, base_val in base.items():
        got = medians.get(key)
        if got is None:
            failures.append(f"{key}: row missing from bench output")
            print(f"  FAIL  {key}: row missing from bench output")
            continue
        limit = base_val * factor
        status = "ok  " if got <= limit else "FAIL"
        if got > limit:
            failures.append(f"{key}: median {got} > {limit:.1f} (baseline {base_val} x{factor})")
        print(f"  {status}  {key}: median {got} (baseline {base_val}, limit {limit:.1f})")
    if "guest_load" in medians:
        print(f"  info  guest_load: median {medians['guest_load']} (recorded only, not gated)")

    # Issue #7 gate, as a tool: a warm (precompile-cache-hit) load
    # must clear the issue's absolute bar — median < 100 ms on the
    # bench VM — and must beat the same run's cold compile. The
    # 100 ms bar is absolute (not baseline-relative) because
    # deserialize cost is dominated by artifact size, not runner
    # class; the warm-vs-cold comparison is same-run, so VM load
    # drift hits both sides.
    warm = medians.get("guest_load_warm")
    if warm is None:
        failures.append("guest_load_warm: row missing from bench output")
        print("  FAIL  guest_load_warm: row missing from bench output")
    else:
        if warm < 100_000:
            print(f"  ok    guest_load_warm: median {warm} µs < 100 ms (issue #7 gate)")
        else:
            failures.append(f"guest_load_warm: median {warm} µs >= 100 ms (issue #7 gate)")
            print(f"  FAIL  guest_load_warm: median {warm} µs >= 100 ms (issue #7 gate)")
        cold = medians.get("guest_load")
        if cold is not None:
            if warm < cold:
                print(f"  ok    invariant: guest_load_warm ({warm}) < guest_load cold ({cold})")
            else:
                failures.append(
                    f"invariant: guest_load_warm median {warm} !< guest_load cold {cold}"
                )
                print(f"  FAIL  invariant: guest_load_warm ({warm}) !< guest_load cold ({cold})")

    # Issue #8 gate, as a tool: the binary turbo lane's median must
    # beat the JSON lane's median in the SAME interleaved bench run
    # (the pair is measured alternating in one loop, so runner load
    # drift hits both). The TCP round-trip row is reported only: its
    # absolute value is dominated by loopback/syscall cost on the
    # runner class, but it must be present (the lane must really run).
    binary = medians.get("execute_binary_lane")
    paired = medians.get("execute_json_paired")
    if binary is None or paired is None:
        failures.append("execute_binary_lane/execute_json_paired: rows missing from bench output")
        print("  FAIL  execute_binary_lane: row missing from bench output")
    else:
        if binary < paired:
            print(f"  ok    invariant: execute_binary_lane ({binary}) < paired JSON lane ({paired})")
        else:
            failures.append(
                f"invariant: execute_binary_lane median {binary} !< paired JSON median {paired}"
            )
            print(f"  FAIL  invariant: execute_binary_lane ({binary}) !< paired JSON ({paired})")
    tcp = medians.get("execute_binary_tcp")
    if tcp is None:
        failures.append("execute_binary_tcp: row missing from bench output")
        print("  FAIL  execute_binary_tcp: row missing from bench output")
    else:
        print(f"  info  execute_binary_tcp: median {tcp} µs (recorded only, not gated)")

    # Issue #13 rows: recorded only — must be present (the sizes must
    # really run) but are never factor-gated.
    for key in (
        "execute_size_1000_fn_id",
        "execute_size_1000_json",
        "execute_size_100000_fn_id",
        "execute_size_100000_json",
    ):
        if key in medians:
            print(f"  info  {key}: median {medians[key]} µs (recorded only, not gated)")
        else:
            failures.append(f"{key}: row missing from bench output")
            print(f"  FAIL  {key}: row missing from bench output")

    after = medians.get("execute_after_fn_id")
    before = medians.get("execute_before_json")
    if after is not None and before is not None:
        if after < before:
            print(f"  ok    invariant: execute_after ({after}) < execute_before ({before})")
        else:
            failures.append(f"invariant: execute_after median {after} !< execute_before {before}")
            print(f"  FAIL  invariant: execute_after ({after}) !< execute_before ({before})")

    if failures:
        print(f"\nBENCH GATE VERDICT: FAIL ({len(failures)} failure(s))")
        return 1
    print("\nBENCH GATE VERDICT: PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())
