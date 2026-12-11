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
//!
//! (e) Issue #13 addendum: EXECUTE at realistic arena sizes
//!     (len=1000, len=100000; len=8 is section (b)), both lanes. The
//!     head-to-head against the real TurboMCP lives in
//!     tools/headtohead/ and is recorded in docs/BENCH.md.
//!
//! (f) Issue #15: SEARCH recall harness — a labelled query set
//!     (805 queries, 5 categories) over a 1,000-function synthetic
//!     registry with known relevant sets, reporting recall@1 and
//!     recall@5 per category and overall. This is the gate any
//!     future ranking change must attach (see docs/BENCH.md #15
//!     section); the same generator + floors are locked as a test
//!     in host/tests/search_recall.rs.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rul_mcp_host::Host;
use rul_mcp_wasm::binary::{encode_frame, handle_frame, BinaryClient, KIND_EXECUTE};
use rul_mcp_wasm::{register_samples, Server, SUM_SRC};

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
    let host = Host::load_guest_file(path).expect("load guest (era bench)");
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

/// Issue #15 recall harness: deterministic synthetic registry —
/// 200 topic groups × 5 members (one per action) = 1,000 functions.
/// Every function also carries a unique token (`uniq{i}`) and the
/// same generic filler words ("compute", "over", "dataset",
/// "values", "analytics") + the shared SUM_SRC source tokens, so
/// generic-token collisions are part of the measured reality.
/// Mirrored by host/tests/search_recall.rs (the gate test).
const RECALL_ACTIONS: [&str; 5] = ["aggregate", "filter", "sort", "join", "window"];
const RECALL_GROUPS: usize = 200;

fn recall_registry(path: &Path) -> Host {
    let host = Host::load_guest_file(path).expect("load guest (recall harness)");
    for g in 0..RECALL_GROUPS {
        for (m, action) in RECALL_ACTIONS.iter().enumerate() {
            let i = g * RECALL_ACTIONS.len() + m;
            let topic = format!("topic{g:03}");
            let name = format!("{action}_{topic}_{m}");
            let desc = format!("compute {action} over {topic} dataset values member uniq{i}");
            let tags: Vec<&str> = vec![topic.as_str(), action, "analytics"];
            host.register_function(&name, &desc, &tags, SUM_SRC)
                .expect("register recall function");
        }
    }
    assert_eq!(host.function_count(), 1000);
    host
}

/// One labelled query: the query string plus the fn_id set that a
/// correct ranker must surface.
struct LabelledQuery {
    category: &'static str,
    query: String,
    relevant: Vec<u32>,
}

fn recall_queries() -> Vec<LabelledQuery> {
    let per_group = RECALL_ACTIONS.len() as u32;
    let mut qs = Vec::new();
    // unique-token: the owner of `uniq{i}` is the only relevant hit.
    for i in (0..1000u32).step_by(5) {
        qs.push(LabelledQuery {
            category: "unique-token",
            query: format!("uniq{i}"),
            relevant: vec![i],
        });
    }
    // topic: all 5 members of the group are relevant.
    for g in 0..RECALL_GROUPS as u32 {
        qs.push(LabelledQuery {
            category: "topic-group",
            query: format!("topic{g:03}"),
            relevant: (0..per_group).map(|m| g * per_group + m).collect(),
        });
    }
    // action+topic pair: exactly one member matches both tokens.
    for g in 0..RECALL_GROUPS as u32 {
        let m = 2u32;
        qs.push(LabelledQuery {
            category: "action+topic",
            query: format!("{} topic{g:03}", RECALL_ACTIONS[m as usize]),
            relevant: vec![g * per_group + m],
        });
    }
    // topic+member: the member-index token ("2") appears in 200
    // functions across all groups; only one function owns both
    // tokens, so this separates exact-token counting from
    // single-token popularity.
    for g in 0..RECALL_GROUPS as u32 {
        let m = 2u32;
        qs.push(LabelledQuery {
            category: "topic+member",
            query: format!("topic{g:03} {m}"),
            relevant: vec![g * per_group + m],
        });
    }
    // action-only: 200 relevant functions (one per group); recall@5
    // asks whether the top-5 are all true action owners.
    for (m, action) in RECALL_ACTIONS.iter().enumerate() {
        qs.push(LabelledQuery {
            category: "action-only",
            query: action.to_string(),
            relevant: (0..RECALL_GROUPS as u32)
                .map(|g| g * per_group + m as u32)
                .collect(),
        });
    }
    qs
}

