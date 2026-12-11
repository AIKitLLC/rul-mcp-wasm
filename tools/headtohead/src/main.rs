//! Issue #13 head-to-head harness: the real TurboMCP (crates.io
//! `turbomcp` 3.7.3) on the identical workload to our bench — sum of
//! N ones — measured in-process through its own dispatch
//! (`call_tool`), same stats (mean / median / p95) and the same
//! iteration counts as mcp/src/bin/bench.rs section (e).
//!
//! Honest scope: TurboMCP is a general MCP SDK with STATIC
//! macro-defined native tools. It has no registry, no
//! functions.search and no sandboxed program execution, so the only
//! equivalent EXECUTE workload is a native `sum_values` tool summing
//! a Vec<f64>, and the discovery counterpart of SEARCH is
//! `tools/list` (priced here). Nothing is simulated: this is the
//! published crate, dispatched the way its own examples test it.
//!
//! Exact sums are asserted on every timed call.

use std::time::{Duration, Instant};

use turbomcp::prelude::*;

#[derive(Clone)]
struct BenchServer;

#[server(name = "headtohead", version = "0.1.0")]
impl BenchServer {
    /// Sum all values — the native equivalent of our rul SUM program.
    #[tool]
    async fn sum_values(&self, inputs: Vec<f64>) -> f64 {
        inputs.iter().sum()
    }
}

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

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let server = BenchServer;
    let ctx = turbomcp::RequestContext::stdio();

    // tools/list: the discovery counterpart (TurboMCP has no SEARCH).
    let tools = server.list_tools();
    assert_eq!(tools.len(), 1, "exactly the sum_values tool");
    assert_eq!(tools[0].name, "sum_values");
    let mut list_samples = Vec::new();
    for _ in 0..5000 {
        let start = Instant::now();
        let t = server.list_tools();
        list_samples.push(start.elapsed());
        assert_eq!(t.len(), 1);
        std::hint::black_box(&t);
    }
    let (list_mean, list_median, list_p95) = stats(list_samples);

    println!("| Measurement | Mean | Median | p95 | Iters |");
    println!("|---|---|---|---|---|");
    // Same sizes and iteration counts as our bench section (e)
    // (len=8 uses the section-(b) count of 5000).
    for (n, iters) in [(8usize, 5000usize), (1000, 2000), (100_000, 200)] {
        let args = serde_json::json!({"inputs": vec![1.0f64; n]});
        for _ in 0..20 {
            let r = server
                .call_tool("sum_values", args.clone(), &ctx)
                .await?;
            let v: f64 = r.first_text().expect("text result").parse()?;
            assert_eq!(v, n as f64, "warmup exact sum N={n}");
        }
        let mut samples = Vec::new();
        for _ in 0..iters {
            let start = Instant::now();
            let r = server
                .call_tool("sum_values", args.clone(), &ctx)
                .await?;
            samples.push(start.elapsed());
            let v: f64 = r.first_text().expect("text result").parse()?;
            assert_eq!(v, n as f64, "exact sum N={n}");
        }
        let (mean, median, p95) = stats(samples);
        println!(
            "| TurboMCP call_tool — native sum_values, N={n} | {} | {} | {} | {} |",
            fmt_d(mean),
            fmt_d(median),
            fmt_d(p95),
            iters
        );
    }
    println!(
        "| TurboMCP tools/list (1 static tool) | {} | {} | {} | 5000 |",
        fmt_d(list_mean),
        fmt_d(list_median),
        fmt_d(list_p95)
    );
    Ok(())
}
