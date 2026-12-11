//! Stdio shell for the rul-mcp-wasm MCP server.
//!
//! Usage: `rul-mcp-wasm [--guest <path-to-rul_mcp_guest.wasm>] [--enable-register] [--registry-file <path>] [--pack <path>]... [--binary-listen <addr>] [--http-listen <addr>] [--pool <n>]`
//!
//! `--pack <path>` (issue #19, repeatable) loads a function pack —
//! a JSON file of name/description/tags/source entries in the
//! format documented in `examples/README.md` — and registers every
//! function through the same guest admission path as the startup
//! samples, after them (or after a restored snapshot's functions).
//! A pack that cannot be read, parsed or admitted aborts startup:
//! the server never silently serves half a pack. `--pack` cannot
//! be combined with `--registry-file`: pack registrations would
//! be written into the snapshot and then registered AGAIN from the
//! pack on the next start, duplicating every function under new
//! fn_ids — so the combination is refused at startup instead.
//!
//! `--pool <n>` sets the guest instance pool size (issue #16,
//! ADR-011): n guests instantiated from the one compiled module,
//! EXECUTEs dispatched round-robin across them so concurrent
//! connections (HTTP / binary lane) run in parallel. Default 4.
//! Guest-side memory cost is O(n x program cache); the registry
//! and SEARCH index are shared, not replicated.
//!
//! `--http-listen 127.0.0.1:<port>` runs the process as the
//! Streamable HTTP transport (issue #10, ADR-008) instead of the
//! stdio server: a POST-only stateless endpoint at `/mcp` for the
//! 2026-07-28 era. Loopback only for now — the transport has no
//! auth until issue #11 lands, so a non-loopback bind is refused at
//! startup, exactly like the binary lane. Port 0 picks an ephemeral
//! port; the bound address is printed to stderr.
//!
//! `--binary-listen 127.0.0.1:<port>` runs the process as the binary
//! turbo lane instead of the stdio JSON-RPC server (issue #8,
//! ADR-007): a separate process serves EXECUTE over length-prefixed
//! binary frames on a TCP loopback socket (loopback only — the lane
//! has no auth, same trust domain as the stdio pipe; port 0 picks an
//! ephemeral port, and the bound address is printed to stderr). The
//! registry is loaded exactly as in stdio mode (samples, or the
//! `--registry-file` snapshot).
//! The guest path falls back to $RUL_MCP_GUEST_WASM, then to the
//! workspace build output `target/wasm32-unknown-unknown/release/
//! rul_mcp_guest.wasm` relative to the current directory.
//!
//! Guest loading uses the wasmtime precompile cache (issue #7,
//! ADR-006): the compiled module is cached under
//! $RUL_MCP_PRECOMPILE_CACHE_DIR (default: a per-user temp dir),
//! keyed by the guest bytes + wasmtime version + target, so repeat
//! starts deserialize instead of paying the ~1–2.25 s Cranelift
//! compile. Set $RUL_MCP_PRECOMPILE_CACHE_DIR=off to disable it.
//!
//! `--enable-register` exposes the runtime-registration tools
//! (`functions.register` / `functions.unregister`, issue #5). It is
//! OFF by default — see ADR-004: a publicly reachable deployment
//! must not let any client mutate the registry unless its operator
//! explicitly opted in.
//!
//! `--registry-file <path>` (fallback $RUL_MCP_REGISTRY_FILE) turns
//! on registry persistence (issue #6, ADR-005). If the file exists
//! it is restored — every program re-verified in the guest — INSTEAD
//! of registering the startup samples, and startup fails if the
//! snapshot is unreadable or a program no longer verifies: the
//! server never silently serves an empty registry in place of a
//! persisted one. If the file does not exist, the samples are
//! registered and the initial snapshot is written. From then on
//! every register/unregister rewrites the snapshot atomically.
//!
//! The read loop is byte-based and bounded (issue #2): it never
//! buffers more than `MAX_REQUEST_LINE_BYTES` for one request,
//! answers an overlong line with the shared -32600 response and
//! drains the rest of that line, and answers a line that is not
//! valid UTF-8 with -32700 — in both cases the server keeps
//! serving. (The previous `BufRead::lines()` loop had no length
//! limit and let a single invalid-UTF-8 line kill the process.)

use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use rul_mcp_host::Host;
use rul_mcp_wasm::{binary, http};
use rul_mcp_wasm::{
    invalid_utf8_response, load_pack_file, oversized_line_response, register_pack,
    register_samples, Server, MAX_REQUEST_LINE_BYTES,
};

fn guest_path() -> PathBuf {
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--guest" {
            if let Some(p) = args.next() {
                return PathBuf::from(p);
            }
        }
    }
    if let Ok(p) = std::env::var("RUL_MCP_GUEST_WASM") {
        return PathBuf::from(p);
    }
    PathBuf::from("target/wasm32-unknown-unknown/release/rul_mcp_guest.wasm")
}

