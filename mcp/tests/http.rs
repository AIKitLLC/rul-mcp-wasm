//! Issue #10: Streamable HTTP transport for the 2026-07-28 era
//! (ADR-008) — POST-only, stateless, no `Mcp-Session-Id`.
//!
//! Gate (from the issue): the same e2e scenarios that run over stdio
//! run over HTTP (discover -> search -> execute, unsupported version
//! -> -32022); the stdio suite is untouched and green (its own
//! suites pin that).
//!
//! These tests drive the REAL HTTP channel: a server thread serving
//! a real `Server` on a loopback listener with an ephemeral port,
//! spoken to with raw HTTP over a TCP stream (no mock, no in-process
//! shortcut for the wire assertions).

use std::io::{Read, Write};
use std::path::PathBuf;
use std::thread::JoinHandle;

use rul_mcp_host::Host;
use rul_mcp_wasm::http::serve;
use rul_mcp_wasm::{register_samples, Server, PROTOCOL_VERSION_MODERN};
use serde_json::{json, Value};

fn guest_wasm_path() -> PathBuf {
    if let Ok(p) = std::env::var("RUL_MCP_GUEST_WASM") {
        return PathBuf::from(p);
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../target/wasm32-unknown-unknown/release/rul_mcp_guest.wasm")
}

fn live_server() -> Server {
    let guest = guest_wasm_path();
    assert!(
        guest.exists(),
        "guest module missing at {} — run scripts/build-guest.sh",
        guest.display()
    );
    let mut host = Host::load_guest_file(&guest).expect("guest module loads");
    register_samples(&mut host);
    Server::new(host)
}

fn spawn_http() -> (std::net::SocketAddr, JoinHandle<()>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().unwrap();
    let server = live_server();
    let handle = std::thread::spawn(move || {
        let _ = serve(server, listener);
    });
    (addr, handle)
}

/// One raw HTTP exchange. `headers` are extra header lines beyond
/// the defaults (Host, Content-Length, Connection: close).
struct RawResponse {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl RawResponse {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).expect("response body is JSON")
    }
}

fn raw_request(
    addr: std::net::SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> RawResponse {
    let mut stream = std::net::TcpStream::connect(addr).expect("connect http");
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\n");
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    ));
    stream.write_all(req.as_bytes()).expect("write request");
    let mut raw = String::new();
    stream.read_to_string(&mut raw).expect("read response");
    let (head, resp_body) = raw.split_once("\r\n\r\n").expect("header/body split");
    let mut lines = head.lines();
    let status: u16 = lines
        .next()
        .expect("status line")
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse()
        .expect("numeric status");
    let resp_headers = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect();
    RawResponse {
        status,
        headers: resp_headers,
        body: resp_body.to_string(),
    }
}

fn modern_meta() -> Value {
    json!({
        "io.modelcontextprotocol/protocolVersion": PROTOCOL_VERSION_MODERN,
        "io.modelcontextprotocol/clientCapabilities": {},
        "io.modelcontextprotocol/clientInfo": {"name": "http-test", "version": "0"},
    })
}

/// POST a JSON-RPC request with the required transport headers for
/// the modern era (protocol version header + matching `_meta`).
fn post_modern(addr: std::net::SocketAddr, req: &Value) -> RawResponse {
    raw_request(
        addr,
        "POST",
        "/mcp",
        &[
            ("Content-Type", "application/json"),
            ("MCP-Protocol-Version", PROTOCOL_VERSION_MODERN),
        ],
        &req.to_string(),
    )
}

fn tool_payload(resp: &RawResponse) -> Value {
    let body = resp.json();
    let text = body["result"]["content"][0]["text"]
        .as_str()
        .expect("tool result text");
    serde_json::from_str(text).expect("tool payload is JSON")
}

