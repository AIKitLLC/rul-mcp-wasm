//! Issue #7 probe/gate: the wasmtime precompile cache.
//!
//! Characterizes the behavior `Host::load_guest_file` must have:
//!   1. First load with a cache dir POPULATES the cache (a `.cwasm`
//!      artifact appears) and later loads in a fresh Host are warm:
//!      median load < 100 ms (the issue gate on the bench VM), with
//!      execute results bit-exact vs the cold path.
//!   2. A CORRUPT cache artifact must never be executed and must
//!      never fail the load: fall back to compiling the guest from
//!      its `.wasm` and repopulate the cache.
//!   3. Opt-out (`RUL_MCP_PRECOMPILE_CACHE_DIR=off`) disables the
//!      cache entirely: no directory is created, loads still work.
//!
//! The cache is controlled only through the environment variable in
//! these tests, so they exercise exactly the public surface a server
//! operator uses. Tests in this binary share that variable, so they
//! serialize on a mutex.
//!
//! Requires the guest module: build it first with scripts/build-guest.sh
//! (or set RUL_MCP_GUEST_WASM to its path).

use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Instant;

use rul_mcp_host::Host;

const SUM_SRC: &str = "\
cap 0x0
arena 0 len=8 lane=f64x8
node $v = ArenaInput f64x8 a=0
node $s = ReduceSum f64x1 a=$v
output $s
";

static ENV_LOCK: Mutex<()> = Mutex::new(());

fn guest_wasm_path() -> PathBuf {
    if let Ok(p) = std::env::var("RUL_MCP_GUEST_WASM") {
        return PathBuf::from(p);
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../target/wasm32-unknown-unknown/release/rul_mcp_guest.wasm")
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rul-mcp-precompile-test-{tag}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn cache_artifacts(dir: &std::path::Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| p.extension().is_some_and(|x| x == "cwasm"))
                .collect()
        })
        .unwrap_or_default();
    out.sort();
    out
}

fn load_and_check_sum() -> f64 {
    let path = guest_wasm_path();
    assert!(
        path.exists(),
        "guest module missing at {} — run scripts/build-guest.sh first",
        path.display()
    );
    let mut host = Host::load_guest_file(&path).expect("load guest");
    let fn_id = host
        .register_function("s", "d", &[], SUM_SRC)
        .expect("register sum");
    host.execute(fn_id, &[1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0])
        .expect("execute sum")
        .result
}

fn env_guard() -> std::sync::MutexGuard<'static, ()> {
    // A panicking sibling test must not cascade-fail the rest.
    ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

#[test]
fn warm_start_uses_cache_and_is_fast() {
    let _guard = env_guard();
    let dir = temp_dir("warm");
    std::env::set_var("RUL_MCP_PRECOMPILE_CACHE_DIR", &dir);

    // Cold load populates the cache.
    assert_eq!(load_and_check_sum(), 36.0);
    let artifacts = cache_artifacts(&dir);
    assert_eq!(
        artifacts.len(),
        1,
        "first load must populate exactly one cache artifact in {}",
        dir.display()
    );

    // Warm loads: median of 5 fresh Host loads must clear the
    // issue gate (< 100 ms on the bench VM).
    let mut times: Vec<u128> = (0..5)
        .map(|_| {
            let start = Instant::now();
            let v = load_and_check_sum();
            assert_eq!(v, 36.0);
            start.elapsed().as_millis()
        })
        .collect();
    times.sort_unstable();
    let median = times[times.len() / 2];
    assert!(
        median < 100,
        "warm load median {median} ms must be < 100 ms (times: {times:?})"
    );

    std::env::remove_var("RUL_MCP_PRECOMPILE_CACHE_DIR");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn corrupt_cache_falls_back_to_compile() {
    let _guard = env_guard();
    let dir = temp_dir("corrupt");
    std::env::set_var("RUL_MCP_PRECOMPILE_CACHE_DIR", &dir);

    assert_eq!(load_and_check_sum(), 36.0);
    let artifacts = cache_artifacts(&dir);
    assert_eq!(artifacts.len(), 1, "cache must be populated first");

    // Corrupt the artifact: a poisoned cache must never be executed
    // and never fail the load — compile from the .wasm instead.
    std::fs::write(&artifacts[0], b"not a compiled module").unwrap();
    assert_eq!(load_and_check_sum(), 36.0);

    // The fallback repopulates a valid artifact.
    let repaired = std::fs::read(&artifacts[0]).unwrap();
    assert_ne!(repaired, b"not a compiled module");

    std::env::remove_var("RUL_MCP_PRECOMPILE_CACHE_DIR");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn opt_out_disables_cache() {
    let _guard = env_guard();
    let dir = temp_dir("optout");
    std::env::set_var("RUL_MCP_PRECOMPILE_CACHE_DIR", "off");

    assert_eq!(load_and_check_sum(), 36.0);
    assert!(
        !dir.exists(),
        "opt-out must not create or use any cache directory"
    );

    std::env::remove_var("RUL_MCP_PRECOMPILE_CACHE_DIR");
}
