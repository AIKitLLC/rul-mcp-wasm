#!/usr/bin/env python3
"""Demo client (issue #19): the end-to-end walkthrough of
rul-mcp-wasm, printed as the whole conversation.

It starts the REAL server binary over stdio with the example pack
loaded (`--pack examples/analytics-pack.json`) and drives it the
way a user would:

  MODERN era (2026-07-28, stateless, per-request `_meta`):
    server/discover -> tools/list -> functions.search ->
    functions.execute (mean, threshold counter, token counter)

  LEGACY era (2025-06-18, initialize handshake), a second server
  instance:
    initialize -> notifications/initialized -> tools/list ->
    functions.search -> functions.execute (variance)

Every result is asserted EXACTLY equal to the same computation
done natively here in the client (Python floats are IEEE-754
doubles). The full request/response conversation is printed so a
new user can see the intended flow, not just a verdict.

Usage:
    python3 examples/demo_client.py [--server PATH] [--guest PATH]
                                     [--pack PATH]

Defaults: server = target/release/rul-mcp-wasm (falls back to
target/debug), guest = the workspace build output used by
main.rs, pack = examples/analytics-pack.json next to this script.
Exit code 0 = DEMO VERDICT: PASS, 1 = FAIL.
"""

import argparse
import json
import math
import subprocess
import sys
from pathlib import Path

MODERN_META = {
    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
    "io.modelcontextprotocol/clientCapabilities": {},
    "io.modelcontextprotocol/clientInfo": {"name": "demo-client", "version": "1"},
}

VALUES = [4.0, 8.0, 15.0, 16.0, 23.0, 42.0, 4.0, 8.0]

failures = []


def check(label, cond, detail=""):
    if cond:
        print(f"  ok    {label}")
    else:
        print(f"  FAIL  {label}  {detail}")
        failures.append(label)


def show(direction, obj):
    print(f"{direction} {json.dumps(obj)}")


class Client:
    def __init__(self, server, guest, pack):
        self.proc = subprocess.Popen(
            [server, "--guest", guest, "--pack", pack],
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
        show("->", req)
        self.proc.stdin.write(json.dumps(req) + "\n")
        self.proc.stdin.flush()
        line = self.proc.stdout.readline()
        if not line:
            raise RuntimeError(f"server closed stdout on {method}")
        resp = json.loads(line)
        show("<-", resp)
        return resp

    def notify(self, method):
        req = {"jsonrpc": "2.0", "method": method}
        show("->", req)
        self.proc.stdin.write(json.dumps(req) + "\n")
        self.proc.stdin.flush()

    def call_tool(self, name, arguments, modern=True):
        params = {"name": name, "arguments": arguments}
        if modern:
            params["_meta"] = MODERN_META
        return self.send("tools/call", params)

    def close(self):
        try:
            self.proc.stdin.close()
            self.proc.wait(timeout=10)
        except Exception:
            self.proc.kill()


def tool_payload(resp):
    return json.loads(resp["result"]["content"][0]["text"])


def search_fn(client, query, want_name, modern=True):
    resp = client.call_tool("functions.search", {"query": query, "k": 3}, modern=modern)
    payload = tool_payload(resp)
    top = payload["results"][0]
    check(
        f"search {query!r} -> top-1 is {want_name}",
        top["name"] == want_name,
        f"got {top}",
    )
    return top["fn_id"]


def execute_expect(client, fn_id, inputs, want, label, modern=True):
    resp = client.call_tool(
        "functions.execute", {"fn_id": fn_id, "inputs": inputs}, modern=modern
    )
    payload = tool_payload(resp)
    check(
        f"execute {label} == {want} (exact)",
        payload["result"] == want,
        f"got {payload}",
    )


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--server", default=None)
    ap.add_argument("--guest", default=None)
    ap.add_argument("--pack", default=None)
    args = ap.parse_args()

    here = Path(__file__).resolve().parent
    root = here.parent
    server = args.server
    if server is None:
        for cand in (root / "target/release/rul-mcp-wasm", root / "target/debug/rul-mcp-wasm"):
            if cand.exists():
                server = str(cand)
                break
    guest = args.guest or str(
        root / "target/wasm32-unknown-unknown/release/rul_mcp_guest.wasm"
    )
    pack = args.pack or str(here / "analytics-pack.json")
    if server is None:
        print("demo: no server binary found — build with: cargo build --release -p rul-mcp-wasm")
        return 1

    mean = sum(VALUES) / len(VALUES)
    variance = sum((v - mean) ** 2 for v in VALUES) / len(VALUES)

    print("=" * 72)
    print("MODERN era (2026-07-28): discover -> search -> execute")
    print("=" * 72)
    client = Client(server, guest, pack)
    try:
        resp = client.send("server/discover", {"_meta": MODERN_META})
        versions = resp["result"]["supportedVersions"]
        check(
            "discover advertises both eras",
            versions == ["2026-07-28", "2025-06-18"],
            f"got {versions}",
        )
        resp = client.send("tools/list", {"_meta": MODERN_META})
        names = [t["name"] for t in resp["result"]["tools"]]
        check(
            "tools/list is only the meta-tools",
            names == ["functions.search", "functions.execute", "functions.execute_batch", "functions.stats"],
            f"got {names}",
        )
        fn_id = search_fn(client, "mean average window", "mean_values")
        execute_expect(client, fn_id, VALUES, mean, "mean_values")
        fn_id = search_fn(client, "count above thresholds", "count_above_thresholds")
        execute_expect(
            client, fn_id, VALUES + [10.0] * 8, 4.0, "count_above_thresholds"
        )
        fn_id = search_fn(client, "token occurrence counter", "count_token_matches")
        execute_expect(client, fn_id, VALUES + [4.0] * 8, 2.0, "count_token_matches")
    finally:
        client.close()

    print()
    print("=" * 72)
    print("LEGACY era (2025-06-18): initialize -> search -> execute")
    print("=" * 72)
    client = Client(server, guest, pack)
    try:
        resp = client.send(
            "initialize",
            {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "demo-client", "version": "1"},
            },
        )
        check(
            "initialize answers the legacy era",
            resp["result"]["protocolVersion"] == "2025-06-18",
            f"got {resp}",
        )
        client.notify("notifications/initialized")
        resp = client.send("tools/list", {})
        names = [t["name"] for t in resp["result"]["tools"]]
        check("legacy tools/list is the meta-tools", "functions.execute" in names, f"got {names}")
        fn_id = search_fn(client, "variance spread window", "variance_values", modern=False)
        execute_expect(client, fn_id, VALUES, variance, "variance_values", modern=False)
    finally:
        client.close()

    print()
    if failures:
        print(f"DEMO VERDICT: FAIL ({len(failures)} check(s) failed)")
        return 1
    print("DEMO VERDICT: PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())
