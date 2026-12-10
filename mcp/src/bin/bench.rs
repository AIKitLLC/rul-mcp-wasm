//! Slice-1 bench: real measured numbers only, printed as Markdown.
//!
//! (a) SEARCH latency over a 1,000-function registry.
//! (c) Slice 2 addendum: EXECUTE through the MCP handler in the
//!     LEGACY era (initialize, then bare tools/call) vs the MODERN
//!     stateless era (no initialize, per-request `_meta` carrying
//!     protocolVersion 2026-07-28), measured in the same run.
//!
//! (b) EXECUTE dispatch for one tiny program, two paths over the SAME
//!     guest execution:
//!     - BEFORE (JSON/by-name): a full JSON-RPC `tools/call` line,
//!       dispatched by tool-name string with JSON args, through this
//!       server's own MCP handler (the TurboMCP-style dispatch shape).
//!     - AFTER (fn_id/frame): an in-process host call addressed by
//!       numeric fn_id with a binary f64 frame.
//! The difference between the two rows is dispatch/serialization
//! overhead only; the guest execution underneath is identical. This
//! bench does NOT measure TurboMCP itself and does NOT compare against
//! native rul execution.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rul_mcp_host::Host;
use rul_mcp_wasm::{Server, SUM_SRC};

fn guest_path() -> PathBuf {
    if let Ok(p) = std::env::var("RUL_MCP_GUEST_WASM") {
        return PathBuf::from(p);
    }
    PathBuf::from("target/wasm32-unknown-unknown/release/rul_mcp_guest.wasm")
}

/// (mean, median, p95). The sandbox VM is shared and heavily loaded;
/// the distributions are heavy-tailed (occasional multi-ms scheduling
/// spikes), so the median is the robust headline and the mean is kept
/// visible to show the tail's cost honestly.
fn stats(mut samples: Vec<Duration>) -> (Duration, Duration, Duration) {
    samples.sort();
    let n = samples.len();
    let mean = samples.iter().sum::<Duration>() / n as u32;
    let median = samples[n / 2];
    let p95 = samples[((n as f64 * 0.95) as usize).min(n - 1)];
    (mean, median, p95)
}

fn fmt_d(d: Duration) -> String {
    format!("{:.1} µs", d.as_nanos() as f64 / 1_000.0)
}

/// Build one era's server + request line (Slice 2 era bench).
/// Legacy sends `initialize` first, then bare `tools/call` lines;
/// modern never initializes and carries `_meta` on every request.
/// Same tiny program (sum of 8 f64), same guest execution underneath.
fn era_server(path: &Path, modern: bool) -> (Server, String) {
    let mut host = Host::load_guest_file(path).expect("load guest (era bench)");
    host.register_function(
        "sum_values",
        "Sum all values in a single column",
        &["sum"],
        SUM_SRC,
    )
    .expect("register sum (era bench)");
    let mut server = Server::new(host);
    if !modern {
        let init = serde_json::json!({
            "jsonrpc": "2.0", "id": 0, "method": "initialize",
            "params": {"protocolVersion": "2025-06-18", "capabilities": {},
                       "clientInfo": {"name": "bench", "version": "0"}}
        })
        .to_string();
        server.handle_line(&init).expect("initialize response");
    }
    let mut params = serde_json::json!({
        "name": "functions.execute",
        "arguments": {"fn_id": 0, "inputs": [1,1,1,1,1,1,1,1]}
    });
    if modern {
        params["_meta"] = serde_json::json!({
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientCapabilities": {},
            "io.modelcontextprotocol/clientInfo": {"name": "bench", "version": "0"}
        });
    }
    let request = serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": params
    })
    .to_string();
    // Untimed probe: the request must succeed in the chosen era.
    let probe: serde_json::Value =
        serde_json::from_str(&server.handle_line(&request).expect("probe response"))
            .expect("parse probe");
    assert_eq!(
        probe["result"]["isError"], false,
        "era probe failed (modern = {modern}): {probe}"
    );
    (server, request)
}

