//! Streamable HTTP transport for the 2026-07-28 era (issue #10,
//! ADR-008).
//!
//! A POST-only, fully stateless HTTP endpoint next to the stdio
//! lane: `POST /mcp` carries one JSON-RPC request and returns one
//! JSON-RPC response. There is no `Mcp-Session-Id` (the server never
//! mints one, and a client-sent one is ignored — no state is keyed
//! by it), no SSE stream (GET/DELETE answer 405), and no legacy era:
//! `initialize` over HTTP is rejected, because the legacy handshake
//! is connection state and this transport is stateless by design.
//! The stdio path keeps serving legacy clients unchanged.
//!
//! The handler logic is NOT forked: after the transport checks
//! below, the request body goes verbatim to
//! [`crate::Server::handle_line`], so per-request `_meta`
//! validation, era shaping, tool dispatch and error codes are
//! byte-identical to the stdio path.
//!
//! # Transport checks (this module's whole job)
//!
//! In order, each with a JSON-RPC-shaped error body:
//!
//! 1. Path must be `/mcp` (404 otherwise); method must be POST
//!    (405, `Allow: POST`).
//! 2. `Content-Type` must be `application/json` (415 otherwise).
//! 3. `Origin`, when present, must name a loopback host (403
//!    otherwise) — the spec's DNS-rebinding guard. Non-browser
//!    clients send no `Origin` and are unaffected.
//! 4. `MCP-Protocol-Version` is required on every POST: missing ->
//!    400; a version we do not speak -> 400 with the -32022
//!    `UnsupportedProtocolVersionError` body; a version that
//!    disagrees with the body's `_meta` protocolVersion -> 400.
//! 5. `Mcp-Method` / `Mcp-Name`, when present, must agree with the
//!    body's method / `tools/call` name (400 otherwise). They are
//!    routing hints, never a substitute for the body.
//! 6. `initialize` -> 400 with -32601 (legacy is out of scope here,
//!    ADR-008 §2).
//!
//! Status mapping for the shared handler's response: a JSON-RPC
//! result -> 200; a notification (no response) -> 202 with an empty
//! body; protocol-level errors that mean the request itself was not
//! a valid modern request (-32022, -32600, -32700) -> 400; every
//! other JSON-RPC error (unknown method/tool, invalid params) ->
//! 200, with the error in the body where JSON-RPC clients look.
//!
//! # Concurrency / Big O
//!
//! Connections are served one thread per connection, one request
//! per connection (`Connection: close`), over the shared pooled
//! host (issue #16): EXECUTEs from concurrent connections run on
//! different guest instances. Per request the transport work is
//! O(body bytes) to read + O(header count) fixed lookups; the body
//! cap is the JSON lane's `MAX_REQUEST_LINE_BYTES`, enforced before
//! buffering (an announced-larger body is 413 and the connection
//! closes — its framing cannot be trusted, same policy as the
//! binary lane's oversized length, ADR-007 §3).

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};

use serde_json::{json, Value};

use crate::auth::{now_secs, required_scope, AuthConfig, METADATA_PATH};
use crate::{
    Server, ERR_UNSUPPORTED_PROTOCOL_VERSION, MAX_REQUEST_LINE_BYTES, META_PROTOCOL_VERSION,
    SUPPORTED_VERSIONS,
};

/// The one endpoint path. Anything else is a 404: this server has
/// exactly one resource.
pub const HTTP_PATH: &str = "/mcp";

/// Cap on the header block (request line + headers), in bytes. Real
/// MCP headers are a few hundred bytes; the cap exists so a peer
/// streaming endless header lines cannot grow memory (issue #2's
/// bounded-reader rule, applied to the new surface).
pub const MAX_HEADER_BYTES: usize = 64 * 1024;

/// One parsed HTTP request: everything `handle_http` needs, nothing
/// transport-shaped leaks past this struct.
pub struct HttpRequest {
    pub method: String,
    pub path: String,
    /// Header names stored lower-cased; values trimmed.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl HttpRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
}

/// One HTTP response: status, extra headers, body bytes.
pub struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

fn json_error_response(status: u16, id: &Value, code: i64, message: &str) -> HttpResponse {
    HttpResponse {
        status,
        headers: Vec::new(),
        body: json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
            .to_string()
            .into_bytes(),
    }
}

fn json_error_data_response(
    status: u16,
    id: &Value,
    code: i64,
    message: &str,
    data: Value,
) -> HttpResponse {
    HttpResponse {
        status,
        headers: Vec::new(),
        body: json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message, "data": data}})
            .to_string()
            .into_bytes(),
    }
}

