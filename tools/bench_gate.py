#!/usr/bin/env python3
"""Bench gate: run the real bench binary and compare its medians
against the checked-in baseline (docs/bench-baseline.json).

Gate rules (see docs/BENCH.md for the reasoning):
  * The gated statistic is the MEDIAN of each row. Means on shared
    runners are heavy-tailed (multi-ms scheduling spikes) and would
    make the gate flaky; medians are stable across runs.
  * A gated median FAILS when it exceeds baseline_median * max_factor
    (checked into the baseline file; currently 4.0). The factor is
    deliberately wide: absolute times differ between the recording VM
    and CI runners, so this gate exists to catch LARGE regressions
    (e.g. an accidental fall back to an interpreter-class execute
    path, ~11x at the median) — not to police small constant drift.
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
