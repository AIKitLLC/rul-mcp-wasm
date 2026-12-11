//! Issue #20 gate: `functions.stats` observability.
//!
//! A scripted workload runs through `Server::handle_line` in BOTH
//! eras; the stats snapshot afterwards must reflect the script
//! EXACTLY (counts, error counts, trap counts, latency buckets
//! summing to count). Pinned semantics (docs/PROTOCOL.md):
//!
//! - Only `tools/call` dispatches to a KNOWN tool are counted, keyed
//!   by (tool, era). Unknown tools and protocol-level rejections
//!   before dispatch are not counted.
//! - The snapshot a `functions.stats` call returns does NOT include
//!   that stats call itself (the snapshot is taken before the call
//!   is recorded); the NEXT snapshot shows it.
//! - `functions.execute_batch` counts as ONE request; its
//!   error_count grows by the number of FAILED ITEMS and its
//!   trap_count by the number of TRAPPED ITEMS (per-item outcomes
//!   are the batch's real error surface). A malformed batch itself
//!   (-32602) counts as one error, like any other tool.
//! - Stats state is shared across connections of one server
//!   process: a `fresh_connection` sees the first connection's
//!   counts and adds its own under its era.
//!
//! The trap in the script is a real guest trap: the fuel burner
//! from the issue #3 limits suite (20 chained squarings over 1M
//! elements blows the 500M fuel budget), driven through the JSON
//! lane this time.
//!
//! Requires the guest module: build it first with
//! scripts/build-guest.sh (or set RUL_MCP_GUEST_WASM to its path).

use std::path::PathBuf;

use rul_mcp_host::Host;
use rul_mcp_wasm::{register_samples, Server};
use serde_json::{json, Value};

/// The fuel burner source shape from host/tests/limits.rs: a chain
/// of `chain` squarings over a `len`-element arena. (1M, 20) is
/// calibrated there to exceed EXECUTE_FUEL and trap.
fn chain_src(len: usize, chain: usize) -> String {
    let mut s = String::new();
    s.push_str("cap 0x0\n");
    s.push_str(&format!("arena 0 len={len} lane=f64x8\n"));
    s.push_str("node $v = ArenaInput f64x8 a=0\n");
    s.push_str("node $x0 = Mul f64x8 a=$v b=$v\n");
    for i in 1..chain {
        s.push_str(&format!(
            "node $x{i} = Mul f64x8 a=$x{} b=$x{}\n",
            i - 1,
            i - 1
        ));
    }
    s.push_str(&format!("node $s = ReduceSum f64x1 a=$x{}\n", chain - 1));
    s.push_str("output $s\n");
    s
}

fn live_server_with_burner() -> (Server, u32) {
    let guest = if let Ok(p) = std::env::var("RUL_MCP_GUEST_WASM") {
        PathBuf::from(p)
    } else {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../target/wasm32-unknown-unknown/release/rul_mcp_guest.wasm")
    };
    let mut host = Host::load_guest_file(&guest).expect("guest module loads");
    register_samples(&mut host);
    let burner = host
        .register_function(
            "fuel_burner",
            "burns more fuel than EXECUTE_FUEL and traps",
            &["limits", "trap"],
            &chain_src(1_000_000, 20),
        )
        .expect("register burner");
    (Server::new(host), burner)
}

fn call(server: &mut Server, req: Value) -> Value {
    let line = server
        .handle_line(&req.to_string())
        .expect("a request gets a response");
    serde_json::from_str(&line).expect("response is JSON")
}

fn tool_call(server: &mut Server, id: u64, name: &str, arguments: Value) -> Value {
    call(
        server,
        json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
               "params": {"name": name, "arguments": arguments}}),
    )
}

fn stats_payload(server: &mut Server, id: u64) -> Value {
    let resp = tool_call(server, id, "functions.stats", json!({}));
    assert_eq!(resp["error"], Value::Null, "stats call failed: {resp}");
    assert_eq!(resp["result"]["isError"], false, "stats call: {resp}");
    let text = resp["result"]["content"][0]["text"].as_str().unwrap();
    serde_json::from_str(text).expect("stats payload is JSON")
}

/// Find the (name, era) entry in a stats payload, or None.
fn entry<'a>(payload: &'a Value, name: &str, era: &str) -> Option<&'a Value> {
    payload["tools"]
        .as_array()?
        .iter()
        .find(|t| t["name"] == name && t["era"] == era)
}

fn assert_entry(payload: &Value, name: &str, era: &str, count: u64, errors: u64, traps: u64) {
    let e = entry(payload, name, era)
        .unwrap_or_else(|| panic!("no stats entry for {name}/{era} in {payload}"));
    assert_eq!(e["count"], count, "{name}/{era} count: {e}");
    assert_eq!(e["error_count"], errors, "{name}/{era} errors: {e}");
    assert_eq!(e["trap_count"], traps, "{name}/{era} traps: {e}");
    // The latency histogram covers every counted call exactly once.
    let bucket_sum: u64 = e["latency_buckets"]
        .as_array()
        .expect("latency_buckets is an array")
        .iter()
        .map(|b| b.as_u64().unwrap())
        .sum();
    assert_eq!(
        bucket_sum, count,
        "{name}/{era} buckets must sum to count: {e}"
    );
}

