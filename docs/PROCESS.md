# PROCESS — how changes are made in this repo

Flow v2.1 (Tony, 2026-12-10; recorded here as part of issue #20 so
the process lives with the code). Every issue is worked in five
phases, in order, with two non-negotiable principles:

## Principles

- **GATE = TOOL.** A criterion counts as a gate only when it is a
  runnable command, script, test or CI job in this repo that anyone
  can re-run (`tools/verify.sh`, `cargo test`, the CI `dogfood`
  and `bench-gate` jobs). An agent eyeballing output is support,
  never a gate. Any new gate a change needs is packaged as a tool
  (test/script/CI step) in that same change.
- **DOGFOOD.** The product gates itself: CI builds the real server
  and drives it as a real MCP client over stdio
  (`tools/dogfood.py`), asserting exact equality against native
  results. When a gate needs an MCP client, use the house tooling,
  not a hand-rolled mock.

## The five phases

0. **Pre-flight.** Read the real state first: open issues, `git
   status` + recent log, latest CI run on main must be green (red
   CI is fixed before anything else). Anti-collision: a dirty tree
   or a commit <10 minutes old on the issue's surface means STOP —
   never two workers on one tree. Read the issue body (WHY / Scope
   / Gate), the related code and ADRs before touching anything.
1. **Probe (characterize, RED first).** Write a probe/test that
   demonstrates the CURRENT behaviour on the issue's risk surface,
   including cross-feature interactions (e.g. does the server
   survive a trap and keep serving? does an error in one request
   corrupt the next?). Record which cases are RED (really broken)
   and which are already safe. No RED evidence, no fix in that
   area; safe cases are locked with a test, not "fixed".
2. **Implement.** Minimal change, at the layer that is actually
   broken, inside the issue's Scope only. No scope creep, no new
   issues, no drive-by rewrites. Computation logic is written in
   Rul; host Rust stays thin (protocol/IO/glue). Every fix is
   locked by a test that was RED before the fix and is GREEN after
   (verified by running it against the unfixed code when feasible),
   and packaged as a tool-gate.
3. **Self-gate.** Run the issue's Gate plus the whole gate suite —
   `tools/verify.sh` (guest build, `cargo fmt --check`, `clippy
   -D warnings`, full `cargo test` including the accumulated
   regression pack from every earlier issue, release checks,
   dogfood). State the test totals before/after. Only when green:
   commit to main (message names the issue, `(#N)`), push, and
   confirm the GitHub Actions run for the EXACT head SHA is green
   (all jobs, including dogfood and bench-gate).
4. **Independent verify, then close.** The implementer never
   grades their own work. A separate pass (another agent or the
   next scheduled run) re-checks: (a) the commit diff matches the
   issue's scope, no creep; (b) `tools/verify.sh` re-run from a
   clean state; (c) the CI run belongs to the exact pushed SHA;
   (d) cross-interactions via the regression pack. Only an
   independent PASS may comment the full evidence (probe
   before/after, test counts, commit hash, CI run) on the issue
   and close it. Without a verifier, the implementer comments the
   self-gate evidence marked "awaiting independent verify" and
   leaves the issue OPEN.

## Rules that override convenience

- **Exact equality** for anything touching execute: results are
  compared bit-for-bit against the native oracle, never
  approximately. Bench numbers used in a comparison are measured
  in the same session; a Big O note is required for new
  operations, and O(1) may only be claimed when its constant is
  the bottleneck (state the constant honestly).
- **Two consecutive failures of the same gate: STOP.** No retry
  loops. Leave the issue open, comment the real state and the
  known cause, and escalate to Tony.
- **Blocker honesty.** Missing dependency, risk flag, or a needed
  owner decision: do not close, do not invent numbers. Comment
  the true state on the issue and report what is blocked and what
  is needed to proceed.
- No force-push. No edits to `vendor/rul` outside the refresh
  procedure in `vendor/PROVENANCE.md`.