/// Is this `Origin` value a loopback origin? Parses
/// `scheme://host[:port]` by hand (no URL crate in the tree): the
/// host must be `localhost`, `127.0.0.1` or `[::1]`. Anything
/// unparseable is NOT loopback — fail closed on the rebinding guard.
fn origin_is_loopback(origin: &str) -> bool {
    let Some(rest) = origin.split("://").nth(1) else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or("");
    let host = if let Some(stripped) = authority.strip_prefix('[') {
        // IPv6 literal: [::1] or [::1]:port
        match stripped.split(']').next() {
            Some(h) => h.to_string(),
            None => return false,
        }
    } else {
        authority.split(':').next().unwrap_or("").to_string()
    };
    matches!(host.as_str(), "localhost" | "127.0.0.1" | "::1")
}

/// Handle ONE HTTP request against the shared server and produce
/// the response. Never panics: every failure is a response, so one
/// bad request can never poison the next (issue #2's invariant on
/// the new transport).
pub fn handle_http(server: &mut Server, req: &HttpRequest) -> HttpResponse {
    handle_http_auth(server, req, None)
}

/// `handle_http` with the OAuth 2.1 resource-server gate of issue
/// #11 (ADR-009) when `auth` is configured. With `auth: None` the
/// behaviour is exactly the pre-#11 loopback-only transport.
pub fn handle_http_auth(
    server: &mut Server,
    req: &HttpRequest,
    auth: Option<&AuthConfig>,
) -> HttpResponse {
    // 0. RFC 9728 protected-resource metadata (only exists when
    // auth is configured; without auth there is no AS to point at).
    let raw_path = req.path.split('?').next().unwrap_or("");
    if raw_path == METADATA_PATH {
        let Some(cfg) = auth else {
            return json_error_response(
                404,
                &Value::Null,
                -32600,
                "not found: auth is not configured on this server",
            );
        };
        if req.method != "GET" {
            let mut resp = json_error_response(
                405,
                &Value::Null,
                -32600,
                "method not allowed: the metadata document is read with GET",
            );
            resp.headers.push(("Allow".to_string(), "GET".to_string()));
            return resp;
        }
        return HttpResponse {
            status: 200,
            headers: Vec::new(),
            body: cfg.metadata().to_string().into_bytes(),
        };
    }
    // 1. Path + method.
    let path = req.path.split('?').next().unwrap_or("");
    if path != HTTP_PATH {
        return json_error_response(
            404,
            &Value::Null,
            -32600,
            &format!("not found: {path} (the only endpoint is {HTTP_PATH})"),
        );
    }
    if req.method != "POST" {
        let mut resp = json_error_response(
            405,
            &Value::Null,
            -32600,
            "method not allowed: this endpoint is POST-only (stateless Streamable HTTP; no SSE stream)",
        );
        resp.headers.push(("Allow".to_string(), "POST".to_string()));
        return resp;
    }
    // 2. Content-Type.
    match req.header("content-type") {
        Some(ct) if ct.split(';').next().unwrap_or("").trim() == "application/json" => {}
        _ => {
            return json_error_response(
                415,
                &Value::Null,
                -32600,
                "unsupported media type: Content-Type must be application/json",
            )
        }
    }
    // 3. Origin (DNS-rebinding guard): fail closed.
    if let Some(origin) = req.header("origin") {
        if !origin_is_loopback(origin) {
            return json_error_response(
                403,
                &Value::Null,
                -32600,
                &format!("forbidden: Origin {origin} is not a loopback origin"),
            );
        }
    }
    // The body must be text before anything else can be checked;
    // the shared layer owns the -32700 wording for non-UTF-8.
    let body_text = match std::str::from_utf8(&req.body) {
        Ok(t) => t,
        Err(_) => {
            return HttpResponse {
                status: 400,
                headers: Vec::new(),
                body: crate::invalid_utf8_response().into_bytes(),
            }
        }
    };
    let parsed: Option<Value> = serde_json::from_str(body_text).ok();
    let id = parsed
        .as_ref()
        .and_then(|v| v.get("id").cloned())
        .unwrap_or(Value::Null);
    let body_method = parsed
        .as_ref()
        .and_then(|v| v.get("method"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    // 3b. OAuth 2.1 resource-server gate (issue #11, ADR-009), when
    // configured: a valid bearer token for THIS resource, granting
    // the scope this call needs. Runs before protocol-version
    // checks so an unauthenticated caller learns nothing about the
    // protocol surface beyond the challenge.
    if let Some(cfg) = auth {
        let presented = req
            .header("authorization")
            .and_then(|v| v.strip_prefix("Bearer ").or(v.strip_prefix("bearer ")));
        let Some(token) = presented else {
            let mut resp = json_error_response(
                401,
                &id,
                -32600,
                "unauthorized: a Bearer access token is required (see the protected-resource metadata)",
            );
            resp.headers
                .push(("WWW-Authenticate".to_string(), cfg.challenge(None)));
            return resp;
        };
        let scopes = match cfg.validate(token.trim(), now_secs()) {
            Ok(s) => s,
            Err(e) => {
                let mut resp = json_error_response(401, &id, -32600, e.message());
                resp.headers.push((
                    "WWW-Authenticate".to_string(),
                    cfg.challenge(Some("invalid_token")),
                ));
                return resp;
            }
        };
        let tool_name = parsed
            .as_ref()
            .and_then(|v| v.get("params"))
            .and_then(|p| p.get("name"))
            .and_then(Value::as_str);
        if let Some(required) = required_scope(&body_method, tool_name) {
            if !scopes.iter().any(|s| s == required) {
                let mut resp = json_error_response(
                    403,
                    &id,
                    -32602,
                    &format!("insufficient scope: this call requires the '{required}' scope"),
                );
                resp.headers.push((
                    "WWW-Authenticate".to_string(),
                    cfg.insufficient_scope_challenge(required),
                ));
                return resp;
            }
        }
    }
    // 4. MCP-Protocol-Version: required on every POST.
    let Some(header_version) = req.header("mcp-protocol-version") else {
        return json_error_response(
            400,
            &id,
            -32602,
            "missing required header: MCP-Protocol-Version",
        );
    };
    if !SUPPORTED_VERSIONS.contains(&header_version) {
        return json_error_data_response(
            400,
            &id,
            ERR_UNSUPPORTED_PROTOCOL_VERSION,
            &format!(
                "UnsupportedProtocolVersionError: protocol version {header_version} is not supported (supported: {})",
                SUPPORTED_VERSIONS.join(", ")
            ),
            json!({"supported": SUPPORTED_VERSIONS, "requested": header_version}),
        );
    }
    if let Some(meta_version) = parsed
        .as_ref()
        .and_then(|v| v.get("params"))
        .and_then(|p| p.get("_meta"))
        .and_then(|m| m.get(META_PROTOCOL_VERSION))
        .and_then(Value::as_str)
    {
        if meta_version != header_version {
            return json_error_response(
                400,
                &id,
                -32602,
                &format!(
                    "MCP-Protocol-Version header ({header_version}) disagrees with _meta protocolVersion ({meta_version})"
                ),
            );
        }
    }
    // 5. Mcp-Method / Mcp-Name routing hints must agree with the body.
    if let Some(m) = req.header("mcp-method") {
        if m != body_method {
            return json_error_response(
                400,
                &id,
                -32602,
                &format!(
                    "Mcp-Method header ({m}) disagrees with the request method ({body_method})"
                ),
            );
        }
    }
    if let Some(n) = req.header("mcp-name") {
        let body_name = parsed
            .as_ref()
            .and_then(|v| v.get("params"))
            .and_then(|p| p.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if body_method != "tools/call" || n != body_name {
            return json_error_response(
                400,
                &id,
                -32602,
                &format!(
                    "Mcp-Name header ({n}) disagrees with the request tool name ({body_name})"
                ),
            );
        }
    }
    // 6. Legacy over HTTP is out of scope (ADR-008 §2): the legacy
    // era is a handshake, and a handshake is connection state.
    if body_method == "initialize" {
        return json_error_response(
            400,
            &id,
            -32601,
            "method not found: initialize (the legacy era is not served over HTTP; use the modern stateless era, or stdio for legacy clients)",
        );
    }

    // Transport checks passed: the SHARED handler owns everything
    // else — _meta validation identical to stdio, by construction.
    match server.handle_line(body_text) {
        None => HttpResponse {
            status: 202,
            headers: Vec::new(),
            body: Vec::new(),
        },
        Some(line) => {
            let status = match serde_json::from_str::<Value>(&line) {
                Ok(v) => match v
                    .get("error")
                    .and_then(|e| e.get("code"))
                    .and_then(Value::as_i64)
                {
                    Some(code)
                        if code == ERR_UNSUPPORTED_PROTOCOL_VERSION
                            || code == -32600
                            || code == -32700 =>
                    {
                        400
                    }
                    _ => 200,
                },
                Err(_) => 200,
            };
            HttpResponse {
                status,
                headers: Vec::new(),
                body: line.into_bytes(),
            }
        }
    }
}

/// Serve the HTTP transport on `listener` until the listener fails:
/// one thread per connection (issue #16), one request per
/// connection. Per-connection failures end only that connection.
pub fn serve(mut server: Server, listener: TcpListener) -> std::io::Result<()> {
    serve_with_auth(&mut server, listener, None)
}

/// Serve with the issue-#11 auth gate when `auth` is `Some`.
/// Each connection is served on its own thread by a FRESH
/// per-connection `Server` over the shared pooled host (issue #16):
/// the transport is stateless, so no protocol state crosses
/// connections, while EXECUTEs run concurrently on the guest pool.
pub fn serve_with_auth(
    server: &mut Server,
    listener: TcpListener,
    auth: Option<AuthConfig>,
) -> std::io::Result<()> {
    let auth = auth.map(std::sync::Arc::new);
    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let mut conn_server = server.fresh_connection();
                let auth = auth.clone();
                std::thread::spawn(move || {
                    let _ = serve_connection(&mut conn_server, stream, auth.as_deref());
                });
            }
            Err(_) => continue,
        }
    }
    Ok(())
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        202 => "Accepted",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        415 => "Unsupported Media Type",
        500 => "Internal Server Error",
        _ => "Unknown",
    }
}

