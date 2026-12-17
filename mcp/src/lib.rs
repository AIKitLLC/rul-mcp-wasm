//! MCP server logic (stdio JSON-RPC) for rul-mcp-wasm.
//!
//! The server exposes meta-tools, never one tool per registered
//! function:
//!
//! - `functions.search`  — `{query, k?}` -> `[{fn_id, name, description, score}]`
//! - `functions.execute` — `{fn_id, inputs: [f64]}` -> `{fn_id, result, registry_version}`
//! - `functions.execute_batch` (issue #9) — `{calls: [{fn_id, inputs}]}`
//!   -> `{results: [...], registry_version}`: many EXECUTEs in one
//!   round-trip. Items run sequentially, in request order, against
//!   the registry snapshot at batch start — `registry_version` is
//!   captured once before the first item and reported once for the
//!   whole batch (EXECUTE never mutates the registry, so it cannot
//!   move mid-batch). Each item yields `{fn_id, result}` or
//!   `{fn_id, error}`: one bad item never fails the whole batch.
//!   Only a malformed batch itself (missing/non-array `calls`, or
//!   more than `MAX_BATCH_CALLS` items) is a whole-request -32602.
//! - `functions.stats` (issue #20) — `{}` -> per-(tool, era)
//!   `{count, error_count, trap_count, latency_buckets}` counters
//!   kept by the host side since process start. Always-on, like
//!   search/execute — NOT gated by `--enable-register`. The snapshot
//!   a stats call returns never includes that call itself (it is
//!   taken before the call is recorded). Full contract:
//!   docs/PROTOCOL.md.
//! - `functions.register` / `functions.unregister` (issue #5,
//!   ADR-004) — runtime registration, **only when the operator
//!   enables it** (`--enable-register` on the binary). Registration
//!   is OFF by default: the two registration tools are then absent
//!   from `tools/list` and calling them gets the same -32602
//!   "unknown tool" answer as any unlisted tool. When enabled, a
//!   registered program goes through the guest's exact same
//!   verify-once + CAP_NONE admission gate as the startup samples;
//!   `registry_version` bumps on every successful register and
//!   unregister, and `fn_id`s are monotonic and never reused.
//!
//! Agents discover functions through SEARCH and invoke them by numeric
//! `fn_id` with a flat f64 frame, instead of swallowing a `tools/list`
//! of every function and calling by name with JSON payloads per call.
//!
//! # Protocol eras (ADR-002)
//!
//! Dual-era server, stdio only:
//!
//! - **Modern (2026-07-28, stateless):** no handshake. Every request
//!   carries `io.modelcontextprotocol/protocolVersion` and
//!   `io.modelcontextprotocol/clientCapabilities` in `params._meta`
//!   (clients SHOULD also send `clientInfo`). `server/discover`
//!   advertises supported versions, capabilities and identity. Every
//!   result carries `io.modelcontextprotocol/serverInfo` in `_meta`
//!   and `resultType: "complete"`. An unsupported version returns
//!   `UnsupportedProtocolVersionError` (-32022) with
//!   `data: {supported, requested}`.
//! - **Legacy (2025-06-18):** the old `initialize` handshake still
//!   answers, for Claude/Cursor-era clients. `notifications/initialized`
//!   stays a no-op. Legacy `ping` works only after a successful
//!   `initialize`; modern `ping` is rejected with -32601 (`ping` was
//!   removed in 2026-07-28).
//!
//! Requests that carry neither `_meta` nor a prior `initialize` are
//! treated as modern (stateless is the default): they are answered
//! with the modern result shape.
//!
//! The binary turbo lane for EXECUTE (issue #8, ADR-007) lives in
//! [`binary`]: a separate TCP-loopback channel speaking
//! length-prefixed frames, no JSON in the hot path. SEARCH stays on
//! this JSON lane. Frame v2 (issue #12, ADR-010) extends that lane
//! with named arenas in and typed (scalar | column) results out;
//! SEARCH hits on this lane carry each function's arena/result
//! schema so clients can build v2 requests.
//!
//! The Streamable HTTP transport for the modern era (issue #10,
//! ADR-008) lives in [`http`]: a POST-only stateless endpoint that
//! runs the transport checks (protocol-version header, routing
//! headers, Origin) and then delegates the body verbatim to
//! `handle_line` — the handler is shared, never forked.
//!
//! Result shaping is era-aware: modern results carry
//! `io.modelcontextprotocol/serverInfo` in `_meta` and
//! `resultType: "complete"`; legacy results (after `initialize`) keep
//! the exact Slice-1 shape — no `_meta`, no `resultType` — so old
//! clients see byte-equivalent responses. `tools/list` carries the
//! cache hints (`ttlMs`, `cacheScope`) in both eras: the list is
//! constant either way and legacy clients ignore unknown fields.
//!
//! `handle_line` is transport-free so tests and the bench can drive the
//! exact JSON-RPC path in-process; `main.rs` is a thin stdio shell.
//!
//! # Adversarial hardening (issue #2)
//!
//! Request lines are capped at `MAX_REQUEST_LINE_BYTES`; a parsed
//! top-level value that is not a request object gets -32600; `fn_id`
//! is range-checked instead of wrapping; non-finite execute results
//! are tool errors, never a silent `"result": null`. The stdio shell
//! reads bytes with the same cap and answers invalid UTF-8 lines
//! with -32700 instead of dying. The corpus that pins all of this
//! lives in `mcp/tests/adversarial.rs`.

pub mod auth;
pub mod binary;
pub mod http;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rul_mcp_host::{Host, HostError};
use serde_json::{json, Value};

pub const TOOL_SEARCH: &str = "functions.search";
pub const TOOL_EXECUTE: &str = "functions.execute";
pub const TOOL_EXECUTE_BATCH: &str = "functions.execute_batch";
pub const TOOL_REGISTER: &str = "functions.register";
pub const TOOL_UNREGISTER: &str = "functions.unregister";
pub const TOOL_STATS: &str = "functions.stats";

/// Upper bounds (microseconds) of the first four latency histogram
/// buckets kept per (tool, era) by `functions.stats` (issue #20);
/// the fifth bucket counts everything slower. Buckets are wide and
/// log-spaced on purpose: they exist to spot orders-of-magnitude
/// regressions (a trap burning the whole fuel budget lands in the
/// last bucket), not to do performance accounting. Part of the
/// wire contract — the stats payload repeats these bounds.
pub const LATENCY_BUCKET_BOUNDS_US: [u64; 4] = [100, 1_000, 10_000, 100_000];

/// Per-(tool, era) counters behind `functions.stats` (issue #20).
/// Recording a call is O(1) in the hot path: one mutex lock, one
/// map lookup over at most 6 tools x 2 eras = 12 entries, a few
/// integer increments and one histogram increment. The latency is
/// measured with one `Instant` read pair around the dispatch.
#[derive(Default)]
struct ToolCounters {
    count: u64,
    error_count: u64,
    trap_count: u64,
    /// Five buckets split by [`LATENCY_BUCKET_BOUNDS_US`]; always
    /// sums to `count`.
    latency_buckets: [u64; 5],
}

