//! Issue #5 gate: runtime function registration over MCP.
//!
//! E2E over stdio against the real server binary:
//! register a new program -> SEARCH finds it -> EXECUTE returns the
//! exact native-oracle result -> unregister -> EXECUTE on that fn_id
//! fails with the documented error ("unknown fn_id", the same error
//! EXECUTE gives for any never-registered id). Plus the safety and
//! bookkeeping edges the issue scope names:
//!
//! - registration is OFF by default (safe for a publicly reachable
//!   deployment, ADR-004): `tools/list` shows only the original
//!   meta-tools and a register call is rejected; `--enable-register`
//!   turns the two extra meta-tools on.
//! - `registry_version` bumps on EVERY successful mutation (register
//!   and unregister) and on nothing else; failed registrations
//!   consume neither a version bump nor an fn_id.
//! - fn_id allocation is monotonic and never reused: after
//!   unregistering fn_id N, the next registration gets a fresh id > N,
//!   and EXECUTE on N stays "unknown fn_id".
//! - a rejected program (assemble error, non-CAP_NONE capability)
//!   goes through the same guest verify-once + CAP_NONE gate as
//!   host-side registration and never enters the registry.
//! - errors never poison the server: the sample functions keep
//!   executing exactly after every failure above.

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

    fn call(&mut self, id: u64, name: &str, arguments: Value) -> Value {
        self.send(&json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {"name": name, "arguments": arguments}
        }))
    }

    fn shutdown(mut self) {
        self.child.kill().unwrap();
        let _ = self.child.wait();
    }
}

