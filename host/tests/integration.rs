//! Integration tests: the rul engine running INSIDE the WASM guest
//! must agree bit-exactly with the same programs run natively, invalid
//! and capability-carrying programs must be rejected at registration,
//! and SEARCH must rank a distinctive term's function at top-1.
//!
//! Requires the guest module: build it first with scripts/build-guest.sh
//! (or set RUL_MCP_GUEST_WASM to its path).

use std::path::PathBuf;

use rul::engine::{execute_tier2_fused, RuntimeValue, VerifiedProgram};
use rul::transpiler::assemble_rul;
use rul::verifier::verify_program;
use rul_mcp_host::{Host, HostError};

const SUM_SRC: &str = "\
cap 0x0
arena 0 len=8 lane=f64x8
node $v = ArenaInput f64x8 a=0
node $s = ReduceSum f64x1 a=$v
output $s
";

const WEIGHTED_SRC: &str = "\
cap 0x0
arena 0 len=8 lane=f64x8
arena 1 len=8 lane=f64x8
node $a = ArenaInput f64x8 a=0
node $b = ArenaInput f64x8 a=1
node $p = Mul f64x8 a=$a b=$b
node $s = ReduceSum f64x1 a=$p
output $s
";

const CLAMP_SRC: &str = "\
cap 0x0
arena 0 len=8 lane=f64x8
node $v = ArenaInput f64x8 a=0
node $hi = ConstF64 f64x1 const=10.0
node $lo = ConstF64 f64x1 const=0.0
node $c1 = Min f64x8 a=$v b=$hi
node $c2 = Max f64x8 a=$c1 b=$lo
node $s = ReduceSum f64x1 a=$c2
output $s
";

const CAP_SRC: &str = "\
cap 0x40
arena 0 len=8 lane=f64x8
node $v = ArenaInput f64x8 a=0
node $s = ReduceSum f64x1 a=$v
output $s
";