/// One raw request line as read from stdin.
enum RawLine {
    /// Clean end of input: no bytes, no partial line pending.
    Eof,
    /// A complete (or EOF-terminated) line, newline stripped.
    Text(String),
    /// The line exceeded `MAX_REQUEST_LINE_BYTES`; the rest of it
    /// has already been drained and discarded.
    Oversized,
    /// The line's bytes are not valid UTF-8.
    InvalidUtf8,
}

/// Read one line from `reader` without ever buffering more than
/// `MAX_REQUEST_LINE_BYTES` + one chunk. Reading is chunked through
/// a `take` adapter so a peer streaming an endless line cannot grow
/// memory: once the cap trips, further chunks are discarded until
/// the line finally ends (or EOF does).
fn read_request_line(reader: &mut impl BufRead) -> std::io::Result<RawLine> {
    const CHUNK: u64 = 8192;
    let mut buf: Vec<u8> = Vec::new();
    let mut oversized = false;
    loop {
        let mut chunk: Vec<u8> = Vec::new();
        let n = reader.by_ref().take(CHUNK).read_until(b'\n', &mut chunk)?;
        if n == 0 {
            // EOF. A pending partial line still counts as a line
            // (the pre-#2 `lines()` loop yielded it too); a pending
            // oversized line still counts as oversized.
            if oversized {
                return Ok(RawLine::Oversized);
            }
            if buf.is_empty() {
                return Ok(RawLine::Eof);
            }
            break;
        }
        let ends_line = chunk.ends_with(b"\n");
        if !oversized {
            // +1 tolerates the trailing '\n' itself.
            if buf.len() + chunk.len() > MAX_REQUEST_LINE_BYTES + 1 {
                oversized = true;
                buf.clear();
                buf.shrink_to_fit();
            } else {
                buf.extend_from_slice(&chunk);
            }
        }
        if ends_line {
            break;
        }
        if n < CHUNK as usize {
            // read_until stopped short of the chunk budget without a
            // newline: that is EOF — this was the final line.
            break;
        }
    }
    if oversized {
        return Ok(RawLine::Oversized);
    }
    if buf.ends_with(b"\n") {
        buf.pop();
        if buf.ends_with(b"\r") {
            buf.pop();
        }
    }
    match String::from_utf8(buf) {
        Ok(text) => Ok(RawLine::Text(text)),
        Err(_) => Ok(RawLine::InvalidUtf8),
    }
}

fn registration_enabled() -> bool {
    std::env::args().skip(1).any(|a| a == "--enable-register")
}

fn registry_file() -> Option<PathBuf> {
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--registry-file" {
            if let Some(p) = args.next() {
                return Some(PathBuf::from(p));
            }
        }
    }
    std::env::var("RUL_MCP_REGISTRY_FILE")
        .ok()
        .map(PathBuf::from)
}

fn binary_listen_addr() -> Option<String> {
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--binary-listen" {
            if let Some(p) = args.next() {
                return Some(p);
            }
        }
    }
    None
}

fn arg_value(flag: &str) -> Option<String> {
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == flag {
            if let Some(p) = args.next() {
                return Some(p);
            }
        }
    }
    None
}

/// Issue #11 (ADR-009): `--auth-issuer <url>` turns the HTTP
/// transport into an OAuth 2.1 resource server. The HS256 secret
/// comes from $RUL_MCP_AUTH_SECRET (never argv — argv is visible in
/// `ps`); the resource identifier defaults to the issuer-side
/// audience `https://<bind>/mcp`-style value the operator sets with
/// `--auth-resource`. All three must be consistent or startup
/// fails: a half-configured auth gate is worse than none.
fn auth_config() -> Result<Option<rul_mcp_wasm::auth::AuthConfig>, String> {
    let Some(issuer) = arg_value("--auth-issuer") else {
        return Ok(None);
    };
    let secret = std::env::var("RUL_MCP_AUTH_SECRET").map_err(|_| {
        "--auth-issuer requires $RUL_MCP_AUTH_SECRET to be set (the HS256 shared secret)"
            .to_string()
    })?;
    if secret.is_empty() {
        return Err("--auth-issuer: $RUL_MCP_AUTH_SECRET is empty".to_string());
    }
    let resource = arg_value("--auth-resource")
        .or_else(|| std::env::var("RUL_MCP_AUTH_RESOURCE").ok())
        .ok_or("--auth-issuer requires --auth-resource <resource identifier> (the aud tokens must name)")?;
    Ok(Some(rul_mcp_wasm::auth::AuthConfig {
        issuer,
        resource,
        secret: secret.into_bytes(),
    }))
}

fn http_listen_addr() -> Option<String> {
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--http-listen" {
            if let Some(p) = args.next() {
                return Some(p);
            }
        }
    }
    None
}

/// Load the guest and seed the registry (samples, or the
/// `--registry-file` snapshot) — shared by the stdio mode and the
/// binary-lane mode so both channels serve the same registry shape.
/// Guest pool size (issue #16): `--pool <n>`, default 4.
fn pool_size() -> usize {
    arg_value("--pool")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(4)
}