fn write_response(stream: &mut TcpStream, resp: &HttpResponse) -> std::io::Result<()> {
    let mut head = format!(
        "HTTP/1.1 {} {}\r\nContent-Length: {}\r\nConnection: close\r\n",
        resp.status,
        reason(resp.status),
        resp.body.len()
    );
    if !resp.body.is_empty() {
        head.push_str("Content-Type: application/json\r\n");
    }
    for (k, v) in &resp.headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    stream.write_all(&resp.body)?;
    stream.flush()
}

fn serve_connection(
    server: &mut Server,
    stream: TcpStream,
    auth: Option<&AuthConfig>,
) -> std::io::Result<()> {
    let mut writer = stream.try_clone()?;
    let mut reader = BufReader::new(stream);
    let req = match read_request(&mut reader) {
        Ok(Some(req)) => req,
        Ok(None) => return Ok(()), // clean EOF before any request
        Err(resp) => {
            let _ = write_response(&mut writer, &resp);
            return Ok(());
        }
    };
    let resp = handle_http_auth(server, &req, auth);
    write_response(&mut writer, &resp)
}

/// Read one HTTP request (head + body) with both sizes capped.
/// `Err(response)` is a complete error response to send back
/// (malformed head, oversized body); `Ok(None)` is a clean EOF.
fn read_request(reader: &mut BufReader<TcpStream>) -> Result<Option<HttpRequest>, HttpResponse> {
    let bad = |msg: &str| {
        json_error_response(
            400,
            &Value::Null,
            -32600,
            &format!("invalid request: {msg}"),
        )
    };
    // Request line.
    let mut line = String::new();
    let n = reader
        .read_line(&mut line)
        .map_err(|_| bad("unreadable request line"))?;
    if n == 0 {
        return Ok(None);
    }
    if line.len() > MAX_HEADER_BYTES {
        return Err(bad("request line exceeds the header cap"));
    }
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("").to_string();
    if method.is_empty() || path.is_empty() {
        return Err(bad("malformed request line"));
    }
    // Headers, one line at a time, total-capped.
    let mut headers: Vec<(String, String)> = Vec::new();
    let mut total = line.len();
    loop {
        let mut hline = String::new();
        let n = reader
            .read_line(&mut hline)
            .map_err(|_| bad("unreadable header line"))?;
        if n == 0 {
            return Err(bad("connection closed inside the header block"));
        }
        total += n;
        if total > MAX_HEADER_BYTES {
            return Err(bad("header block exceeds the header cap"));
        }
        let trimmed = hline.trim_end();
        if trimmed.is_empty() {
            break;
        }
        let Some((name, value)) = trimmed.split_once(':') else {
            return Err(bad("malformed header line"));
        };
        headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
    }
    // Body: exactly Content-Length bytes, capped before buffering.
    let content_length = headers
        .iter()
        .find(|(k, _)| k == "content-length")
        .and_then(|(_, v)| v.parse::<usize>().ok())
        .unwrap_or(0);
    if content_length > MAX_REQUEST_LINE_BYTES {
        return Err(HttpResponse {
            status: 413,
            headers: Vec::new(),
            body: json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32600,
                "message": format!("invalid request: request body exceeds the {MAX_REQUEST_LINE_BYTES}-byte limit")}})
            .to_string()
            .into_bytes(),
        });
    }
    let mut body = vec![0u8; content_length];
    reader
        .read_exact(&mut body)
        .map_err(|_| bad("connection closed inside the body"))?;
    Ok(Some(HttpRequest {
        method,
        path,
        headers,
        body,
    }))
}
