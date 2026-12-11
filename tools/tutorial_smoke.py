#!/usr/bin/env python3
"""Tutorial smoke gate: docs/TUTORIAL.md is a gate, not a screenshot.

Re-runs the tutorial's core path end to end against the REAL
server binary, so tutorial rot fails CI (wired into
tools/verify.sh and the CI `dogfood` job):

  1. Doc sanity: the tutorial still names the core commands and
     files it walks the reader through (cheap rot check).
  2. The "write your own pack" JSON is EXTRACTED VERBATIM from
     the ```json fenced block in docs/TUTORIAL.md (the pack named
     `my-first-pack`) — never a copy kept in this script — written
     to a temp file and loaded with --pack, exactly as a reader
     would.
  3. Session A (the shipped analytics pack): server/discover ->
     functions.search ("mean average window") -> top-1
     mean_values -> functions.execute on the tutorial window,
     asserted bit-exactly (15.0, registry_version 12).
  4. Session B (the extracted tutorial pack): functions.search
     ("root mean square") -> top-1 rms_values ->
     functions.execute, asserted bit-exactly against the native
     computation here in the client (registry_version 4).

Missing build artifacts are built first (guest via
scripts/build-guest.sh, server via cargo build --release), so
the script also works from a clean checkout; in CI both already
exist and nothing is rebuilt.

Usage:
    python3 tools/tutorial_smoke.py [--server PATH] [--guest PATH]

Exit code 0 = TUTORIAL SMOKE VERDICT: PASS, 1 = FAIL.
"""

import argparse
import json
import math
import re
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
TUTORIAL = ROOT / "docs" / "TUTORIAL.md"
ANALYTICS_PACK = ROOT / "examples" / "analytics-pack.json"

MODERN_META = {
    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
    "io.modelcontextprotocol/clientCapabilities": {},
    "io.modelcontextprotocol/clientInfo": {"name": "tutorial-smoke", "version": "1"},
}

# The tutorial's demo window (docs/TUTORIAL.md steps 4-5).
WINDOW = [4.0, 8.0, 15.0, 16.0, 23.0, 42.0, 4.0, 8.0]

# Strings the tutorial must keep naming; if an edit drops one,
# the walkthrough no longer covers the core path.
REQUIRED_SNIPPETS = [
    "scripts/build-guest.sh",
    "cargo build --release -p rul-mcp-wasm",
    "python3 examples/demo_client.py",
    "--pack examples/analytics-pack.json",
    "docs/BENCH.md",
    "my-first-pack",
]

failures = []


def check(label, cond, detail=""):
    if cond:
        print(f"  ok    {label}")
    else:
        print(f"  FAIL  {label}  {detail}")
        failures.append(label)


class Client:
    def __init__(self, server, guest, pack):
        self.proc = subprocess.Popen(
            [server, "--guest", guest, "--pack", str(pack)],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            text=True,
        )
        self.next_id = 0

    def send(self, method, params=None):
        self.next_id += 1
        req = {"jsonrpc": "2.0", "id": self.next_id, "method": method}
        if params is not None:
            req["params"] = params
        self.proc.stdin.write(json.dumps(req) + "\n")
        self.proc.stdin.flush()
        line = self.proc.stdout.readline()
        if not line:
            raise RuntimeError(f"server closed stdout on {method}")
        return json.loads(line)

    def call_tool(self, name, arguments):
        return self.send(
            "tools/call",
            {"name": name, "arguments": arguments, "_meta": MODERN_META},
        )

    def close(self):
        try:
            self.proc.stdin.close()
            self.proc.wait(timeout=10)
        except Exception:
            self.proc.kill()


def tool_payload(resp):
    return json.loads(resp["result"]["content"][0]["text"])


def extract_tutorial_pack():
    """The Step-5 pack, verbatim from docs/TUTORIAL.md."""
    text = TUTORIAL.read_text()
    for block in re.findall(r"```json\n(.*?)```", text, re.DOTALL):
        try:
            pack = json.loads(block)
        except json.JSONDecodeError:
            continue
        if isinstance(pack, dict) and pack.get("name") == "my-first-pack":
            return block
    return None


