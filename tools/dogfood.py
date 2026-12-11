#!/usr/bin/env python3
"""Dogfood client: drive the REAL rul-mcp-wasm server binary over stdio
exactly as an MCP client would, and assert product-level behaviour.

This is the product gating itself (Tony, 2026-12-10: GATE = TOOL,
DOGFOOD first). It is NOT a mock and does not link the server library:
it spawns the compiled `rul-mcp-wasm` binary, speaks newline-delimited
JSON-RPC on its stdin/stdout, and checks:

  1. `server/discover` (modern era, per-request `_meta`, no handshake)
     advertises both protocol versions and this server's identity.
  2. `tools/list` is exactly the four meta-tools — never one tool per
     registered function.
  3. `functions.search` finds each built-in sample by a natural query
     with the right function at top-1.
  4. `functions.execute` on real Rul programs returns results that are
     EXACTLY equal (bit-for-bit f64 equality via JSON round-trip) to
     the same computations performed natively here in the client
     (Python floats are IEEE-754 doubles, same arithmetic).
  5. Runtime registration (issue #5 / ADR-004): a second server
     instance started with `--enable-register` lists six meta-tools
     and completes register -> search -> execute (exact) ->
     unregister -> execute-fails with `unknown fn_id`. The default
     instance above proves registration stays OFF unless opted in.
  6. Persistence (issue #6 / ADR-005): an instance started with
     `--registry-file` registers a function, is killed with SIGKILL
     (no shutdown hook), and after a restart the same fn_id executes
     with the exact same result at the same registry_version.
  7. Binary turbo lane (issue #8 / ADR-007): an instance started
     with `--binary-listen` serves EXECUTE over TCP loopback in
     length-prefixed binary frames; this client re-implements the
     frame format independently, asserts exact-equality against
     native computation, and checks a malformed frame is rejected
     without killing the channel.
  9. Streamable HTTP transport (issue #10 / ADR-008): an instance
     started with `--http-listen` serves the modern era at
     `POST /mcp`; this client drives discover -> search -> execute
     over real HTTP (exact-equality), and checks the transport
     rejections (missing protocol-version header, unsupported
     version -> -32022, evil Origin -> 403, GET -> 405).

  8. Batch execute (issue #9): `functions.execute_batch` with a
     mixed batch (valid + unknown fn_id + bad frame + valid) returns
     per-item outcomes in request order, valid items exact against
     the native computations, and `registry_version` reported once.

Usage:
    python3 tools/dogfood.py [--server PATH] [--guest PATH]

Defaults: server = target/release/rul-mcp-wasm (falls back to
target/debug), guest = the workspace build output used by main.rs.
Exit code 0 = dogfood PASS, 1 = FAIL (every failure is printed).
"""

import argparse
import json
import subprocess
import sys

MODERN_META = {
    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
    "io.modelcontextprotocol/clientCapabilities": {},
    "io.modelcontextprotocol/clientInfo": {"name": "dogfood", "version": "1"},
}

failures = []


def check(label, cond, detail=""):
    if cond:
        print(f"  ok    {label}")
    else:
        print(f"  FAIL  {label}  {detail}")
        failures.append(label)


