//! MCP server logic (stdio JSON-RPC) for rul-mcp-wasm.
//!
//! The server exposes exactly TWO meta-tools, never one tool per
//! registered function:
//!
//! - `functions.search`  — `{query, k?}` -> `[{fn_id, name, description, score}]`
//! - `functions.execute` — `{fn_id, inputs: [f64]}` -> `{fn_id, result, registry_version}`
//!
//! Agents discover functions through SEARCH and invoke them by numeric
//! `fn_id` with a flat f64 frame, instead of swallowing a `tools/list`
//! of every function and calling by name with JSON payloads per call.
//!
//! `handle_line` is transport-free so tests and the bench can drive the
//! exact JSON-RPC path in-process; `main.rs` is a thin stdio shell.

use rul_mcp_host::Host;
use serde_json::{json, Value};

pub const TOOL_SEARCH: &str = "functions.search";
pub const TOOL_EXECUTE: &str = "functions.execute";

pub struct Server {
    host: Host,
}

impl Server {
    pub fn new(host: Host) -> Server {
        Server { host }
    }

    pub fn host(&mut self) -> &mut Host {
        &mut self.host
    }

    /// Handle one JSON-RPC line. Returns the response line, or None for
    /// notifications (which must not be answered).
    pub fn handle_line(&mut self, line: &str) -> Option<String> {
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
        let id = req.get("id").cloned().unwrap_or(Value::Null);
        let method = req.get("method").and_then(Value::as_str).unwrap_or("");
        if method.starts_with("notifications/") || method == "initialized" {
            return None;
        }
        let response = match method {
            "initialize" => result_line(
                &id,
                json!({
                    "protocolVersion": "2025-06-18",
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "rul-mcp-wasm", "version": "0.1.0"}
                }),
            ),
            "ping" => result_line(&id, json!({})),
            "tools/list" => result_line(&id, json!({"tools": tools_list()})),
            "tools/call" => self.handle_tools_call(&id, req.get("params")),
            _ => error_line(&id, -32601, &format!("method not found: {method}")),
        };
        Some(response)
    }

    fn handle_tools_call(&mut self, id: &Value, params: Option<&Value>) -> String {
        let Some(params) = params else {
            return error_line(id, -32602, "missing params");
        };
        let name = params.get("name").and_then(Value::as_str).unwrap_or("");
        let args = params
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));
        match name {
            TOOL_SEARCH => {
                let Some(query) = args.get("query").and_then(Value::as_str) else {
                    return error_line(
                        id,
                        -32602,
                        "functions.search requires string argument `query`",
                    );
                };
                let k = args.get("k").and_then(Value::as_u64).unwrap_or(5) as usize;
                let hits = self.host.search(query, k.max(1));
                let results: Vec<Value> = hits
                    .iter()
                    .map(|h| {
                        json!({
                            "fn_id": h.fn_id,
                            "name": h.name,
                            "description": h.description,
                            "score": h.score,
                        })
                    })
                    .collect();
                tool_result(id, &json!({"results": results}).to_string(), false)
            }
            TOOL_EXECUTE => {
                let Some(fn_id) = args.get("fn_id").and_then(Value::as_u64) else {
                    return error_line(
                        id,
                        -32602,
                        "functions.execute requires integer argument `fn_id`",
                    );
                };
                let Some(inputs) = args.get("inputs").and_then(Value::as_array) else {
                    return error_line(
                        id,
                        -32602,
                        "functions.execute requires array argument `inputs`",
                    );
                };
                let frame: Vec<f64> = inputs.iter().filter_map(Value::as_f64).collect();
                if frame.len() != inputs.len() {
                    return error_line(id, -32602, "`inputs` must contain only numbers");
                }
                match self.host.execute(fn_id as u32, &frame) {
                    Ok(outcome) => tool_result(
                        id,
                        &json!({
                            "fn_id": outcome.fn_id,
                            "result": outcome.result,
                            "registry_version": outcome.registry_version,
                        })
                        .to_string(),
                        false,
                    ),
                    Err(e) => tool_result(id, &format!("execute failed: {e}"), true),
                }
            }
            other => error_line(id, -32602, &format!("unknown tool: {other}")),
        }
    }
}

fn tools_list() -> Value {
    json!([
        {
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
        },
        {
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
        }
    ])
}

fn result_line(id: &Value, result: Value) -> String {
    json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string()
}

fn error_line(id: &Value, code: i64, message: &str) -> String {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}).to_string()
}

fn tool_result(id: &Value, text: &str, is_error: bool) -> String {
    result_line(
        id,
        json!({
            "content": [{"type": "text", "text": text}],
            "isError": is_error
        }),
    )
}

/// Built-in sample functions registered by the server binary at
/// startup (Slice 1 bootstrap; a registration surface is Slice 2).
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
