//! Issue #16 probe + gate: concurrent EXECUTE via a guest instance
//! pool.
//!
//! Characterization (pre-#16): `Host` owned ONE guest instance behind
//! `&mut self` — it was neither shareable nor callable from several
//! threads at once, so concurrent EXECUTE was impossible by
//! construction (this file did not compile against the pre-#16 API:
//! `Host: Sync` failed and `execute` required `&mut`).
//!
//! Gate semantics pinned here:
//! - a pooled `Host` is `Send + Sync` and every public operation
//!   takes `&self`, so one `Arc<Host>` serves many threads;
//! - mixed search / execute / register stress from many threads
//!   yields EXACT results (bit-for-bit f64 equality with the native
//!   arithmetic the programs encode);
//! - no half-registered function is ever observable: any `fn_id` a
//!   SEARCH returns while registrations are in flight executes
//!   successfully (registration replicates to every pool instance
//!   before the registry update becomes visible);
//! - concurrent registrations get unique monotonic ids and the
//!   registry version advances exactly once per registration.

use std::path::PathBuf;
use std::sync::Arc;
use std::thread;

use rul_mcp_host::Host;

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

fn guest_wasm_path() -> PathBuf {
    if let Ok(p) = std::env::var("RUL_MCP_GUEST_WASM") {
        return PathBuf::from(p);
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../target/wasm32-unknown-unknown/release/rul_mcp_guest.wasm")
}

fn pooled_host(n: usize) -> Arc<Host> {
    let host = Host::load_guest_file_with_pool(&guest_wasm_path(), n).expect("load pooled guest");
    assert_eq!(host.pool_size(), n);
    Arc::new(host)
}

fn frame(seed: u32) -> [f64; 8] {
    let s = seed as f64;
    [
        s,
        s + 1.0,
        s + 2.0,
        s + 3.0,
        s + 4.0,
        s + 5.0,
        s + 6.0,
        s + 7.0,
    ]
}

fn frame_sum(seed: u32) -> f64 {
    frame(seed).iter().sum()
}

#[test]
fn pool_of_zero_is_rejected() {
    let err = Host::load_guest_file_with_pool(&guest_wasm_path(), 0)
        .err()
        .expect("pool size 0 must fail");
    assert!(
        format!("{err}").contains("pool"),
        "error names the pool: {err}"
    );
}

#[test]
fn pooled_host_is_send_and_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Host>();
}

#[test]
fn concurrent_mixed_stress_exact_results() {
    let host = pooled_host(4);
    let sum_id = host
        .register_function("sum_values", "Sum eight values", &["sum"], SUM_SRC)
        .expect("register sum");
    let weighted_id = host
        .register_function(
            "weighted_sum",
            "Weighted sum dot product",
            &["weighted"],
            WEIGHTED_SRC,
        )
        .expect("register weighted");
    let base_version = host.registry_version();

    let mut handles = Vec::new();

    // 4 executor threads: exact results on both programs.
    for t in 0..4u32 {
        let host = Arc::clone(&host);
        handles.push(thread::spawn(move || {
            for i in 0..100u32 {
                let seed = t * 1000 + i;
                let out = host
                    .execute(sum_id, &frame(seed))
                    .expect("concurrent execute sum");
                assert_eq!(out.result, frame_sum(seed), "exact sum, seed {seed}");
                assert!(out.registry_version >= base_version);

                let mut wframe = frame(seed).to_vec();
                wframe.extend_from_slice(&[0.5; 8]);
                let out = host
                    .execute(weighted_id, &wframe)
                    .expect("concurrent execute weighted");
                assert_eq!(
                    out.result,
                    frame_sum(seed) * 0.5,
                    "exact weighted, seed {seed}"
                );
            }
        }));
    }

    // 2 searcher threads: every hit they can observe must execute —
    // a half-registered function (visible in the index, missing in
    // some pool guest) would fail here.
    for _ in 0..2 {
        let host = Arc::clone(&host);
        handles.push(thread::spawn(move || {
            for _ in 0..80 {
                for hit in host.search("sum", 5) {
                    let len = host.meta(hit.fn_id).expect("search hit has meta").frame_len;
                    host.execute(hit.fn_id, &vec![1.0; len])
                        .expect("search hit must execute (no half-registered fn)");
                }
            }
        }));
    }

    // 1 registrar thread: 20 new functions while the stress runs.
    let registrar = {
        let host = Arc::clone(&host);
        thread::spawn(move || {
            let mut ids = Vec::new();
            for i in 0..20u32 {
                let id = host
                    .register_function(
                        &format!("extra_{i}"),
                        "extra sum function registered under load",
                        &["extra", "sum"],
                        SUM_SRC,
                    )
                    .expect("concurrent register");
                // Immediately executable, exactly, from this thread.
                let out = host
                    .execute(id, &frame(i))
                    .expect("freshly registered fn executes");
                assert_eq!(out.result, frame_sum(i));
                ids.push(id);
            }
            ids
        })
    };

    for h in handles {
        h.join().expect("stress thread must not panic");
    }
    let registered_ids = registrar.join().expect("registrar thread must not panic");
    assert_eq!(registered_ids.len(), 20);
    let mut sorted = registered_ids.clone();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(sorted.len(), 20, "concurrent register ids are unique");
    assert_eq!(
        host.registry_version(),
        base_version + 20,
        "one version bump per registration, no more"
    );
    assert_eq!(host.function_count(), 22);
}

#[test]
fn concurrent_registers_from_two_threads_get_unique_ids() {
    let host = pooled_host(2);
    let mut handles = Vec::new();
    for t in 0..2 {
        let host = Arc::clone(&host);
        handles.push(thread::spawn(move || {
            let mut ids = Vec::new();
            for i in 0..10 {
                ids.push(
                    host.register_function(
                        &format!("t{t}_fn{i}"),
                        "registered concurrently",
                        &["conc"],
                        SUM_SRC,
                    )
                    .expect("register"),
                );
            }
            ids
        }));
    }
    let mut all: Vec<u32> = handles
        .into_iter()
        .flat_map(|h| h.join().expect("registrar thread"))
        .collect();
    all.sort_unstable();
    all.dedup();
    assert_eq!(all.len(), 20, "no id was issued twice");
    assert_eq!(host.registry_version(), 20);
    // Every one of them executes exactly on the pool afterwards.
    for id in all {
        assert_eq!(host.execute(id, &frame(3)).unwrap().result, frame_sum(3));
    }
}

#[test]
fn pool_replicates_unregister_to_every_instance() {
    let host = pooled_host(4);
    let keep = host
        .register_function("keep", "stays", &["keep"], SUM_SRC)
        .unwrap();
    let drop_id = host
        .register_function("drop", "goes away", &["drop"], SUM_SRC)
        .unwrap();
    host.unregister_function(drop_id).expect("unregister");
    // Hammer the pool: whichever instance serves, the dropped id is
    // gone and the kept id is exact.
    let mut handles = Vec::new();
    for _ in 0..4 {
        let host = Arc::clone(&host);
        handles.push(thread::spawn(move || {
            for _ in 0..50 {
                assert_eq!(host.execute(keep, &frame(1)).unwrap().result, frame_sum(1));
                assert!(
                    host.execute(drop_id, &frame(1)).is_err(),
                    "unregistered id must fail on every pool instance"
                );
            }
        }));
    }
    for h in handles {
        h.join().expect("thread");
    }
}
