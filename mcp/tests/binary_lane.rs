//! Issue #8: binary turbo lane for EXECUTE — length-prefixed frames,
//! no JSON in the hot path (ADR-007).
//!
//! Gate (from the issue): exact-equality of results between lanes on
//! the test programs; malformed frames rejected without killing the
//! channel; JSON lane untouched (its own suites pin that).
//!
//! These tests drive the REAL TCP channel: a server thread serving a
//! real `Host` on a loopback listener with an ephemeral port, spoken
//! to with the checked-in client helpers from `rul_mcp_wasm::binary`.

use std::path::PathBuf;
use std::thread::JoinHandle;

use rul_mcp_host::Host;
use rul_mcp_wasm::binary::{
    encode_frame, serve, BinaryClient, BinaryError, ERR_MALFORMED, ERR_UNKNOWN_FUNCTION,
    ERR_UNSUPPORTED_VERSION, FORMAT_VERSION, FORMAT_VERSION_V2, KIND_ERROR, KIND_EXECUTE, MAGIC,
    MAX_BINARY_PAYLOAD_BYTES,
};
use rul_mcp_wasm::{register_samples, Server};
use serde_json::{json, Value};

fn guest_wasm_path() -> PathBuf {
    if let Ok(p) = std::env::var("RUL_MCP_GUEST_WASM") {
        return PathBuf::from(p);
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../target/wasm32-unknown-unknown/release/rul_mcp_guest.wasm")
}

fn live_host() -> Host {
    let guest = guest_wasm_path();
    assert!(
        guest.exists(),
        "guest module missing at {} — run scripts/build-guest.sh",
        guest.display()
    );
    let mut host = Host::load_guest_file(&guest).expect("guest module loads");
    register_samples(&mut host);
    host
}

/// Spawn the binary lane on an ephemeral loopback port; returns the
/// address and the serving thread (detached: it serves until the
/// process ends, which is fine for a test process).
fn spawn_lane() -> (std::net::SocketAddr, JoinHandle<()>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().unwrap();
    let host = live_host();
    let handle = std::thread::spawn(move || {
        let _ = serve(host, listener);
    });
    (addr, handle)
}

fn json_lane_result(server: &mut Server, fn_id: u32, inputs: &[f64]) -> f64 {
    let req = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "functions.execute",
                   "arguments": {"fn_id": fn_id, "inputs": inputs}}});
    let line = server.handle_line(&req.to_string()).expect("response");
    let resp: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(resp["result"]["isError"], false, "json lane: {resp}");
    let text = resp["result"]["content"][0]["text"].as_str().unwrap();
    let payload: Value = serde_json::from_str(text).unwrap();
    payload["result"].as_f64().unwrap()
}

#[test]
fn binary_lane_exact_equality_with_json_lane_on_all_samples() {
    let (addr, _t) = spawn_lane();
    let mut client = BinaryClient::connect(addr).expect("connect binary lane");
    let mut json_server = Server::new(live_host());

    // (fn_id, frame) for the three startup samples, in registration
    // order: sum_values(0), weighted_sum(1), clamp_sum(2).
    let cases: Vec<(u32, Vec<f64>)> = vec![
        (0, vec![1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0]),
        (
            1,
            vec![
                1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0, 0.5, 1.0, 1.5, 2.0, 0.5, 1.0, 1.5, 2.0,
            ],
        ),
        (2, vec![-5.0, 15.0, 3.0, 0.0, 10.0, 7.5, -1.0, 20.0]),
        // Non-round values: equality must be bit-exact, not approximate.
        (0, vec![0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8]),
    ];
    for (fn_id, frame) in &cases {
        let outcome = client.execute(*fn_id, frame).expect("binary execute");
        let json_result = json_lane_result(&mut json_server, *fn_id, frame);
        assert_eq!(
            outcome.result.to_bits(),
            json_result.to_bits(),
            "fn_id {fn_id}: binary result bits must equal JSON lane bits"
        );
        assert_eq!(outcome.registry_version, 3, "samples registry version");
    }
}

#[test]
fn binary_lane_unknown_fn_and_bad_frame_are_per_call_errors() {
    let (addr, _t) = spawn_lane();
    let mut client = BinaryClient::connect(addr).expect("connect");
    match client.execute(9999, &[1.0]) {
        Err(BinaryError::Server { code, .. }) => assert_eq!(code, ERR_UNKNOWN_FUNCTION),
        other => panic!("expected unknown-function server error, got {other:?}"),
    }
    // Wrong frame length for fn 0 (expects 8): a per-call error too.
    match client.execute(0, &[1.0, 2.0]) {
        Err(BinaryError::Server { .. }) => {}
        other => panic!("expected frame-length server error, got {other:?}"),
    }
    // The channel is still alive and exact after both errors.
    let outcome = client.execute(0, &[1.0; 8]).expect("execute after errors");
    assert_eq!(outcome.result, 8.0);
}

