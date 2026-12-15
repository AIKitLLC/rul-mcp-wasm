//! Sandbox invariant tests (issue #4).
//!
//! The security story of this project is "the guest has no imports
//! and only CAP_NONE programs run". These tests LOCK that story into
//! the regular suite as runnable gates:
//!
//! 1. The built guest `.wasm`'s import section is empty — parsed
//!    directly from the binary, so a future guest change that adds an
//!    import fails CI here even if instantiation would still work.
//! 2. Register-path fuzz over capability masks: every non-zero mask
//!    (all 64 single bits, named combos, `u64::MAX`, PRNG masks) must
//!    be rejected with the stable guest code 2, and a program that
//!    carries FFI metadata under `cap 0x0` must also be code 2.
//! 3. Register-path fuzz over malformed sources (every truncation of
//!    a valid program + PRNG byte mutations), checked DIFFERENTIALLY
//!    against the native rul oracle: the guest's accept/reject
//!    decision and its exact error code (1 assemble / 2 capability /
//!    3 verifier) must match what the native assembler + capability
//!    gate + verifier predict for the same source. Error codes are
//!    part of the host API surface, so they are asserted exactly.
//!
//! Cross-interaction: after hundreds of rejections the same host must
//! still register and execute a valid CAP_NONE program exactly — a
//! rejection must never poison the guest (the trap-survival lesson of
//! issue #3 applied to the register path).
//!
//! Gate check (issue #4): removing the capability check in
//! `guest_register` makes test 2 fail (the masks would register).
//!
//! Requires the guest module: build it first with
//! scripts/build-guest.sh (or set RUL_MCP_GUEST_WASM to its path).

use std::path::PathBuf;

use rul::bytecode::CAP_NONE;
use rul::engine::VerifiedProgram;
use rul::transpiler::assemble_rul;
use rul_mcp_host::{Host, HostError};

const SUM_SRC: &str = "\
cap 0x0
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

/// Deterministic PRNG (xorshift64*) — the fuzz must be reproducible
/// from a clean checkout, so no `rand` dependency and no time seed.
struct XorShift(u64);

impl XorShift {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
}

/// Count entries in the wasm import section (section id 2) by parsing
/// the binary directly: magic + version, then (id, LEB128 size,
/// payload) sections; the import payload starts with a LEB128 count.
/// A module with no import section at all has zero imports.
fn wasm_import_count(bytes: &[u8]) -> usize {
    assert!(
        bytes.len() >= 8 && &bytes[0..4] == b"\0asm",
        "not a wasm module"
    );
    let mut pos = 8;
    let read_leb = |pos: &mut usize| -> usize {
        let mut result: usize = 0;
        let mut shift = 0;
        loop {
            let byte = bytes[*pos];
            *pos += 1;
            result |= ((byte & 0x7f) as usize) << shift;
            if byte & 0x80 == 0 {
                return result;
            }
            shift += 7;
        }
    };
    while pos < bytes.len() {
        let id = bytes[pos];
        pos += 1;
        let size = read_leb(&mut pos);
        if id == 2 {
            return read_leb(&mut pos);
        }
        pos += size;
    }
    0
}

#[test]
fn guest_import_section_is_empty() {
    let bytes = std::fs::read(guest_wasm_path()).expect("read guest wasm");
    assert_eq!(
        wasm_import_count(&bytes),
        0,
        "guest module must import nothing — the sandbox story is an \
         empty import section, instantiated with an empty linker"
    );
    // And the host must still load it (empty imports by construction).
    let _host = load_host();
}

/// What the native oracle predicts for a source: `Ok(())` = the
/// program is admissible (assembles, CAP_NONE + no FFI, verifies);
/// `Err(code)` = the guest must reject with exactly this code.
fn native_expectation(source: &str) -> Result<(), i32> {
    let program = match assemble_rul(source) {
        Ok(p) => p,
        Err(_) => return Err(1),
    };
    if program.capability_mask != CAP_NONE || !program.ffi_meta.is_empty() {
        return Err(2);
    }
    if VerifiedProgram::verify(program).is_err() {
        return Err(3);
    }
    Ok(())
}

fn assert_register_outcome(host: &mut Host, source: &str, context: &str) -> bool {
    let before = host.function_count();
    match (host.register_function("fuzz", "fuzz case", &[], source), native_expectation(source)) {
        (Ok(_), Ok(())) => true,
        (Err(HostError::RegisterRejected { code, .. }), Err(want)) => {
            assert_eq!(
                code, want,
                "{context}: rejection code must stay stable (want {want})\nsource:\n{source}"
            );
            assert_eq!(
                host.function_count(),
                before,
                "{context}: rejected program must not enter the registry"
            );
            false
        }
        (Ok(_), Err(want)) => panic!(
            "{context}: guest ACCEPTED a program the native oracle rejects with code {want}\nsource:\n{source}"
        ),
        (Err(e), Ok(())) => panic!(
            "{context}: guest REJECTED a program the native oracle admits: {e}\nsource:\n{source}"
        ),
        (Err(e), Err(want)) => panic!(
            "{context}: expected RegisterRejected code {want}, got {e}\nsource:\n{source}"
        ),
    }
}