/// All stats state of one server process, shared by every
/// connection (`Server::fresh_connection` clones the `Arc`, exactly
/// like the shared host of issue #16).
#[derive(Default)]
struct StatsState {
    entries: BTreeMap<(String, &'static str), ToolCounters>,
}

fn latency_bucket(elapsed: Duration) -> usize {
    let us = elapsed.as_micros() as u64;
    LATENCY_BUCKET_BOUNDS_US
        .iter()
        .position(|&bound| us <= bound)
        .unwrap_or(LATENCY_BUCKET_BOUNDS_US.len())
}

/// Did this host error come from a real guest trap? The host maps a
/// wasmtime trap to `HostError::Runtime` with a message starting
/// `wasm trap:` (see `runtime_error` in the host crate); other
/// runtime errors (fuel bookkeeping, memory refusal at the host
/// layer) are errors but not traps.
fn is_trap(e: &HostError) -> bool {
    matches!(e, HostError::Runtime(m) if m.starts_with("wasm trap:"))
}

/// MCP logging severity rank (2026-07-28 `logLevel`): the eight
/// syslog-style levels, ascending. `None` for anything else.
fn log_level_rank(level: &str) -> Option<u8> {
    match level {
        "debug" => Some(0),
        "info" => Some(1),
        "notice" => Some(2),
        "warning" => Some(3),
        "error" => Some(4),
        "critical" => Some(5),
        "alert" => Some(6),
        "emergency" => Some(7),
        _ => None,
    }
}

/// Should an event of severity `event_level` be emitted for a
/// request that asked for `_meta.logLevel = requested`? The server
/// keeps NO log-level state (2026-07-28 removed it): the level is
/// per-request. Absent or invalid `logLevel` falls back to the
/// `error` threshold, so errors and traps still surface while
/// anything chattier stays silent.
fn should_log(event_level: &str, requested: Option<&str>) -> bool {
    let threshold = requested
        .and_then(log_level_rank)
        .unwrap_or_else(|| log_level_rank("error").expect("error is a level"));
    log_level_rank(event_level).is_some_and(|rank| rank >= threshold)
}

/// Current protocol version (stateless core).
pub const PROTOCOL_VERSION_MODERN: &str = "2026-07-28";
/// Legacy protocol version, still spoken via the `initialize` handshake.
pub const PROTOCOL_VERSION_LEGACY: &str = "2025-06-18";
/// Every version this server speaks, modern first.
pub const SUPPORTED_VERSIONS: [&str; 2] = [PROTOCOL_VERSION_MODERN, PROTOCOL_VERSION_LEGACY];

pub const SERVER_NAME: &str = "rul-mcp-wasm";
pub const SERVER_VERSION: &str = "0.1.0";

/// `tools/list` is constant for a given server configuration (the
/// three always-on meta-tools, plus the registration pair when the
/// operator enabled it), so clients may cache it for one hour.
/// `cacheScope: "public"` — the list is the same for every client of
/// the same server.
pub const TOOLS_LIST_TTL_MS: u64 = 3_600_000;
pub const TOOLS_LIST_CACHE_SCOPE: &str = "public";

/// `_meta` keys defined by the 2026-07-28 specification.
pub const META_PROTOCOL_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
pub const META_CLIENT_CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";
pub const META_CLIENT_INFO: &str = "io.modelcontextprotocol/clientInfo";
pub const META_SERVER_INFO: &str = "io.modelcontextprotocol/serverInfo";

/// JSON-RPC code for a rejected protocol version:
/// `UnsupportedProtocolVersionError` (-32022) in revision 2026-07-28.
/// The official changelog page could not be fetched from this sandbox
/// (browser service error), but the code is corroborated by two
/// independent write-ups of the final spec and by this repo's e2e
/// acceptance test, which pins -32022 with
/// `data: {supported, requested}`. (An earlier draft of this slice
/// used -32602, the 2025-11-25 lifecycle precedent; that was wrong
/// for the modern error — see ADR-002 §5.)
pub const ERR_UNSUPPORTED_PROTOCOL_VERSION: i64 = -32022;

/// Hard cap on one request line, in bytes (16 MiB). Requests are
/// single-line JSON; the largest legitimate payload is an execute
/// frame, and 16 MiB of JSON numbers is ~700k f64 elements — far
/// beyond any registered function's frame. The cap exists because the
/// stdio shell buffers one whole line before parsing: without it a
/// peer can force unbounded memory growth with a line that never
/// ends (issue #2). Enforced in `handle_line` (defense in depth for
/// in-process callers) and again by the bounded reader in `main.rs`,
/// which never buffers more than this plus one chunk.
pub const MAX_REQUEST_LINE_BYTES: usize = 16 * 1024 * 1024;

/// Hard cap on the number of calls in one `functions.execute_batch`
/// request (issue #9). A batch runs its items sequentially against
/// one registry snapshot; the cap bounds the worst-case work — and
/// the response size — of a single request. Running a batch costs
/// O(total frame elements) across its items: each item costs exactly
/// what a single EXECUTE costs, and the cap only bounds the item
/// count (frame sizes are already bounded per function).
pub const MAX_BATCH_CALLS: usize = 64;

/// The response for a request line longer than
/// `MAX_REQUEST_LINE_BYTES`. Shared by `handle_line` and the stdio
/// shell so both layers answer identically: -32600 (the request was
/// never parsed, so it cannot be treated as a valid Request object).
pub fn oversized_line_response() -> String {
    error_line(
        &Value::Null,
        -32600,
        &format!("invalid request: request line exceeds the {MAX_REQUEST_LINE_BYTES}-byte limit"),
    )
}

/// The response for a stdio line that is not valid UTF-8: -32700,
/// the same family as a JSON parse error (the line never became
/// text, let alone JSON). The stdio shell emits this and keeps
/// serving — before issue #2 an invalid-UTF-8 line killed the
/// whole server process.
pub fn invalid_utf8_response() -> String {
    error_line(
        &Value::Null,
        -32700,
        "parse error: request line is not valid UTF-8",
    )
}

pub struct Server {
    /// The shared host (issue #16): the guest pool + registry live
    /// behind `Arc`, so several connection-handling threads can each
    /// own a `Server` over the SAME host — per-connection protocol
    /// state (`legacy_initialized`, below) stays per-`Server`, the
    /// expensive state is shared.
    host: Arc<Host>,
    /// True once a legacy client completed `initialize`. This is the
    /// only per-connection protocol state the server keeps, and it only
    /// gates legacy `ping` — it is not a session: no session id exists,
    /// and modern requests never consult it.
    legacy_initialized: bool,
    /// Whether the runtime-registration tools (`functions.register` /
    /// `functions.unregister`, issue #5) are exposed. OFF by default
    /// (ADR-004): a publicly reachable deployment must not let any
    /// client mutate the registry unless its operator opted in.
    registration_enabled: bool,
    /// `functions.stats` counters (issue #20), shared across
    /// connections exactly like the host: behind an `Arc` cloned by
    /// `fresh_connection`, so one process has one set of counters.
    stats: Arc<Mutex<StatsState>>,
}

impl Server {
    pub fn new(host: Host) -> Server {
        Server {
            host: Arc::new(host),
            legacy_initialized: false,
            registration_enabled: false,
            stats: Arc::new(Mutex::new(StatsState::default())),
        }
    }

    /// A fresh per-connection server over the SAME shared host
    /// (issue #16): protocol state starts clean (no legacy
    /// handshake carried over), the registration gate is copied,
    /// and the host — pool, registry, SEARCH index — is shared, so
    /// concurrent connections execute against one registry.
    pub fn fresh_connection(&self) -> Server {
        Server {
            host: Arc::clone(&self.host),
            legacy_initialized: false,
            registration_enabled: self.registration_enabled,
            stats: Arc::clone(&self.stats),
        }
    }

    /// The shared host handle (issue #16).
    pub fn shared_host(&self) -> Arc<Host> {
        Arc::clone(&self.host)
    }

    /// Enable or disable the runtime-registration tools (issue #5).
    /// The server binary wires this to `--enable-register`.
    pub fn set_registration_enabled(&mut self, enabled: bool) {
        self.registration_enabled = enabled;
    }

    pub fn registration_enabled(&self) -> bool {
        self.registration_enabled
    }

    pub fn host(&self) -> &Host {
        &self.host
    }

    /// Record one dispatched tool call in the stats state
    /// (issue #20). O(1) per request: one mutex lock, one lookup in
    /// a map bounded by 6 tools x 2 eras, counter + histogram
    /// increments. `errors`/`traps` are outcome counts: 0/1 for a
    /// single call, per-item sums for `functions.execute_batch`.
    fn record_stats(&self, tool: &str, era: Era, elapsed: Duration, errors: u64, traps: u64) {
        let mut state = self.stats.lock().expect("stats lock poisoned");
        let entry = state
            .entries
            .entry((tool.to_string(), era.as_str()))
            .or_default();
        entry.count += 1;
        entry.error_count += errors;
        entry.trap_count += traps;
        entry.latency_buckets[latency_bucket(elapsed)] += 1;
    }