fn era_call(server: &mut Server, request: &str) -> Duration {
    let start = Instant::now();
    let response = server.handle_line(request).expect("response");
    let elapsed = start.elapsed();
    let v: serde_json::Value = serde_json::from_str(&response).expect("parse response");
    let text = v["result"]["content"][0]["text"]
        .as_str()
        .expect("tool text");
    let payload: serde_json::Value = serde_json::from_str(text).expect("parse payload");
    assert_eq!(payload["result"].as_f64(), Some(8.0));
    elapsed
}

/// EXECUTE in both eras, INTERLEAVED: the eras are measured inside
/// one loop, alternating which era goes first each iteration, so
/// load drift on the shared VM hits both eras equally. (Measuring
/// the eras in two sequential blocks was order-sensitive: the
/// second block — always modern — absorbed whatever load arrived
/// mid-run, and sequential runs overstated the modern delta.)
fn era_execute_stats_interleaved(
    path: &Path,
) -> (
    (Duration, Duration, Duration),
    (Duration, Duration, Duration),
) {
    let (mut legacy_server, legacy_req) = era_server(path, false);
    let (mut modern_server, modern_req) = era_server(path, true);
    for _ in 0..500 {
        let _ = legacy_server.handle_line(&legacy_req);
        let _ = modern_server.handle_line(&modern_req);
    }
    let mut legacy_samples = Vec::new();
    let mut modern_samples = Vec::new();
    for i in 0..5000 {
        if i % 2 == 0 {
            legacy_samples.push(era_call(&mut legacy_server, &legacy_req));
            modern_samples.push(era_call(&mut modern_server, &modern_req));
        } else {
            modern_samples.push(era_call(&mut modern_server, &modern_req));
            legacy_samples.push(era_call(&mut legacy_server, &legacy_req));
        }
    }
    (stats(legacy_samples), stats(modern_samples))
}

