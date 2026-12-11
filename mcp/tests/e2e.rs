//! End-to-end test: drive the real server binary over stdio with
//! initialize + tools/list + functions.search + functions.execute and
//! assert the responses. Requires the guest module (scripts/build-guest.sh).

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde_json::{json, Value};

fn guest_wasm_path() -> PathBuf {
    if let Ok(p) = std::env::var("RUL_MCP_GUEST_WASM") {
        return PathBuf::from(p);
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../target/wasm32-unknown-unknown/release/rul_mcp_guest.wasm")
}

struct StdioClient {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl StdioClient {
    fn send(&mut self, req: &Value) -> Value {
        writeln!(self.stdin, "{req}").unwrap();
        self.stdin.flush().unwrap();
        let mut line = String::new();
        self.stdout.read_line(&mut line).unwrap();
        assert!(!line.is_empty(), "server closed stdout unexpectedly");
        serde_json::from_str(&line).unwrap()
    }
}

fn tool_payload(resp: &Value) -> Value {
    let text = resp["result"]["content"][0]["text"]
        .as_str()
        .expect("tool result text");
    serde_json::from_str(text).expect("tool payload is JSON")
}

#[test]
fn mcp_stdio_end_to_end() {
    let guest = guest_wasm_path();
    assert!(
        guest.exists(),
        "guest module missing at {} — run scripts/build-guest.sh",
        guest.display()
    );
    let mut child = Command::new(env!("CARGO_BIN_EXE_rul-mcp-wasm"))
        .arg("--guest")
        .arg(&guest)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn server");
    let stdin = child.stdin.take().unwrap();
    let stdout = BufReader::new(child.stdout.take().unwrap());
    let mut client = StdioClient {
        child,
        stdin,
        stdout,
    };

    // initialize
    let resp = client.send(&json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "e2e", "version": "0"}}
    }));
    assert_eq!(resp["result"]["serverInfo"]["name"], "rul-mcp-wasm");

    // ping
    let resp = client.send(&json!({"jsonrpc": "2.0", "id": 2, "method": "ping"}));
    assert_eq!(resp["id"], 2);
    assert!(resp.get("result").is_some());

    // tools/list: exactly the four meta-tools, NOT one per function.
    let resp = client.send(&json!({"jsonrpc": "2.0", "id": 3, "method": "tools/list"}));
    let tools = resp["result"]["tools"].as_array().expect("tools array");
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(
        names,
        [
            "functions.search",
            "functions.execute",
            "functions.execute_batch",
            "functions.stats"
        ]
    );

    // search: the weighted dot product function must be top-1.
    let resp = client.send(&json!({
        "jsonrpc": "2.0", "id": 4, "method": "tools/call",
        "params": {"name": "functions.search", "arguments": {"query": "weighted dot product", "k": 3}}
    }));
    assert_eq!(resp["result"]["isError"], false);
    let payload = tool_payload(&resp);
    let results = payload["results"].as_array().expect("results");
    assert!(!results.is_empty());
    assert_eq!(results[0]["name"], "weighted_sum");
    let fn_id = results[0]["fn_id"].as_u64().unwrap();

    // execute it: values . weights = 50.0 exactly.
    let resp = client.send(&json!({
        "jsonrpc": "2.0", "id": 5, "method": "tools/call",
        "params": {"name": "functions.execute", "arguments": {
            "fn_id": fn_id,
            "inputs": [1,2,3,4,5,6,7,8, 0.5,1.0,1.5,2.0,0.5,1.0,1.5,2.0]
        }}
    }));
    assert_eq!(resp["result"]["isError"], false);
    let payload = tool_payload(&resp);
    assert_eq!(payload["result"].as_f64(), Some(50.0));
    assert_eq!(
        payload["registry_version"].as_u64(),
        Some(3),
        "three sample functions registered at startup"
    );

    // unknown method -> JSON-RPC error
    let resp = client.send(&json!({"jsonrpc": "2.0", "id": 6, "method": "nope/nope"}));
    assert_eq!(resp["error"]["code"], -32601);

    client.child.kill().unwrap();
    let _ = client.child.wait();
}

// ---------------------------------------------------------------------------
// Slice 2: modern era (MCP revision 2026-07-28, stateless) + era rules.
// The legacy test above is the Slice-1 flow and must keep passing
// unchanged; everything below exercises the new surface.
// ---------------------------------------------------------------------------

fn spawn_client() -> StdioClient {
    let guest = guest_wasm_path();
    assert!(
        guest.exists(),
        "guest module missing at {} — run scripts/build-guest.sh",
        guest.display()
    );
    let mut child = Command::new(env!("CARGO_BIN_EXE_rul-mcp-wasm"))
        .arg("--guest")
        .arg(&guest)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn server");
    let stdin = child.stdin.take().unwrap();
    let stdout = BufReader::new(child.stdout.take().unwrap());
    StdioClient {
        child,
        stdin,
        stdout,
    }
}

fn modern_meta() -> Value {
    json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientCapabilities": {},
        "io.modelcontextprotocol/clientInfo": {"name": "e2e-modern", "version": "0"}
    })
}

