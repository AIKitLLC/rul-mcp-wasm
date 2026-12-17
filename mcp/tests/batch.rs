//! Issue #9 gate: `functions.execute_batch` — many calls, one round-trip.
//!
//! E2E over stdio against the real server binary. The gate from the
//! issue body: a mixed batch (valid + unknown fn_id + bad frame)
//! returns per-item outcomes in request order, one bad item never
//! fails the whole batch, and single-execute results bit-match batch
//! results. Plus the scope edges:
//!
//! - `registry_version` is reported ONCE per batch; every item runs
//!   against the registry snapshot at batch start (execute never
//!   mutates the registry, so the version cannot move mid-batch).
//! - Batch size is capped at `MAX_BATCH_CALLS`; an over-cap batch is
//!   a whole-request -32602, while malformed ITEMS are per-item
//!   errors, never whole-batch failures.
//! - A trapping / non-finite item does not poison the server: later
//!   items in the same batch and later requests still execute
//!   exactly (cross-interaction with the #2/#3 hardening).
//! - With registration enabled (#5), a batch can execute a function
//!   registered earlier in the same session, and the reported
//!   version is the post-registration one.

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use rul_mcp_wasm::MAX_BATCH_CALLS;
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

fn tool_payload(resp: &Value) -> Value {
    let text = resp["result"]["content"][0]["text"]
        .as_str()
        .expect("tool result text");
    serde_json::from_str(text).expect("tool payload is JSON")
}

const SUM_INPUTS: [f64; 8] = [1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0]; // sum_values -> 36.0
const WEIGHTED_INPUTS: [f64; 16] = [
    1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0, // values
    0.5, 1.0, 1.5, 2.0, 0.5, 1.0, 1.5, 2.0, // weights -> 50.0
];

#[test]
fn batch_mixed_outcomes_in_order_and_bit_match_single() {
    let mut client = spawn(&[]);

    // Single executes first: the oracle the batch must bit-match.
    let single_sum = client.call(
        1,
        "functions.execute",
        json!({"fn_id": 0, "inputs": SUM_INPUTS}),
    );
    assert_eq!(single_sum["result"]["isError"], false);
    let single_sum = tool_payload(&single_sum);
    let single_weighted = client.call(
        2,
        "functions.execute",
        json!({"fn_id": 1, "inputs": WEIGHTED_INPUTS}),
    );
    let single_weighted = tool_payload(&single_weighted);

    // Mixed batch: valid, unknown fn_id, bad frame, valid — in order.
    let resp = client.call(
        3,
        "functions.execute_batch",
        json!({"calls": [
            {"fn_id": 0, "inputs": SUM_INPUTS},
            {"fn_id": 9999, "inputs": [1.0]},
            {"fn_id": 0, "inputs": [1.0, 2.0]},
            {"fn_id": 1, "inputs": WEIGHTED_INPUTS},
        ]}),
    );
    assert_eq!(
        resp["result"]["isError"], false,
        "one bad item must never fail the whole batch: {resp}"
    );
    let payload = tool_payload(&resp);
    assert_eq!(
        payload["registry_version"].as_u64(),
        Some(3),
        "registry_version reported once per batch"
    );
    let results = payload["results"].as_array().expect("results array");
    assert_eq!(results.len(), 4, "one outcome per request, in order");

    // Item 0: valid, bit-matches the single execute.
    assert_eq!(results[0]["fn_id"].as_u64(), Some(0));
    assert_eq!(
        results[0]["result"].as_f64().map(f64::to_bits),
        single_sum["result"].as_f64().map(f64::to_bits),
        "batch result bit-matches single execute"
    );
    // Item 1: unknown fn_id is a per-item error.
    assert_eq!(results[1]["fn_id"].as_u64(), Some(9999));
    assert!(
        results[1]["error"]
            .as_str()
            .unwrap_or("")
            .contains("unknown fn_id"),
        "unknown fn_id item: {}",
        results[1]
    );
    // Item 2: bad frame (2 inputs for an 8-wide arena) is a per-item error.
    assert_eq!(results[2]["fn_id"].as_u64(), Some(0));
    assert!(
        results[2].get("error").is_some(),
        "bad frame item: {}",
        results[2]
    );
    assert!(results[2].get("result").is_none());
    // Item 3: the valid item AFTER the failures still executed exactly.
    assert_eq!(
        results[3]["result"].as_f64().map(f64::to_bits),
        single_weighted["result"].as_f64().map(f64::to_bits),
        "item after failures bit-matches single execute"
    );

    // Cross-interaction: the server is unharmed — a single execute
    // after the mixed batch still returns the exact result.
    let after = client.call(
        4,
        "functions.execute",
        json!({"fn_id": 0, "inputs": SUM_INPUTS}),
    );
    assert_eq!(tool_payload(&after)["result"].as_f64(), Some(36.0));

    client.child.kill().unwrap();
    let _ = client.child.wait();
}