    /// The `functions.stats` payload: every (tool, era) that has
    /// seen at least one call since process start, in sorted order.
    /// O(entries) with entries <= 12.
    fn stats_snapshot(&self) -> Value {
        let state = self.stats.lock().expect("stats lock poisoned");
        let tools: Vec<Value> = state
            .entries
            .iter()
            .map(|((name, era), c)| {
                json!({
                    "name": name,
                    "era": era,
                    "count": c.count,
                    "error_count": c.error_count,
                    "trap_count": c.trap_count,
                    "latency_buckets": c.latency_buckets,
                })
            })
            .collect();
        json!({
            "latency_bucket_bounds_us": LATENCY_BUCKET_BOUNDS_US,
            "tools": tools,
        })
    }

    /// Handle one JSON-RPC line. Returns the response line, or None for
    /// notifications (which must not be answered).
    pub fn handle_line(&mut self, line: &str) -> Option<String> {
        // FIX(#2): reject oversized lines before parsing — parsing a
        // peer-controlled line of unbounded length is the memory-DoS
        // surface; the stdio shell enforces the same cap while
        // reading, this guard covers in-process callers.
        if line.len() > MAX_REQUEST_LINE_BYTES {
            return Some(oversized_line_response());
        }
        let req: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(e) => {
                return Some(error_line(
                    &Value::Null,
                    -32700,
                    &format!("parse error: {e}"),
                ));
            }
        };
        // FIX(#2): a parsed top-level value that is not an object —
        // a batch array, a bare scalar — is not a Request object.
        // It used to fall through to "method not found: " (-32601);
        // JSON-RPC defines -32600 Invalid Request for exactly this.
        if !req.is_object() {
            return Some(error_line(
                &Value::Null,
                -32600,
                "invalid request: top-level value must be a JSON-RPC request object",
            ));
        }
        let id = req.get("id").cloned().unwrap_or(Value::Null);
        // FIX(#25): JSON-RPC 2.0 §4.1 requires `"jsonrpc": "2.0"` and a
        // string `method` on every request/notification object; missing
        // or wrong values are -32600 Invalid Request, not -32601.
        if req.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            return Some(error_line(
                &id,
                -32600,
                "invalid request: `jsonrpc` must be \"2.0\"",
            ));
        }
        let Some(method) = req.get("method").and_then(Value::as_str) else {
            return Some(error_line(
                &id,
                -32600,
                "invalid request: `method` must be a string",
            ));
        };
        // FIX(#25): JSON-RPC 2.0 §4.1 defines any Request object without
        // an `id` member as a Notification; the server MUST NOT reply.
        if req.get("id").is_none()
            || method.starts_with("notifications/")
            || method == "initialized"
        {
            return None;
        }

        // `initialize` is the legacy handshake itself: it never carries
        // modern `_meta`, so it skips the per-request version check.
        let (is_modern, meta_err) = if method == "initialize" {
            (false, None)
        } else {
            check_request_meta(&req, &id)
        };
        if let Some(err) = meta_err {
            return Some(err);
        }
        // Era for shaping this response: a modern `_meta` always wins;
        // otherwise the connection is legacy only after `initialize`,
        // and modern (stateless default) before that.
        let era = if is_modern || !self.legacy_initialized {
            Era::Modern
        } else {
            Era::Legacy
        };
        // Per-request log level (issue #20): `_meta.logLevel` of THIS
        // request only — 2026-07-28 removed server-side log-level
        // state, so nothing is remembered between requests.
        let log_level = req
            .get("params")
            .and_then(|p| p.get("_meta"))
            .and_then(|m| m.get("logLevel"))
            .and_then(Value::as_str);

