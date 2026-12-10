//! Issue #3: fuel and memory limit enforcement.
//!
//! Slice 3 asserted the safety envelope by construction (fuel set to
//! 500M per call, 256 MiB memory cap via `ResourceLimiter`); these
//! tests assert it by evidence:
//!
//! - a program that burns more than `EXECUTE_FUEL` traps with the
//!   fuel error surface — never a hang, never a host OOM;
//! - a program whose frame would grow guest memory past
//!   `MAX_GUEST_MEMORY` is refused by the limiter with a clean host
//!   error — never an OOM kill;
//! - after EACH trap/refusal, the same `Host` (same wasmtime store,
//!   same guest) registers and executes a normal function and returns
//!   the exact expected result — no poisoned store.
//!
//! The survival half is the one that was actually broken when this
//! suite was written: the guest held its PROGRAMS lock across
//! execution, a trap aborts a wasm call without dropping guards, and
//! the next `guest_register` panicked on the still-held lock. The
//! guest now clones the program out of the cache before executing and
//! grows the scratch buffer fallibly (see guest/src/lib.rs,
//! `ALLOC_REFUSED`), and these tests pin that behaviour.
//!
//! Requires the guest module: build it first with
//! scripts/build-guest.sh (or set RUL_MCP_GUEST_WASM to its path).

use std::path::PathBuf;
use std::time::{Duration, Instant};

use rul_mcp_host::{Host, HostError};

const SUM_SRC: &str = "\
cap 0x0
arena 0 len=8 lane=f64x8
node $v = ArenaInput f64x8 a=0
node $s = ReduceSum f64x1 a=$v
output $s
";

const SUM_FRAME: [f64; 8] = [1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0];

/// A chain of `chain` squarings over a `len`-element arena, reduced
/// to a scalar. Execution cost is O(len * chain) element-ops, so the
/// pair (len, chain) dials the fuel burn precisely while the source
/// stays tiny and registration stays cheap.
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

/// A plain ReduceSum over a `len`-element arena: the frame alone is
/// `len * 8` bytes of guest memory, so `len` dials memory pressure.
fn big_sum_src(len: usize) -> String {
    format!(
        "cap 0x0\narena 0 len={len} lane=f64x8\n\
         node $v = ArenaInput f64x8 a=0\n\
         node $s = ReduceSum f64x1 a=$v\noutput $s\n"
    )
}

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

/// The survival probe: register a NEW function on the same host and
/// execute it, expecting the exact known answer. Registration is part
/// of the probe on purpose — pre-fix, the register after a trap is
/// what panicked inside the guest.
fn assert_store_survives(host: &mut Host) {
    let id = host
        .register_function("survivor", "post-trap probe", &["limits"], SUM_SRC)
        .expect("register must work after a trap");
    let out = host
        .execute(id, &SUM_FRAME)
        .expect("execute must work after a trap");
    assert_eq!(out.result, 36.0, "post-trap result must be exact");
}

#[test]
fn fuel_exhaustion_traps_cleanly_and_the_store_survives() {
    let mut host = load_host();

    // Control: the same program shape at 1/10 the work completes with
    // the exact result — so the trap below is the fuel limit, not a
    // defect in the program. 1M ones squared twice, summed: 1M * 1.0.
    let control_id = host
        .register_function(
            "control",
            "short chain",
            &["limits"],
            &chain_src(1_000_000, 2),
        )
        .expect("register control");
    let out = host
        .execute(control_id, &vec![1.0; 1_000_000])
        .expect("control execute");
    assert_eq!(out.result, 1_000_000.0);

    // Burner: 20 chained squarings over 1M elements = 20M element-ops,
    // measured to blow the 500M fuel budget (calibrated same-session;
    // fuel is an instruction count, so this is machine-independent).
    let burner_id = host
        .register_function(
            "burner",
            "fuel burner",
            &["limits"],
            &chain_src(1_000_000, 20),
        )
        .expect("register burner");
    let started = Instant::now();
    let err = host
        .execute(burner_id, &vec![1.0001; 1_000_000])
        .expect_err("fuel burner must not complete");
    let elapsed = started.elapsed();
    match &err {
        HostError::Runtime(msg) => assert!(
            msg.contains("all fuel consumed"),
            "trap must name fuel exhaustion, got: {msg}"
        ),
        other => panic!("expected HostError::Runtime trap, got {other:?}"),
    }
    assert!(
        elapsed < Duration::from_secs(60),
        "fuel trap must be prompt, not a hang (took {elapsed:?})"
    );

    // The store is not poisoned: a fresh register + execute on the
    // SAME host returns the exact result, and the pre-trap control
    // function still executes exactly.
    assert_store_survives(&mut host);
    let out = host
        .execute(control_id, &vec![1.0; 1_000_000])
        .expect("control must still execute after the trap");
    assert_eq!(out.result, 1_000_000.0);
}

#[test]
fn memory_cap_refuses_oversized_frame_and_the_store_survives() {
    let mut host = load_host();

    // Under-cap control: an 8M-element arena = a 64 MiB frame.
    // Peak guest memory (scratch + the guest's frame copy + engine
    // buffers) stays well under the 256 MiB cap and the result is
    // exact — the cap must not refuse legitimate large programs.
    let under_id = host
        .register_function(
            "under",
            "64 MiB frame",
            &["limits"],
            &big_sum_src(8_000_000),
        )
        .expect("register under-cap");
    let out = host
        .execute(under_id, &vec![1.0; 8_000_000])
        .expect("under-cap execute");
    assert_eq!(out.result, 8_000_000.0);

    // Over-cap: a 40M-element arena needs a 320 MiB frame — past the
    // 256 MiB cap. Registration must still succeed (registering does
    // not allocate the arena); the execute must be refused by the
    // limiter as a clean host error, not an OOM or a trap mid-copy.
    let over_id = host
        .register_function(
            "over",
            "320 MiB frame",
            &["limits"],
            &big_sum_src(40_000_000),
        )
        .expect("register over-cap");
    let started = Instant::now();
    let err = host
        .execute(over_id, &vec![1.0; 40_000_000])
        .expect_err("over-cap frame must be refused");
    let elapsed = started.elapsed();
    match &err {
        HostError::Runtime(msg) => assert!(
            msg.contains("memory cap"),
            "refusal must name the memory cap, got: {msg}"
        ),
        other => panic!("expected HostError::Runtime refusal, got {other:?}"),
    }
    assert!(
        elapsed < Duration::from_secs(60),
        "memory refusal must be prompt, not a hang (took {elapsed:?})"
    );

    // No poisoned store: fresh register + execute is exact, and the
    // under-cap function still executes exactly on the same host.
    assert_store_survives(&mut host);
    let out = host
        .execute(under_id, &vec![1.0; 8_000_000])
        .expect("under-cap must still execute after the refusal");
    assert_eq!(out.result, 8_000_000.0);
}
