#!/usr/bin/env bash
# verify.sh — THE gate for a change to rul-mcp-wasm (Tony, 2026-12-10:
# GATE = TOOL). One command runs every check Phase 3/4 of the process
# requires; a human or an agent eyeballing output is support, not a
# gate. Anyone can re-run this from a clean checkout:
#
#     scripts/build-guest.sh   # (verify.sh runs it for you if needed)
#     tools/verify.sh
#
# Steps:
#   1. guest build   scripts/build-guest.sh (host/mcp tests load the .wasm)
#   2. fmt           cargo fmt --all -- --check
#   3. clippy        cargo clippy --workspace --all-targets -- -D warnings
#   4. test          cargo test --workspace (unit + integration + e2e +
#                    the accumulated regression pack from every issue)
#   5. dogfood       python3 tools/dogfood.py — the real server binary
#                    driven over stdio as an MCP client would;
#                    examples/demo_client.py and
#                    tools/tutorial_smoke.py (the docs/TUTORIAL.md
#                    core path, pack extracted verbatim from the doc)
#   6. bench gate    python3 tools/bench_gate.py — only with --bench
#                    (slow: full release bench; CI runs it every push)
#   7. CI            the GitHub Actions run for the CURRENT head SHA
#                    must exist and have conclusion=success. Before a
#                    push there is no such run: the step reports SKIP
#                    and does not fail the verdict — re-run after push.
#
# Output ends with a VERDICT block; exit code is 0 only if no step
# FAILED. Big O: every step is O(workspace) at most; the bench is
# O(bench iterations) by design and therefore opt-in locally.

set -u
# pipefail: the cargo-test step pipes through tee; without this its
# exit code is tee's and a failing suite would report PASS (found
# by issue #12's self-gate, where the totals line disagreed with
# the step verdict).
set -o pipefail
cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$PATH"

RUN_BENCH=0
for arg in "$@"; do
    case "$arg" in
        --bench) RUN_BENCH=1 ;;
        *) echo "unknown argument: $arg (only --bench is supported)" >&2; exit 2 ;;
    esac
done

declare -a RESULTS=()
FAILED=0

step() {
    local name="$1"; shift
    echo
    echo "=== verify: $name ==="
    if "$@"; then
        RESULTS+=("PASS  $name")
    else
        RESULTS+=("FAIL  $name")
        FAILED=1
    fi
}

step "guest build" scripts/build-guest.sh
step "fmt --check" cargo fmt --all -- --check
step "clippy -D warnings" cargo clippy --workspace --all-targets -- -D warnings

echo
echo "=== verify: cargo test (workspace) ==="
TEST_LOG="$(mktemp)"
if cargo test --workspace 2>&1 | tee "$TEST_LOG"; then
    RESULTS+=("PASS  cargo test")
else
    RESULTS+=("FAIL  cargo test")
    FAILED=1
fi
TEST_TOTALS="$(grep -E 'test result:' "$TEST_LOG" | awk '{p+=$4; f+=$6} END {printf "%d passed, %d failed", p, f}')"
rm -f "$TEST_LOG"
echo "test totals: $TEST_TOTALS"

if command -v python3 >/dev/null 2>&1; then
    step "release check (issues #17/#18)" python3 tools/release_check.py
    step "build server (release, for dogfood)" cargo build --release -p rul-mcp-wasm
    step "dogfood (real server over stdio)" python3 tools/dogfood.py
    step "demo client (issue #19: pack + both eras)" python3 examples/demo_client.py
    step "tutorial smoke (docs/TUTORIAL.md core path)" python3 tools/tutorial_smoke.py
else
    RESULTS+=("SKIP  dogfood (python3 not found)")
fi

if [ "$RUN_BENCH" -eq 1 ]; then
    step "bench gate" python3 tools/bench_gate.py
else
    RESULTS+=("SKIP  bench gate (pass --bench to run; CI always runs it)")
fi

echo
echo "=== verify: CI run for head SHA ==="
HEAD_SHA="$(git rev-parse HEAD)"
CI_STATUS="SKIP"
if command -v gh >/dev/null 2>&1; then
    CI_JSON="$(gh run list --repo AIKitLLC/rul-mcp-wasm --commit "$HEAD_SHA" --limit 1 \
        --json databaseId,status,conclusion,url 2>/dev/null || true)"
    if [ -n "$CI_JSON" ] && [ "$CI_JSON" != "[]" ]; then
        CONCLUSION="$(printf '%s' "$CI_JSON" | python3 -c 'import json,sys; print(json.load(sys.stdin)[0].get("conclusion") or "")')"
        RUN_URL="$(printf '%s' "$CI_JSON" | python3 -c 'import json,sys; print(json.load(sys.stdin)[0].get("url") or "")')"
        echo "head $HEAD_SHA — CI conclusion: ${CONCLUSION:-<none yet>}  $RUN_URL"
        if [ "$CONCLUSION" = "success" ]; then
            CI_STATUS="PASS"
        else
            CI_STATUS="FAIL"
            FAILED=1
        fi
    else
        echo "head $HEAD_SHA — no CI run found for this SHA (not pushed yet?)"
    fi
else
    echo "gh not found — cannot check CI"
fi
RESULTS+=("$CI_STATUS  CI run for head SHA ($HEAD_SHA)")

echo
echo "================ VERDICT ================"
for r in "${RESULTS[@]}"; do echo "$r"; done
echo "test totals: $TEST_TOTALS"
if [ "$FAILED" -eq 0 ]; then
    echo "VERIFY: PASS"
    exit 0
else
    echo "VERIFY: FAIL"
    exit 1
fi