        let response = match method {
            "initialize" => self.handle_initialize(&id, req.get("params")),
            "server/discover" => result_line(
                &id,
                shape_result(
                    json!({
                        "resultType": "complete",
                        "supportedVersions": SUPPORTED_VERSIONS,
                        "capabilities": {"tools": {}},
                        "serverInfo": server_info(),
                        "ttlMs": TOOLS_LIST_TTL_MS,
                        "cacheScope": TOOLS_LIST_CACHE_SCOPE,
                    }),
                    era,
                ),
            ),
            "ping" => {
                if is_modern {
                    error_line(
                        &id,
                        -32601,
                        "method not found: ping (removed in protocol version 2026-07-28)",
                    )
                } else if self.legacy_initialized {
                    result_line(&id, json!({}))
                } else {
                    error_line(
                        &id,
                        -32601,
                        "method not found: ping (legacy clients must complete initialize first; modern clients: ping was removed in 2026-07-28)",
                    )
                }
            }
            "tools/list" => result_line(
                &id,
                shape_result(
                    json!({
                        "resultType": "complete",
                        "tools": tools_list(self.registration_enabled),
                        "ttlMs": TOOLS_LIST_TTL_MS,
                        "cacheScope": TOOLS_LIST_CACHE_SCOPE,
                    }),
                    era,
                ),
            ),
            "tools/call" => self.handle_tools_call(&id, req.get("params"), era, log_level),
            _ => error_line(&id, -32601, &format!("method not found: {method}")),
        };
        Some(response)
    }

    /// Legacy handshake: answer with the requested version when we speak
    /// it, else -32602 with the supported/requested versions (2025-era
    /// shape). Marks the connection legacy-initialized on success.
    fn handle_initialize(&mut self, id: &Value, params: Option<&Value>) -> String {
        let requested = params
            .and_then(|p| p.get("protocolVersion"))
            .and_then(Value::as_str)
            .unwrap_or(PROTOCOL_VERSION_LEGACY);
        if !SUPPORTED_VERSIONS.contains(&requested) {
            return error_line_data(
                id,
                -32602,
                "Unsupported protocol version",
                json!({"supported": SUPPORTED_VERSIONS, "requested": requested}),
            );
        }
        self.legacy_initialized = true;
        // Legacy handshake keeps the exact Slice-1 shape: no `_meta`,
        // no `resultType`. Identity travels top-level in `serverInfo`.
        result_line(
            id,
            json!({
                "protocolVersion": requested,
                "capabilities": {"tools": {}},
                "serverInfo": server_info(),
            }),
        )
    }

    /// `tools/call` entry point: dispatch, then record the call in
    /// the stats state and emit the failure log event (issue #20).
    /// Recording happens AFTER dispatch, which is exactly what makes
    /// a `functions.stats` snapshot exclude the stats call that
    /// produced it. Calls that never reach a known tool (missing
    /// params, unknown tool name) are not recorded — they have no
    /// (tool, era) entry to land in.
    fn handle_tools_call(
        &mut self,
        id: &Value,
        params: Option<&Value>,
        era: Era,
        log_level: Option<&str>,
    ) -> String {
        let started = Instant::now();
        let (response, tool, errors, traps) = self.dispatch_tools_call(id, params, era);
        if let Some(tool) = tool {
            self.record_stats(tool, era, started.elapsed(), errors, traps);
            // The server's only log output: tool-call failure events
            // on stderr, severity `error`, gated by THIS request's
            // `_meta.logLevel` (default threshold `error`).
            if errors > 0 && should_log("error", log_level) {
                eprintln!(
                    "rul-mcp-wasm: tool call failed: tool={tool} era={} errors={errors} traps={traps}",
                    era.as_str()
                );
            }
        }
        response
    }

    /// Dispatch one `tools/call` to its tool. Returns the response
    /// line plus the stats outcome (issue #20): the tool's constant
    /// name (`None` when no known tool was reached) and the
    /// error/trap counts to record — 0/1 for a single call, per-item
    /// sums for `functions.execute_batch`.
    fn dispatch_tools_call(
        &mut self,
        id: &Value,
        params: Option<&Value>,
        era: Era,
    ) -> (String, Option<&'static str>, u64, u64) {
        let Some(params) = params else {
            return (error_line(id, -32602, "missing params"), None, 0, 0);
        };
        let name = params.get("name").and_then(Value::as_str).unwrap_or("");
        let args = params
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));
        match name {
            TOOL_SEARCH => {
                let Some(query) = args.get("query").and_then(Value::as_str) else {
                    return (
                        error_line(
                            id,
                            -32602,
                            "functions.search requires string argument `query`",
                        ),
                        Some(TOOL_SEARCH),
                        1,
                        0,
                    );
                };
                // FIX(#25): enforce the inputSchema contract for `k`
                // (`integer`, `minimum: 1`, default 5 when omitted).
                // Reject k=0, negative, float, string, bool, null with
                // -32602 instead of silently clamping or defaulting.
                let k = match args.get("k") {
                    None => 5usize,
                    Some(v) => match v.as_u64() {
                        Some(n) if n >= 1 => usize::try_from(n).unwrap_or(usize::MAX),
                        _ => {
                            return (
                                error_line(
                                    id,
                                    -32602,
                                    "functions.search argument `k` must be an integer >= 1",
                                ),
                                Some(TOOL_SEARCH),
                                1,
                                0,
                            );
                        }
                    },
                };
                let hits = self.host.search(query, k);
                let results: Vec<Value> = hits
                    .iter()
                    .map(|h| {
                        // Issue #12: every hit carries the function's
                        // arena/result schema — the named arenas a
                        // frame-v2 client supplies (flat-frame order)
                        // and the result type tag. Every program's
                        // own result is `scalar` (kernel contract);
                        // `column` results are composed at the frame
                        // layer from several programs (ADR-010).
                        json!({
                            "fn_id": h.fn_id,
                            "name": h.name,
                            "description": h.description,
                            "score": h.score,
                            "arenas": h.arenas.iter().map(|a| json!({"name": a.name, "len": a.len})).collect::<Vec<_>>(),
                            "result": {"type": "scalar"},
                        })
                    })
                    .collect();
                (
                    tool_result(id, &json!({"results": results}).to_string(), false, era),
                    Some(TOOL_SEARCH),
                    0,
                    0,
                )
            }
            TOOL_EXECUTE => {
                let Some(fn_id_raw) = args.get("fn_id").and_then(Value::as_u64) else {
                    return (
                        error_line(
                            id,
                            -32602,
                            "functions.execute requires integer argument `fn_id`",
                        ),
                        Some(TOOL_EXECUTE),
                        1,
                        0,
                    );
                };
                // FIX(#2): fn_id is a u32 handle. A plain `as u32`
                // cast silently wrapped out-of-range values — fn_id
                // 4294967296 (2^32) executed function 0 and returned
                // its result as if nothing was wrong. Reject instead.
                let Ok(fn_id) = u32::try_from(fn_id_raw) else {
                    return (
                        error_line(
                            id,
                            -32602,
                            "functions.execute argument `fn_id` is out of range",
                        ),
                        Some(TOOL_EXECUTE),
                        1,
                        0,
                    );
                };
                let Some(inputs) = args.get("inputs").and_then(Value::as_array) else {
                    return (
                        error_line(
                            id,
                            -32602,
                            "functions.execute requires array argument `inputs`",
                        ),
                        Some(TOOL_EXECUTE),
                        1,
                        0,
                    );
                };
                let frame: Vec<f64> = inputs.iter().filter_map(Value::as_f64).collect();
                if frame.len() != inputs.len() {
                    return (
                        error_line(id, -32602, "`inputs` must contain only numbers"),
                        Some(TOOL_EXECUTE),
                        1,
                        0,
                    );
                }
                match self.host.execute(fn_id, &frame) {
                    // FIX(#2): a non-finite result (inf from overflow,
                    // NaN from inf + -inf, both reachable with finite
                    // inputs like 1e308 * 1e308) used to serialize as
                    // `"result": null` with isError=false — valid JSON
                    // but silently wrong data. Report it as a tool
                    // error instead; the wire format stays valid and
                    // the failure is visible to the caller.
                    Ok(outcome) if !outcome.result.is_finite() => (
                        tool_result(
                            id,
                            "execute failed: program produced a non-finite result (inf or NaN)",
                            true,
                            era,
                        ),
                        Some(TOOL_EXECUTE),
                        1,
                        0,
                    ),
                    Ok(outcome) => (
                        tool_result(
                            id,
                            &json!({
                                "fn_id": outcome.fn_id,
                                "result": outcome.result,
                                "registry_version": outcome.registry_version,
                            })
                            .to_string(),
                            false,
                            era,
                        ),
                        Some(TOOL_EXECUTE),
                        0,
                        0,
                    ),
                    Err(e) => {
                        // Stats (issue #20): a trap is the subset of
                        // execute errors where the guest itself
                        // trapped (fuel, unreachable, ...) — not
                        // host-side rejections like unknown fn_id.
                        let traps = u64::from(is_trap(&e));
                        (
                            tool_result(id, &format!("execute failed: {e}"), true, era),
                            Some(TOOL_EXECUTE),
                            1,
                            traps,
                        )
                    }
                }
            }
            TOOL_EXECUTE_BATCH => {
                let Some(calls) = args.get("calls").and_then(Value::as_array) else {
                    return (
                        error_line(
                            id,
                            -32602,
                            "functions.execute_batch requires array argument `calls`",
                        ),
                        Some(TOOL_EXECUTE_BATCH),
                        1,
                        0,
                    );
                };
                if calls.len() > MAX_BATCH_CALLS {
                    return (
                        error_line(
                            id,
                            -32602,
                            &format!(
                                "functions.execute_batch accepts at most {MAX_BATCH_CALLS} calls per batch, got {}",
                                calls.len()
                            ),
                        ),
                        Some(TOOL_EXECUTE_BATCH),
                        1,
                        0,
                    );
                }
                // Snapshot semantics (issues #9 & #26): hold the
                // registry READ lock across the entire batch so
                // concurrent register/unregister over HTTP
                // (--enable-register) cannot interleave mid-batch.
                let snapshot = self.host.batch_snapshot();
                let registry_version = snapshot.registry_version();
                // Stats semantics (issue #20): the batch is ONE
                // request (count += 1 in the wrapper), but its
                // error/trap counts are PER-ITEM sums — per-item
                // outcomes are the batch's real error surface.
                let mut error_count = 0u64;
                let mut trap_count = 0u64;
                let results: Vec<Value> = calls
                    .iter()
                    .map(|item| {
                        let (item_result, e, t) = Self::execute_batch_item(&snapshot, item);
                        error_count += e;
                        trap_count += t;
                        item_result
                    })
                    .collect();
                drop(snapshot);
                (
                    tool_result(
                        id,
                        &json!({
                            "results": results,
                            "registry_version": registry_version,
                        })
                        .to_string(),
                        false,
                        era,
                    ),
                    Some(TOOL_EXECUTE_BATCH),
                    error_count,
                    trap_count,
                )
            }
            TOOL_REGISTER if self.registration_enabled => {
                let Some(name) = args.get("name").and_then(Value::as_str) else {
                    return (
                        error_line(
                            id,
                            -32602,
                            "functions.register requires string argument `name`",
                        ),
                        Some(TOOL_REGISTER),
                        1,
                        0,
                    );
                };
                if name.is_empty() {
                    return (
                        error_line(
                            id,
                            -32602,
                            "functions.register argument `name` must not be empty",
                        ),
                        Some(TOOL_REGISTER),
                        1,
                        0,
                    );
                }
                let description = args
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let tags: Vec<String> = match args.get("tags") {
                    None => Vec::new(),
                    Some(Value::Array(items)) => {
                        let mut tags = Vec::with_capacity(items.len());
                        for item in items {
                            let Some(tag) = item.as_str() else {
                                return (
                                    error_line(
                                        id,
                                        -32602,
                                        "functions.register argument `tags` must contain only strings",
                                    ),
                                    Some(TOOL_REGISTER),
                                    1,
                                    0,
                                );
                            };
                            tags.push(tag.to_string());
                        }
                        tags
                    }
                    Some(_) => {
                        return (
                            error_line(
                                id,
                                -32602,
                                "functions.register requires array-of-strings argument `tags`",
                            ),
                            Some(TOOL_REGISTER),
                            1,
                            0,
                        );
                    }
                };
                let Some(source) = args.get("source").and_then(Value::as_str) else {
                    return (
                        error_line(
                            id,
                            -32602,
                            "functions.register requires string argument `source`",
                        ),
                        Some(TOOL_REGISTER),
                        1,
                        0,
                    );
                };
                let tag_refs: Vec<&str> = tags.iter().map(String::as_str).collect();
                match self
                    .host
                    .register_function(name, description, &tag_refs, source)
                {
                    Ok(fn_id) => (
                        tool_result(
                            id,
                            &json!({
                                "fn_id": fn_id,
                                "registry_version": self.host.registry_version(),
                            })
                            .to_string(),
                            false,
                            era,
                        ),
                        Some(TOOL_REGISTER),
                        0,
                        0,
                    ),
                    Err(e) => (
                        tool_result(id, &format!("register failed: {e}"), true, era),
                        Some(TOOL_REGISTER),
                        1,
                        0,
                    ),
                }
            }
            TOOL_UNREGISTER if self.registration_enabled => {
                let Some(fn_id_raw) = args.get("fn_id").and_then(Value::as_u64) else {
                    return (
                        error_line(
                            id,
                            -32602,
                            "functions.unregister requires integer argument `fn_id`",
                        ),
                        Some(TOOL_UNREGISTER),
                        1,
                        0,
                    );
                };
                // Same range check as EXECUTE (#2): never wrap a
                // wider integer into a live u32 handle.
                let Ok(fn_id) = u32::try_from(fn_id_raw) else {
                    return (
                        error_line(
                            id,
                            -32602,
                            "functions.unregister argument `fn_id` is out of range",
                        ),
                        Some(TOOL_UNREGISTER),
                        1,
                        0,
                    );
                };
                match self.host.unregister_function(fn_id) {
                    Ok(()) => (
                        tool_result(
                            id,
                            &json!({
                                "fn_id": fn_id,
                                "registry_version": self.host.registry_version(),
                            })
                            .to_string(),
                            false,
                            era,
                        ),
                        Some(TOOL_UNREGISTER),
                        0,
                        0,
                    ),
                    Err(e) => (
                        tool_result(id, &format!("unregister failed: {e}"), true, era),
                        Some(TOOL_UNREGISTER),
                        1,
                        0,
                    ),
                }
            }
            TOOL_STATS => {
                // The snapshot is taken here, during dispatch —
                // BEFORE `handle_tools_call` records this call — so
                // a stats response never counts the call that
                // produced it. Arguments are ignored: the snapshot
                // is the whole state, there is nothing to filter by.
                let snapshot = self.stats_snapshot();
                (
                    tool_result(id, &snapshot.to_string(), false, era),
                    Some(TOOL_STATS),
                    0,
                    0,
                )
            }
            other => (
                error_line(id, -32602, &format!("unknown tool: {other}")),
                None,
                0,
                0,
            ),
        }
    }

    /// Run one item of a `functions.execute_batch` call (issue #9).
    ///
    /// Mirrors the single-EXECUTE validation and error wording, but
    /// every failure is a per-item `{"fn_id", "error"}` entry — never
    /// a protocol error — so one bad item cannot fail the batch. The
    /// `fn_id` is echoed when the item carried one (even an invalid
    /// one, so the caller can correlate); it is `null` when the item
    /// had no usable `fn_id` field at all.
    /// Returns the per-item result value plus its stats outcome
    /// (issue #20): `(value, errors, traps)` with errors/traps 0/1 —
    /// the batch arm sums them into the batch's per-item counts.
    fn execute_batch_item(
        snapshot: &rul_mcp_host::RegistryBatchGuard<'_>,
        item: &Value,
    ) -> (Value, u64, u64) {
        let fail = |fn_id: Value, message: String| -> (Value, u64, u64) {
            (json!({"fn_id": fn_id, "error": message}), 1, 0)
        };
        let Some(obj) = item.as_object() else {
            return fail(
                Value::Null,
                "batch item must be an object {fn_id, inputs}".to_string(),
            );
        };
        let fn_id_echo = obj.get("fn_id").cloned().unwrap_or(Value::Null);
        let Some(fn_id_raw) = obj.get("fn_id").and_then(Value::as_u64) else {
            return fail(
                fn_id_echo,
                "batch item requires integer `fn_id`".to_string(),
            );
        };
        // Same range check as EXECUTE (#2): never wrap a wider
        // integer into a live u32 handle.
        let Ok(fn_id) = u32::try_from(fn_id_raw) else {
            return fail(fn_id_echo, "`fn_id` is out of range".to_string());
        };
        let Some(inputs) = obj.get("inputs").and_then(Value::as_array) else {
            return fail(
                json!(fn_id),
                "batch item requires array `inputs`".to_string(),
            );
        };
        let frame: Vec<f64> = inputs.iter().filter_map(Value::as_f64).collect();
        if frame.len() != inputs.len() {
            return fail(
                json!(fn_id),
                "`inputs` must contain only numbers".to_string(),
            );
        }
        match snapshot.execute(fn_id, &frame) {
            // Same rule as single EXECUTE (#2): a non-finite result
            // is an error, never a silent `"result": null`.
            Ok(outcome) if !outcome.result.is_finite() => fail(
                json!(fn_id),
                "execute failed: program produced a non-finite result (inf or NaN)".to_string(),
            ),
            Ok(outcome) => (
                json!({"fn_id": outcome.fn_id, "result": outcome.result}),
                0,
                0,
            ),
            Err(e) => {
                let traps = u64::from(is_trap(&e));
                (
                    json!({"fn_id": fn_id, "error": format!("execute failed: {e}")}),
                    1,
                    traps,
                )
            }
        }
    }
}

