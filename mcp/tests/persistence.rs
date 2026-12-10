//! Issue #6 gate (E2E over stdio, real server binary):
//! register -> kill -9 -> restart -> SEARCH/EXECUTE return identical
//! results with the same fn_ids and registry_version. Plus:
//!
//! - the snapshot is seeded at first startup (samples included), so
//!   even a server that never sees a client mutation restarts with
//!   its samples at the same ids;
//! - mutations after a restore keep the id space monotonic across
//!   the restart (no reuse of retired ids);
//! - a corrupt snapshot aborts startup with a nonzero exit — the
//!   server never silently serves an empty registry instead;
//! - without `--registry-file` nothing changes (covered by the rest
//!   of the regression pack; this file always passes the flag).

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

    /// kill -9: no shutdown hook, no cleanup — the crash the issue
    /// gate is written against.
    fn kill9(mut self) {
        self.child.kill().unwrap();
        let _ = self.child.wait();
    }
}

fn spawn(registry_file: &PathBuf) -> StdioClient {
    let guest = guest_wasm_path();
    assert!(
        guest.exists(),
        "guest module missing at {} — run scripts/build-guest.sh",
        guest.display()
    );
    let mut child = Command::new(env!("CARGO_BIN_EXE_rul-mcp-wasm"))
        .arg("--guest")
        .arg(&guest)
        .arg("--enable-register")
        .arg("--registry-file")
        .arg(registry_file)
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

const DOUBLE_SRC: &str = "\
cap 0x0
arena 0 len=8 lane=f64x8
node $v = ArenaInput f64x8 a=0
node $two = ConstF64 f64x1 const=2.0
node $d = Mul f64x8 a=$v b=$two
node $s = ReduceSum f64x1 a=$d
output $s
";

fn temp_registry(test: &str) -> (PathBuf, PathBuf) {
    let dir = std::env::temp_dir().join(format!(
        "rul-mcp-e2e-persistence-{test}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let file = dir.join("registry.json");
    (dir, file)
}

fn execute(client: &mut StdioClient, id: u64, fn_id: u64) -> Value {
    client.call(
        id,
        "functions.execute",
        json!({"fn_id": fn_id, "inputs": [1, 2, 3, 4, 5, 6, 7, 8]}),
    )
}

#[test]
fn register_kill9_restart_gate_flow() {
    let (dir, file) = temp_registry("gate");

    // First run: snapshot seeded with the samples at startup. The
    // guest load takes seconds (Cranelift compile), so wait for the
    // seed file instead of asserting the instant after spawn.
    let mut client = spawn(&file);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while !file.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "initial snapshot seeded at startup"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let resp = client.call(
        1,
        "functions.register",
        json!({
            "name": "double_sum",
            "description": "Double each value then sum the doubled values",
            "tags": ["double", "sum"],
            "source": DOUBLE_SRC,
        }),
    );
    assert!(!is_tool_error(&resp), "register failed: {resp}");
    let payload = tool_payload(&resp);
    assert_eq!(payload["fn_id"].as_u64(), Some(3));
    assert_eq!(payload["registry_version"].as_u64(), Some(4));
    let resp = execute(&mut client, 2, 3);
    assert_eq!(tool_payload(&resp)["result"].as_f64(), Some(72.0));
    client.kill9();

    // Restart: same fn_id, same version, exact same result.
    let mut client = spawn(&file);
    let resp = client.call(
        1,
        "functions.search",
        json!({"query": "double doubled values", "k": 3}),
    );
    let payload = tool_payload(&resp);
    assert_eq!(payload["results"][0]["name"], "double_sum");
    assert_eq!(payload["results"][0]["fn_id"].as_u64(), Some(3));
    let resp = execute(&mut client, 2, 3);
    assert!(!is_tool_error(&resp), "execute after restart: {resp}");
    let payload = tool_payload(&resp);
    assert_eq!(payload["result"].as_f64(), Some(72.0));
    assert_eq!(payload["registry_version"].as_u64(), Some(4));
    // The samples survived at their original ids too.
    let resp = execute(&mut client, 3, 0);
    assert_eq!(tool_payload(&resp)["result"].as_f64(), Some(36.0));

    // Mutations continue monotonically across the restart: the next
    // registration is fn_id 4 (never a reused id), version 5; an
    // unregister persists as version 6.
    let resp = client.call(
        4,
        "functions.register",
        json!({
            "name": "double_again",
            "description": "Double each value then sum, registered after a restart",
            "tags": ["double"],
            "source": DOUBLE_SRC,
        }),
    );
    let payload = tool_payload(&resp);
    assert_eq!(payload["fn_id"].as_u64(), Some(4));
    assert_eq!(payload["registry_version"].as_u64(), Some(5));
    let resp = client.call(5, "functions.unregister", json!({"fn_id": 3}));
    assert!(!is_tool_error(&resp));
    assert_eq!(tool_payload(&resp)["registry_version"].as_u64(), Some(6));
    client.kill9();

    // Second restart: the unregister persisted, the survivor is exact.
    let mut client = spawn(&file);
    let resp = execute(&mut client, 1, 3);
    assert!(is_tool_error(&resp));
    assert!(tool_text(&resp).contains("unknown fn_id 3"));
    let resp = execute(&mut client, 2, 4);
    assert!(!is_tool_error(&resp));
    let payload = tool_payload(&resp);
    assert_eq!(payload["result"].as_f64(), Some(72.0));
    assert_eq!(payload["registry_version"].as_u64(), Some(6));
    client.kill9();

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn corrupt_snapshot_aborts_startup() {
    let (dir, file) = temp_registry("corrupt");
    std::fs::write(&file, b"{\"format\":1,\"registry_vers").unwrap();
    let guest = guest_wasm_path();
    let output = Command::new(env!("CARGO_BIN_EXE_rul-mcp-wasm"))
        .arg("--guest")
        .arg(&guest)
        .arg("--registry-file")
        .arg(&file)
        .stdin(Stdio::null())
        .output()
        .expect("run server against corrupt snapshot");
    assert!(
        !output.status.success(),
        "server must refuse to start on a corrupt snapshot"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("persistence"),
        "startup error names the persistence layer: {stderr}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
