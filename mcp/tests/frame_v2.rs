//! Issue #12: Frame v2 — multiple named arenas in, typed results
//! out (ADR-010).
//!
//! Gate (from the issue): exact-equality vs Slice 1/2 programs on
//! v1 frames; a 2-arena weighted program and a 2-column result
//! program match the native oracle bit-for-bit on v2.
//!
//! Probe history: both probe tests below were written against the
//! pre-fix surface and were RED (v2 frames rejected with
//! ERR_UNSUPPORTED_VERSION; SEARCH hits carried no `arenas`). The
//! remaining tests are the regression pack for the fix.

use std::path::PathBuf;

use rul_mcp_host::Host;
use rul_mcp_wasm::binary::{
    serve, BinaryClient, BinaryError, ERR_ARENA_SCHEMA, ERR_MALFORMED, ERR_UNKNOWN_FUNCTION,
    RESULT_COLUMN, RESULT_SCALAR,
};
use rul_mcp_wasm::{register_samples, Server};
use serde_json::{json, Value};

const DIFF_SRC: &str = "\
cap 0x0
arena 0 len=8 lane=f64x8
arena 1 len=8 lane=f64x8
node $a = ArenaInput f64x8 a=0
node $b = ArenaInput f64x8 a=1
node $d = Sub f64x8 a=$a b=$b
node $s = ReduceSum f64x1 a=$d
output $s
";

fn guest_wasm_path() -> PathBuf {
    if let Ok(p) = std::env::var("RUL_MCP_GUEST_WASM") {
        return PathBuf::from(p);
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../target/wasm32-unknown-unknown/release/rul_mcp_guest.wasm")
}

fn live_host() -> Host {
    let mut host = Host::load_guest_file(&guest_wasm_path()).expect("guest loads");
    register_samples(&mut host);
    host
}

/// Samples + a second 2-arena program (`arena_diff_sum`, fn_id 3)
/// sharing weighted_sum's exact arena layout, for column tests.
fn live_host_with_diff() -> Host {
    let mut host = live_host();
    host.register_function(
        "arena_diff_sum",
        "Sum of the elementwise difference of two columns, eight rows each",
        &["difference", "sub"],
        DIFF_SRC,
    )
    .expect("register arena_diff_sum");
    host
}

fn spawn_lane(host: Host) -> std::net::SocketAddr {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        let _ = serve(host, listener);
    });
    addr
}

fn values() -> [f64; 8] {
    [1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0]
}

fn weights() -> [f64; 8] {
    [0.5, 1.0, 1.5, 2.0, 0.5, 1.0, 1.5, 2.0]
}

/// Build a v2 execute frame by hand: version byte 2, kind 4.
fn v2_frame(tag: u8, fn_ids: &[u32], arenas: &[(&str, &[f64])]) -> Vec<u8> {
    let mut payload = Vec::new();
    payload.push(tag);
    payload.extend_from_slice(&(fn_ids.len() as u32).to_le_bytes());
    for id in fn_ids {
        payload.extend_from_slice(&id.to_le_bytes());
    }
    payload.extend_from_slice(&(arenas.len() as u32).to_le_bytes());
    for (name, col) in arenas {
        payload.extend_from_slice(&(name.len() as u16).to_le_bytes());
        payload.extend_from_slice(name.as_bytes());
        payload.extend_from_slice(&(col.len() as u32).to_le_bytes());
        for v in *col {
            payload.extend_from_slice(&v.to_le_bytes());
        }
    }
    let mut frame = Vec::new();
    frame.extend_from_slice(b"RULB");
    frame.push(2u8);
    frame.push(4u8);
    frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    frame.extend_from_slice(&payload);
    frame
}

fn server_error_code(result: Result<rul_mcp_wasm::binary::BinaryV2Outcome, BinaryError>) -> u32 {
    match result {
        Err(BinaryError::Server { code, .. }) => code,
        other => panic!("expected a server error frame, got {other:?}"),
    }
}

// ---- The original probes (RED before the fix) ----

