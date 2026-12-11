//! Issue #11 gate (ADR-009): OAuth 2.1 resource server over HTTP.
//! No token -> 401 with metadata challenge; metadata document at
//! the RFC 9728 path; search-only token -> execute rejected (403
//! insufficient_scope); full-scope token -> all flows pass with
//! exact results; wrong iss/aud/expired/tampered -> 401; and a
//! rejected request never poisons the next one.
//!
//! Tokens are minted with the crate's own test tooling
//! (`auth::mint_token`, a stand-in AS) — the wire is the real HTTP
//! channel on an ephemeral loopback port.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::thread::JoinHandle;

use rul_mcp_host::Host;
use rul_mcp_wasm::auth::{mint_token, AuthConfig};
use rul_mcp_wasm::http::serve_with_auth;
use rul_mcp_wasm::{register_samples, Server, PROTOCOL_VERSION_MODERN};
use serde_json::{json, Value};

const ISSUER: &str = "https://issuer.example";
const RESOURCE: &str = "https://mcp.example";
const SECRET: &[u8] = b"e2e-test-secret";
const FAR_FUTURE: u64 = 4_102_444_800; // 2100-01-01

fn cfg() -> AuthConfig {
    AuthConfig {
        issuer: ISSUER.into(),
        resource: RESOURCE.into(),
        secret: SECRET.to_vec(),
    }
}

fn token(scope: &str) -> String {
    mint_token(
        SECRET,
        &json!({"iss": ISSUER, "aud": RESOURCE, "exp": FAR_FUTURE, "scope": scope}),
    )
}

fn spawn_auth() -> (std::net::SocketAddr, JoinHandle<()>) {
    let guest = if let Ok(p) = std::env::var("RUL_MCP_GUEST_WASM") {
        PathBuf::from(p)
    } else {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../target/wasm32-unknown-unknown/release/rul_mcp_guest.wasm")
    };
    let mut host = Host::load_guest_file(&guest).expect("guest loads");
    register_samples(&mut host);
    let mut server = Server::new(host);
    server.set_registration_enabled(true);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().unwrap();
    let handle = std::thread::spawn(move || {
        let _ = serve_with_auth(&mut server, listener, Some(cfg()));
    });
    (addr, handle)
}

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
        serde_json::from_str(&self.body).expect("JSON body")
    }
}

fn raw(
    addr: std::net::SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> RawResponse {
    let mut stream = std::net::TcpStream::connect(addr).expect("connect");
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\n");
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    ));
    stream.write_all(req.as_bytes()).expect("write");
    let mut raw = String::new();
    stream.read_to_string(&mut raw).expect("read");
    let (head, resp_body) = raw.split_once("\r\n\r\n").expect("split");
    let mut lines = head.lines();
    let status: u16 = lines
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let headers = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect();
    RawResponse {
        status,
        headers,
        body: resp_body.to_string(),
    }
}

/// A valid .rls program (same shape as the registration suite's).
const DOUBLE_SRC: &str = "\
cap 0x0
arena 0 len=8 lane=f64x8
node $v = ArenaInput f64x8 a=0
node $two = ConstF64 f64x1 const=2.0
node $d = Mul f64x8 a=$v b=$two
node $s = ReduceSum f64x1 a=$d
output $s
";

fn meta() -> Value {
    json!({"io.modelcontextprotocol/protocolVersion": PROTOCOL_VERSION_MODERN,
           "io.modelcontextprotocol/clientCapabilities": {},
           "io.modelcontextprotocol/clientInfo": {"name": "auth-test", "version": "0"}})
}

fn post(addr: std::net::SocketAddr, token_hdr: Option<String>, req: &Value) -> RawResponse {
    let mut headers: Vec<(&str, &str)> = vec![
        ("Content-Type", "application/json"),
        ("MCP-Protocol-Version", PROTOCOL_VERSION_MODERN),
    ];
    let auth_value;
    if let Some(t) = &token_hdr {
        auth_value = format!("Bearer {t}");
        headers.push(("Authorization", &auth_value));
    }
    raw(addr, "POST", "/mcp", &headers, &req.to_string())
}

fn call(name: &str, args: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call",
           "params": {"_meta": meta(), "name": name, "arguments": args}})
}

fn tool_payload(resp: &RawResponse) -> Value {
    let text = resp.json()["result"]["content"][0]["text"]
        .as_str()
        .expect("tool text")
        .to_string();
    serde_json::from_str(&text).expect("payload JSON")
}

#[test]
fn metadata_document_is_served_at_the_rfc9728_path() {
    let (addr, _t) = spawn_auth();
    let resp = raw(
        addr,
        "GET",
        "/.well-known/oauth-protected-resource",
        &[],
        "",
    );
    assert_eq!(resp.status, 200, "metadata: {}", resp.body);
    let doc = resp.json();
    assert_eq!(doc["resource"], RESOURCE);
    assert_eq!(doc["authorization_servers"], json!([ISSUER]));
    assert_eq!(
        doc["scopes_supported"],
        json!(["functions.search", "functions.execute"])
    );
    assert_eq!(doc["bearer_methods_supported"], json!(["header"]));
}