#[test]
fn http_discover_search_execute_exact_equality() {
    let (addr, _t) = spawn_http();

    // server/discover over HTTP.
    let resp = post_modern(
        addr,
        &json!({"jsonrpc": "2.0", "id": 1, "method": "server/discover",
                "params": {"_meta": modern_meta()}}),
    );
    assert_eq!(resp.status, 200, "discover: {}", resp.body);
    let body = resp.json();
    assert_eq!(
        body["result"]["supportedVersions"],
        json!(["2026-07-28", "2025-06-18"])
    );
    assert_eq!(body["result"]["serverInfo"]["name"], "rul-mcp-wasm");
    // Stateless: the server must never mint a session id.
    assert!(resp.header("Mcp-Session-Id").is_none());

    // functions.search over HTTP.
    let resp = post_modern(
        addr,
        &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
                "params": {"_meta": modern_meta(), "name": "functions.search",
                           "arguments": {"query": "weighted dot product", "k": 3}}}),
    );
    assert_eq!(resp.status, 200, "search: {}", resp.body);
    let payload = tool_payload(&resp);
    assert_eq!(payload["results"][0]["name"], "weighted_sum");
    let fn_id = payload["results"][0]["fn_id"].as_u64().unwrap();

    // functions.execute over HTTP: exact result (50.0), same as stdio.
    let resp = post_modern(
        addr,
        &json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call",
                "params": {"_meta": modern_meta(), "name": "functions.execute",
                           "arguments": {"fn_id": fn_id,
                                         "inputs": [1,2,3,4,5,6,7,8, 0.5,1.0,1.5,2.0,0.5,1.0,1.5,2.0]}}}),
    );
    assert_eq!(resp.status, 200, "execute: {}", resp.body);
    let payload = tool_payload(&resp);
    assert_eq!(payload["result"].as_f64(), Some(50.0));
    assert_eq!(payload["registry_version"].as_u64(), Some(3));
}

#[test]
fn http_unsupported_version_is_32022() {
    let (addr, _t) = spawn_http();
    let mut meta = modern_meta();
    meta["io.modelcontextprotocol/protocolVersion"] = json!("1999-01-01");
    let resp = raw_request(
        addr,
        "POST",
        "/mcp",
        &[
            ("Content-Type", "application/json"),
            ("MCP-Protocol-Version", "1999-01-01"),
        ],
        &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list",
                "params": {"_meta": meta}})
        .to_string(),
    );
    assert_eq!(resp.status, 400, "status: {}", resp.body);
    let body = resp.json();
    assert_eq!(body["error"]["code"], -32022);
    assert_eq!(body["error"]["data"]["requested"], "1999-01-01");
}

#[test]
fn http_missing_protocol_version_header_is_rejected() {
    let (addr, _t) = spawn_http();
    let resp = raw_request(
        addr,
        "POST",
        "/mcp",
        &[("Content-Type", "application/json")],
        &json!({"jsonrpc": "2.0", "id": 1, "method": "server/discover",
                "params": {"_meta": modern_meta()}})
        .to_string(),
    );
    assert_eq!(resp.status, 400, "status: {}", resp.body);
    // And the server survives: a well-formed request still works.
    let resp = post_modern(
        addr,
        &json!({"jsonrpc": "2.0", "id": 2, "method": "server/discover",
                "params": {"_meta": modern_meta()}}),
    );
    assert_eq!(resp.status, 200);
}

#[test]
fn http_header_meta_version_mismatch_is_rejected() {
    let (addr, _t) = spawn_http();
    let resp = raw_request(
        addr,
        "POST",
        "/mcp",
        &[
            ("Content-Type", "application/json"),
            ("MCP-Protocol-Version", "2025-06-18"),
        ],
        &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list",
                "params": {"_meta": modern_meta()}})
        .to_string(),
    );
    assert_eq!(resp.status, 400, "status: {}", resp.body);
}

#[test]
fn http_mcp_method_and_name_headers_are_honoured() {
    let (addr, _t) = spawn_http();
    let req = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                     "params": {"_meta": modern_meta(), "name": "functions.search",
                                "arguments": {"query": "sum", "k": 1}}});
    // Correct headers: passes.
    let resp = raw_request(
        addr,
        "POST",
        "/mcp",
        &[
            ("Content-Type", "application/json"),
            ("MCP-Protocol-Version", PROTOCOL_VERSION_MODERN),
            ("Mcp-Method", "tools/call"),
            ("Mcp-Name", "functions.search"),
        ],
        &req.to_string(),
    );
    assert_eq!(resp.status, 200, "matching headers: {}", resp.body);
    // Mcp-Method that disagrees with the body: rejected.
    let resp = raw_request(
        addr,
        "POST",
        "/mcp",
        &[
            ("Content-Type", "application/json"),
            ("MCP-Protocol-Version", PROTOCOL_VERSION_MODERN),
            ("Mcp-Method", "tools/list"),
        ],
        &req.to_string(),
    );
    assert_eq!(resp.status, 400, "method mismatch: {}", resp.body);
    // Mcp-Name that disagrees with params.name: rejected.
    let resp = raw_request(
        addr,
        "POST",
        "/mcp",
        &[
            ("Content-Type", "application/json"),
            ("MCP-Protocol-Version", PROTOCOL_VERSION_MODERN),
            ("Mcp-Name", "functions.execute"),
        ],
        &req.to_string(),
    );
    assert_eq!(resp.status, 400, "name mismatch: {}", resp.body);
}