#[test]
fn mcp_stdio_modern_era_end_to_end() {
    let mut client = spawn_client();

    // server/discover as the VERY FIRST request — no initialize.
    let resp = client.send(&json!({
        "jsonrpc": "2.0", "id": 1, "method": "server/discover",
        "params": {"_meta": modern_meta()}
    }));
    let versions = resp["result"]["supportedVersions"]
        .as_array()
        .expect("supportedVersions array");
    let versions: Vec<&str> = versions.iter().map(|v| v.as_str().unwrap()).collect();
    assert_eq!(versions, ["2026-07-28", "2025-06-18"]);
    assert!(resp["result"]["capabilities"]["tools"].is_object());
    assert_eq!(resp["result"]["serverInfo"]["name"], "rul-mcp-wasm");

    // tools/list with per-request _meta, still no initialize: result
    // carries serverInfo in _meta plus the cache hints, and the tool
    // list is still exactly the four meta-tools.
    let resp = client.send(&json!({
        "jsonrpc": "2.0", "id": 2, "method": "tools/list",
        "params": {"_meta": modern_meta()}
    }));
    assert_eq!(
        resp["result"]["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
        "rul-mcp-wasm"
    );
    assert_eq!(resp["result"]["ttlMs"], 3_600_000);
    assert_eq!(resp["result"]["cacheScope"], "public");
    let tools = resp["result"]["tools"].as_array().expect("tools array");
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(
        names,
        [
            "functions.search",
            "functions.execute",
            "functions.execute_batch",
            "functions.stats"
        ]
    );

    // search with _meta, no initialize ever sent.
    let resp = client.send(&json!({
        "jsonrpc": "2.0", "id": 3, "method": "tools/call",
        "params": {"name": "functions.search", "arguments": {"query": "weighted dot product", "k": 3},
                   "_meta": modern_meta()}
    }));
    assert_eq!(resp["result"]["isError"], false);
    assert_eq!(
        resp["result"]["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
        "rul-mcp-wasm"
    );
    let payload = tool_payload(&resp);
    let results = payload["results"].as_array().expect("results");
    assert_eq!(results[0]["name"], "weighted_sum");
    let fn_id = results[0]["fn_id"].as_u64().unwrap();

    // execute with _meta: weighted sum is still exactly 50.0.
    let resp = client.send(&json!({
        "jsonrpc": "2.0", "id": 4, "method": "tools/call",
        "params": {"name": "functions.execute", "arguments": {
            "fn_id": fn_id,
            "inputs": [1,2,3,4,5,6,7,8, 0.5,1.0,1.5,2.0,0.5,1.0,1.5,2.0]
        }, "_meta": modern_meta()}
    }));
    assert_eq!(resp["result"]["isError"], false);
    let payload = tool_payload(&resp);
    assert_eq!(payload["result"].as_f64(), Some(50.0));
    assert_eq!(payload["registry_version"].as_u64(), Some(3));

    // ping was REMOVED in revision 2026-07-28: in the modern era it
    // is an unknown method.
    let resp = client.send(&json!({
        "jsonrpc": "2.0", "id": 5, "method": "ping",
        "params": {"_meta": modern_meta()}
    }));
    assert_eq!(resp["error"]["code"], -32601);

    client.child.kill().unwrap();
    let _ = client.child.wait();
}

#[test]
fn mcp_stdio_bare_first_request_is_modern() {
    let mut client = spawn_client();

    // Neither initialize nor _meta: stateless is the default, so the
    // connection is treated as modern and results carry _meta.
    let resp = client.send(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}));
    assert_eq!(
        resp["result"]["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
        "rul-mcp-wasm"
    );
    assert!(resp["result"]["ttlMs"].is_number());
    assert_eq!(resp["result"]["cacheScope"], "public");

    // And execute works on the same connection (fn_id 0 = sum_values,
    // the first sample registered at startup): 8 x 1.0 = 8.0.
    let resp = client.send(&json!({
        "jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": {"name": "functions.execute", "arguments": {"fn_id": 0, "inputs": [1,1,1,1,1,1,1,1]}}
    }));
    assert_eq!(resp["result"]["isError"], false);
    let payload = tool_payload(&resp);
    assert_eq!(payload["result"].as_f64(), Some(8.0));

    client.child.kill().unwrap();
    let _ = client.child.wait();
}

#[test]
fn mcp_stdio_modern_unsupported_version_rejected() {
    let mut client = spawn_client();

    let resp = client.send(&json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/list",
        "params": {"_meta": {
            "io.modelcontextprotocol/protocolVersion": "1999-01-01",
            "io.modelcontextprotocol/clientCapabilities": {}
        }}
    }));
    // UnsupportedProtocolVersionError: the dedicated -32022 code of
    // revision 2026-07-28, with the versions in the error data.
    assert_eq!(resp["error"]["code"], -32022);
    let message = resp["error"]["message"].as_str().expect("error message");
    assert!(
        message.contains("1999-01-01"),
        "error names the rejected version: {message}"
    );
    assert_eq!(resp["error"]["data"]["requested"], "1999-01-01");
    assert_eq!(
        resp["error"]["data"]["supported"],
        json!(["2026-07-28", "2025-06-18"]),
        "error data names the supported versions"
    );

    client.child.kill().unwrap();
    let _ = client.child.wait();
}