#[test]
fn no_token_is_401_with_metadata_challenge_and_server_survives() {
    let (addr, _t) = spawn_auth();
    let resp = post(
        addr,
        None,
        &call("functions.search", json!({"query": "sum", "k": 1})),
    );
    assert_eq!(resp.status, 401, "no token: {}", resp.body);
    let challenge = resp
        .header("WWW-Authenticate")
        .expect("challenge header")
        .to_string();
    assert!(challenge.starts_with("Bearer "), "{challenge}");
    assert!(
        challenge.contains(
            "resource_metadata=\"https://mcp.example/.well-known/oauth-protected-resource\""
        ),
        "{challenge}"
    );
    // Cross-request survival: a valid request right after works.
    let resp = post(
        addr,
        Some(token("functions.search")),
        &call("functions.search", json!({"query": "sum", "k": 1})),
    );
    assert_eq!(resp.status, 200, "after 401: {}", resp.body);
}

#[test]
fn search_only_token_searches_but_execute_and_register_are_403() {
    let (addr, _t) = spawn_auth();
    let search_tok = token("functions.search");
    let resp = post(
        addr,
        Some(search_tok.clone()),
        &call(
            "functions.search",
            json!({"query": "weighted dot product", "k": 3}),
        ),
    );
    assert_eq!(resp.status, 200, "search: {}", resp.body);
    let fn_id = tool_payload(&resp)["results"][0]["fn_id"].as_u64().unwrap();

    let resp = post(
        addr,
        Some(search_tok.clone()),
        &call(
            "functions.execute",
            json!({"fn_id": fn_id, "inputs": [1,2,3]}),
        ),
    );
    assert_eq!(
        resp.status, 403,
        "execute with search-only token: {}",
        resp.body
    );
    let challenge = resp
        .header("WWW-Authenticate")
        .expect("challenge")
        .to_string();
    assert!(
        challenge.contains("error=\"insufficient_scope\""),
        "{challenge}"
    );
    assert!(
        challenge.contains("scope=\"functions.execute\""),
        "{challenge}"
    );

    let resp = post(
        addr,
        Some(search_tok),
        &call(
            "functions.register",
            json!({"name": "x", "description": "x", "tags": ["x"], "source": DOUBLE_SRC}),
        ),
    );
    assert_eq!(
        resp.status, 403,
        "register with search-only token: {}",
        resp.body
    );
}

#[test]
fn full_scope_token_runs_all_flows_exactly() {
    let (addr, _t) = spawn_auth();
    let full = token("functions.search functions.execute");
    let resp = post(
        addr,
        Some(full.clone()),
        &json!({"jsonrpc": "2.0", "id": 1, "method": "server/discover", "params": {"_meta": meta()}}),
    );
    assert_eq!(resp.status, 200, "discover: {}", resp.body);

    let resp = post(
        addr,
        Some(full.clone()),
        &call(
            "functions.search",
            json!({"query": "weighted dot product", "k": 3}),
        ),
    );
    assert_eq!(resp.status, 200);
    let payload = tool_payload(&resp);
    assert_eq!(payload["results"][0]["name"], "weighted_sum");
    let fn_id = payload["results"][0]["fn_id"].as_u64().unwrap();

    let resp = post(
        addr,
        Some(full.clone()),
        &call(
            "functions.execute",
            json!({"fn_id": fn_id, "inputs": [1,2,3,4,5,6,7,8, 0.5,1.0,1.5,2.0,0.5,1.0,1.5,2.0]}),
        ),
    );
    assert_eq!(resp.status, 200, "execute: {}", resp.body);
    let payload = tool_payload(&resp);
    assert_eq!(payload["result"].as_f64(), Some(50.0));
    assert_eq!(payload["registry_version"].as_u64(), Some(3));

    // Register is in the execute-scope family and works too.
    let resp = post(
        addr,
        Some(full),
        &call(
            "functions.register",
            json!({"name": "double_sum", "description": "Double each value then sum the doubled values", "tags": ["double", "sum"], "source": DOUBLE_SRC}),
        ),
    );
    assert_eq!(resp.status, 200, "register: {}", resp.body);
    assert!(tool_payload(&resp)["fn_id"].as_u64().is_some());
}

#[test]
fn wrong_issuer_wrong_audience_expired_and_tampered_tokens_are_401() {
    let (addr, _t) = spawn_auth();
    let req = call("functions.search", json!({"query": "sum", "k": 1}));
    let bad_tokens = [
        mint_token(
            SECRET,
            &json!({"iss": "https://evil.example", "aud": RESOURCE, "exp": FAR_FUTURE, "scope": "functions.search"}),
        ),
        mint_token(
            SECRET,
            &json!({"iss": ISSUER, "aud": "https://other.example", "exp": FAR_FUTURE, "scope": "functions.search"}),
        ),
        mint_token(
            SECRET,
            &json!({"iss": ISSUER, "aud": RESOURCE, "exp": 1_000_000_000u64, "scope": "functions.search"}),
        ),
        mint_token(
            b"wrong-secret",
            &json!({"iss": ISSUER, "aud": RESOURCE, "exp": FAR_FUTURE, "scope": "functions.search"}),
        ),
        "not-a-jwt".to_string(),
    ];
    for (i, t) in bad_tokens.iter().enumerate() {
        let resp = post(addr, Some(t.clone()), &req);
        assert_eq!(resp.status, 401, "bad token #{i}: {}", resp.body);
        let challenge = resp
            .header("WWW-Authenticate")
            .expect("challenge")
            .to_string();
        assert!(
            challenge.contains("error=\"invalid_token\""),
            "#{i}: {challenge}"
        );
    }
    // And after all those rejections the server still serves.
    let resp = post(addr, Some(token("functions.search")), &req);
    assert_eq!(resp.status, 200);
}