fn spawn(extra_args: &[&str]) -> StdioClient {
    let guest = guest_wasm_path();
    assert!(
        guest.exists(),
        "guest module missing at {} — run scripts/build-guest.sh",
        guest.display()
    );
    let mut child = Command::new(env!("CARGO_BIN_EXE_rul-mcp-wasm"))
        .arg("--guest")
        .arg(&guest)
        .args(extra_args)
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

fn tool_text(resp: &Value) -> &str {
    resp["result"]["content"][0]["text"]
        .as_str()
        .expect("tool result text")
}

fn tool_payload(resp: &Value) -> Value {
    serde_json::from_str(tool_text(resp)).expect("tool payload is JSON")
}

fn is_tool_error(resp: &Value) -> bool {
    resp["result"]["isError"] == json!(true)
}

/// A new rul program a client could plausibly register at runtime:
/// double each of eight values, then sum. Native oracle: 2 * sum(xs).
const DOUBLE_SRC: &str = "\
cap 0x0
arena 0 len=8 lane=f64x8
node $v = ArenaInput f64x8 a=0
node $two = ConstF64 f64x1 const=2.0
node $d = Mul f64x8 a=$v b=$two
node $s = ReduceSum f64x1 a=$d
output $s
";

fn register_double(client: &mut StdioClient, id: u64) -> Value {
    client.call(
        id,
        "functions.register",
        json!({
            "name": "double_sum",
            "description": "Double each value then sum the doubled values",
            "tags": ["double", "sum"],
            "source": DOUBLE_SRC,
        }),
    )
}

fn execute(client: &mut StdioClient, id: u64, fn_id: u64, inputs: Value) -> Value {
    client.call(
        id,
        "functions.execute",
        json!({"fn_id": fn_id, "inputs": inputs}),
    )
}

#[test]
fn register_search_execute_unregister_gate_flow() {
    let mut client = spawn(&["--enable-register"]);

    // tools/list grows to exactly the six meta-tools when enabled.
    let resp = client.send(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}));
    let names: Vec<&str> = resp["result"]["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "functions.search",
            "functions.execute",
            "functions.execute_batch",
            "functions.stats",
            "functions.register",
            "functions.unregister"
        ]
    );

    // register -> fn_id 3 (after the three samples), version 3 -> 4.
    let resp = register_double(&mut client, 2);
    assert!(!is_tool_error(&resp), "register failed: {resp}");
    let payload = tool_payload(&resp);
    assert_eq!(payload["fn_id"].as_u64(), Some(3));
    assert_eq!(payload["registry_version"].as_u64(), Some(4));

    // SEARCH finds it, top-1.
    let resp = client.call(
        3,
        "functions.search",
        json!({"query": "double doubled values", "k": 3}),
    );
    assert!(!is_tool_error(&resp));
    let payload = tool_payload(&resp);
    let results = payload["results"].as_array().expect("results");
    assert_eq!(results[0]["name"], "double_sum");
    assert_eq!(results[0]["fn_id"].as_u64(), Some(3));

    // EXECUTE: exact native-oracle result, 2 * (1+..+8) = 72.0.
    let resp = execute(&mut client, 4, 3, json!([1, 2, 3, 4, 5, 6, 7, 8]));
    assert!(!is_tool_error(&resp), "execute failed: {resp}");
    let payload = tool_payload(&resp);
    assert_eq!(payload["result"].as_f64(), Some(72.0));
    assert_eq!(payload["registry_version"].as_u64(), Some(4));

    // unregister -> version bumps again, 4 -> 5.
    let resp = client.call(5, "functions.unregister", json!({"fn_id": 3}));
    assert!(!is_tool_error(&resp), "unregister failed: {resp}");
    let payload = tool_payload(&resp);
    assert_eq!(payload["fn_id"].as_u64(), Some(3));
    assert_eq!(payload["registry_version"].as_u64(), Some(5));

    // EXECUTE on the removed id fails with the documented error.
    let resp = execute(&mut client, 6, 3, json!([1, 2, 3, 4, 5, 6, 7, 8]));
    assert!(is_tool_error(&resp), "execute after unregister: {resp}");
    assert!(
        tool_text(&resp).contains("unknown fn_id 3"),
        "documented error names the id: {}",
        tool_text(&resp)
    );

    // SEARCH no longer returns it.
    let resp = client.call(
        7,
        "functions.search",
        json!({"query": "double doubled values", "k": 5}),
    );
    let payload = tool_payload(&resp);
    let names: Vec<&str> = payload["results"]
        .as_array()
        .expect("results")
        .iter()
        .map(|r| r["name"].as_str().unwrap())
        .collect();
    assert!(
        !names.contains(&"double_sum"),
        "unregistered function still searchable: {names:?}"
    );

    // The server is unharmed: a sample still executes exactly.
    let resp = execute(&mut client, 8, 0, json!([1, 1, 1, 1, 1, 1, 1, 1]));
    assert!(!is_tool_error(&resp));
    let payload = tool_payload(&resp);
    assert_eq!(payload["result"].as_f64(), Some(8.0));
    assert_eq!(payload["registry_version"].as_u64(), Some(5));

    client.shutdown();
}

#[test]
fn registration_is_disabled_by_default() {
    let mut client = spawn(&[]);

    // The default surface: exactly the four always-on meta-tools.
    let resp = client.send(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}));
    let names: Vec<&str> = resp["result"]["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "functions.search",
            "functions.execute",
            "functions.execute_batch",
            "functions.stats"
        ]
    );

    // Register and unregister are not callable tools by default:
    // same -32602 "unknown tool" answer any unlisted tool gets.
    let resp = register_double(&mut client, 2);
    assert_eq!(resp["error"]["code"], -32602, "register by default: {resp}");
    let resp = client.call(3, "functions.unregister", json!({"fn_id": 0}));
    assert_eq!(
        resp["error"]["code"], -32602,
        "unregister by default: {resp}"
    );

    // Nothing mutated: the samples execute at registry_version 3.
    let resp = execute(&mut client, 4, 0, json!([1, 1, 1, 1, 1, 1, 1, 1]));
    assert!(!is_tool_error(&resp));
    let payload = tool_payload(&resp);
    assert_eq!(payload["result"].as_f64(), Some(8.0));
    assert_eq!(payload["registry_version"].as_u64(), Some(3));

    client.shutdown();
}