/// Validate the modern `_meta` on a request.
///
/// Returns `(is_modern, error_response)`:
/// - No `_meta`, or `_meta` without the modern keys: not modern, no
///   error (unversioned / legacy-era request).
/// - `_meta` carrying `protocolVersion` and/or `clientCapabilities`:
///   modern. Both keys are required by the spec; a missing/mistyped
///   `protocolVersion` is -32602, an unknown version is
///   `UnsupportedProtocolVersionError` (-32022) with the rejected and
///   supported versions named in the message and
///   `data: {supported, requested}`. `clientInfo` is optional
///   (SHOULD-send) and never validated.
fn check_request_meta(req: &Value, id: &Value) -> (bool, Option<String>) {
    let Some(meta) = req.get("params").and_then(|p| p.get("_meta")) else {
        return (false, None);
    };
    let pv = meta.get(META_PROTOCOL_VERSION);
    let cc = meta.get(META_CLIENT_CAPABILITIES);
    if pv.is_none() && cc.is_none() {
        return (false, None);
    }
    let Some(version) = pv.and_then(Value::as_str) else {
        return (
            true,
            Some(error_line(
                id,
                -32602,
                "missing required _meta field: io.modelcontextprotocol/protocolVersion",
            )),
        );
    };
    if !SUPPORTED_VERSIONS.contains(&version) {
        return (
            true,
            Some(error_line_data(
                id,
                ERR_UNSUPPORTED_PROTOCOL_VERSION,
                &format!(
                    "UnsupportedProtocolVersionError: protocol version {version} is not supported (supported: {})",
                    SUPPORTED_VERSIONS.join(", ")
                ),
                json!({"supported": SUPPORTED_VERSIONS, "requested": version}),
            )),
        );
    }
    match cc {
        None => (
            true,
            Some(error_line(
                id,
                -32602,
                "missing required _meta field: io.modelcontextprotocol/clientCapabilities",
            )),
        ),
        Some(v) if !v.is_object() => (
            true,
            Some(error_line(
                id,
                -32602,
                "invalid _meta field: io.modelcontextprotocol/clientCapabilities must be an object",
            )),
        ),
        _ => (true, None),
    }
}

fn server_info() -> Value {
    json!({"name": SERVER_NAME, "version": SERVER_VERSION})
}

