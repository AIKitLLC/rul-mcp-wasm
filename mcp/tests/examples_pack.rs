//! Issue #19 gate: the checked-in example pack
//! (`examples/analytics-pack.json`) and the demo client.
//!
//! - every pack function is admitted by the guest and its EXECUTE
//!   result agrees BIT-EXACTLY with the same program run natively
//!   (the rul oracle: assemble + verify + Tier-2 fused execute);
//! - closed-form answers for the demo frames, independent of
//!   either engine;
//! - the pack is findable: SEARCH ranks a pack function top-1 for
//!   its distinctive query, over the samples + pack registry the
//!   demo client runs against;
//! - pack parsing is structural and loud: wrong format version,
//!   missing fields, empty function list and duplicate names are
//!   all load errors naming the problem; a program the guest
//!   rejects fails registration naming the function;
//! - cross-interaction: loading the pack does not disturb the
//!   startup samples (their fn_ids and results are unchanged, and
//!   the registry version moves by exactly the pack size).
//!
//! Requires the guest module: build it first with
//! scripts/build-guest.sh (or set RUL_MCP_GUEST_WASM to its path).

use std::path::PathBuf;

use rul::engine::{execute_tier2_fused, RuntimeValue, VerifiedProgram};
use rul::transpiler::assemble_rul;
use rul::verifier::verify_program;
use rul_mcp_host::Host;
use rul_mcp_wasm::{load_pack_file, parse_pack, register_pack, register_samples, Server};
use serde_json::{json, Value};

fn guest_wasm_path() -> PathBuf {
    if let Ok(p) = std::env::var("RUL_MCP_GUEST_WASM") {
        return PathBuf::from(p);
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../target/wasm32-unknown-unknown/release/rul_mcp_guest.wasm")
}

fn pack_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../examples/analytics-pack.json")
}

fn load_host() -> Host {
    let path = guest_wasm_path();
    assert!(
        path.exists(),
        "guest module missing at {} — run scripts/build-guest.sh first",
        path.display()
    );
    Host::load_guest_file(&path).expect("load guest")
}

/// Native oracle: assemble + verify + Tier-2 fused execute, AND
/// `VerifiedProgram::verify` -> `execute_tier2` parity (`verify_ns == 0`),
/// natively.
fn native_result(source: &str, frame: &[f64]) -> f64 {
    let prog = assemble_rul(source).expect("assemble");
    verify_program(&prog).expect("verify");
    let mut inputs: Vec<&[f64]> = Vec::new();
    let mut offset = 0usize;
    for arena in &prog.arenas {
        let n = arena.element_count as usize;
        inputs.push(&frame[offset..offset + n]);
        offset += n;
    }
    assert_eq!(offset, frame.len(), "frame must cover all arenas");
    let report = execute_tier2_fused(&prog, &inputs).expect("native execute");
    let fused_val = match report.output {
        RuntimeValue::Scalar(v) => v,
        other => panic!("expected scalar output, got {other:?}"),
    };
    let verified = VerifiedProgram::verify(prog).expect("VerifiedProgram::verify");
    let verified_report = verified
        .execute_tier2(&inputs)
        .expect("native VerifiedProgram execute_tier2");
    assert_eq!(
        verified_report.telemetry.verify_ns, 0,
        "VerifiedProgram::execute_tier2 must not re-verify on execute"
    );
    let verified_val = match verified_report.output {
        RuntimeValue::Scalar(v) => v,
        other => panic!("expected scalar output from VerifiedProgram, got {other:?}"),
    };
    assert_eq!(
        verified_val.to_bits(),
        fused_val.to_bits(),
        "VerifiedProgram::execute_tier2 diverged from execute_tier2_fused"
    );
    verified_val
}

/// The demo window the demo client and README use.
fn demo_values() -> Vec<f64> {
    vec![4.0, 8.0, 15.0, 16.0, 23.0, 42.0, 4.0, 8.0]
}

/// A demo frame for a pack function: the demo window for every
/// single-arena function; the two-arena counters get the window
/// plus their per-position second arena (thresholds all 10, token
/// targets all 4).
fn demo_frame(name: &str) -> Vec<f64> {
    let mut frame = demo_values();
    match name {
        "count_above_thresholds" => frame.extend([10.0; 8]),
        "count_token_matches" => frame.extend([4.0; 8]),
        _ => {}
    }
    frame
}

/// Closed-form answers for the demo frames, computed by hand:
/// values sum to 120 (mean 15), squared deviations sum to 1134
/// (variance 141.75), squares sum to 2934, four values exceed 10,
/// the token 4 occurs twice.
fn closed_form(name: &str) -> Option<f64> {
    let v = demo_values();
    match name {
        "mean_values" => Some(15.0),
        "variance_values" => Some(141.75),
        "stddev_values" => Some(141.75f64.sqrt()),
        "min_value" => Some(4.0),
        "max_value" => Some(42.0),
        "value_range" => Some(38.0),
        "sum_of_squares" => Some(2934.0),
        "count_above_thresholds" => Some(4.0),
        "count_token_matches" => Some(2.0),
        _ => {
            let _ = v;
            None
        }
    }
}