#[test]
fn batch_per_item_validation_errors_never_fail_the_batch() {
    let mut client = spawn(&[]);

    let resp = client.call(
        1,
        "functions.execute_batch",
        json!({"calls": [
            {"fn_id": 4294967296u64, "inputs": [1.0]},
            {"fn_id": 0, "inputs": ["not-a-number"]},
            {"fn_id": 0},
            {"inputs": [1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0]},
            42,
            {"fn_id": 0, "inputs": [1e308, 1e308, 1e308, 1e308, 1e308, 1e308, 1e308, 1e308]},
            {"fn_id": 0, "inputs": SUM_INPUTS},
        ]}),
    );
    assert_eq!(resp["result"]["isError"], false, "batch survives: {resp}");
    let payload = tool_payload(&resp);
    let results = payload["results"].as_array().unwrap();
    assert_eq!(results.len(), 7);
    for (i, item) in results.iter().enumerate().take(6) {
        assert!(
            item.get("error").is_some(),
            "item {i} must be a per-item error: {item}"
        );
        assert!(item.get("result").is_none(), "item {i} has no result");
    }
    // The non-finite item (index 5) names the non-finite failure,
    // exactly like single execute (#2) — never a silent null result.
    assert!(
        results[5]["error"]
            .as_str()
            .unwrap_or("")
            .contains("non-finite"),
        "non-finite item: {}",
        results[5]
    );
    // And the trailing valid item still executed exactly.
    assert_eq!(results[6]["result"].as_f64(), Some(36.0));

    client.child.kill().unwrap();
    let _ = client.child.wait();
}

#[test]
fn batch_whole_request_shape_and_cap() {
    let mut client = spawn(&[]);

    // Missing `calls` -> whole-request -32602 (same family as
    // functions.execute's missing-argument errors).
    let resp = client.call(1, "functions.execute_batch", json!({}));
    assert_eq!(resp["error"]["code"], -32602, "missing calls: {resp}");

    // `calls` not an array -> -32602.
    let resp = client.call(2, "functions.execute_batch", json!({"calls": {"fn_id": 0}}));
    assert_eq!(resp["error"]["code"], -32602, "non-array calls: {resp}");

    // Empty batch is well-formed: no items, version still reported once.
    let resp = client.call(3, "functions.execute_batch", json!({"calls": []}));
    assert_eq!(resp["result"]["isError"], false);
    let payload = tool_payload(&resp);
    assert_eq!(payload["results"].as_array().unwrap().len(), 0);
    assert_eq!(payload["registry_version"].as_u64(), Some(3));

    // Exactly at the cap: accepted.
    let at_cap: Vec<Value> = (0..MAX_BATCH_CALLS)
        .map(|_| json!({"fn_id": 0, "inputs": SUM_INPUTS}))
        .collect();
    let resp = client.call(4, "functions.execute_batch", json!({"calls": at_cap}));
    assert_eq!(resp["result"]["isError"], false, "at-cap batch: {resp}");
    assert_eq!(
        tool_payload(&resp)["results"].as_array().unwrap().len(),
        MAX_BATCH_CALLS
    );

    // One over the cap: whole-request -32602, nothing executed.
    let over_cap: Vec<Value> = (0..=MAX_BATCH_CALLS)
        .map(|_| json!({"fn_id": 0, "inputs": SUM_INPUTS}))
        .collect();
    let resp = client.call(5, "functions.execute_batch", json!({"calls": over_cap}));
    assert_eq!(resp["error"]["code"], -32602, "over-cap batch: {resp}");

    client.child.kill().unwrap();
    let _ = client.child.wait();
}

#[test]
fn batch_is_listed_and_uses_post_registration_snapshot() {
    let mut client = spawn(&["--enable-register"]);

    // tools/list advertises the batch tool alongside the others.
    let resp = client.send(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}));
    let names: Vec<&str> = resp["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(
        names.contains(&"functions.execute_batch"),
        "tools/list: {names:?}"
    );

    // Register a new function (double each of 8 values, then sum):
    // version 3 -> 4, fn_id 3.
    let resp = client.call(
        2,
        "functions.register",
        json!({
            "name": "double_sum",
            "description": "Double each value then sum",
            "tags": ["double", "sum"],
            "source": "cap 0x0\narena 0 len=8 lane=f64x8\nnode $v = ArenaInput f64x8 a=0\nnode $t = ConstF64 f64x1 const=2.0\nnode $d = Mul f64x8 a=$v b=$t\nnode $s = ReduceSum f64x1 a=$d\noutput $s\n"
        }),
    );
    assert_eq!(resp["result"]["isError"], false, "register: {resp}");
    assert_eq!(tool_payload(&resp)["fn_id"].as_u64(), Some(3));

    // Batch over the new function + a sample: the single reported
    // registry_version is the post-registration snapshot (4).
    let resp = client.call(
        3,
        "functions.execute_batch",
        json!({"calls": [
            {"fn_id": 3, "inputs": SUM_INPUTS},
            {"fn_id": 0, "inputs": SUM_INPUTS},
        ]}),
    );
    let payload = tool_payload(&resp);
    assert_eq!(payload["registry_version"].as_u64(), Some(4));
    let results = payload["results"].as_array().unwrap();
    assert_eq!(results[0]["result"].as_f64(), Some(72.0));
    assert_eq!(results[1]["result"].as_f64(), Some(36.0));

    client.child.kill().unwrap();
    let _ = client.child.wait();
}