fn guest_wasm_path() -> PathBuf {
    if let Ok(p) = std::env::var("RUL_MCP_GUEST_WASM") {
        return PathBuf::from(p);
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../target/wasm32-unknown-unknown/release/rul_mcp_guest.wasm")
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

#[test]
fn guest_matches_native_oracle_exactly() {
    let cases: [(&str, &str, Vec<f64>); 3] = [
        ("sum_values", SUM_SRC, (1..=8).map(|i| i as f64).collect()),
        (
            "weighted_sum",
            WEIGHTED_SRC,
            vec![
                1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0, // values
                0.5, 1.0, 1.5, 2.0, 0.5, 1.0, 1.5, 2.0, // weights
            ],
        ),
        (
            "clamp_sum",
            CLAMP_SRC,
            vec![-5.0, 3.0, 12.0, 7.5, 0.0, 10.0, 25.0, -1.0],
        ),
    ];
    let host = load_host();
    for (name, source, frame) in &cases {
        let fn_id = host
            .register_function(name, "oracle test function", &["test"], source)
            .expect("register");
        let outcome = host.execute(fn_id, frame).expect("guest execute");
        let want = native_result(source, frame);
        assert_eq!(outcome.result, want, "guest != native for {name}");
        assert_eq!(outcome.registry_version, host.registry_version());
    }
    // Known closed-form answers, independent of either engine:
    let host = load_host();
    let sum_id = host.register_function("s", "d", &[], SUM_SRC).unwrap();
    assert_eq!(
        host.execute(sum_id, &[1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0])
            .unwrap()
            .result,
        36.0
    );
    let clamp_id = host.register_function("c", "d", &[], CLAMP_SRC).unwrap();
    assert_eq!(
        host.execute(clamp_id, &[-5.0, 3.0, 12.0, 7.5, 0.0, 10.0, 25.0, -1.0])
            .unwrap()
            .result,
        40.5
    );
}

#[test]
fn register_rejects_invalid_source() {
    let host = load_host();
    let err = host
        .register_function("bad", "not a program", &[], "this is not rul at all\n")
        .expect_err("invalid source must be rejected");
    match err {
        HostError::RegisterRejected { code, .. } => assert_eq!(code, 1),
        other => panic!("expected RegisterRejected code 1, got {other}"),
    }
    assert_eq!(
        host.function_count(),
        0,
        "rejected function must not enter the registry"
    );
}

#[test]
fn register_rejects_non_cap_none() {
    let host = load_host();
    let err = host
        .register_function("cap", "declares CAP_NET", &[], CAP_SRC)
        .expect_err("non-CAP_NONE program must be rejected");
    match err {
        HostError::RegisterRejected { code, .. } => assert_eq!(code, 2),
        other => panic!("expected RegisterRejected code 2, got {other}"),
    }
    assert_eq!(host.function_count(), 0);
}

#[test]
fn execute_unknown_fn_and_bad_frame() {
    let host = load_host();
    let fn_id = host.register_function("s", "d", &[], SUM_SRC).unwrap();
    match host.execute(9999, &[0.0; 8]) {
        Err(HostError::UnknownFunction(9999)) => {}
        other => panic!("expected UnknownFunction, got {other:?}"),
    }
    match host.execute(fn_id, &[1.0, 2.0]) {
        Err(HostError::FrameLength {
            expected: 8,
            got: 2,
            ..
        }) => {}
        other => panic!("expected FrameLength, got {other:?}"),
    }
}

#[test]
fn search_top1_for_distinctive_term() {
    let host = load_host();
    let n = 256;
    let mut target_id = None;
    for i in 0..n {
        let mut description =
            format!("synthetic function {i} performs routine aggregation over numeric columns");
        if i == 137 {
            description.push_str(" with xylophonequark calibration");
        }
        let id = host
            .register_function(
                &format!("synthetic_{i}"),
                &description,
                &["synthetic"],
                SUM_SRC,
            )
            .expect("register synthetic");
        if i == 137 {
            target_id = Some(id);
        }
    }
    assert_eq!(host.function_count(), n);
    let hits = host.search("xylophonequark", 5);
    assert!(!hits.is_empty(), "distinctive term must hit");
    assert_eq!(
        hits[0].fn_id,
        target_id.unwrap(),
        "distinctive term must rank its function top-1"
    );
    assert!(hits[0].score > 0.0);
}

#[test]
fn unregister_removes_function_and_retires_its_id() {
    // Issue #5, host layer: unregister drops the function from the
    // registry, the SEARCH index and the guest cache; the version
    // bumps; the id is never reused.
    let host = load_host();
    let a = host.register_function("a", "first", &[], SUM_SRC).unwrap();
    let b = host.register_function("b", "second", &[], SUM_SRC).unwrap();
    assert_eq!(host.registry_version(), 2);

    host.unregister_function(a).expect("unregister a");
    assert_eq!(host.registry_version(), 3);
    assert_eq!(host.function_count(), 1);
    assert!(host.meta(a).is_none());
    match host.execute(a, &[1.0; 8]) {
        Err(HostError::UnknownFunction(id)) => assert_eq!(id, a),
        other => panic!("expected UnknownFunction({a}), got {other:?}"),
    }
    // SEARCH no longer surfaces the removed function.
    assert!(host.search("first", 5).iter().all(|h| h.fn_id != a));

    // Unregistering the same id again is UnknownFunction, no bump.
    match host.unregister_function(a) {
        Err(HostError::UnknownFunction(id)) => assert_eq!(id, a),
        other => panic!("expected UnknownFunction({a}), got {other:?}"),
    }
    assert_eq!(host.registry_version(), 3);

    // A fresh registration gets a NEW id (> b), never the retired one,
    // and the surviving function still executes exactly.
    let c = host.register_function("c", "third", &[], SUM_SRC).unwrap();
    assert!(c > b, "fn_id must be monotonic: a={a} b={b} c={c}");
    assert_eq!(host.execute(b, &[1.0; 8]).unwrap().result, 8.0);
    assert_eq!(host.execute(c, &[2.0; 8]).unwrap().result, 16.0);
}