/// Every `--pack <path>` argument, in command-line order (issue #19).
fn pack_files() -> Vec<PathBuf> {
    let mut packs = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--pack" {
            if let Some(p) = args.next() {
                packs.push(PathBuf::from(p));
            }
        }
    }
    packs
}

fn build_host() -> Result<Host, String> {
    let path = guest_path();
    let packs = pack_files();
    if !packs.is_empty() && registry_file().is_some() {
        // Refused, not silently resolved either way — see the
        // module docs: pack + persistence duplicates on restart.
        return Err(
            "--pack cannot be combined with --registry-file: pack functions would \
             persist into the snapshot and duplicate on the next start; run with \
             one or the other"
                .to_string(),
        );
    }
    let mut host =
        Host::load_guest_file_with_pool(&path, pool_size()).map_err(|e| e.to_string())?;
    match registry_file() {
        Some(file) if file.exists() => {
            // Restore INSTEAD of the samples (the snapshot was taken
            // from a registry that already contains them). Any error
            // aborts startup — see the module docs / ADR-005.
            let snap = Host::load_snapshot(&file).map_err(|e| e.to_string())?;
            host.restore_snapshot(&snap).map_err(|e| e.to_string())?;
            host.set_snapshot_path(file);
        }
        Some(file) => {
            register_samples(&mut host);
            host.set_snapshot_path(file);
            host.save_snapshot().map_err(|e| e.to_string())?;
        }
        None => {
            register_samples(&mut host);
        }
    }
    // Function packs (issue #19): after the base registry exists,
    // through the same admission path. Any failure aborts startup.
    for pack_path in &packs {
        let pack = load_pack_file(pack_path)?;
        register_pack(&mut host, &pack)?;
        eprintln!(
            "rul-mcp-wasm: loaded pack `{}` ({} functions) from {}",
            pack.name,
            pack.functions.len(),
            pack_path.display()
        );
    }
    Ok(host)
}

fn run() -> Result<(), String> {
    if let Some(addr) = binary_listen_addr() {
        // Binary turbo lane mode (issue #8, ADR-007): loopback only —
        // the lane has no auth, so a non-loopback bind is refused at
        // startup rather than silently exposing EXECUTE to a network.
        let addr: std::net::SocketAddr = addr
            .parse()
            .map_err(|e| format!("--binary-listen: invalid socket address: {e}"))?;
        if !addr.ip().is_loopback() {
            return Err(format!(
                "--binary-listen: refusing non-loopback address {addr} (the binary lane has no auth; loopback only)"
            ));
        }
        let host = build_host()?;
        let listener = std::net::TcpListener::bind(addr).map_err(|e| e.to_string())?;
        let bound = listener.local_addr().map_err(|e| e.to_string())?;
        eprintln!("rul-mcp-wasm binary lane listening on {bound}");
        return binary::serve(host, listener).map_err(|e| e.to_string());
    }
    if let Some(addr) = http_listen_addr() {
        // Streamable HTTP mode (issue #10, ADR-008) + auth (issue
        // #11, ADR-009): without auth the bind stays loopback-only;
        // WITH --auth-issuer configured the resource-server gate is
        // what protects EXECUTE, so a non-loopback bind is allowed.
        let auth = auth_config()?;
        let addr: std::net::SocketAddr = addr
            .parse()
            .map_err(|e| format!("--http-listen: invalid socket address: {e}"))?;
        if !addr.ip().is_loopback() && auth.is_none() {
            return Err(format!(
                "--http-listen: refusing non-loopback address {addr} (no auth configured; pass --auth-issuer + $RUL_MCP_AUTH_SECRET + --auth-resource, or bind loopback)"
            ));
        }
        let host = build_host()?;
        let mut server = Server::new(host);
        server.set_registration_enabled(registration_enabled());
        let listener = std::net::TcpListener::bind(addr).map_err(|e| e.to_string())?;
        let bound = listener.local_addr().map_err(|e| e.to_string())?;
        eprintln!(
            "rul-mcp-wasm http transport listening on {bound} (auth: {})",
            if auth.is_some() {
                "oauth2 resource server"
            } else {
                "off, loopback only"
            }
        );
        return http::serve_with_auth(&mut server, listener, auth).map_err(|e| e.to_string());
    }
    let host = build_host()?;
    let mut server = Server::new(host);
    server.set_registration_enabled(registration_enabled());

    let stdin = std::io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let mut stdout = std::io::stdout();
    loop {
        let response = match read_request_line(&mut reader).map_err(|e| e.to_string())? {
            RawLine::Eof => break,
            RawLine::Oversized => Some(oversized_line_response()),
            RawLine::InvalidUtf8 => Some(invalid_utf8_response()),
            RawLine::Text(line) => {
                if line.trim().is_empty() {
                    continue;
                }
                server.handle_line(&line)
            }
        };
        if let Some(response) = response {
            writeln!(stdout, "{response}").map_err(|e| e.to_string())?;
            stdout.flush().map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("rul-mcp-wasm: {e}");
            ExitCode::FAILURE
        }
    }
}