#[test]
fn probe_v2_named_arena_scalar_executes() {
    let addr = spawn_lane(live_host());
    let mut client = BinaryClient::connect(addr).expect("connect");
    // Arenas deliberately sent in REVERSE order: naming, not
    // position, must decide which column lands in which arena.
    let frame = v2_frame(
        RESULT_SCALAR,
        &[1],
        &[("arena1", &weights()), ("arena0", &values())],
    );
    let (kind, payload) = client.raw_exchange(&frame).expect("v2 exchange");
    assert_eq!(
        kind, 5,
        "expected v2 result kind 5, got {kind} payload {payload:?}"
    );
    assert_eq!(payload[0], 1, "scalar result tag");
    let count = u32::from_le_bytes(payload[1..5].try_into().unwrap());
    assert_eq!(count, 1);
    let result = f64::from_le_bytes(payload[5..13].try_into().unwrap());
    assert_eq!(result.to_bits(), 50.0f64.to_bits());
    let version = u64::from_le_bytes(payload[13..21].try_into().unwrap());
    assert_eq!(version, 3, "samples registry version");
}

#[test]
fn probe_search_carries_arena_and_result_schema() {
    let mut server = Server::new(live_host());
    let req = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "functions.search",
                   "arguments": {"query": "weighted dot product", "k": 1}}});
    let line = server.handle_line(&req.to_string()).expect("response");
    let resp: Value = serde_json::from_str(&line).unwrap();
    let text = resp["result"]["content"][0]["text"].as_str().unwrap();
    let payload: Value = serde_json::from_str(text).unwrap();
    let hit = &payload["results"][0];
    assert_eq!(hit["name"], "weighted_sum");
    assert_eq!(
        hit["arenas"],
        json!([{"name": "arena0", "len": 8}, {"name": "arena1", "len": 8}]),
        "search hit must carry the arena schema"
    );
    assert_eq!(hit["result"], json!({"type": "scalar"}));
}

// ---- Gate tests for the fix ----

#[test]
fn v2_scalar_is_bit_exact_with_the_json_lane_on_non_round_inputs() {
    let addr = spawn_lane(live_host());
    let mut client = BinaryClient::connect(addr).expect("connect");
    let mut json_server = Server::new(live_host());
    let a = [0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8];
    let b = [1.1, 0.7, 2.3, 0.9, 1.7, 0.3, 2.9, 1.3];
    let out = client
        .execute_v2(RESULT_SCALAR, &[1], &[("arena0", &a), ("arena1", &b)])
        .expect("v2 scalar execute");
    // Native-oracle / JSON-lane comparison via the JSON lane itself:
    let mut flat = a.to_vec();
    flat.extend_from_slice(&b);
    let req = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "functions.execute",
                   "arguments": {"fn_id": 1, "inputs": flat}}});
    let line = json_server.handle_line(&req.to_string()).expect("response");
    let resp: Value = serde_json::from_str(&line).unwrap();
    let text = resp["result"]["content"][0]["text"].as_str().unwrap();
    let payload: Value = serde_json::from_str(text).unwrap();
    let json_result = payload["result"].as_f64().unwrap();
    assert_eq!(out.values.len(), 1);
    assert_eq!(out.values[0].to_bits(), json_result.to_bits());
    assert_eq!(out.result_tag, RESULT_SCALAR);
}

#[test]
fn v2_two_column_result_matches_native_oracle_bit_for_bit() {
    let addr = spawn_lane(live_host_with_diff());
    let mut client = BinaryClient::connect(addr).expect("connect");
    // weighted_sum (fn 1) and arena_diff_sum (fn 3) over the SAME
    // named arenas: one request, two output columns.
    let out = client
        .execute_v2(
            RESULT_COLUMN,
            &[1, 3],
            &[("arena1", &weights()), ("arena0", &values())],
        )
        .expect("v2 column execute");
    assert_eq!(out.result_tag, RESULT_COLUMN);
    assert_eq!(out.registry_version, 4, "snapshot after 4 registrations");
    // Native oracle in exact f64 arithmetic (all operands are exact
    // binary fractions, so any summation order is bit-exact):
    // weighted = 50.0, diff = sum(a) - sum(w) = 36 - 10 = 26.0.
    assert_eq!(out.values.len(), 2);
    assert_eq!(out.values[0].to_bits(), 50.0f64.to_bits());
    assert_eq!(out.values[1].to_bits(), 26.0f64.to_bits());
}