// ---------------------------------------------------------------------------
// Issue #26: execute_batch snapshot isolation under concurrent mutations.
// ---------------------------------------------------------------------------

#[test]
fn batch_snapshot_isolated_from_concurrent_register_and_unregister() {
    use std::path::PathBuf;
    use std::sync::{mpsc, Arc};
    use std::time::Duration;

    use rul_mcp_host::{Host, HostError};
    use rul_mcp_wasm::{register_samples, Server};

    let wasm_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../target/wasm32-unknown-unknown/release/rul_mcp_guest.wasm");
    let mut host = Host::load_guest_file_with_pool(&wasm_path, 2).expect("load pooled host");
    register_samples(&mut host);
    let mut server = Server::new(host);
    let host = server.shared_host();

    const DOUBLE_SUM: &str = "cap 0x0\narena 0 len=8 lane=f64x8\nnode $v = ArenaInput f64x8 a=0\nnode $t = ConstF64 f64x1 const=2.0\nnode $d = Mul f64x8 a=$v b=$t\nnode $s = ReduceSum f64x1 a=$d\noutput $s\n";

    // Part A: deterministic barrier test on Host::batch_snapshot().
    // While the batch holds the start snapshot (version 3), a concurrent
    // thread trying to register fn_id 3 and unregister fn_id 0 MUST NOT
    // become visible until the batch drops its snapshot.
    let (entered_tx, entered_rx) = mpsc::channel();
    let (mutator_done_tx, mutator_done_rx) = mpsc::channel();

    let host_mut = Arc::clone(&host);
    let mutator = std::thread::spawn(move || {
        entered_rx.recv().unwrap();
        let new_id = host_mut
            .register_function("double_sum", "Double then sum", &["double"], DOUBLE_SUM)
            .expect("register");
        assert_eq!(new_id, 3);
        host_mut.unregister_function(0).expect("unregister 0");
        mutator_done_tx.send(()).unwrap();
    });

    {
        let snap = host.batch_snapshot();
        assert_eq!(snap.registry_version(), 3);
        let first = snap.execute(0, &SUM_INPUTS).expect("item 1");
        assert_eq!(first.result, 36.0);
        assert_eq!(first.registry_version, 3);

        // Unblock the mutator thread and give it time to attempt the write lock.
        entered_tx.send(()).unwrap();
        std::thread::sleep(Duration::from_millis(30));

        // Mutator must still be blocked on the registry write lock.
        assert!(
            mutator_done_rx.try_recv().is_err(),
            "mutator must not commit while batch snapshot is active"
        );

        // Item 2 sees the EXACT start snapshot: fn_id 0 still exists,
        // fn_id 3 does not exist yet, and version is still 3.
        let second = snap.execute(0, &SUM_INPUTS).expect("item 2");
        assert_eq!(second.result, 36.0);
        assert_eq!(second.registry_version, 3);
        assert!(matches!(
            snap.execute(3, &SUM_INPUTS),
            Err(HostError::UnknownFunction(3))
        ));
    }

    // Once the batch snapshot drops, the mutator completes immediately.
    mutator_done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("mutator should finish after batch snapshot drops");
    mutator.join().unwrap();

    // Part B: through Server::handle_line (functions.execute_batch),
    // verify the new post-mutation snapshot (version 5) is visible cleanly.
    let req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "functions.execute_batch",
            "arguments": {
                "calls": [
                    {"fn_id": 3, "inputs": SUM_INPUTS},
                    {"fn_id": 0, "inputs": SUM_INPUTS}
                ]
            }
        }
    })
    .to_string();
    let resp: Value = serde_json::from_str(&server.handle_line(&req).unwrap()).unwrap();
    let payload = tool_payload(&resp);
    assert_eq!(payload["registry_version"].as_u64(), Some(5));
    let results = payload["results"].as_array().unwrap();
    assert_eq!(results[0]["result"].as_f64(), Some(72.0));
    assert!(results[1]["error"].is_string(), "fn_id 0 was unregistered");
}