#[test]
fn http_invalid_origin_is_403_valid_local_origin_passes() {
    let (addr, _t) = spawn_http();
    let req = json!({"jsonrpc": "2.0", "id": 1, "method": "server/discover",
                     "params": {"_meta": modern_meta()}});
    let resp = raw_request(
        addr,
        "POST",
        "/mcp",
        &[
            ("Content-Type", "application/json"),
            ("MCP-Protocol-Version", PROTOCOL_VERSION_MODERN),
            ("Origin", "https://evil.example.com"),
        ],
        &req.to_string(),
    );
    assert_eq!(resp.status, 403, "evil origin: {}", resp.body);
    let resp = raw_request(
        addr,
        "POST",
        "/mcp",
        &[
            ("Content-Type", "application/json"),
            ("MCP-Protocol-Version", PROTOCOL_VERSION_MODERN),
            ("Origin", "http://localhost:3000"),
        ],
        &req.to_string(),
    );
    assert_eq!(resp.status, 200, "local origin: {}", resp.body);
}

#[test]
fn http_is_post_only_and_path_and_content_type_are_checked() {
    let (addr, _t) = spawn_http();
    let resp = raw_request(addr, "GET", "/mcp", &[], "");
    assert_eq!(resp.status, 405, "GET: {}", resp.body);
    let resp = raw_request(addr, "DELETE", "/mcp", &[], "");
    assert_eq!(resp.status, 405, "DELETE: {}", resp.body);

    let req = json!({"jsonrpc": "2.0", "id": 1, "method": "server/discover",
                     "params": {"_meta": modern_meta()}});
    let resp = raw_request(
        addr,
        "POST",
        "/elsewhere",
        &[
            ("Content-Type", "application/json"),
            ("MCP-Protocol-Version", PROTOCOL_VERSION_MODERN),
        ],
        &req.to_string(),
    );
    assert_eq!(resp.status, 404, "wrong path: {}", resp.body);
    let resp = raw_request(
        addr,
        "POST",
        "/mcp",
        &[
            ("Content-Type", "text/plain"),
            ("MCP-Protocol-Version", PROTOCOL_VERSION_MODERN),
        ],
        &req.to_string(),
    );
    assert_eq!(resp.status, 415, "wrong content type: {}", resp.body);
}

#[test]
fn http_legacy_initialize_is_out_of_scope() {
    // ADR-008 decision: legacy over HTTP is NOT served — the legacy
    // era is stateful (an initialize handshake), which contradicts
    // the stateless HTTP shape. The stdio path keeps legacy.
    let (addr, _t) = spawn_http();
    let resp = raw_request(
        addr,
        "POST",
        "/mcp",
        &[
            ("Content-Type", "application/json"),
            ("MCP-Protocol-Version", "2025-06-18"),
        ],
        &json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": {"protocolVersion": "2025-06-18", "capabilities": {},
                           "clientInfo": {"name": "legacy", "version": "0"}}})
        .to_string(),
    );
    assert_eq!(resp.status, 400, "initialize: {}", resp.body);
    assert_eq!(resp.json()["error"]["code"], -32601);
}

#[test]
fn http_notification_gets_202_and_bad_json_does_not_poison_next_request() {
    let (addr, _t) = spawn_http();
    let resp = raw_request(
        addr,
        "POST",
        "/mcp",
        &[
            ("Content-Type", "application/json"),
            ("MCP-Protocol-Version", PROTOCOL_VERSION_MODERN),
        ],
        &json!({"jsonrpc": "2.0", "method": "notifications/cancelled",
                "params": {"_meta": modern_meta()}})
        .to_string(),
    );
    assert_eq!(resp.status, 202, "notification: {}", resp.body);
    assert!(resp.body.is_empty());

    // Malformed JSON body: a -32700 JSON-RPC error, and the NEXT
    // request on the same server still works (cross-request
    // survival, the issue-#2 invariant on the new transport).
    let resp = raw_request(
        addr,
        "POST",
        "/mcp",
        &[
            ("Content-Type", "application/json"),
            ("MCP-Protocol-Version", PROTOCOL_VERSION_MODERN),
        ],
        "{not json",
    );
    assert_eq!(resp.status, 400, "bad json: {}", resp.body);
    assert_eq!(resp.json()["error"]["code"], -32700);
    let resp = post_modern(
        addr,
        &json!({"jsonrpc": "2.0", "id": 9, "method": "server/discover",
                "params": {"_meta": modern_meta()}}),
    );
    assert_eq!(resp.status, 200);
}