fn main() {
    let path = guest_path();

    // --- (0) Guest module load, cold: compile + instantiate, fresh
    // Host each time, precompile cache explicitly DISABLED so this
    // row stays the honest Cranelift cost (Slice 3). ---
    let mut load_samples = Vec::new();
    for _ in 0..10 {
        let start = Instant::now();
        let h = Host::load_guest_file_with_cache(&path, None).expect("load guest (timing)");
        load_samples.push(start.elapsed());
        drop(h);
    }
    let (load_mean, load_median, load_p95) = stats(load_samples);

    // --- (0b) Guest module load, WARM (issue #7): same fresh-Host
    // load through a precompile cache dir populated once (untimed);
    // every timed load must be a cache hit (deserialize, no JIT). ---
    let warm_dir = std::env::temp_dir().join(format!("rul-mcp-bench-warm-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&warm_dir);
    drop(
        Host::load_guest_file_with_cache(&path, Some(&warm_dir))
            .expect("load guest (warm populate)"),
    );
    let mut warm_samples = Vec::new();
    for _ in 0..10 {
        let start = Instant::now();
        let h =
            Host::load_guest_file_with_cache(&path, Some(&warm_dir)).expect("load guest (warm)");
        warm_samples.push(start.elapsed());
        drop(h);
    }
    let (warm_mean, warm_median, warm_p95) = stats(warm_samples);
    let _ = std::fs::remove_dir_all(&warm_dir);

    let mut host = Host::load_guest_file(&path).expect("load guest");

    // --- Registry of 1,000 synthetic functions (setup, not timed) ---
    let setup_start = Instant::now();
    for i in 0..1000 {
        host.register_function(
            &format!("synthetic_{i}"),
            &format!("synthetic benchmark function {i} computes the unq{i} aggregation over numeric columns and totals"),
            &["synthetic", "bench"],
            SUM_SRC,
        )
        .expect("register synthetic");
    }
    let setup = setup_start.elapsed();
    assert_eq!(host.function_count(), 1000);

    // --- (a) SEARCH over the 1,000-function registry ---
    let mut search_samples = Vec::new();
    for i in 0..300 {
        let query = format!("unq{}", i % 1000);
        let start = Instant::now();
        let hits = host.search(&query, 5);
        search_samples.push(start.elapsed());
        assert_eq!(
            hits[0].name,
            format!("synthetic_{}", i % 1000),
            "bench query must hit its function top-1"
        );
    }
    let (search_mean, search_median, search_p95) = stats(search_samples);

    // --- (b) EXECUTE dispatch ---
    let frame = [1.0f64; 8];
    // AFTER: in-process, by fn_id, binary frame.
    for _ in 0..500 {
        host.execute(0, &frame).expect("warmup");
    }
    let mut after_samples = Vec::new();
    for _ in 0..5000 {
        let start = Instant::now();
        let out = host.execute(0, &frame).expect("execute after");
        after_samples.push(start.elapsed());
        assert_eq!(out.result, 8.0);
    }
    let (after_mean, after_median, after_p95) = stats(after_samples);

    // BEFORE: full JSON-RPC line through the MCP handler, same program
    // (fn_id 0 of a fresh registry holding the same sum function).
    let mut host2 = Host::load_guest_file(&path).expect("load guest 2");
    host2
        .register_function(
            "sum_values",
            "Sum all values in a single column",
            &["sum"],
            SUM_SRC,
        )
        .expect("register sum");
    let mut server = Server::new(host2);
    let request = serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "functions.execute", "arguments": {"fn_id": 0, "inputs": [1,1,1,1,1,1,1,1]}}
    })
    .to_string();
    for _ in 0..500 {
        let response = server.handle_line(&request).expect("warmup response");
        drop(response);
    }
    let mut before_samples = Vec::new();
    for _ in 0..5000 {
        let start = Instant::now();
        let response = server.handle_line(&request).expect("response");
        before_samples.push(start.elapsed());
        let v: serde_json::Value = serde_json::from_str(&response).expect("parse response");
        let text = v["result"]["content"][0]["text"]
            .as_str()
            .expect("tool text");
        let payload: serde_json::Value = serde_json::from_str(text).expect("parse payload");
        assert_eq!(payload["result"].as_f64(), Some(8.0));
    }
    let (before_mean, before_median, before_p95) = stats(before_samples);

    // --- (c) Slice 2: legacy era vs modern stateless era, same run,
    // interleaved so VM load drift hits both eras equally ---
    let ((legacy_mean, legacy_median, legacy_p95), (modern_mean, modern_median, modern_p95)) =
        era_execute_stats_interleaved(&path);
    let era_delta_pct = (modern_median.as_nanos() as f64 - legacy_median.as_nanos() as f64)
        / legacy_median.as_nanos() as f64
        * 100.0;

    println!("| Measurement | Mean | Median | p95 | Iters |");
    println!("|---|---|---|---|---|");
    println!(
        "| Guest load — compile + instantiate module (fresh Host) | {} | {} | {} | 10 |",
        fmt_d(load_mean),
        fmt_d(load_median),
        fmt_d(load_p95)
    );
    println!(
        "| Guest load WARM — precompile cache hit (fresh Host) | {} | {} | {} | 10 |",
        fmt_d(warm_mean),
        fmt_d(warm_median),
        fmt_d(warm_p95)
    );
    println!(
        "| SEARCH over 1,000-function registry (k=5) | {} | {} | {} | 300 |",
        fmt_d(search_mean),
        fmt_d(search_median),
        fmt_d(search_p95)
    );
    println!(
        "| EXECUTE BEFORE — JSON-RPC tools/call by tool name, JSON args | {} | {} | {} | 5000 |",
        fmt_d(before_mean),
        fmt_d(before_median),
        fmt_d(before_p95)
    );
    println!(
        "| EXECUTE AFTER — in-process by fn_id, binary f64 frame | {} | {} | {} | 5000 |",
        fmt_d(after_mean),
        fmt_d(after_median),
        fmt_d(after_p95)
    );
    println!(
        "| EXECUTE Slice 2 LEGACY era — initialize, then tools/call without _meta | {} | {} | {} | 5000 |",
        fmt_d(legacy_mean),
        fmt_d(legacy_median),
        fmt_d(legacy_p95)
    );
    println!(
        "| EXECUTE Slice 2 MODERN era — no initialize, tools/call with _meta (2026-07-28) | {} | {} | {} | 5000 |",
        fmt_d(modern_mean),
        fmt_d(modern_median),
        fmt_d(modern_p95)
    );
    println!();
    println!("Slice 2 era delta (modern vs legacy execute median, same run): {era_delta_pct:+.2}%");
    println!();
    println!(
        "Registry setup (register 1,000 functions, incl. guest assemble+verify each): {:.2} s",
        setup.as_secs_f64()
    );
}