#[test]
fn pack_functions_match_native_oracle_exactly() {
    let pack = load_pack_file(&pack_path()).expect("checked-in pack parses");
    assert_eq!(pack.name, "analytics-basics");
    assert_eq!(pack.functions.len(), 9, "the v1 pack ships 9 functions");

    let mut host = load_host();
    let ids = register_pack(&mut host, &pack).expect("every pack function is admitted");
    assert_eq!(ids.len(), pack.functions.len());

    for (f, &fn_id) in pack.functions.iter().zip(&ids) {
        let frame = demo_frame(&f.name);
        let got = host.execute(fn_id, &frame).expect("guest execute").result;
        let want = native_result(&f.source, &frame);
        assert_eq!(got, want, "guest != native for {}", f.name);
        if let Some(exact) = closed_form(&f.name) {
            assert_eq!(got, exact, "guest != closed form for {}", f.name);
        }
    }
}

#[test]
fn pack_loads_after_samples_without_disturbing_them() {
    let pack = load_pack_file(&pack_path()).expect("pack parses");
    let mut host = load_host();
    let sample_ids = register_samples(&mut host);
    let version_with_samples = host.registry_version();
    let sample_frame: Vec<f64> = (1..=8).map(|i| i as f64).collect();
    let before = host
        .execute(sample_ids[0], &sample_frame)
        .expect("sample executes before pack")
        .result;

    let pack_ids = register_pack(&mut host, &pack).expect("pack registers after samples");
    // fn_ids continue monotonically after the samples; the registry
    // version moves by exactly the pack size; samples are untouched.
    assert_eq!(pack_ids[0], sample_ids[2] + 1);
    assert_eq!(
        host.registry_version(),
        version_with_samples + pack.functions.len() as u64
    );
    let after = host
        .execute(sample_ids[0], &sample_frame)
        .expect("sample executes after pack")
        .result;
    assert_eq!(before, after);
    assert_eq!(after, 36.0, "sum of 1..=8");
}

#[test]
fn pack_functions_are_searchable_top1() {
    let pack = load_pack_file(&pack_path()).expect("pack parses");
    let mut host = load_host();
    register_samples(&mut host);
    register_pack(&mut host, &pack).expect("pack registers");
    let mut server = Server::new(host);

    let req = json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": {}
            },
            "name": "functions.search",
            "arguments": {"query": "token occurrence counter", "k": 3}
        }
    });
    let resp: Value =
        serde_json::from_str(&server.handle_line(&req.to_string()).expect("response"))
            .expect("response is JSON");
    let text = resp["result"]["content"][0]["text"]
        .as_str()
        .expect("tool text");
    let payload: Value = serde_json::from_str(text).expect("payload is JSON");
    assert_eq!(
        payload["results"][0]["name"], "count_token_matches",
        "token counter must rank top-1 for its distinctive query: {payload}"
    );
}

#[test]
fn parse_pack_rejects_structural_errors_loudly() {
    // Not JSON at all.
    assert!(parse_pack("nope").unwrap_err().contains("not valid JSON"));
    // Wrong format version.
    let err = parse_pack(r#"{"format": 99, "name": "x", "functions": [{"name": "f", "description": "d", "source": "cap 0x0\n"}]}"#)
        .unwrap_err();
    assert!(err.contains("unsupported format 99"), "{err}");
    // Empty function list.
    let err = parse_pack(r#"{"format": 1, "name": "x", "functions": []}"#).unwrap_err();
    assert!(err.contains("empty"), "{err}");
    // Missing source on an entry.
    let err = parse_pack(
        r#"{"format": 1, "name": "x", "functions": [{"name": "f", "description": "d"}]}"#,
    )
    .unwrap_err();
    assert!(
        err.contains("functions[0]") && err.contains("source"),
        "{err}"
    );
    // Duplicate names inside one pack.
    let err = parse_pack(
        r#"{"format": 1, "name": "x", "functions": [
            {"name": "f", "description": "d", "source": "cap 0x0\n"},
            {"name": "f", "description": "d2", "source": "cap 0x0\n"}
        ]}"#,
    )
    .unwrap_err();
    assert!(err.contains("duplicate"), "{err}");
}

#[test]
fn register_pack_names_the_function_the_guest_rejects() {
    // Structural parse passes (the parser does not judge programs);
    // the guest admission gate rejects, and the error names it.
    let pack = parse_pack(
        r#"{"format": 1, "name": "bad-pack", "functions": [
            {"name": "not_a_program", "description": "d", "source": "this is not rul at all\n"}
        ]}"#,
    )
    .expect("structurally valid pack parses");
    let mut host = load_host();
    let err = register_pack(&mut host, &pack).unwrap_err();
    assert!(err.contains("not_a_program"), "{err}");
    assert_eq!(host.function_count(), 0, "nothing was registered");
}