/// Which protocol era shapes a response.
///
/// `Modern` is the 2026-07-28 stateless era (also the default for
/// requests that carry neither `_meta` nor a prior `initialize`);
/// `Legacy` is the 2025-06-18 era entered via `initialize`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Era {
    Modern,
    Legacy,
}

impl Era {
    /// The era label used as the stats key and in log lines.
    fn as_str(self) -> &'static str {
        match self {
            Era::Modern => "modern",
            Era::Legacy => "legacy",
        }
    }
}

/// Shape a result for its era. Results are built in the modern shape
/// (server identity in `_meta`, `resultType: "complete"`); legacy
/// results strip both, keeping the exact Slice-1 shape so old clients
/// see byte-equivalent responses. `ttlMs`/`cacheScope` survive in both
/// eras — the list is constant either way and legacy clients ignore
/// unknown fields.
fn shape_result(mut result: Value, era: Era) -> Value {
    if era == Era::Modern {
        if let Some(obj) = result.as_object_mut() {
            obj.insert(
                "_meta".to_string(),
                json!({META_SERVER_INFO: server_info()}),
            );
        }
        result
    } else {
        if let Some(obj) = result.as_object_mut() {
            obj.remove("_meta");
            obj.remove("resultType");
        }
        result
    }
}

fn tools_list(registration_enabled: bool) -> Value {
    let mut tools = vec![
        json!({
            "name": TOOL_SEARCH,
            "description": "Search the registered rul function registry by free text. Returns the nearest-k functions as {fn_id, name, description, score}. Use this instead of listing every function.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "Free-text search over function names, descriptions, tags and program source tokens."},
                    "k": {"type": "integer", "minimum": 1, "description": "Max results (default 5)."}
                },
                "required": ["query"]
            }
        }),
        json!({
            "name": TOOL_EXECUTE,
            "description": "Execute a registered rul function by numeric fn_id over a flat f64 frame (concatenated arena columns, arena lengths are fixed per function). Runs inside the WASM guest; returns the program's single scalar result.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "fn_id": {"type": "integer", "description": "Function id returned by functions.search."},
                    "inputs": {"type": "array", "items": {"type": "number"}, "description": "Flat f64 frame."}
                },
                "required": ["fn_id", "inputs"]
            }
        }),
        json!({
            "name": TOOL_EXECUTE_BATCH,
            "description": "Execute many registered rul functions in one round-trip. Takes {calls: [{fn_id, inputs}]} (at most 64 calls) and returns {results, registry_version}: one entry per call, in request order, each either {fn_id, result} or {fn_id, error} — one bad item never fails the whole batch. All items run against the registry snapshot at batch start; registry_version is that snapshot, reported once.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "calls": {
                        "type": "array",
                        "description": "The calls to execute, in order. At most 64 per batch.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "fn_id": {"type": "integer", "description": "Function id returned by functions.search."},
                                "inputs": {"type": "array", "items": {"type": "number"}, "description": "Flat f64 frame."}
                            },
                            "required": ["fn_id", "inputs"]
                        }
                    }
                },
                "required": ["calls"]
            }
        }),
        json!({
            "name": TOOL_STATS,
            "description": "Host-side observability for this server process (always on, not gated by --enable-register): per-tool, per-era call counts, error counts, guest-trap counts and latency histogram buckets since process start. The snapshot never includes this stats call itself. Takes no arguments.",
            "inputSchema": {
                "type": "object",
                "properties": {}
            }
        }),
    ];
    // Issue #5 / ADR-004: the registration pair is listed only when
    // the operator enabled it — an unlisted tool is not callable
    // (handle_tools_call answers it with -32602 like any unknown
    // tool), so the advertised surface and the real surface agree.
    if registration_enabled {
        tools.push(json!({
            "name": TOOL_REGISTER,
            "description": "Register a new rul program at runtime (only present when the operator started the server with --enable-register). The program goes through the same guest verify-once + CAP_NONE admission gate as startup functions. Returns {fn_id, registry_version}; fn_ids are monotonic and never reused.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": {"type": "string", "description": "Function name (searchable)."},
                    "description": {"type": "string", "description": "What the program computes (searchable)."},
                    "tags": {"type": "array", "items": {"type": "string"}, "description": "Search tags."},
                    "source": {"type": "string", "description": "The .rul program source text."}
                },
                "required": ["name", "source"]
            }
        }));
        tools.push(json!({
            "name": TOOL_UNREGISTER,
            "description": "Remove a registered function by fn_id (only present when the operator started the server with --enable-register). Returns {fn_id, registry_version}. The fn_id is retired and never reused; later executes on it fail with 'unknown fn_id'.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "fn_id": {"type": "integer", "description": "Function id returned by functions.search or functions.register."}
                },
                "required": ["fn_id"]
            }
        }));
    }
    Value::Array(tools)
}

fn result_line(id: &Value, result: Value) -> String {
    json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string()
}

fn error_line(id: &Value, code: i64, message: &str) -> String {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}).to_string()
}

fn error_line_data(id: &Value, code: i64, message: &str, data: Value) -> String {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message, "data": data}})
        .to_string()
}

fn tool_result(id: &Value, text: &str, is_error: bool, era: Era) -> String {
    result_line(
        id,
        shape_result(
            json!({
                "resultType": "complete",
                "content": [{"type": "text", "text": text}],
                "isError": is_error
            }),
            era,
        ),
    )
}

/// Built-in sample functions registered by the server binary at
/// startup. Runtime registration over MCP (issue #5) is a separate,
/// opt-in surface — see `Server::set_registration_enabled` / ADR-004.
/// Returns their fn_ids in registration order.
pub fn register_samples(host: &mut Host) -> Vec<u32> {
    vec![
        host.register_function(
            "sum_values",
            "Sum all values in a single column of eight numbers; total aggregate over one arena",
            &["sum", "aggregate", "total"],
            SUM_SRC,
        )
        .expect("register sum_values"),
        host.register_function(
            "weighted_sum",
            "Weighted sum: dot product of a values column with a weights column, eight rows each",
            &["weighted", "dot", "product", "sum"],
            WEIGHTED_SRC,
        )
        .expect("register weighted_sum"),
        host.register_function(
            "clamp_sum",
            "Clamp each value into the range zero to ten, then sum the clamped values",
            &["clamp", "bound", "range", "sum"],
            CLAMP_SRC,
        )
        .expect("register clamp_sum"),
    ]
}

pub const SUM_SRC: &str = "\
cap 0x0
arena 0 len=8 lane=f64x8
node $v = ArenaInput f64x8 a=0
node $s = ReduceSum f64x1 a=$v
output $s
";

pub const WEIGHTED_SRC: &str = "\
cap 0x0
arena 0 len=8 lane=f64x8
arena 1 len=8 lane=f64x8
node $a = ArenaInput f64x8 a=0
node $b = ArenaInput f64x8 a=1
node $p = Mul f64x8 a=$a b=$b
node $s = ReduceSum f64x1 a=$p
output $s
";

pub const CLAMP_SRC: &str = "\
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

/// One function entry of a function pack (issue #19): exactly the
/// fields runtime registration takes — name, description, tags and
/// the `.rul` source — so a pack function goes through the guest's
/// same verify-once + CAP_NONE admission path as every other
/// registration. Nothing in a pack is trusted: admission is the gate.
#[derive(Clone, Debug, PartialEq)]
pub struct PackFunction {
    pub name: String,
    pub description: String,
    pub tags: Vec<String>,
    pub source: String,
}

/// A function pack (issue #19): a named JSON file of
/// [`PackFunction`]s an operator loads at startup with `--pack
/// <path>` (see `examples/README.md` for the format). Packs are the
/// file-based sibling of runtime registration (issue #5) and of the
/// registry snapshot (issue #6): same admission path, no new trust.
#[derive(Clone, Debug, PartialEq)]
pub struct FunctionPack {
    pub name: String,
    pub description: String,
    pub functions: Vec<PackFunction>,
}

/// Pack file format version written by this repo's examples. A file
/// carrying any other version is rejected at load.
pub const PACK_FORMAT: u64 = 1;