#[test]
fn registration_edges_version_and_id_accounting() {
    let mut client = spawn(&["--enable-register"]);

    // Missing `source` is a JSON-RPC invalid-params error, no mutation.
    let resp = client.call(
        1,
        "functions.register",
        json!({"name": "x", "description": "y"}),
    );
    assert_eq!(resp["error"]["code"], -32602, "missing source: {resp}");

    // Assemble error: rejected by the guest gate, no mutation.
    let resp = client.call(
        2,
        "functions.register",
        json!({
            "name": "broken",
            "description": "not a rul program",
            "source": "this is not rul source at all",
        }),
    );
    assert!(is_tool_error(&resp), "broken source: {resp}");

    // Capability gate: a program declaring a non-CAP_NONE mask is
    // rejected by the same gate host-side registration uses.
    let cap_src = DOUBLE_SRC.replacen("cap 0x0", "cap 0x1", 1);
    let resp = client.call(
        3,
        "functions.register",
        json!({
            "name": "cap_escape",
            "description": "declares capabilities",
            "source": cap_src,
        }),
    );
    assert!(is_tool_error(&resp), "capability escape: {resp}");

    // The failures above consumed no fn_id and no version: the first
    // successful registration is fn_id 3 at registry_version 4.
    let resp = register_double(&mut client, 4);
    assert!(!is_tool_error(&resp), "register failed: {resp}");
    let payload = tool_payload(&resp);
    assert_eq!(payload["fn_id"].as_u64(), Some(3));
    assert_eq!(payload["registry_version"].as_u64(), Some(4));

    // Same source again: a DISTINCT fn_id (allocation is monotonic,
    // names/sources may repeat), version 5.
    let resp = register_double(&mut client, 5);
    assert!(!is_tool_error(&resp));
    let payload = tool_payload(&resp);
    assert_eq!(payload["fn_id"].as_u64(), Some(4));
    assert_eq!(payload["registry_version"].as_u64(), Some(5));

    // Unregister of an unknown id is a tool error, no version bump.
    let resp = client.call(6, "functions.unregister", json!({"fn_id": 9999}));
    assert!(is_tool_error(&resp), "unregister unknown: {resp}");

    // fn_id range check, same as EXECUTE (#2): 2^32 must not wrap to 0.
    let resp = client.call(7, "functions.unregister", json!({"fn_id": 4294967296u64}));
    assert_eq!(resp["error"]["code"], -32602, "fn_id wrap: {resp}");

    // Unregister fn_id 3 (version 5 -> 6), then register again: the
    // new id is 5 — id 3 is NEVER reused within the registry epoch.
    let resp = client.call(8, "functions.unregister", json!({"fn_id": 3}));
    assert!(!is_tool_error(&resp));
    assert_eq!(tool_payload(&resp)["registry_version"].as_u64(), Some(6));
    let resp = register_double(&mut client, 9);
    assert!(!is_tool_error(&resp));
    let payload = tool_payload(&resp);
    assert_eq!(payload["fn_id"].as_u64(), Some(5));
    assert_eq!(payload["registry_version"].as_u64(), Some(7));

    // The fresh registration executes exactly; the retired id and
    // the surviving duplicate behave as documented.
    let resp = execute(&mut client, 10, 5, json!([1, 2, 3, 4, 5, 6, 7, 8]));
    assert!(!is_tool_error(&resp));
    assert_eq!(tool_payload(&resp)["result"].as_f64(), Some(72.0));
    let resp = execute(&mut client, 11, 3, json!([1, 2, 3, 4, 5, 6, 7, 8]));
    assert!(is_tool_error(&resp));
    assert!(tool_text(&resp).contains("unknown fn_id 3"));
    let resp = execute(&mut client, 12, 4, json!([1, 2, 3, 4, 5, 6, 7, 8]));
    assert!(!is_tool_error(&resp));
    assert_eq!(tool_payload(&resp)["result"].as_f64(), Some(72.0));

    client.shutdown();
}