#[test]
fn v1_frames_keep_working_interleaved_with_v2_on_one_connection() {
    let addr = spawn_lane(live_host());
    let mut client = BinaryClient::connect(addr).expect("connect");
    let v1 = client.execute(0, &values()).expect("v1 before v2");
    assert_eq!(v1.result, 36.0);
    let v2 = client
        .execute_v2(RESULT_SCALAR, &[0], &[("arena0", &values())])
        .expect("v2 between v1s");
    assert_eq!(v2.values, vec![36.0]);
    let v1 = client.execute(0, &values()).expect("v1 after v2");
    assert_eq!(v1.result.to_bits(), v2.values[0].to_bits());
}

#[test]
fn v2_schema_errors_are_per_call_and_the_channel_survives() {
    let addr = spawn_lane(live_host_with_diff());
    let mut client = BinaryClient::connect(addr).expect("connect");

    // Unknown arena name.
    let code = server_error_code(client.execute_v2(
        RESULT_SCALAR,
        &[1],
        &[("arena0", &values()), ("bogus", &weights())],
    ));
    assert_eq!(code, ERR_ARENA_SCHEMA);
    // Missing arena.
    let code = server_error_code(client.execute_v2(RESULT_SCALAR, &[1], &[("arena0", &values())]));
    assert_eq!(code, ERR_ARENA_SCHEMA);
    // Duplicate arena name.
    let code = server_error_code(client.execute_v2(
        RESULT_SCALAR,
        &[1],
        &[("arena0", &values()), ("arena0", &weights())],
    ));
    assert_eq!(code, ERR_ARENA_SCHEMA);
    // Column of programs with DIFFERENT arena layouts (fn 0 has one
    // arena, fn 1 has two).
    let code = server_error_code(client.execute_v2(
        RESULT_COLUMN,
        &[0, 1],
        &[("arena0", &values()), ("arena1", &weights())],
    ));
    assert_eq!(code, ERR_ARENA_SCHEMA);
    // Unknown fn_id inside a column.
    let code = server_error_code(client.execute_v2(
        RESULT_COLUMN,
        &[1, 9999],
        &[("arena0", &values()), ("arena1", &weights())],
    ));
    assert_eq!(code, ERR_UNKNOWN_FUNCTION);
    // Scalar tag with two fn_ids is malformed.
    let code = server_error_code(client.execute_v2(
        RESULT_SCALAR,
        &[1, 3],
        &[("arena0", &values()), ("arena1", &weights())],
    ));
    assert_eq!(code, ERR_MALFORMED);

    // After every error the SAME connection still executes exactly.
    let out = client
        .execute_v2(
            RESULT_COLUMN,
            &[1, 3],
            &[("arena0", &values()), ("arena1", &weights())],
        )
        .expect("channel survives v2 errors");
    assert_eq!(out.values, vec![50.0, 26.0]);
}

#[test]
fn v2_wrong_column_length_is_a_frame_length_error() {
    let addr = spawn_lane(live_host());
    let mut client = BinaryClient::connect(addr).expect("connect");
    let short = [1.0, 2.0, 3.0];
    match client.execute_v2(
        RESULT_SCALAR,
        &[1],
        &[("arena0", &short), ("arena1", &weights())],
    ) {
        Err(BinaryError::Server { code, .. }) => assert_eq!(code, 4, "ERR_FRAME_LENGTH"),
        other => panic!("expected frame-length error, got {other:?}"),
    }
    let out = client
        .execute_v2(RESULT_SCALAR, &[0], &[("arena0", &values())])
        .expect("channel survives");
    assert_eq!(out.values, vec![36.0]);
}

#[test]
fn search_schema_for_a_single_arena_function() {
    let mut server = Server::new(live_host());
    let req = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "functions.search",
                   "arguments": {"query": "sum values total", "k": 5}}});
    let line = server.handle_line(&req.to_string()).expect("response");
    let resp: Value = serde_json::from_str(&line).unwrap();
    let text = resp["result"]["content"][0]["text"].as_str().unwrap();
    let payload: Value = serde_json::from_str(text).unwrap();
    let hit = payload["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["name"] == "sum_values")
        .expect("sum_values is a hit");
    assert_eq!(hit["arenas"], json!([{"name": "arena0", "len": 8}]));
    assert_eq!(hit["result"], json!({"type": "scalar"}));
}