/// Parse + structurally validate pack text (the file form of a
/// [`FunctionPack`]). Every check names what is wrong: a malformed
/// pack is an operator-visible startup error, never a silently
/// partial load. Checks: integer `format` == [`PACK_FORMAT`],
/// non-empty `name`, a non-empty `functions` array whose entries
/// each carry string `name` / `description` / `source` (optional
/// string-array `tags`), and no duplicate function names inside
/// one pack. Program validity is NOT checked here — the guest's
/// admission path is the only program gate, same as snapshots.
pub fn parse_pack(text: &str) -> Result<FunctionPack, String> {
    let value: Value =
        serde_json::from_str(text).map_err(|e| format!("pack is not valid JSON: {e}"))?;
    let format = value
        .get("format")
        .and_then(Value::as_u64)
        .ok_or("pack: missing or non-integer `format`")?;
    if format != PACK_FORMAT {
        return Err(format!(
            "pack: unsupported format {format} (this build reads format {PACK_FORMAT})"
        ));
    }
    let name = value
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or("pack: missing or empty `name`")?
        .to_string();
    let description = value
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let items = value
        .get("functions")
        .and_then(Value::as_array)
        .ok_or("pack: missing or non-array `functions`")?;
    if items.is_empty() {
        return Err(
            "pack: `functions` is empty — a pack with no functions is a typo, not a pack"
                .to_string(),
        );
    }
    let mut functions = Vec::with_capacity(items.len());
    let mut seen = std::collections::HashSet::new();
    for (i, item) in items.iter().enumerate() {
        let at = |field: &str| format!("pack functions[{i}]: missing or mistyped `{field}`");
        let fname = item
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| at("name"))?
            .to_string();
        if !seen.insert(fname.clone()) {
            return Err(format!(
                "pack functions[{i}]: duplicate function name `{fname}` in one pack"
            ));
        }
        let fdesc = item
            .get("description")
            .and_then(Value::as_str)
            .ok_or_else(|| at("description"))?
            .to_string();
        let tags: Vec<String> = match item.get("tags") {
            None => Vec::new(),
            Some(Value::Array(items)) => {
                let mut tags = Vec::with_capacity(items.len());
                for t in items {
                    tags.push(t.as_str().ok_or_else(|| at("tags"))?.to_string());
                }
                tags
            }
            Some(_) => return Err(at("tags")),
        };
        let source = item
            .get("source")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| at("source"))?
            .to_string();
        functions.push(PackFunction {
            name: fname,
            description: fdesc,
            tags,
            source,
        });
    }
    Ok(FunctionPack {
        name,
        description,
        functions,
    })
}

/// Load a pack file from disk and parse it (see [`parse_pack`]).
pub fn load_pack_file(path: &std::path::Path) -> Result<FunctionPack, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("pack {}: cannot read file: {e}", path.display()))?;
    parse_pack(&text).map_err(|e| format!("pack {}: {e}", path.display()))
}