#[test]
fn stats_reflect_a_scripted_workload_exactly_in_both_eras() {
    let (mut server, burner) = live_server_with_burner();
    let frame8: Vec<f64> = (1..=8).map(|i| i as f64).collect();
    let burn_frame: Vec<f64> = vec![1.0001; 1_000_000];

    // ---- Modern era script (no _meta, no initialize: stateless
    // default era is modern). ----
    let r = tool_call(&mut server, 1, "functions.search", json!({"query": "sum"}));
    assert_eq!(r["result"]["isError"], false);
    let r = tool_call(
        &mut server,
        2,
        "functions.search",
        json!({"query": "weighted dot product"}),
    );
    assert_eq!(r["result"]["isError"], false);

    // One good execute (fn_id 0 = sum_values, exact result 36).
    let r = tool_call(
        &mut server,
        3,
        "functions.execute",
        json!({"fn_id": 0, "inputs": frame8}),
    );
    assert_eq!(r["result"]["isError"], false, "execute: {r}");
    // One unknown-fn execute: tool error, NOT a trap.
    let r = tool_call(
        &mut server,
        4,
        "functions.execute",
        json!({"fn_id": 999, "inputs": []}),
    );
    assert_eq!(r["result"]["isError"], true, "unknown fn: {r}");
    // One trapping execute: fuel exhaustion inside the guest.
    let r = tool_call(
        &mut server,
        5,
        "functions.execute",
        json!({"fn_id": burner, "inputs": burn_frame}),
    );
    assert_eq!(r["result"]["isError"], true, "burner: {r}");
    let text = r["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("wasm trap"), "burner must trap, got: {text}");
    // One malformed execute (fn_id mistyped): -32602, still an
    // execute call for stats purposes.
    let r = tool_call(
        &mut server,
        6,
        "functions.execute",
        json!({"fn_id": "zero", "inputs": []}),
    );
    assert_eq!(r["error"]["code"], -32602, "mistyped fn_id: {r}");

    // One batch: ok item + unknown-fn item + trapping item.
    let r = tool_call(
        &mut server,
        7,
        "functions.execute_batch",
        json!({"calls": [
            {"fn_id": 0, "inputs": frame8},
            {"fn_id": 999, "inputs": []},
            {"fn_id": burner, "inputs": burn_frame},
        ]}),
    );
    assert_eq!(r["result"]["isError"], false, "batch shell: {r}");

    // ---- Snapshot #1: exact reflection of the script so far. The
    // stats call that produced it is NOT in it. ----
    let snap = stats_payload(&mut server, 8);
    assert_eq!(
        snap["latency_bucket_bounds_us"],
        json!([100, 1000, 10000, 100000]),
        "bucket bounds are part of the contract: {snap}"
    );
    assert_entry(&snap, "functions.search", "modern", 2, 0, 0);
    // execute: good + unknown + trap + malformed = 4 calls,
    // 3 errors (unknown, trap, -32602), 1 trap.
    assert_entry(&snap, "functions.execute", "modern", 4, 3, 1);
    // batch: 1 request, 2 failed items (unknown + trap), 1 trap.
    assert_entry(&snap, "functions.execute_batch", "modern", 1, 2, 1);
    assert!(
        entry(&snap, "functions.stats", "modern").is_none(),
        "the stats call must not count itself in its own snapshot: {snap}"
    );

    // ---- Snapshot #2: the first stats call is now visible. ----
    let snap = stats_payload(&mut server, 9);
    assert_entry(&snap, "functions.stats", "modern", 1, 0, 0);
    assert_entry(&snap, "functions.execute", "modern", 4, 3, 1);

    // ---- Legacy era on a FRESH CONNECTION (shared stats): the
    // legacy counts land under era=legacy, the modern counts from
    // the first connection are still there. ----
    let mut conn = server.fresh_connection();
    let r = call(
        &mut conn,
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
               "params": {"protocolVersion": "2025-06-18"}}),
    );
    assert_eq!(r["error"], Value::Null, "initialize: {r}");
    let r = tool_call(
        &mut conn,
        2,
        "functions.execute",
        json!({"fn_id": 0, "inputs": frame8}),
    );
    assert_eq!(r["result"]["isError"], false, "legacy execute: {r}");

    let snap = stats_payload(&mut conn, 3);
    assert_entry(&snap, "functions.execute", "legacy", 1, 0, 0);
    // Shared state: the first connection's modern counts survive.
    assert_entry(&snap, "functions.execute", "modern", 4, 3, 1);
    assert_entry(&snap, "functions.search", "modern", 2, 0, 0);
    // This snapshot was taken on the legacy connection BEFORE its
    // own stats call was recorded: the only stats entry is the
    // modern one from snapshot #2's call... plus snapshot #2 itself
    // was counted after it returned, so modern stats count is 2.
    assert_entry(&snap, "functions.stats", "modern", 2, 0, 0);
    assert!(
        entry(&snap, "functions.stats", "legacy").is_none(),
        "legacy stats call must not count itself either: {snap}"
    );
}

#[test]
fn stats_tool_is_always_listed_and_registration_gate_does_not_hide_it() {
    let (mut server, _burner) = live_server_with_burner();
    // Registration is OFF by default on this server; functions.stats
    // is an always-on meta-tool like search/execute, NOT part of the
    // registration pair.
    let resp = call(
        &mut server,
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
    );
    let names: Vec<&str> = resp["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(
        names.contains(&"functions.stats"),
        "functions.stats must be listed with registration off: {names:?}"
    );
    assert!(
        !names.contains(&"functions.register"),
        "registration pair stays hidden: {names:?}"
    );
    // And it answers on a server where nothing else has run: an
    // empty tools array (no calls recorded yet), not an error.
    let snap = stats_payload(&mut server, 2);
    assert_eq!(snap["tools"], json!([]), "fresh server stats: {snap}");
}
