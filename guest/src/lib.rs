//! rul-mcp guest: the rul engine compiled to `wasm32-unknown-unknown`.
//!
//! The guest owns NO transport and NO registry metadata. It does exactly
//! two things, both inside the WASM sandbox:
//!
//! 1. **Register** a rul program (`.rul` source text) under a numeric
//!    `fn_id`: `assemble_rul` -> capability gate ->
//!    `VerifiedProgram::verify` -> cache as `Arc<VerifiedProgram>`.
//!    Verification and L1-tile planning happen ONCE, here, at register
//!    time (`verify_ns == 0` on execute).
//! 2. **Execute** a cached program by `fn_id` over a flat little-endian
//!    f64 frame, returning its single scalar output.
//!
//! # ABI (all over linear memory, plain C ABI)
//!
//! - `guest_alloc(len) -> ptr`: (re)size the shared scratch buffer and
//!   return its offset. The host writes input bytes there, then calls
//!   `guest_register` / `guest_execute`, which read from the scratch.
//!   Returns `ALLOC_REFUSED` (`u32::MAX`) when the host's memory cap
//!   refuses the growth — deliberately NOT a trap, so no guest lock is
//!   ever held across one (see `ALLOC_REFUSED`).
//! - `guest_register(fn_id, len) -> i32`: scratch holds `len` bytes of
//!   UTF-8 `.rul` source. Returns 0 on success, else:
//!   1 = assemble error, 2 = capability rejected (declared mask is not
//!   `CAP_NONE`, or the program carries FFI imports), 3 = verifier
//!   rejected the program, 4 = `fn_id` already registered.
//! - `guest_execute(fn_id, len) -> f64`: scratch holds `len` bytes =
//!   `len/8` little-endian f64 values, split across the program's arenas
//!   in arena order (arena element counts are baked into the program).
//!   Returns the scalar result, or NaN on error with the code available
//!   via `guest_last_error()`: 1 = unknown fn_id, 2 = frame length
//!   mismatch, 3 = execution error, 4 = non-scalar output.
//! - `guest_unregister(fn_id) -> i32`: drop the cached program for
//!   `fn_id` (issue #5 runtime registration). Returns 0 on success,
//!   1 when the fn_id is unknown. Removal is a plain cache delete —
//!   no lock is held across execution anywhere, so it cannot poison
//!   the guest the way a trap mid-execute could (see `guest_execute`).
//! - `guest_frame_len(fn_id) -> i32`: total f64 elements the program
//!   expects, or -1 for an unknown fn_id.
//! - `guest_program_count() -> u32`, `guest_last_error() -> i32`.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use rul::bytecode::CAP_NONE;
use rul::engine::{RuntimeValue, VerifiedProgram};
use rul::transpiler::assemble_rul;

static PROGRAMS: Mutex<BTreeMap<u32, Arc<VerifiedProgram>>> = Mutex::new(BTreeMap::new());
static SCRATCH: Mutex<Vec<u8>> = Mutex::new(Vec::new());
static LAST_ERROR: Mutex<i32> = Mutex::new(0);

fn set_last_error(code: i32) {
    *LAST_ERROR.lock().unwrap() = code;
}

/// Returned by `guest_alloc` when the guest's memory cannot grow to
/// the requested size (the host's `ResourceLimiter` refused the growth
/// past the memory cap). The host's follow-up `memory.write` to this
/// offset fails cleanly with a host-side error — the point is that the
/// refusal happens WITHOUT a wasm trap: a trap aborts the call without
/// dropping Mutex guards, so a trap taken while a guest lock is held
/// would leave that lock held forever and poison every later call
/// (observed in the issue #3 calibration: after a fuel trap, the next
/// `guest_register` panicked on the still-held PROGRAMS lock).
pub const ALLOC_REFUSED: u32 = u32::MAX;

/// (Re)size the shared scratch buffer; returns its offset in memory.
///
/// Growth is fallible (`try_reserve_exact`): if the runtime refuses to
/// grow linear memory past the cap, this returns `ALLOC_REFUSED`
/// instead of trapping inside the allocator while the SCRATCH lock is
/// held (see `ALLOC_REFUSED`).
#[no_mangle]
pub extern "C" fn guest_alloc(len: u32) -> u32 {
    let len = len as usize;
    let mut scratch = SCRATCH.lock().unwrap();
    if scratch.len() < len {
        let extra = len.saturating_sub(scratch.capacity());
        if extra > 0 && scratch.try_reserve_exact(extra).is_err() {
            return ALLOC_REFUSED;
        }
        // Capacity is now reserved, so this resize cannot allocate
        // and therefore cannot trap.
        scratch.resize(len, 0);
    }
    scratch.as_mut_ptr() as u32
}