/// Register every function of a pack through the host's one
/// admission path, in file order. Returns the assigned fn_ids in
/// the same order. On an admission failure the error names the
/// function; functions already registered from this pack stay
/// registered (registration is monotonic — there is no rollback
/// across the registry, same as sequential `functions.register`
/// calls). Cost: O(pack functions x admission cost).
pub fn register_pack(host: &mut Host, pack: &FunctionPack) -> Result<Vec<u32>, String> {
    let mut ids = Vec::with_capacity(pack.functions.len());
    for f in &pack.functions {
        let tags: Vec<&str> = f.tags.iter().map(String::as_str).collect();
        let id = host
            .register_function(&f.name, &f.description, &tags, &f.source)
            .map_err(|e| format!("pack `{}`: function `{}` rejected: {e}", pack.name, f.name))?;
        ids.push(id);
    }
    Ok(ids)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// A live server: real guest + the three sample functions, driven
    /// in-process through `handle_line`. Requires the guest module
    /// (scripts/build-guest.sh), same as the e2e test.
    fn live_server() -> Server {
        let guest = if let Ok(p) = std::env::var("RUL_MCP_GUEST_WASM") {
            PathBuf::from(p)
        } else {
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../target/wasm32-unknown-unknown/release/rul_mcp_guest.wasm")
        };
        let mut host = Host::load_guest_file(&guest).expect("guest module loads");
        register_samples(&mut host);
        Server::new(host)
    }

    fn call(server: &mut Server, req: Value) -> Value {
        let line = server
            .handle_line(&req.to_string())
            .expect("a request gets a response");
        serde_json::from_str(&line).expect("response is JSON")
    }

    fn modern_meta(version: &str) -> Value {
        json!({
            "io.modelcontextprotocol/protocolVersion": version,
            "io.modelcontextprotocol/clientCapabilities": {},
            "io.modelcontextprotocol/clientInfo": {"name": "test-client", "version": "0"},
        })
    }

    fn server_info_in(resp: &Value) -> &Value {
        &resp["result"]["_meta"]["io.modelcontextprotocol/serverInfo"]
    }

    #[test]
    fn log_level_threshold_defaults_to_error_and_honours_the_request() {
        // Absent or invalid _meta.logLevel: the threshold is `error`
        // — failure events surface, anything chattier stays silent.
        assert!(should_log("error", None));
        assert!(should_log("error", Some("bogus")));
        assert!(!should_log("info", None));
        assert!(!should_log("debug", Some("bogus")));
        // An explicit level admits events at or above it only.
        assert!(should_log("error", Some("debug")));
        assert!(should_log("error", Some("error")));
        assert!(!should_log("error", Some("emergency")));
        assert!(should_log("emergency", Some("emergency")));
        assert!(!should_log("warning", Some("error")));
        // Unknown event levels never log.
        assert!(!should_log("bogus", Some("debug")));
    }

    #[test]
    fn discover_returns_both_versions_capabilities_and_identity() {
        let mut server = live_server();
        // Bare discover (no _meta): a client probing for modern support.
        let resp = call(
            &mut server,
            json!({"jsonrpc": "2.0", "id": 1, "method": "server/discover"}),
        );
        assert_eq!(resp["error"], Value::Null);
        let result = &resp["result"];
        assert_eq!(result["resultType"], "complete");
        assert_eq!(
            result["supportedVersions"],
            json!(["2026-07-28", "2025-06-18"])
        );
        assert_eq!(result["capabilities"], json!({"tools": {}}));
        // Identity is advertised top-level AND in _meta (the discover
        // shape pinned by the e2e test).
        assert_eq!(result["serverInfo"]["name"], "rul-mcp-wasm");
        assert_eq!(server_info_in(&resp)["name"], "rul-mcp-wasm");
        assert_eq!(server_info_in(&resp)["version"], "0.1.0");
        assert_eq!(result["ttlMs"], 3_600_000);
        assert_eq!(result["cacheScope"], "public");
    }

    #[test]
    fn discover_with_modern_meta_also_works() {
        let mut server = live_server();
        let resp = call(
            &mut server,
            json!({"jsonrpc": "2.0", "id": 1, "method": "server/discover",
                   "params": {"_meta": modern_meta("2026-07-28")}}),
        );
        assert_eq!(resp["error"], Value::Null);
        assert_eq!(
            resp["result"]["supportedVersions"],
            json!(["2026-07-28", "2025-06-18"])
        );
    }

    #[test]
    fn modern_tools_call_without_initialize_succeeds() {
        let mut server = live_server();
        // No initialize first: stateless — the request stands alone.
        let resp = call(
            &mut server,
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                   "params": {
                       "_meta": modern_meta("2026-07-28"),
                       "name": "functions.search",
                       "arguments": {"query": "weighted dot product", "k": 3}}}),
        );
        assert_eq!(resp["result"]["isError"], false);
        assert_eq!(resp["result"]["resultType"], "complete");
        assert_eq!(server_info_in(&resp)["name"], "rul-mcp-wasm");
        let text = resp["result"]["content"][0]["text"].as_str().unwrap();
        let payload: Value = serde_json::from_str(text).unwrap();
        assert_eq!(payload["results"][0]["name"], "weighted_sum");
    }

    #[test]
    fn modern_tools_call_with_legacy_version_in_meta_succeeds() {
        // Dual-era: a 2025-06-18 version declared per-request in _meta
        // is a version we speak, so it is served statelessly too.
        let mut server = live_server();
        let resp = call(
            &mut server,
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list",
                   "params": {"_meta": modern_meta("2025-06-18")}}),
        );
        assert_eq!(resp["error"], Value::Null);
        assert_eq!(resp["result"]["tools"].as_array().unwrap().len(), 4);
    }

    #[test]
    fn unsupported_protocol_version_returns_32022() {
        let mut server = live_server();
        let resp = call(
            &mut server,
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                   "params": {
                       "_meta": modern_meta("1999-01-01"),
                       "name": "functions.search",
                       "arguments": {"query": "sum"}}}),
        );
        // -32022 UnsupportedProtocolVersionError (2026-07-28), message
        // names the rejected version and the supported ones.
        assert_eq!(resp["error"]["code"], -32022);
        let message = resp["error"]["message"].as_str().unwrap();
        assert!(message.contains("UnsupportedProtocolVersionError"));
        assert!(message.contains("1999-01-01"));
        assert!(message.contains("2026-07-28"));
        assert_eq!(
            resp["error"]["data"]["supported"],
            json!(["2026-07-28", "2025-06-18"])
        );
        assert_eq!(resp["error"]["data"]["requested"], "1999-01-01");
    }

    #[test]
    fn discover_with_unsupported_version_returns_32022() {
        let mut server = live_server();
        let resp = call(
            &mut server,
            json!({"jsonrpc": "2.0", "id": 1, "method": "server/discover",
                   "params": {"_meta": modern_meta("2030-01-01")}}),
        );
        assert_eq!(resp["error"]["code"], -32022);
    }

    #[test]
    fn modern_meta_missing_protocol_version_is_invalid_params() {
        let mut server = live_server();
        let resp = call(
            &mut server,
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list",
                   "params": {"_meta": {"io.modelcontextprotocol/clientCapabilities": {}}}}),
        );
        assert_eq!(resp["error"]["code"], -32602);
    }

    #[test]
    fn modern_meta_missing_client_capabilities_is_invalid_params() {
        let mut server = live_server();
        let resp = call(
            &mut server,
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list",
                   "params": {"_meta": {"io.modelcontextprotocol/protocolVersion": "2026-07-28"}}}),
        );
        assert_eq!(resp["error"]["code"], -32602);
    }

    #[test]
    fn legacy_initialize_flow_still_works_end_to_end() {
        let mut server = live_server();
        let resp = call(
            &mut server,
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
                   "params": {"protocolVersion": "2025-06-18", "capabilities": {},
                              "clientInfo": {"name": "legacy", "version": "0"}}}),
        );
        assert_eq!(resp["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(resp["result"]["serverInfo"]["name"], "rul-mcp-wasm");

        // notifications/initialized is a no-op (no response line).
        assert!(server
            .handle_line(r#"{"jsonrpc": "2.0", "method": "notifications/initialized"}"#)
            .is_none());

        // Legacy ping works after initialize.
        let resp = call(
            &mut server,
            json!({"jsonrpc": "2.0", "id": 2, "method": "ping"}),
        );
        assert_eq!(resp["error"], Value::Null);
        assert!(resp.get("result").is_some());

        // tools/list, then search, then execute — all legacy, no _meta.
        let resp = call(
            &mut server,
            json!({"jsonrpc": "2.0", "id": 3, "method": "tools/list"}),
        );
        let tools = resp["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 4);
        assert_eq!(resp["result"]["ttlMs"], 3_600_000);
        assert_eq!(resp["result"]["cacheScope"], "public");

        let resp = call(
            &mut server,
            json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call",
                   "params": {"name": "functions.search",
                              "arguments": {"query": "weighted dot product", "k": 3}}}),
        );
        let text = resp["result"]["content"][0]["text"].as_str().unwrap();
        let payload: Value = serde_json::from_str(text).unwrap();
        let fn_id = payload["results"][0]["fn_id"].as_u64().unwrap();

        let resp = call(
            &mut server,
            json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call",
                   "params": {"name": "functions.execute",
                              "arguments": {"fn_id": fn_id,
                                            "inputs": [1,2,3,4,5,6,7,8, 0.5,1.0,1.5,2.0,0.5,1.0,1.5,2.0]}}}),
        );
        assert_eq!(resp["result"]["isError"], false);
        let text = resp["result"]["content"][0]["text"].as_str().unwrap();
        let payload: Value = serde_json::from_str(text).unwrap();
        assert_eq!(payload["result"].as_f64(), Some(50.0));
        assert_eq!(payload["registry_version"].as_u64(), Some(3));
    }

    #[test]
    fn legacy_results_keep_slice1_shape_no_meta_no_result_type() {
        // The bench's era shape probe relies on this: after
        // initialize, results carry neither _meta nor resultType.
        let mut server = live_server();
        let _ = call(
            &mut server,
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
                   "params": {"protocolVersion": "2025-06-18", "capabilities": {},
                              "clientInfo": {"name": "legacy", "version": "0"}}}),
        );
        let resp = call(
            &mut server,
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
        );
        assert!(resp["result"].get("_meta").is_none());
        assert!(resp["result"].get("resultType").is_none());
        // Cache hints still travel: the list is constant in both eras.
        assert_eq!(resp["result"]["ttlMs"], 3_600_000);
        assert_eq!(resp["result"]["cacheScope"], "public");
        // ...but a modern _meta on the same connection flips that one
        // response back to the modern shape.
        let resp = call(
            &mut server,
            json!({"jsonrpc": "2.0", "id": 3, "method": "tools/list",
                   "params": {"_meta": modern_meta("2026-07-28")}}),
        );
        assert_eq!(server_info_in(&resp)["name"], "rul-mcp-wasm");
        assert_eq!(resp["result"]["resultType"], "complete");
    }

    #[test]
    fn legacy_initialize_with_unsupported_version_is_rejected() {
        let mut server = live_server();
        let resp = call(
            &mut server,
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
                   "params": {"protocolVersion": "1999-01-01", "capabilities": {},
                              "clientInfo": {"name": "legacy", "version": "0"}}}),
        );
        assert_eq!(resp["error"]["code"], -32602);
        assert_eq!(
            resp["error"]["data"]["supported"],
            json!(["2026-07-28", "2025-06-18"])
        );
    }

    #[test]
    fn modern_ping_is_rejected() {
        let mut server = live_server();
        let resp = call(
            &mut server,
            json!({"jsonrpc": "2.0", "id": 1, "method": "ping",
                   "params": {"_meta": modern_meta("2026-07-28")}}),
        );
        assert_eq!(resp["error"]["code"], -32601);
        assert!(resp["error"]["message"].as_str().unwrap().contains("ping"));
    }

    #[test]
    fn ping_before_initialize_is_rejected() {
        let mut server = live_server();
        let resp = call(
            &mut server,
            json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}),
        );
        assert_eq!(resp["error"]["code"], -32601);
    }

    #[test]
    fn tools_list_carries_cache_hints_and_server_info() {
        let mut server = live_server();
        let resp = call(
            &mut server,
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list",
                   "params": {"_meta": modern_meta("2026-07-28")}}),
        );
        assert_eq!(resp["result"]["ttlMs"], 3_600_000);
        assert_eq!(resp["result"]["cacheScope"], "public");
        assert_eq!(resp["result"]["resultType"], "complete");
        assert_eq!(server_info_in(&resp)["name"], "rul-mcp-wasm");
        let names: Vec<&str> = resp["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            [
                "functions.search",
                "functions.execute",
                "functions.execute_batch",
                "functions.stats"
            ]
        );
    }

    #[test]
    fn removed_methods_return_method_not_found() {
        let mut server = live_server();
        for method in ["logging/setLevel", "roots/list"] {
            let resp = call(
                &mut server,
                json!({"jsonrpc": "2.0", "id": 1, "method": method,
                       "params": {"_meta": modern_meta("2026-07-28")}}),
            );
            assert_eq!(resp["error"]["code"], -32601, "method {method}");
        }
    }
}
