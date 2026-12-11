//! Issue #15 gate: SEARCH recall harness, locked as a test.
//!
//! Labelled query set (805 queries, 5 categories) over a synthetic
//! registry of 1,000 functions with known relevant sets — the same
//! generator as bench section (f) in `mcp/src/bin/bench.rs`, which
//! prints the full report. Baseline measured 2026-12-11 on the
//! current ranker (exact-token primary + hashed-cosine tiebreak):
//! recall@1 = recall@5 = 1.0000 in every category. The ranker and
//! the corpus are both deterministic, so ANY drop below 1.0 here
//! is a real ranking regression, not noise: a ranking change
//! ships only if this test stays green and its bench harness
//! output is attached to the PR (issue #15 Gate).
//!
//! Requires the guest module: build it first with
//! scripts/build-guest.sh (or set RUL_MCP_GUEST_WASM to its path).

use std::path::PathBuf;

use rul_mcp_host::Host;

const SUM_SRC: &str = "\
cap 0x0
arena 0 len=8 lane=f64x8
node $v = ArenaInput f64x8 a=0
node $s = ReduceSum f64x1 a=$v
output $s
";

const ACTIONS: [&str; 5] = ["aggregate", "filter", "sort", "join", "window"];
const GROUPS: usize = 200;

fn guest_wasm_path() -> PathBuf {
    if let Ok(p) = std::env::var("RUL_MCP_GUEST_WASM") {
        return PathBuf::from(p);
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../target/wasm32-unknown-unknown/release/rul_mcp_guest.wasm")
}

struct LabelledQuery {
    category: &'static str,
    query: String,
    relevant: Vec<u32>,
}

fn labelled_queries() -> Vec<LabelledQuery> {
    let per_group = ACTIONS.len() as u32;
    let mut qs = Vec::new();
    for i in (0..1000u32).step_by(5) {
        qs.push(LabelledQuery {
            category: "unique-token",
            query: format!("uniq{i}"),
            relevant: vec![i],
        });
    }
    for g in 0..GROUPS as u32 {
        qs.push(LabelledQuery {
            category: "topic-group",
            query: format!("topic{g:03}"),
            relevant: (0..per_group).map(|m| g * per_group + m).collect(),
        });
    }
    for g in 0..GROUPS as u32 {
        let m = 2u32;
        qs.push(LabelledQuery {
            category: "action+topic",
            query: format!("{} topic{g:03}", ACTIONS[m as usize]),
            relevant: vec![g * per_group + m],
        });
        qs.push(LabelledQuery {
            category: "topic+member",
            query: format!("topic{g:03} {m}"),
            relevant: vec![g * per_group + m],
        });
    }
    for (m, action) in ACTIONS.iter().enumerate() {
        qs.push(LabelledQuery {
            category: "action-only",
            query: action.to_string(),
            relevant: (0..GROUPS as u32)
                .map(|g| g * per_group + m as u32)
                .collect(),
        });
    }
    qs
}

#[test]
fn search_recall_at_1_and_5_match_baseline() {
    let mut host = Host::load_guest_file(&guest_wasm_path()).expect("load guest");
    for g in 0..GROUPS {
        for (m, action) in ACTIONS.iter().enumerate() {
            let i = g * ACTIONS.len() + m;
            let topic = format!("topic{g:03}");
            let name = format!("{action}_{topic}_{m}");
            let desc = format!("compute {action} over {topic} dataset values member uniq{i}");
            let tags: Vec<&str> = vec![topic.as_str(), action, "analytics"];
            host.register_function(&name, &desc, &tags, SUM_SRC)
                .expect("register recall function");
        }
    }
    assert_eq!(host.function_count(), 1000);

    // Per-category (queries, recall@1 sum, recall@5 sum).
    let mut cats: Vec<(&'static str, usize, f64, f64)> = Vec::new();
    for q in labelled_queries() {
        let hits = host.search(&q.query, 5);
        let r1 = match hits.first() {
            Some(h) if q.relevant.contains(&h.fn_id) => 1.0,
            _ => 0.0,
        };
        let denom = q.relevant.len().min(5) as f64;
        let r5 = hits
            .iter()
            .filter(|h| q.relevant.contains(&h.fn_id))
            .count() as f64
            / denom;
        let idx = match cats.iter().position(|(c, _, _, _)| *c == q.category) {
            Some(i) => i,
            None => {
                cats.push((q.category, 0, 0.0, 0.0));
                cats.len() - 1
            }
        };
        cats[idx].1 += 1;
        cats[idx].2 += r1;
        cats[idx].3 += r5;
        assert_eq!(
            r1,
            1.0,
            "recall@1 regression: category {} query '{}' relevant {:?}, hits {:?}",
            q.category,
            q.query,
            q.relevant,
            hits.iter().map(|h| h.fn_id).collect::<Vec<_>>()
        );
        assert_eq!(
            r5,
            1.0,
            "recall@5 regression: category {} query '{}' relevant {:?}, hits {:?}",
            q.category,
            q.query,
            q.relevant,
            hits.iter().map(|h| h.fn_id).collect::<Vec<_>>()
        );
    }
    assert_eq!(cats.len(), 5, "all five categories exercised: {cats:?}");
    let total: usize = cats.iter().map(|(_, n, _, _)| n).sum();
    assert_eq!(total, 805, "labelled query count drifted: {cats:?}");
}