/// Register the `.rul` source in the scratch buffer under `fn_id`.
/// Verify-once (Rul v1.3.1 GA): `assemble_rul`, the CAP_NONE gate, and
/// `VerifiedProgram::verify` (including L1-tile planning) all run once
/// here; `guest_execute` runs `VerifiedProgram::execute_tier2` with
/// zero per-call re-verification (`verify_ns == 0`).
#[no_mangle]
pub extern "C" fn guest_register(fn_id: u32, len: u32) -> i32 {
    let source = {
        let scratch = SCRATCH.lock().unwrap();
        let n = (len as usize).min(scratch.len());
        String::from_utf8_lossy(&scratch[..n]).into_owned()
    };
    let program = match assemble_rul(&source) {
        Ok(p) => p,
        Err(_) => return 1,
    };
    // Capability gate: only pure CAP_NONE programs with no FFI imports
    // may enter the cache. Anything else is rejected before verify.
    if program.capability_mask != CAP_NONE || !program.ffi_meta.is_empty() {
        return 2;
    }
    let verified = match VerifiedProgram::verify(program) {
        Ok(v) => Arc::new(v),
        Err(_) => return 3,
    };
    let mut programs = PROGRAMS.lock().unwrap();
    if programs.contains_key(&fn_id) {
        return 4;
    }
    programs.insert(fn_id, verified);
    0
}

/// Execute the cached program `fn_id` over the f64 frame in the scratch.
///
/// Trap survival (issue #3): NO guest lock is held while the program
/// runs. A wasm trap (fuel exhaustion, memory refusal inside the
/// engine) aborts the call without dropping Mutex guards, so holding
/// PROGRAMS across `verified.execute_tier2` would leave it locked
/// forever and poison the whole guest — every later register/execute
/// would panic on the contended lock. Instead the cached
/// `Arc<VerifiedProgram>` handle is refcount-cloned (`Arc::clone`,
/// O(1)) out of the map and the guard dropped before execution, giving
/// a store that survives any trap the sandbox can produce without
/// copying program bytecode.
#[no_mangle]
pub extern "C" fn guest_execute(fn_id: u32, len: u32) -> f64 {
    set_last_error(0);
    let frame: Vec<f64> = {
        let scratch = SCRATCH.lock().unwrap();
        let n = (len as usize).min(scratch.len());
        if !n.is_multiple_of(8) {
            set_last_error(2);
            return f64::NAN;
        }
        // Fallible copy out of the scratch: an allocation refusal here
        // must surface as an execution error, not a trap taken while
        // the SCRATCH lock is held (see guest_alloc / ALLOC_REFUSED).
        let mut bytes: Vec<u8> = Vec::new();
        if bytes.try_reserve_exact(n).is_err() {
            set_last_error(3);
            return f64::NAN;
        }
        bytes.extend_from_slice(&scratch[..n]);
        // n is a multiple of 8 (checked above), so the remainder is empty.
        bytes
            .as_chunks::<8>()
            .0
            .iter()
            .map(|c| f64::from_le_bytes(*c))
            .collect()
    };
    let verified = {
        let programs = PROGRAMS.lock().unwrap();
        match programs.get(&fn_id) {
            Some(p) => Arc::clone(p),
            None => {
                set_last_error(1);
                return f64::NAN;
            }
        }
    };
    let arenas = &verified.program().arenas;
    let expected: usize = arenas.iter().map(|a| a.element_count as usize).sum();
    if frame.len() != expected {
        set_last_error(2);
        return f64::NAN;
    }
    let mut inputs: Vec<&[f64]> = Vec::with_capacity(arenas.len());
    let mut offset = 0usize;
    for arena in arenas {
        let n = arena.element_count as usize;
        inputs.push(&frame[offset..offset + n]);
        offset += n;
    }
    // Rul v1.3.1 VerifiedProgram: verified & L1-tile-planned once at
    // guest_register time (verify_ns == 0 on execute) while still
    // enforcing runtime arena count and slice bounds on every call.
    match verified.execute_tier2(&inputs) {
        Ok(report) => match report.output {
            RuntimeValue::Scalar(v) => v,
            _ => {
                set_last_error(4);
                f64::NAN
            }
        },
        Err(_) => {
            set_last_error(3);
            f64::NAN
        }
    }
}

/// Remove the cached program for `fn_id`. Returns 0 on success, 1
/// when the fn_id is unknown. The host mirrors the removal in its
/// registry/index; the fn_id is never reused by the host's monotonic
/// allocator, so a stale handle can never silently land on a
/// different program.
#[no_mangle]
pub extern "C" fn guest_unregister(fn_id: u32) -> i32 {
    let mut programs = PROGRAMS.lock().unwrap();
    if programs.remove(&fn_id).is_some() {
        0
    } else {
        1
    }
}

/// Total f64 elements the program registered as `fn_id` expects, -1 if
/// the fn_id is unknown.
#[no_mangle]
pub extern "C" fn guest_frame_len(fn_id: u32) -> i32 {
    let programs = PROGRAMS.lock().unwrap();
    match programs.get(&fn_id) {
        Some(p) => p
            .program()
            .arenas
            .iter()
            .map(|a| a.element_count as i32)
            .sum(),
        None => -1,
    }
}

/// Number of programs currently cached in the guest.
#[no_mangle]
pub extern "C" fn guest_program_count() -> u32 {
    PROGRAMS.lock().unwrap().len() as u32
}

/// Error code set by the last `guest_execute` call (0 = no error).
#[no_mangle]
pub extern "C" fn guest_last_error() -> i32 {
    *LAST_ERROR.lock().unwrap()
}