def ensure_built(server, guest):
    import os

    env = dict(os.environ)
    env["PATH"] = str(Path.home() / ".cargo" / "bin") + ":" + env.get("PATH", "")
    if not Path(guest).exists():
        print("tutorial smoke: guest wasm missing — running scripts/build-guest.sh")
        subprocess.run(
            ["scripts/build-guest.sh"], cwd=ROOT, env=env, check=True
        )
    if not Path(server).exists():
        print("tutorial smoke: server binary missing — cargo build --release")
        subprocess.run(
            ["cargo", "build", "--release", "-p", "rul-mcp-wasm"],
            cwd=ROOT,
            env=env,
            check=True,
        )


def search_top1(client, query, want_name):
    resp = client.call_tool("functions.search", {"query": query, "k": 3})
    payload = tool_payload(resp)
    top = payload["results"][0] if payload["results"] else {}
    check(
        f"search {query!r} top-1 is {want_name}",
        top.get("name") == want_name,
        f"got {top}",
    )
    return top.get("fn_id")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--server", default=None)
    ap.add_argument("--guest", default=None)
    args = ap.parse_args()

    server = args.server or str(ROOT / "target/release/rul-mcp-wasm")
    guest = args.guest or str(
        ROOT / "target/wasm32-unknown-unknown/release/rul_mcp_guest.wasm"
    )
    ensure_built(server, guest)

    print(f"tutorial smoke: server={server} guest={guest}")

    # --- 1. Doc sanity: the tutorial still covers the core path.
    text = TUTORIAL.read_text()
    for snippet in REQUIRED_SNIPPETS:
        check(f"tutorial names {snippet!r}", snippet in text)

    # --- 2. Extract the reader's own pack from the tutorial.
    pack_block = extract_tutorial_pack()
    check("tutorial Step-5 pack block found (my-first-pack)", pack_block is not None)
    if pack_block is None:
        print("\nTUTORIAL SMOKE VERDICT: FAIL (no pack to execute)")
        return 1

    # --- 3. Session A: the shipped analytics pack, tutorial Step 4.
    print("tutorial smoke: session A — analytics pack (tutorial Step 4)")
    client = Client(server, guest, ANALYTICS_PACK)
    try:
        resp = client.send("server/discover", {"_meta": MODERN_META})
        check(
            "discover advertises both eras",
            resp["result"].get("supportedVersions") == ["2026-07-28", "2025-06-18"],
            f"got {resp['result'].get('supportedVersions')}",
        )
        fn_id = search_top1(client, "mean average window", "mean_values")
        resp = client.call_tool(
            "functions.execute", {"fn_id": fn_id, "inputs": WINDOW}
        )
        payload = tool_payload(resp)
        check(
            "execute mean_values exact (15.0, registry_version 12)",
            payload["result"] == sum(WINDOW) / len(WINDOW) == 15.0
            and payload["registry_version"] == 12,
            f"got {payload}",
        )
    finally:
        client.close()

    # --- 4. Session B: the pack the reader writes in Step 5.
    print("tutorial smoke: session B — pack extracted from the tutorial (Step 5)")
    with tempfile.TemporaryDirectory(prefix="rul-mcp-tutorial-") as td:
        my_pack = Path(td) / "my-pack.json"
        my_pack.write_text(pack_block)
        client = Client(server, guest, my_pack)
        try:
            fn_id = search_top1(client, "root mean square", "rms_values")
            resp = client.call_tool(
                "functions.execute", {"fn_id": fn_id, "inputs": WINDOW}
            )
            payload = tool_payload(resp)
            native = math.sqrt(sum(v * v for v in WINDOW) / len(WINDOW))
            check(
                f"execute rms_values exact (native {native}, registry_version 4)",
                payload["result"] == native
                and payload["registry_version"] == 4,
                f"got {payload}",
            )
        finally:
            client.close()

    if failures:
        print(f"\nTUTORIAL SMOKE VERDICT: FAIL ({len(failures)} check(s) failed)")
        return 1
    print("\nTUTORIAL SMOKE VERDICT: PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())