#[test]
fn register_rejects_every_nonzero_cap_mask() {
    let mut host = load_host();
    let mut masks: Vec<u64> = (0..64).map(|i| 1u64 << i).collect();
    masks.push(u64::MAX);
    masks.push(0x40); // CAP_NET, the case from integration.rs
    masks.push(0x7d7); // CAP_OS_IO_MASK | CAP_NET_RING | CAP_STORAGE_DMA | CAP_GPU_DISPATCH
    let mut rng = XorShift(0x9E37_79B9_7F4A_7C15);
    for _ in 0..256 {
        let m = rng.next();
        if m != 0 {
            masks.push(m);
        }
    }
    for mask in &masks {
        let source = SUM_SRC.replacen("cap 0x0", &format!("cap {mask:#x}"), 1);
        let accepted = assert_register_outcome(&mut host, &source, "cap mask fuzz");
        assert!(!accepted, "non-zero cap mask {mask:#x} must never register");
    }
    assert_eq!(host.function_count(), 0);
    assert_eq!(host.registry_version(), 0);
    // Cross-interaction: hundreds of rejections must not poison the
    // guest — a valid CAP_NONE program still registers and executes
    // exactly afterwards.
    let fn_id = host
        .register_function("sum", "still alive", &[], SUM_SRC)
        .expect("valid register after cap fuzz");
    let out = host
        .execute(fn_id, &[1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0])
        .expect("execute after cap fuzz");
    assert_eq!(out.result, 36.0);
}

#[test]
fn register_rejects_ffi_meta_even_with_cap_none() {
    let host = load_host();
    for hex in ["00", "deadbeef", "00010203040506070809"] {
        let source = format!("{SUM_SRC}ffi_meta hex \"{hex}\"\n");
        match host.register_function("ffi", "carries ffi meta", &[], &source) {
            Err(HostError::RegisterRejected { code: 2, .. }) => {}
            other => panic!("ffi_meta under CAP_NONE must be code 2, got {other:?}"),
        }
    }
    assert_eq!(host.function_count(), 0);
}

#[test]
fn register_fuzz_malformed_sources_match_native_oracle() {
    let mut host = load_host();
    let mut accepted = 0usize;
    let mut rejected = 0usize;
    let mut check = |host: &mut Host, source: &str, context: &str| {
        if assert_register_outcome(host, source, context) {
            accepted += 1;
        } else {
            rejected += 1;
        }
    };

    // Every truncation of a valid program (the full string is the one
    // admissible case).
    for end in 0..=SUM_SRC.len() {
        let source = &SUM_SRC[..end];
        check(&mut host, source, "truncation fuzz");
    }

    // PRNG byte mutations: replace / delete / insert, then the same
    // lossy UTF-8 view the guest register path applies to its input.
    let interesting: &[u8] = b"0123456789abcdefx$= \n.:_-\"\\\xff\x80\x00";
    let mut rng = XorShift(0xD1B5_4A32_D192_ED03);
    for case in 0..400 {
        let mut bytes = SUM_SRC.as_bytes().to_vec();
        let mutations = 1 + (rng.next() % 3) as usize;
        for _ in 0..mutations {
            if bytes.is_empty() {
                break;
            }
            let idx = (rng.next() as usize) % bytes.len();
            match rng.next() % 3 {
                0 => bytes[idx] = interesting[(rng.next() as usize) % interesting.len()],
                1 => {
                    bytes.remove(idx);
                }
                _ => bytes.insert(idx, interesting[(rng.next() as usize) % interesting.len()]),
            }
        }
        let source = String::from_utf8_lossy(&bytes).into_owned();
        check(&mut host, &source, &format!("mutation fuzz case {case}"));
    }

    // Pure garbage inputs.
    for garbage in [
        "",
        "\n",
        "cap",
        "cap 0x",
        "cap 0x0",
        "output $s\n",
        "\u{1f600} not a program at all \u{1f600}",
    ] {
        check(&mut host, garbage, "garbage fuzz");
    }

    // The fuzz is only meaningful if it exercised BOTH outcomes.
    assert!(
        accepted > 0,
        "fuzz never produced an admissible program — corpus is broken"
    );
    assert!(
        rejected > 100,
        "fuzz rejected only {rejected} cases — corpus is too weak"
    );
    // Cross-interaction: the host is still exact after the fuzz storm.
    let fn_id = host
        .register_function("sum", "still alive", &[], SUM_SRC)
        .expect("valid register after malformed fuzz");
    let out = host
        .execute(fn_id, &[1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0])
        .expect("execute after malformed fuzz");
    assert_eq!(out.result, 36.0);
}