#[test]
fn malformed_frames_are_rejected_without_killing_the_channel() {
    let (addr, _t) = spawn_lane();
    let mut client = BinaryClient::connect(addr).expect("connect");

    // (a) Bad magic, well-formed length: error frame, channel lives.
    let mut frame = encode_frame(KIND_EXECUTE, &execute_payload(0, &[1.0; 8]));
    frame[0..4].copy_from_slice(b"XXXX");
    let (kind, payload) = client
        .raw_exchange(&frame)
        .expect("raw exchange (bad magic)");
    assert_eq!(kind, KIND_ERROR);
    assert_eq!(error_code(&payload), ERR_MALFORMED);

    // (b) Unsupported format version: error frame, channel lives.
    // (Since issue #12, version 2 is supported too, so the
    // unsupported probe is one past the newest spoken version.)
    let mut frame = encode_frame(KIND_EXECUTE, &execute_payload(0, &[1.0; 8]));
    frame[4] = FORMAT_VERSION_V2 + 1;
    let (kind, payload) = client
        .raw_exchange(&frame)
        .expect("raw exchange (bad version)");
    assert_eq!(kind, KIND_ERROR);
    assert_eq!(error_code(&payload), ERR_UNSUPPORTED_VERSION);

    // (c) Truncated payload (frame_len claims more f64s than sent):
    // error frame, channel lives.
    let mut payload = Vec::new();
    payload.extend_from_slice(&0u32.to_le_bytes());
    payload.extend_from_slice(&8u32.to_le_bytes()); // claims 8
    payload.extend_from_slice(&1.0f64.to_le_bytes()); // sends 1
    let frame = encode_frame(KIND_EXECUTE, &payload);
    let (kind, resp) = client
        .raw_exchange(&frame)
        .expect("raw exchange (truncated)");
    assert_eq!(kind, KIND_ERROR);
    assert_eq!(error_code(&resp), ERR_MALFORMED);

    // (d) After all three malformed frames, the SAME connection
    // still executes exactly.
    let outcome = client
        .execute(0, &[2.0; 8])
        .expect("execute after malformed");
    assert_eq!(outcome.result, 16.0);
}

#[test]
fn oversized_payload_length_closes_only_that_connection() {
    let (addr, _t) = spawn_lane();
    // A header announcing more than the cap is unrecoverable framing
    // (the peer's stream position is unknowable): the server closes
    // THIS connection but keeps serving new ones (ADR-007 §3).
    let mut header = Vec::new();
    header.extend_from_slice(&MAGIC);
    header.push(FORMAT_VERSION);
    header.push(KIND_EXECUTE);
    header.extend_from_slice(&((MAX_BINARY_PAYLOAD_BYTES as u32) + 1).to_le_bytes());
    let mut client = BinaryClient::connect(addr).expect("connect");
    let outcome = client.raw_exchange(&header);
    assert!(
        outcome.is_err(),
        "oversized announcement must end the connection, got {outcome:?}"
    );
    drop(client);
    // A fresh connection still executes exactly.
    let mut client2 = BinaryClient::connect(addr).expect("reconnect");
    let out = client2.execute(0, &[1.0; 8]).expect("execute on new conn");
    assert_eq!(out.result, 8.0);
}

#[test]
fn non_finite_result_is_an_error_frame_not_a_silent_value() {
    // weighted_sum with 1e308 * 1e308 overflows to +inf inside the
    // guest. The JSON lane reports non-finite results as tool errors
    // (issue #2); the binary lane must not ship a silent inf either.
    let (addr, _t) = spawn_lane();
    let mut client = BinaryClient::connect(addr).expect("connect");
    let mut frame = vec![1e308; 8];
    frame.extend_from_slice(&[1e308; 8]);
    match client.execute(1, &frame) {
        Err(BinaryError::Server { .. }) => {}
        other => panic!("expected non-finite server error, got {other:?}"),
    }
    let out = client.execute(0, &[1.0; 8]).expect("channel survives");
    assert_eq!(out.result, 8.0);
}

fn execute_payload(fn_id: u32, frame: &[f64]) -> Vec<u8> {
    let mut p = Vec::with_capacity(8 + frame.len() * 8);
    p.extend_from_slice(&fn_id.to_le_bytes());
    p.extend_from_slice(&(frame.len() as u32).to_le_bytes());
    for v in frame {
        p.extend_from_slice(&v.to_le_bytes());
    }
    p
}

fn error_code(payload: &[u8]) -> u32 {
    u32::from_le_bytes(payload[0..4].try_into().unwrap())
}