/// recall@1 = fraction of queries whose top-1 hit is relevant;
/// recall@5 = mean over queries of |top-5 ∩ relevant| / min(5, |relevant|).
fn run_recall_harness(host: &Host) -> Vec<(&'static str, usize, f64, f64, Duration)> {
    let queries = recall_queries();
    let mut cats: Vec<(&'static str, usize, f64, f64, Vec<Duration>)> = Vec::new();
    let mut misses: Vec<String> = Vec::new();
    for q in &queries {
        let start = Instant::now();
        let hits = host.search(&q.query, 5);
        let elapsed = start.elapsed();
        let top1 = hits.first().map(|h| h.fn_id);
        let r1 = match top1 {
            Some(id) if q.relevant.contains(&id) => 1.0,
            _ => 0.0,
        };
        if r1 == 0.0 && misses.len() < 10 {
            misses.push(format!(
                "{} '{}' -> top1 {:?}, relevant {:?}",
                q.category,
                q.query,
                top1,
                &q.relevant[..q.relevant.len().min(3)]
            ));
        }
        let denom = q.relevant.len().min(5) as f64;
        let in5 = hits
            .iter()
            .filter(|h| q.relevant.contains(&h.fn_id))
            .count() as f64;
        let r5 = in5 / denom;
        let idx = match cats.iter().position(|(c, _, _, _, _)| *c == q.category) {
            Some(i) => i,
            None => {
                cats.push((q.category, 0, 0.0, 0.0, Vec::new()));
                cats.len() - 1
            }
        };
        cats[idx].1 += 1;
        cats[idx].2 += r1;
        cats[idx].3 += r5;
        cats[idx].4.push(elapsed);
    }
    for m in &misses {
        println!("recall miss: {m}");
    }
    cats.into_iter()
        .map(|(c, n, r1, r5, times)| {
            let (_, median, _) = stats(times);
            (c, n, r1 / n as f64, r5 / n as f64, median)
        })
        .collect()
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

    let host = Host::load_guest_file(&path).expect("load guest");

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
    let host2 = Host::load_guest_file(&path).expect("load guest 2");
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

    // --- (d) Issue #8: binary turbo lane vs JSON lane, same session,
    // INTERLEAVED (alternating order, like the era bench) so VM load
    // drift hits both lanes equally. Two binary rows:
    //   * in-process frame handling (encode + handle_frame + decode
    //     the result payload) — the apples-to-apples counterpart of
    //     the JSON row's in-process handle_line;
    //   * TCP loopback round-trip through the real serve() loop and
    //     the checked-in BinaryClient — the honest end-to-end cost a
    //     fleet client pays, socket included.
    let mut bin_host = Host::load_guest_file(&path).expect("load guest (binary bench)");
    register_samples(&mut bin_host);
    let mut bin_payload = Vec::new();
    bin_payload.extend_from_slice(&0u32.to_le_bytes());
    bin_payload.extend_from_slice(&8u32.to_le_bytes());
    for _ in 0..8 {
        bin_payload.extend_from_slice(&1.0f64.to_le_bytes());
    }
    let bin_frame = encode_frame(KIND_EXECUTE, &bin_payload);
    let mut json_server_b = {
        let mut h = Host::load_guest_file(&path).expect("load guest (binary bench json)");
        register_samples(&mut h);
        Server::new(h)
    };
    let json_req_b = request.clone();
    for _ in 0..500 {
        let resp = handle_frame(&bin_host, &bin_frame);
        assert_eq!(resp[5], 2, "binary warmup must be a result frame");
        let _ = json_server_b.handle_line(&json_req_b);
    }
    let mut bin_samples = Vec::new();
    let mut json_b_samples = Vec::new();
    for i in 0..5000 {
        let bin_call = |host: &mut Host| {
            let start = Instant::now();
            let resp = handle_frame(host, &bin_frame);
            let elapsed = start.elapsed();
            assert_eq!(resp[5], 2, "binary execute must return a result frame");
            let result = f64::from_le_bytes(resp[10..18].try_into().unwrap());
            assert_eq!(result, 8.0);
            elapsed
        };
        if i % 2 == 0 {
            bin_samples.push(bin_call(&mut bin_host));
            json_b_samples.push(era_call(&mut json_server_b, &json_req_b));
        } else {
            json_b_samples.push(era_call(&mut json_server_b, &json_req_b));
            bin_samples.push(bin_call(&mut bin_host));
        }
    }
    let (bin_mean, bin_median, bin_p95) = stats(bin_samples);
    let (json_b_mean, json_b_median, json_b_p95) = stats(json_b_samples);

    // TCP round-trip row: real serve() thread, real BinaryClient.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind binary bench");
    let tcp_addr = listener.local_addr().unwrap();
    let tcp_host = {
        let mut h = Host::load_guest_file(&path).expect("load guest (binary bench tcp)");
        register_samples(&mut h);
        h
    };
    let _tcp_thread = std::thread::spawn(move || {
        let _ = rul_mcp_wasm::binary::serve(tcp_host, listener);
    });
    let mut tcp_client = BinaryClient::connect(tcp_addr).expect("connect binary bench");
    for _ in 0..200 {
        let out = tcp_client.execute(0, &[1.0; 8]).expect("tcp warmup");
        assert_eq!(out.result, 8.0);
    }
    let mut tcp_samples = Vec::new();
    for _ in 0..2000 {
        let start = Instant::now();
        let out = tcp_client.execute(0, &[1.0; 8]).expect("tcp execute");
        tcp_samples.push(start.elapsed());
        assert_eq!(out.result, 8.0);
    }
    let (tcp_mean, tcp_median, tcp_p95) = stats(tcp_samples);
    let bin_vs_json_pct = (bin_median.as_nanos() as f64 - json_b_median.as_nanos() as f64)
        / json_b_median.as_nanos() as f64
        * 100.0;

    // --- (e) Issue #13: realistic arena sizes — EXECUTE at len=1000
    // and len=100000 (the len=8 case is rows (b) above), both lanes:
    // in-process by fn_id and full JSON-RPC tools/call. Probe-verified
    // before this section existed: sum programs with arena len=1000 /
    // len=100000 register and execute exactly in the guest (sum of N
    // ones == N). Iteration counts shrink as N grows so the section
    // stays bounded; exact results are asserted on every call.
    let mut size_rows: Vec<(String, (Duration, Duration, Duration), usize)> = Vec::new();
    for (n, iters) in [(1000usize, 2000usize), (100_000usize, 200usize)] {
        let src = format!(
            "cap 0x0\narena 0 len={n} lane=f64x8\nnode $v = ArenaInput f64x8 a=0\nnode $s = ReduceSum f64x1 a=$v\noutput $s\n"
        );
        let frame = vec![1.0f64; n];
        // fn_id lane.
        let h = Host::load_guest_file(&path).expect("load guest (size bench)");
        let fid = h
            .register_function(&format!("sum_{n}"), "realistic-size sum", &["sum"], &src)
            .expect("register sized sum");
        for _ in 0..50 {
            assert_eq!(h.execute(fid, &frame).expect("warmup").result, n as f64);
        }
        let mut s = Vec::new();
        for _ in 0..iters {
            let start = Instant::now();
            let out = h.execute(fid, &frame).expect("execute sized");
            s.push(start.elapsed());
            assert_eq!(out.result, n as f64);
        }
        size_rows.push((
            format!("EXECUTE size={n} — in-process by fn_id, binary f64 frame"),
            stats(s),
            iters,
        ));
        // JSON lane: fresh server holding only this size's program.
        let h2 = Host::load_guest_file(&path).expect("load guest (size bench json)");
        let fid2 = h2
            .register_function(&format!("sum_{n}"), "realistic-size sum", &["sum"], &src)
            .expect("register sized sum (json)");
        let mut srv = Server::new(h2);
        let request = serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "functions.execute",
                       "arguments": {"fn_id": fid2, "inputs": vec![1.0f64; n]}}
        })
        .to_string();
        for _ in 0..20 {
            let _ = srv.handle_line(&request).expect("json warmup response");
        }
        let mut s = Vec::new();
        for _ in 0..iters {
            let start = Instant::now();
            let response = srv.handle_line(&request).expect("json response");
            s.push(start.elapsed());
            let v: serde_json::Value =
                serde_json::from_str(&response).expect("parse json response");
            let text = v["result"]["content"][0]["text"]
                .as_str()
                .expect("tool text");
            let payload: serde_json::Value = serde_json::from_str(text).expect("parse payload");
            assert_eq!(payload["result"].as_f64(), Some(n as f64));
        }
        size_rows.push((
            format!("EXECUTE size={n} — JSON-RPC tools/call by tool name, JSON args"),
            stats(s),
            iters,
        ));
    }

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
    println!(
        "| EXECUTE BINARY lane — length-prefixed frame, no JSON (in-process) | {} | {} | {} | 5000 |",
        fmt_d(bin_mean),
        fmt_d(bin_median),
        fmt_d(bin_p95)
    );
    println!(
        "| EXECUTE JSON lane (paired with binary, interleaved) | {} | {} | {} | 5000 |",
        fmt_d(json_b_mean),
        fmt_d(json_b_median),
        fmt_d(json_b_p95)
    );
    println!(
        "| EXECUTE BINARY lane — TCP loopback round-trip (real serve + client) | {} | {} | {} | 2000 |",
        fmt_d(tcp_mean),
        fmt_d(tcp_median),
        fmt_d(tcp_p95)
    );
    for (label, (mean, median, p95), iters) in &size_rows {
        println!(
            "| {} | {} | {} | {} | {} |",
            label,
            fmt_d(*mean),
            fmt_d(*median),
            fmt_d(*p95),
            iters
        );
    }
    println!();
    println!(
        "Issue #8 lane delta (binary in-process vs paired JSON median, same run, interleaved): {bin_vs_json_pct:+.2}%"
    );
    println!();
    println!("Slice 2 era delta (modern vs legacy execute median, same run): {era_delta_pct:+.2}%");
    println!();
    println!(
        "Registry setup (register 1,000 functions, incl. guest assemble+verify each): {:.2} s",
        setup.as_secs_f64()
    );

    // --- (f) Issue #15: SEARCH recall harness on a fresh
    // 1,000-function labelled registry (see run_recall_harness).
    // Report-only here; the gate floors live in
    // host/tests/search_recall.rs. ---
    let recall_host = recall_registry(&path);
    let recall_rows = run_recall_harness(&recall_host);
    println!();
    println!("SEARCH recall harness (issue #15) — 1,000-function labelled registry:");
    println!();
    println!("| Query category | Queries | recall@1 | recall@5 | Search median |");
    println!("|---|---|---|---|---|");
    let (mut tq, mut tr1, mut tr5) = (0usize, 0.0f64, 0.0f64);
    for (cat, n, r1, r5, median) in &recall_rows {
        println!(
            "| {} | {} | {:.4} | {:.4} | {} |",
            cat,
            n,
            r1,
            r5,
            fmt_d(*median)
        );
        tq += n;
        tr1 += r1 * *n as f64;
        tr5 += r5 * *n as f64;
    }
    println!(
        "| **overall** | {} | {:.4} | {:.4} | — |",
        tq,
        tr1 / tq as f64,
        tr5 / tq as f64
    );

    // --- (g) Issue #16: EXECUTE throughput vs guest pool size.
    // Fixed load: 4 worker threads x 2,000 executes of the tiny sum
    // program (same program, same frame, exact result asserted in
    // every worker). Only the pool size varies, so the delta is the
    // pool's: with pool=1 the 4 threads serialize on one guest; with
    // pool>=4 they run truly in parallel (up to this VM's cores).
    // Report-only here — the gate is the exactness stress test in
    // host/tests/concurrency.rs; shared-runner throughput is far too
    // noisy to factor-gate honestly.
    println!();
    println!(
        "Concurrent EXECUTE throughput (issue #16) — 4 threads x 2,000 executes, tiny sum program:"
    );
    println!();
    println!("| Pool size | Wall time | Throughput (exec/s) | Per-exec |");
    println!("|---|---|---|---|");
    for pool in [1usize, 2, 4] {
        let h = Host::load_guest_file_with_pool(&path, pool).expect("load guest (pool bench)");
        let fn_id = h
            .register_function("sum_values", "Sum eight values", &["sum"], SUM_SRC)
            .expect("register sum (pool bench)");
        let host = std::sync::Arc::new(h);
        let frame: Vec<f64> = (1..=8).map(|i| i as f64).collect();
        // Warmup: every pool instance serves at least one execute.
        for _ in 0..pool * 2 {
            assert_eq!(host.execute(fn_id, &frame).unwrap().result, 36.0);
        }
        let start = Instant::now();
        let mut workers = Vec::new();
        for _ in 0..4 {
            let host = std::sync::Arc::clone(&host);
            let frame = frame.clone();
            workers.push(std::thread::spawn(move || {
                for _ in 0..2000 {
                    let out = host.execute(fn_id, &frame).expect("pool bench execute");
                    assert_eq!(out.result, 36.0);
                }
            }));
        }
        for w in workers {
            w.join().expect("pool bench worker");
        }
        let wall = start.elapsed();
        let total = 8000f64;
        println!(
            "| {} | {:.2} s | {:.0} | {:.1} µs |",
            pool,
            wall.as_secs_f64(),
            total / wall.as_secs_f64(),
            wall.as_secs_f64() * 1e6 / total
        );
    }
}