class Client:
    def __init__(self, server, guest, extra_args=None):
        self.proc = subprocess.Popen(
            [server, "--guest", guest] + (extra_args or []),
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
    text = resp["result"]["content"][0]["text"]
    return json.loads(text)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--server", default=None)
    ap.add_argument("--guest", default=None)
    args = ap.parse_args()

    server = args.server
    if server is None:
        import os

        for cand in ("target/release/rul-mcp-wasm", "target/debug/rul-mcp-wasm"):
            if os.path.exists(cand):
                server = cand
                break
    guest = args.guest or "target/wasm32-unknown-unknown/release/rul_mcp_guest.wasm"

    print(f"dogfood: server={server} guest={guest}")
    client = Client(server, guest)
    try:
        # --- 1. server/discover, modern era, as the very first request.
        resp = client.send("server/discover", {"_meta": MODERN_META})
        result = resp.get("result", {})
        check(
            "discover supportedVersions",
            result.get("supportedVersions") == ["2026-07-28", "2025-06-18"],
            f"got {result.get('supportedVersions')}",
        )
        check(
            "discover serverInfo",
            result.get("serverInfo", {}).get("name") == "rul-mcp-wasm",
            f"got {result.get('serverInfo')}",
        )

        # --- 2. tools/list: exactly the four meta-tools.
        resp = client.send("tools/list", {"_meta": MODERN_META})
        names = [t["name"] for t in resp["result"]["tools"]]
        check(
            "tools/list is exactly the four meta-tools",
            names
            == [
                "functions.search",
                "functions.execute",
                "functions.execute_batch",
                "functions.stats",
            ],
            f"got {names}",
        )

        # --- 3+4. search -> execute each sample, exact-equality vs native.
        # (query, expected top-1 name, inputs, native computation)
        cases = [
            (
                "sum all values total aggregate",
                "sum_values",
                [1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0],
                lambda xs: sum(xs),
            ),
            (
                "weighted dot product",
                "weighted_sum",
                [1, 2, 3, 4, 5, 6, 7, 8, 0.5, 1.0, 1.5, 2.0, 0.5, 1.0, 1.5, 2.0],
                lambda xs: sum(a * b for a, b in zip(xs[:8], xs[8:])),
            ),
            (
                "clamp each value into range then sum",
                "clamp_sum",
                [-5.0, 15.0, 3.0, 0.0, 10.0, 7.5, -1.0, 20.0],
                lambda xs: sum(min(max(x, 0.0), 10.0) for x in xs),
            ),
        ]
        for query, want_name, inputs, native in cases:
            resp = client.call_tool("functions.search", {"query": query, "k": 3})
            check(
                f"search '{query}' not a tool error",
                resp["result"].get("isError") is False,
                f"got {resp}",
            )
            payload = tool_payload(resp)
            results = payload["results"]
            check(
                f"search '{query}' top-1 is {want_name}",
                results and results[0]["name"] == want_name,
                f"got {[r['name'] for r in results]}",
            )
            fn_id = results[0]["fn_id"]

            resp = client.call_tool(
                "functions.execute", {"fn_id": fn_id, "inputs": inputs}
            )
            check(
                f"execute {want_name} not a tool error",
                resp["result"].get("isError") is False,
                f"got {resp}",
            )
            payload = tool_payload(resp)
            expected = native([float(x) for x in inputs])
            check(
                f"execute {want_name} exact-equality (native {expected})",
                payload["result"] == expected,
                f"got {payload['result']}",
            )

        # --- Cross-request health: an error must not poison the server.
        resp = client.call_tool("functions.execute", {"fn_id": 9999, "inputs": [1.0]})
        check(
            "execute unknown fn_id is a tool error, not a crash",
            resp["result"].get("isError") is True,
            f"got {resp}",
        )
        resp = client.call_tool(
            "functions.execute", {"fn_id": 0, "inputs": [1, 1, 1, 1, 1, 1, 1, 1]}
        )
        payload = tool_payload(resp)
        check(
            "server still exact after an error (sum of 8x1.0 == 8.0)",
            payload["result"] == 8.0,
            f"got {payload['result']}",
        )

        # --- 8. execute_batch (issue #9): a mixed batch returns
        # per-item outcomes in order; valid items bit-match the
        # native computations; registry_version reported once.
        resp = client.call_tool(
            "functions.execute_batch",
            {
                "calls": [
                    {"fn_id": 0, "inputs": [1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0]},
                    {"fn_id": 9999, "inputs": [1.0]},
                    {"fn_id": 0, "inputs": [1.0, 2.0]},
                    {"fn_id": 2, "inputs": [-5.0, 15.0, 3.0, 0.0, 10.0, 7.5, -1.0, 20.0]},
                ]
            },
        )
        check(
            "execute_batch is not a tool error",
            resp["result"].get("isError") is False,
            f"got {resp}",
        )
        payload = tool_payload(resp)
        results = payload["results"]
        check(
            "execute_batch registry_version reported once (3)",
            payload["registry_version"] == 3,
            f"got {payload['registry_version']}",
        )
        check(
            "execute_batch per-item outcomes in order (exact, error, error, exact)",
            len(results) == 4
            and results[0].get("result") == 36.0
            and "unknown fn_id" in results[1].get("error", "")
            and "error" in results[2]
            and results[3].get("result")
            == sum(min(max(x, 0.0), 10.0) for x in [-5.0, 15.0, 3.0, 0.0, 10.0, 7.5, -1.0, 20.0]),
            f"got {results}",
        )
    finally:
        client.close()

    # --- 5. Registration flow on an --enable-register instance.
    print("dogfood: registration flow (--enable-register instance)")
    reg = Client(server, guest, ["--enable-register"])
    try:
        resp = reg.send("tools/list", {"_meta": MODERN_META})
        names = [t["name"] for t in resp["result"]["tools"]]
        check(
            "enabled tools/list is the six meta-tools",
            names
            == [
                "functions.search",
                "functions.execute",
                "functions.execute_batch",
                "functions.stats",
                "functions.register",
                "functions.unregister",
            ],
            f"got {names}",
        )
        double_src = (
            "cap 0x0\n"
            "arena 0 len=8 lane=f64x8\n"
            "node $v = ArenaInput f64x8 a=0\n"
            "node $two = ConstF64 f64x1 const=2.0\n"
            "node $d = Mul f64x8 a=$v b=$two\n"
            "node $s = ReduceSum f64x1 a=$d\n"
            "output $s\n"
        )
        resp = reg.call_tool(
            "functions.register",
            {
                "name": "double_sum",
                "description": "Double each value then sum the doubled values",
                "tags": ["double", "sum"],
                "source": double_src,
            },
        )
        check(
            "register double_sum not a tool error",
            resp["result"].get("isError") is False,
            f"got {resp}",
        )
        payload = tool_payload(resp)
        fn_id = payload["fn_id"]
        check(
            "register returns fn_id 3 at registry_version 4",
            fn_id == 3 and payload["registry_version"] == 4,
            f"got {payload}",
        )
        resp = reg.call_tool(
            "functions.search", {"query": "double doubled values", "k": 3}
        )
        payload = tool_payload(resp)
        check(
            "search finds double_sum top-1",
            payload["results"] and payload["results"][0]["name"] == "double_sum",
            f"got {payload['results']}",
        )
        inputs = [1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0]
        resp = reg.call_tool(
            "functions.execute", {"fn_id": fn_id, "inputs": inputs}
        )
        payload = tool_payload(resp)
        check(
            "execute double_sum exact-equality (native 72.0)",
            payload["result"] == 2.0 * sum(inputs),
            f"got {payload['result']}",
        )
        resp = reg.call_tool("functions.unregister", {"fn_id": fn_id})
        payload = tool_payload(resp)
        check(
            "unregister bumps registry_version to 5",
            payload["registry_version"] == 5,
            f"got {payload}",
        )
        resp = reg.call_tool(
            "functions.execute", {"fn_id": fn_id, "inputs": inputs}
        )
        check(
            "execute after unregister is a tool error (unknown fn_id)",
            resp["result"].get("isError") is True
            and "unknown fn_id" in resp["result"]["content"][0]["text"],
            f"got {resp}",
        )
    finally:
        reg.close()

    # --- 6. Persistence: register -> SIGKILL -> restart -> exact.
    print("dogfood: persistence flow (--registry-file, kill -9 restart)")
    import os
    import tempfile

    double_src = (
        "cap 0x0\n"
        "arena 0 len=8 lane=f64x8\n"
        "node $v = ArenaInput f64x8 a=0\n"
        "node $two = ConstF64 f64x1 const=2.0\n"
        "node $d = Mul f64x8 a=$v b=$two\n"
        "node $s = ReduceSum f64x1 a=$d\n"
        "output $s\n"
    )
    inputs = [1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0]
    with tempfile.TemporaryDirectory(prefix="rul-mcp-dogfood-") as td:
        registry_file = os.path.join(td, "registry.json")
        args = ["--enable-register", "--registry-file", registry_file]
        first = Client(server, guest, args)
        resp = first.call_tool(
            "functions.register",
            {
                "name": "double_sum",
                "description": "Double each value then sum the doubled values",
                "tags": ["double", "sum"],
                "source": double_src,
            },
        )
        payload = tool_payload(resp)
        check(
            "persisted register returns fn_id 3 at registry_version 4",
            payload["fn_id"] == 3 and payload["registry_version"] == 4,
            f"got {payload}",
        )
        # SIGKILL: no shutdown hook runs; the snapshot must already
        # be complete on disk from the mutation itself.
        first.proc.kill()
        first.proc.wait(timeout=10)
        check(
            "snapshot file exists after kill -9",
            os.path.exists(registry_file),
        )
        second = Client(server, guest, args)
        try:
            resp = second.call_tool(
                "functions.execute", {"fn_id": 3, "inputs": inputs}
            )
            payload = tool_payload(resp)
            check(
                "execute after kill -9 restart is exact (72.0, version 4)",
                resp["result"].get("isError") is False
                and payload["result"] == 2.0 * sum(inputs)
                and payload["registry_version"] == 4,
                f"got {payload}",
            )
            resp = second.call_tool(
                "functions.search", {"query": "double doubled values", "k": 3}
            )
            payload = tool_payload(resp)
            check(
                "search after restart finds double_sum at fn_id 3",
                payload["results"]
                and payload["results"][0]["name"] == "double_sum"
                and payload["results"][0]["fn_id"] == 3,
                f"got {payload['results']}",
            )
        finally:
            second.close()

    # --- 7. Binary turbo lane (issue #8 / ADR-007): a second server
    # process in --binary-listen mode, driven over a real TCP socket
    # with an independent Python implementation of the frame format.
    print("dogfood: binary turbo lane (--binary-listen, TCP loopback)")
    import socket
    import struct

    proc = subprocess.Popen(
        [server, "--guest", guest, "--binary-listen", "127.0.0.1:0"],
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        banner = proc.stderr.readline()
        check(
            "binary lane banner announces the bound address",
            "binary lane listening on 127.0.0.1:" in banner,
            f"got {banner!r}",
        )
        port = int(banner.rsplit(":", 1)[1].strip())
        sock = socket.create_connection(("127.0.0.1", port), timeout=10)

        def exchange(frame_bytes):
            sock.sendall(frame_bytes)
            header = b""
            while len(header) < 10:
                chunk = sock.recv(10 - len(header))
                if not chunk:
                    raise RuntimeError("binary lane closed the connection")
                header += chunk
            magic, _ver, kind, plen = struct.unpack("<4sBBI", header)
            assert magic == b"RULB", f"bad response magic {magic!r}"
            payload = b""
            while len(payload) < plen:
                chunk = sock.recv(plen - len(payload))
                if not chunk:
                    raise RuntimeError("binary lane closed mid-payload")
                payload += chunk
            return kind, payload

        def frame(kind, payload):
            return struct.pack("<4sBBI", b"RULB", 1, kind, len(payload)) + payload

        def execute(fn_id, inputs):
            payload = struct.pack("<II", fn_id, len(inputs)) + b"".join(
                struct.pack("<d", v) for v in inputs
            )
            kind, resp = exchange(frame(1, payload))
            if kind == 3:
                code = struct.unpack("<I", resp[:4])[0]
                raise RuntimeError(f"binary execute error {code}: {resp[4:].decode()}")
            assert kind == 2, f"unexpected response kind {kind}"
            result, version = struct.unpack("<dQ", resp)
            return result, version

        inputs = [1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0]
        result, version = execute(0, inputs)
        check(
            "binary execute sum_values exact-equality (native 36.0, version 3)",
            result == sum(inputs) and version == 3,
            f"got result={result} version={version}",
        )
        w_inputs = inputs + [0.5, 1.0, 1.5, 2.0, 0.5, 1.0, 1.5, 2.0]
        result, _ = execute(1, w_inputs)
        expected = sum(a * b for a, b in zip(w_inputs[:8], w_inputs[8:]))
        check(
            "binary execute weighted_sum exact-equality",
            result == expected,
            f"got {result}, native {expected}",
        )
        # Malformed frame (bad magic) on the SAME connection: an
        # error frame comes back and the channel stays alive.
        bad = bytearray(
            frame(1, struct.pack("<II", 0, 8) + b"".join(struct.pack("<d", 1.0) for _ in range(8)))
        )
        bad[0:4] = b"XXXX"
        kind, resp = exchange(bytes(bad))
        code = struct.unpack("<I", resp[:4])[0] if len(resp) >= 4 else None
        check(
            "binary malformed frame rejected (kind=error, code=1)",
            kind == 3 and code == 1,
            f"got kind={kind} code={code}",
        )
        result, _ = execute(0, [1.0] * 8)
        check(
            "binary channel exact after a malformed frame (8.0)",
            result == 8.0,
            f"got {result}",
        )

        # Frame v2 (issue #12 / ADR-010): named arenas in (sent in
        # reverse order — names, not positions, route the columns),
        # typed results out. Same connection, v1 already exercised
        # above: the versions interleave.
        def frame_v2(payload):
            return struct.pack("<4sBBI", b"RULB", 2, 4, len(payload)) + payload

        def execute_v2(tag, fn_ids, arenas):
            payload = struct.pack("<BI", tag, len(fn_ids))
            for fn_id in fn_ids:
                payload += struct.pack("<I", fn_id)
            payload += struct.pack("<I", len(arenas))
            for name, col in arenas:
                payload += struct.pack("<H", len(name)) + name.encode()
                payload += struct.pack("<I", len(col))
                payload += b"".join(struct.pack("<d", v) for v in col)
            kind, resp = exchange(frame_v2(payload))
            if kind == 3:
                code = struct.unpack("<I", resp[:4])[0]
                raise RuntimeError(f"binary v2 execute error {code}: {resp[4:].decode()}")
            assert kind == 5, f"unexpected v2 response kind {kind}"
            rtag = resp[0]
            count = struct.unpack("<I", resp[1:5])[0]
            vals = list(struct.unpack(f"<{count}d", resp[5 : 5 + 8 * count]))
            ver = struct.unpack("<Q", resp[5 + 8 * count : 13 + 8 * count])[0]
            return rtag, vals, ver

        weights = [0.5, 1.0, 1.5, 2.0, 0.5, 1.0, 1.5, 2.0]
        rtag, vals, ver = execute_v2(
            1, [1], [("arena1", weights), ("arena0", inputs)]
        )
        check(
            "binary v2 scalar weighted_sum by named arenas (native 50.0, version 3)",
            rtag == 1 and vals == [50.0] and ver == 3,
            f"got tag={rtag} vals={vals} version={ver}",
        )
        rtag, vals, ver = execute_v2(
            2, [1, 1], [("arena0", inputs), ("arena1", weights)]
        )
        check(
            "binary v2 column result (two programs, one snapshot, [50.0, 50.0])",
            rtag == 2 and vals == [50.0, 50.0] and ver == 3,
            f"got tag={rtag} vals={vals} version={ver}",
        )
        sock.close()
    finally:
        proc.kill()
        proc.wait(timeout=10)

    # --- 9. Streamable HTTP transport (issue #10 / ADR-008): a
    # server process in --http-listen mode, driven over real HTTP
    # with Python's http.client (an independent client of the
    # transport; the JSON-RPC handler is the server's shared one).
    print("dogfood: streamable HTTP transport (--http-listen, POST /mcp)")
    import http.client

    proc = subprocess.Popen(
        [server, "--guest", guest, "--http-listen", "127.0.0.1:0"],
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        banner = proc.stderr.readline()
        check(
            "http transport banner announces the bound address",
            "http transport listening on 127.0.0.1:" in banner,
            f"got {banner!r}",
        )
        import re as _re

        port = int(_re.search(r"127\.0\.0\.1:(\d+)", banner).group(1))

        def http_post(req, extra_headers=None, version="2026-07-28"):
            conn = http.client.HTTPConnection("127.0.0.1", port, timeout=10)
            headers = {"Content-Type": "application/json"}
            if version is not None:
                headers["MCP-Protocol-Version"] = version
            headers.update(extra_headers or {})
            conn.request("POST", "/mcp", json.dumps(req), headers)
            resp = conn.getresponse()
            raw = resp.read().decode()
            conn.close()
            return resp.status, resp, json.loads(raw) if raw else None

        status, resp, body = http_post(
            {"jsonrpc": "2.0", "id": 1, "method": "server/discover",
             "params": {"_meta": MODERN_META}}
        )
        check(
            "http discover advertises both versions, no session id minted",
            status == 200
            and body["result"]["supportedVersions"] == ["2026-07-28", "2025-06-18"]
            and resp.getheader("Mcp-Session-Id") is None,
            f"got status={status} body={body}",
        )
        status, _, body = http_post(
            {"jsonrpc": "2.0", "id": 2, "method": "tools/call",
             "params": {"_meta": MODERN_META, "name": "functions.search",
                        "arguments": {"query": "weighted dot product", "k": 3}}}
        )
        payload = tool_payload(body)
        fn_id = payload["results"][0]["fn_id"]
        check(
            "http search finds weighted_sum at top-1",
            status == 200 and payload["results"][0]["name"] == "weighted_sum",
            f"got status={status} payload={payload}",
        )
        w_inputs = [1, 2, 3, 4, 5, 6, 7, 8, 0.5, 1.0, 1.5, 2.0, 0.5, 1.0, 1.5, 2.0]
        status, _, body = http_post(
            {"jsonrpc": "2.0", "id": 3, "method": "tools/call",
             "params": {"_meta": MODERN_META, "name": "functions.execute",
                        "arguments": {"fn_id": fn_id, "inputs": w_inputs}}}
        )
        payload = tool_payload(body)
        expected = sum(a * b for a, b in zip(w_inputs[:8], w_inputs[8:]))
        check(
            "http execute weighted_sum exact-equality (native 50.0)",
            status == 200 and payload["result"] == expected == 50.0,
            f"got status={status} payload={payload}",
        )
        # Transport rejections.
        status, _, body = http_post(
            {"jsonrpc": "2.0", "id": 4, "method": "server/discover",
             "params": {"_meta": MODERN_META}},
            version=None,
        )
        check(
            "http missing MCP-Protocol-Version header -> 400",
            status == 400,
            f"got status={status} body={body}",
        )
        bad_meta = dict(MODERN_META)
        bad_meta["io.modelcontextprotocol/protocolVersion"] = "1999-01-01"
        status, _, body = http_post(
            {"jsonrpc": "2.0", "id": 5, "method": "tools/list",
             "params": {"_meta": bad_meta}},
            version="1999-01-01",
        )
        check(
            "http unsupported version -> 400 with -32022",
            status == 400 and body["error"]["code"] == -32022,
            f"got status={status} body={body}",
        )
        status, _, body = http_post(
            {"jsonrpc": "2.0", "id": 6, "method": "server/discover",
             "params": {"_meta": MODERN_META}},
            extra_headers={"Origin": "https://evil.example.com"},
        )
        check(
            "http non-loopback Origin -> 403",
            status == 403,
            f"got status={status} body={body}",
        )
        conn = http.client.HTTPConnection("127.0.0.1", port, timeout=10)
        conn.request("GET", "/mcp")
        resp = conn.getresponse()
        resp.read()
        conn.close()
        check("http GET -> 405 (POST-only)", resp.status == 405, f"got {resp.status}")
    finally:
        proc.kill()
        proc.wait(timeout=10)

    # --- 10. OAuth 2.1 resource server (issue #11 / ADR-009): a
    # server process with --auth-issuer; this client mints HS256
    # JWTs with Python's stdlib hmac (an independent implementation
    # of the token format) and checks the spec-shaped gate: no
    # token -> 401 + metadata challenge, metadata document,
    # search-only token -> execute 403 insufficient_scope,
    # full-scope token -> execute exact-equality.
    print("dogfood: OAuth 2.1 resource server (--auth-issuer, RFC 9728/8707/9207)")
    import base64
    import hashlib
    import hmac as hmac_mod
    import os
    import time

    ISSUER = "https://issuer.example"
    RESOURCE = "https://mcp.example"
    SECRET = b"dogfood-secret"

    def b64u(data: bytes) -> str:
        return base64.urlsafe_b64encode(data).rstrip(b"=").decode()

    def mint(scope: str) -> str:
        header = b64u(json.dumps({"alg": "HS256", "typ": "JWT"}).encode())
        claims = {"iss": ISSUER, "aud": RESOURCE, "exp": int(time.time()) + 3600,
                  "scope": scope}
        payload = b64u(json.dumps(claims).encode())
        sig = b64u(hmac_mod.new(SECRET, f"{header}.{payload}".encode(),
                                hashlib.sha256).digest())
        return f"{header}.{payload}.{sig}"

    env = dict(os.environ)
    env["RUL_MCP_AUTH_SECRET"] = SECRET.decode()
    proc = subprocess.Popen(
        [server, "--guest", guest, "--http-listen", "127.0.0.1:0",
         "--auth-issuer", ISSUER, "--auth-resource", RESOURCE],
        stderr=subprocess.PIPE, text=True, env=env,
    )
    try:
        banner = proc.stderr.readline()
        check(
            "auth transport banner announces oauth2 resource server",
            "auth: oauth2 resource server" in banner,
            f"got {banner!r}",
        )
        import re
        port = int(re.search(r"127\.0\.0\.1:(\d+)", banner).group(1))

        def auth_post(req, token=None):
            conn = http.client.HTTPConnection("127.0.0.1", port, timeout=10)
            headers = {"Content-Type": "application/json",
                       "MCP-Protocol-Version": "2026-07-28"}
            if token is not None:
                headers["Authorization"] = f"Bearer {token}"
            conn.request("POST", "/mcp", json.dumps(req), headers)
            resp = conn.getresponse()
            raw = resp.read().decode()
            challenge = resp.getheader("WWW-Authenticate")
            status = resp.status
            conn.close()
            return status, challenge, json.loads(raw) if raw else None

        conn = http.client.HTTPConnection("127.0.0.1", port, timeout=10)
        conn.request("GET", "/.well-known/oauth-protected-resource")
        resp = conn.getresponse()
        doc = json.loads(resp.read().decode())
        conn.close()
        check(
            "auth metadata document (RFC 9728)",
            resp.status == 200 and doc["resource"] == RESOURCE
            and doc["authorization_servers"] == [ISSUER]
            and doc["scopes_supported"] == ["functions.search", "functions.execute"],
            f"got status={resp.status} doc={doc}",
        )
        search_req = {"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                      "params": {"_meta": MODERN_META, "name": "functions.search",
                                 "arguments": {"query": "weighted dot product", "k": 3}}}
        status, challenge, body = auth_post(search_req)
        check(
            "auth no token -> 401 with resource_metadata challenge",
            status == 401 and challenge is not None
            and "resource_metadata=" in challenge,
            f"got status={status} challenge={challenge} body={body}",
        )
        status, _, body = auth_post(search_req, token=mint("functions.search"))
        payload = tool_payload(body)
        fn_id = payload["results"][0]["fn_id"]
        check(
            "auth search-only token can search",
            status == 200 and payload["results"][0]["name"] == "weighted_sum",
            f"got status={status} payload={payload}",
        )
        exec_req = {"jsonrpc": "2.0", "id": 2, "method": "tools/call",
                    "params": {"_meta": MODERN_META, "name": "functions.execute",
                               "arguments": {"fn_id": fn_id, "inputs": w_inputs}}}
        status, challenge, body = auth_post(exec_req, token=mint("functions.search"))
        check(
            "auth search-only token -> execute 403 insufficient_scope",
            status == 403 and challenge is not None
            and "insufficient_scope" in challenge,
            f"got status={status} challenge={challenge} body={body}",
        )
        status, _, body = auth_post(exec_req, token=mint("functions.search functions.execute"))
        payload = tool_payload(body)
        check(
            "auth full-scope token execute exact-equality (native 50.0)",
            status == 200 and payload["result"] == 50.0,
            f"got status={status} payload={payload}",
        )
    finally:
        proc.kill()
        proc.wait(timeout=10)

    if failures:
        print(f"\nDOGFOOD VERDICT: FAIL ({len(failures)} check(s) failed)")
        return 1
    print("\nDOGFOOD VERDICT: PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())
