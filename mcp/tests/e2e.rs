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

    // tools/list: exactly the two meta-tools, NOT one per function.
    let resp = client.send(&json!({"jsonrpc": "2.0", "id": 3, "method": "tools/list"}));
    let tools = resp["result"]["tools"].as_array().expect("tools array");
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["functions.search", "functions.execute"]);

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
