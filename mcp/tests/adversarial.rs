//! Adversarial robustness corpus for the MCP layer (issue #2).
//!
//! Every case drives the REAL server (the stdio binary, or the same
//! `Server::handle_line` the binary wraps) with hostile input and
//! asserts the outcome is one of: a valid JSON-RPC response, a clean
//! documented error, or a clean connection close — never a panic,
//! abort, or hang. All reads carry timeouts so a hang fails the
//! test instead of stalling the suite, and the stdio corpus asserts
//! after its cases that the SAME server process still answers
//! `server/discover` (the issue Gate).
//!
//! Findings from probing the pre-fix server, and where each landed:
//!
//! - Already safe, now locked by tests: deep nesting (serde_json's
//!   128 recursion limit -> -32700), `1e400` anywhere (serde_json
//!   rejects it at parse time, "number out of range" -> -32700),
//!   truncated lines (-32700), wrong-typed `_meta` *fields*
//!   (-32602), huge `k`, huge `inputs` arrays (clean tool errors),
//!   empty lines (skipped), EOF mid-line (clean exit 0), non-object
//!   `_meta` (ignored, request answered as unversioned — pinned as
//!   benign).
//! - FIX(#2) cases, marked inline: an invalid-UTF-8 line killed
//!   the server process; there was no request-line length limit
//!   (unbounded buffering in the stdio shell); batch arrays and
//!   other non-object top-level values got -32601 instead of
//!   -32600; `fn_id` values above u32::MAX silently wrapped and
//!   executed the wrong function; non-finite execute results
//!   (inf/NaN, reachable from finite inputs) were reported as
//!   `"result": null` with `isError: false`.

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::mpsc::{channel, Receiver};
use std::time::Duration;

use serde_json::{json, Value};

use rul_mcp_host::Host;
use rul_mcp_wasm::{register_samples, Server, MAX_REQUEST_LINE_BYTES};

/// Guest load under a debug wasmtime build is slow (~tens of
/// seconds on a shared VM); the readiness wait must not be the
/// thing that flakes.
const READY_TIMEOUT: Duration = Duration::from_secs(180);
/// Per-step reads once the server is warm.
const STEP_TIMEOUT: Duration = Duration::from_secs(30);

fn guest_wasm_path() -> PathBuf {
    if let Ok(p) = std::env::var("RUL_MCP_GUEST_WASM") {
        return PathBuf::from(p);
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../target/wasm32-unknown-unknown/release/rul_mcp_guest.wasm")
}

// ---------------------------------------------------------------------------
// Raw stdio client: byte-level sends, line reads with timeouts.
// ---------------------------------------------------------------------------

struct RawClient {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Receiver<Vec<u8>>,
}

impl RawClient {
    fn spawn() -> RawClient {
        let guest = guest_wasm_path();
        assert!(
            guest.exists(),
            "guest module missing at {} — run scripts/build-guest.sh",
            guest.display()
        );
        let mut child = Command::new(env!("CARGO_BIN_EXE_rul-mcp-wasm"))
            .arg("--guest")
            .arg(&guest)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn server");
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = channel::<Vec<u8>>();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout as ChildStdout);
            loop {
                let mut line = Vec::new();
                match reader.read_until(b'\n', &mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if tx.send(line).is_err() {
                            break;
                        }
                    }
                }
            }
        });
        RawClient {
            child,
            stdin: Some(stdin),
            lines: rx,
        }
    }

    fn send(&mut self, bytes: &[u8]) {
        let stdin = self.stdin.as_mut().expect("stdin still open");
        stdin.write_all(bytes).expect("write to server stdin");
        stdin.flush().expect("flush server stdin");
    }

    fn send_line(&mut self, line: &str) {
        self.send(line.as_bytes());
        self.send(b"\n");
    }

    /// Read one raw response line; a timeout or a closed stream is a
    /// test failure, never a hang.
    fn read_line(&self, timeout: Duration) -> Vec<u8> {
        self.lines
            .recv_timeout(timeout)
            .expect("server did not respond in time (hang or crash)")
    }

    /// Read one response line and assert it is valid UTF-8 carrying
    /// valid JSON — the server must never emit anything else.
    fn read_json(&self, timeout: Duration) -> Value {
        let raw = self.read_line(timeout);
        let text = String::from_utf8(raw).expect("server emitted non-UTF-8 output");
        serde_json::from_str(&text)
            .unwrap_or_else(|e| panic!("server emitted invalid JSON ({e}): {text:.200}"))
    }

    /// server/discover, asserted healthy. Used for readiness and for
    /// the post-corpus survival checks.
    fn discover(&mut self, id: u64, timeout: Duration) -> Value {
        self.send_line(&format!(
            r#"{{"jsonrpc":"2.0","id":{id},"method":"server/discover"}}"#
        ));
        let resp = self.read_json(timeout);
        assert_eq!(resp["id"].as_u64(), Some(id), "discover response id");
        assert!(
            resp["result"]["supportedVersions"].is_array(),
            "discover must answer with supportedVersions, got: {resp}"
        );
        resp
    }

    fn ready(&mut self) {
        self.discover(900, READY_TIMEOUT);
    }

    fn close_stdin(&mut self) {
        drop(self.stdin.take());
    }

    fn wait_exit(&mut self, timeout: Duration) -> std::process::ExitStatus {
        let start = std::time::Instant::now();
        loop {
            if let Some(status) = self.child.try_wait().expect("try_wait") {
                return status;
            }
            assert!(
                start.elapsed() < timeout,
                "server did not exit within {timeout:?}"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn is_running(&mut self) -> bool {
        self.child.try_wait().expect("try_wait").is_none()
    }
}

impl Drop for RawClient {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn error_code(resp: &Value) -> i64 {
    resp["error"]["code"]
        .as_i64()
        .unwrap_or_else(|| panic!("expected a JSON-RPC error, got: {resp}"))
}

// ---------------------------------------------------------------------------
// The stdio corpus: one process, every hostile case, then survival.
// ---------------------------------------------------------------------------

#[test]
fn adversarial_stdio_corpus_server_survives_every_case() {
    let mut client = RawClient::spawn();
    client.ready();

    // Deep nesting, bare: serde_json's recursion limit answers
    // -32700 (already safe — locked here).
    let deep = format!("{}{}", "[".repeat(5000), "]".repeat(5000));
    client.send_line(&deep);
    assert_eq!(error_code(&client.read_json(STEP_TIMEOUT)), -32700);

    // Deep nesting inside a request's params: same -32700.
    let brackets = format!("{}{}", "[".repeat(2000), "]".repeat(2000));
    let nested =
        format!(r#"{{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{{"x":{brackets}}}}}"#);
    client.send_line(&nested);
    assert_eq!(error_code(&client.read_json(STEP_TIMEOUT)), -32700);

    // 1e400 as id and inside execute inputs: serde_json rejects
    // out-of-range numbers at parse time (already safe — locked).
    client.send_line(r#"{"jsonrpc":"2.0","id":1e400,"method":"server/discover"}"#);
    assert_eq!(error_code(&client.read_json(STEP_TIMEOUT)), -32700);
    client.send_line(
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"functions.execute","arguments":{"fn_id":0,"inputs":[1e400,1,1,1,1,1,1,1]}}}"#,
    );
    assert_eq!(error_code(&client.read_json(STEP_TIMEOUT)), -32700);

    // FIX(#2): batch arrays are not Request objects -> -32600
    // Invalid Request (was -32601 "method not found: ").
    client.send_line(
        r#"[{"jsonrpc":"2.0","id":1,"method":"server/discover"},{"jsonrpc":"2.0","id":2,"method":"tools/list"}]"#,
    );
    assert_eq!(error_code(&client.read_json(STEP_TIMEOUT)), -32600);

    // FIX(#2): bare top-level scalars take the same -32600 path.
    for scalar in ["42", "\"hello\"", "null", "true"] {
        client.send_line(scalar);
        assert_eq!(
            error_code(&client.read_json(STEP_TIMEOUT)),
            -32600,
            "scalar {scalar}"
        );
    }

    // Truncated line: -32700 parse error (already safe — locked).
    client.send_line(r#"{"jsonrpc":"2.0","id":9,"meth"#);
    assert_eq!(error_code(&client.read_json(STEP_TIMEOUT)), -32700);

    // Wrong-typed _meta field: protocolVersion as a number -> the
    // existing -32602 validation (already safe — locked).
    client.send_line(
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/list","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":42}}}"#,
    );
    assert_eq!(error_code(&client.read_json(STEP_TIMEOUT)), -32602);

    // Non-object _meta (number, array): carries no modern keys, so
    // the request is answered as unversioned. Pinned as benign —
    // no crash, no era confusion in the response shape that matters.
    for meta in ["42", "[]"] {
        client.send_line(&format!(
            r#"{{"jsonrpc":"2.0","id":4,"method":"tools/list","params":{{"_meta":{meta}}}}}"#
        ));
        let resp = client.read_json(STEP_TIMEOUT);
        assert_eq!(
            resp["result"]["tools"].as_array().map(Vec::len),
            Some(4),
            "_meta {meta} must still be answered"
        );
    }

    // Huge k (u64::MAX): search just returns what exists (already
    // safe — the ranker truncates a registry-sized vec, locked).
    client.send_line(
        r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"functions.search","arguments":{"query":"sum","k":18446744073709551615}}}"#,
    );
    let resp = client.read_json(STEP_TIMEOUT);
    assert_eq!(resp["result"]["isError"], false);

    // Huge inputs array: clean tool error about frame length
    // (already safe — locked).
    let huge_inputs = format!(
        r#"{{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{{"name":"functions.execute","arguments":{{"fn_id":0,"inputs":[{}]}}}}}}"#,
        vec!["1"; 100_000].join(",")
    );
    client.send_line(&huge_inputs);
    let resp = client.read_json(STEP_TIMEOUT);
    assert_eq!(resp["result"]["isError"], true);

    // FIX(#2): fn_id = 2^32 used to wrap to fn_id 0 and EXECUTE it,
    // returning a successful wrong result. Now -32602.
    client.send_line(
        r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"functions.execute","arguments":{"fn_id":4294967296,"inputs":[1,1,1,1,1,1,1,1]}}}"#,
    );
    assert_eq!(error_code(&client.read_json(STEP_TIMEOUT)), -32602);

    // Negative fn_id: already -32602 (as_u64 rejects it) — locked.
    client.send_line(
        r#"{"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"functions.execute","arguments":{"fn_id":-1,"inputs":[1,1,1,1,1,1,1,1]}}}"#,
    );
    assert_eq!(error_code(&client.read_json(STEP_TIMEOUT)), -32602);

    // FIX(#2): non-finite results. weighted_sum (fn_id 1) over
    // 1e308-scale values overflows to +inf; mixing +inf and -inf
    // products yields NaN. Both used to come back as
    // `"result": null` with isError=false — now a tool error that
    // names the non-finite result. (read_json above also proves the
    // wire output stayed valid JSON.)
    let big = ["1e308"; 8].join(",");
    client.send_line(&format!(
        r#"{{"jsonrpc":"2.0","id":10,"method":"tools/call","params":{{"name":"functions.execute","arguments":{{"fn_id":1,"inputs":[{big},{big}]}}}}}}"#
    ));
    let resp = client.read_json(STEP_TIMEOUT);
    assert_eq!(resp["result"]["isError"], true, "inf result: {resp}");
    let text = resp["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("non-finite"), "inf result text: {text}");

    client.send_line(
        r#"{"jsonrpc":"2.0","id":11,"method":"tools/call","params":{"name":"functions.execute","arguments":{"fn_id":1,"inputs":[1e308,-1e308,0,0,0,0,0,0,1e308,1e308,0,0,0,0,0,0]}}}"#,
    );
    let resp = client.read_json(STEP_TIMEOUT);
    assert_eq!(resp["result"]["isError"], true, "NaN result: {resp}");
    let text = resp["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("non-finite"), "NaN result text: {text}");

    // FIX(#2): an invalid-UTF-8 line used to kill the whole server
    // process (the old `lines()` loop propagated the decode error
    // and exited). Now: a -32700 response, and the process lives.
    client.send(b"\xff\xfe\xfd garbage \x80\x81\n");
    assert_eq!(error_code(&client.read_json(STEP_TIMEOUT)), -32700);
    assert!(client.is_running(), "server died on invalid UTF-8");

    // FIX(#2): an overlong line (cap + 4 KiB of junk) is answered
    // with the -32600 limit response after the shell drains it —
    // previously the shell buffered lines without any limit.
    let mut overlong = vec![b'a'; MAX_REQUEST_LINE_BYTES + 4096];
    overlong.push(b'\n');
    client.send(&overlong);
    let resp = client.read_json(STEP_TIMEOUT);
    assert_eq!(error_code(&resp), -32600);
    assert!(
        resp["error"]["message"]
            .as_str()
            .unwrap()
            .contains("exceeds"),
        "oversized message: {resp}"
    );
    assert!(client.is_running(), "server died on an overlong line");

    // Empty line: skipped, produces NO response — so the next line
    // read must be the discover response sent after it.
    client.send(b"\n");
    let resp = client.discover(77, STEP_TIMEOUT);
    assert_eq!(resp["id"].as_u64(), Some(77));

    // The Gate: after the entire corpus, the same process still
    // answers server/discover correctly.
    client.discover(78, STEP_TIMEOUT);
    assert!(client.is_running());
}

// ---------------------------------------------------------------------------
// Transport edge cases that need their own process.
// ---------------------------------------------------------------------------

#[test]
fn stdio_eof_mid_line_exits_cleanly() {
    let mut client = RawClient::spawn();
    client.ready();
    // Partial request, no newline, then EOF: the server answers the
    // partial line (a parse error) and exits 0 — locked behavior,
    // observed pre-fix as well.
    client.send(b"{\"jsonrpc\":\"2.0\",\"id\":9,\"meth");
    client.close_stdin();
    let status = client.wait_exit(STEP_TIMEOUT);
    assert!(status.success(), "exit status: {status}");
}

#[test]
fn stdio_valid_request_under_the_line_cap_still_works() {
    let mut client = RawClient::spawn();
    client.ready();
    // A legitimate multi-megabyte request (4 MiB search query) is
    // well under the 16 MiB cap and must be served normally — the
    // cap targets unbounded buffering, not large-but-valid calls.
    let query = format!("{} sum", "a".repeat(4 * 1024 * 1024));
    client.send_line(&format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"functions.search","arguments":{{"query":"{query}","k":1}}}}}}"#
    ));
    let resp = client.read_json(STEP_TIMEOUT);
    assert_eq!(resp["result"]["isError"], false, "resp: {resp}");
    client.discover(2, STEP_TIMEOUT);
}

// ---------------------------------------------------------------------------
// Handler-level corpus: same classes through `Server::handle_line`,
// one guest load for all of them.
// ---------------------------------------------------------------------------

fn live_server() -> Server {
    let guest = guest_wasm_path();
    let mut host = Host::load_guest_file(&guest).expect("guest module loads");
    register_samples(&mut host);
    Server::new(host)
}

fn call_raw(server: &mut Server, line: &str) -> Value {
    let out = server.handle_line(line).expect("a request gets a response");
    serde_json::from_str(&out)
        .unwrap_or_else(|e| panic!("handler emitted invalid JSON ({e}): {out:.200}"))
}

#[test]
fn handler_level_adversarial_cases() {
    let mut server = live_server();

    // Deep nesting -> serde_json recursion limit -> -32700.
    let deep = format!("{}{}", "[".repeat(5000), "]".repeat(5000));
    assert_eq!(error_code(&call_raw(&mut server, &deep)), -32700);

    // FIX(#2): batch array and bare scalars -> -32600, not -32601.
    assert_eq!(
        error_code(&call_raw(
            &mut server,
            r#"[{"jsonrpc":"2.0","id":1,"method":"server/discover"}]"#
        )),
        -32600
    );
    for scalar in ["42", "\"hello\"", "null", "true"] {
        assert_eq!(error_code(&call_raw(&mut server, scalar)), -32600);
    }

    // FIX(#2): the handle_line length guard answers an oversized
    // line with the same -32600 limit response as the stdio shell,
    // without parsing it.
    let oversized = "a".repeat(MAX_REQUEST_LINE_BYTES + 1);
    let resp = call_raw(&mut server, &oversized);
    assert_eq!(error_code(&resp), -32600);
    assert!(resp["error"]["message"]
        .as_str()
        .unwrap()
        .contains("exceeds"));

    // Boundary: a valid request line of EXACTLY the cap length is
    // still served (the guard is `>`, not `>=`).
    let skeleton = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"functions.search","arguments":{"query":"","k":1}}}"#;
    let pad = MAX_REQUEST_LINE_BYTES - skeleton.len();
    let line = skeleton.replace(
        "\"query\":\"\"",
        &format!("\"query\":\"{}\"", "a".repeat(pad)),
    );
    assert_eq!(line.len(), MAX_REQUEST_LINE_BYTES);
    let resp = call_raw(&mut server, &line);
    assert_eq!(resp["result"]["isError"], false, "boundary resp: {resp}");

    // FIX(#2): fn_id beyond u32::MAX -> -32602, never a wrapped
    // execute of fn_id 0.
    let resp = call_raw(
        &mut server,
        &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": {"name": "functions.execute",
                           "arguments": {"fn_id": 4294967296u64,
                                         "inputs": [1,1,1,1,1,1,1,1]}}})
        .to_string(),
    );
    assert_eq!(error_code(&resp), -32602);

    // FIX(#2): non-finite results are tool errors (inf here, via
    // 1e308 * 1e308 products in weighted_sum, fn_id 1).
    let big = vec![1e308; 16];
    let resp = call_raw(
        &mut server,
        &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
                "params": {"name": "functions.execute",
                           "arguments": {"fn_id": 1, "inputs": big}}})
        .to_string(),
    );
    assert_eq!(resp["result"]["isError"], true);
    let text = resp["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("non-finite"), "text: {text}");

    // Wrong-typed _meta fields -> the existing -32602 validation.
    let resp = call_raw(
        &mut server,
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/list","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":42}}}"#,
    );
    assert_eq!(error_code(&resp), -32602);
    let resp = call_raw(
        &mut server,
        r#"{"jsonrpc":"2.0","id":4,"method":"tools/list","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":"nope"}}}"#,
    );
    assert_eq!(error_code(&resp), -32602);

    // Truncated line -> -32700.
    assert_eq!(
        error_code(&call_raw(&mut server, r#"{"jsonrpc":"2.0","id":9,"meth"#)),
        -32700
    );

    // And the handler is unharmed after all of it.
    let resp = call_raw(
        &mut server,
        r#"{"jsonrpc":"2.0","id":10,"method":"server/discover"}"#,
    );
    assert!(resp["result"]["supportedVersions"].is_array());
}

// ---------------------------------------------------------------------------
// Issue #25: JSON-RPC 2.0 conformance & functions.search `k` validation.
// ---------------------------------------------------------------------------

#[test]
fn jsonrpc_conformance_and_search_k_validation() {
    let mut host = Host::load_guest_file(&guest_wasm_path()).expect("load guest");
    register_samples(&mut host);
    let mut server = Server::new(host);

    // 1. JSON-RPC 2.0 §4.1: any valid Request object without an `id`
    //    member is a Notification and MUST NOT receive a response.
    for notif in [
        r#"{"jsonrpc":"2.0","method":"tools/list"}"#,
        r#"{"jsonrpc":"2.0","method":"server/discover"}"#,
        r#"{"jsonrpc":"2.0","method":"unknown/notification"}"#,
        r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}}"#,
    ] {
        assert!(
            server.handle_line(notif).is_none(),
            "notification without id must not produce a response: {notif}"
        );
    }

    // 2. Missing or wrong `jsonrpc` version -> -32600 Invalid Request.
    for bad_version in [
        r#"{"id":1,"method":"tools/list"}"#,
        r#"{"method":"tools/list"}"#,
        r#"{"jsonrpc":"1.0","id":2,"method":"tools/list"}"#,
        r#"{"jsonrpc":2.0,"id":3,"method":"tools/list"}"#,
        r#"{"jsonrpc":null,"id":4,"method":"tools/list"}"#,
    ] {
        let resp = call_raw(&mut server, bad_version);
        assert_eq!(error_code(&resp), -32600, "bad jsonrpc: {bad_version}");
    }

    // 3. Missing or non-string `method` -> -32600 Invalid Request (not -32601).
    for bad_method in [
        r#"{"jsonrpc":"2.0","id":5}"#,
        r#"{"jsonrpc":"2.0","id":6,"method":123}"#,
        r#"{"jsonrpc":"2.0","id":7,"method":null}"#,
        r#"{"jsonrpc":"2.0","id":8,"method":["tools/list"]}"#,
    ] {
        let resp = call_raw(&mut server, bad_method);
        assert_eq!(error_code(&resp), -32600, "bad method: {bad_method}");
    }

    // 4. `functions.search` `k` must strictly satisfy its inputSchema
    //    (integer >= 1). Reject 0, negative, float, string, bool, null.
    for bad_k in [
        json!(0),
        json!(-1),
        json!(1.5),
        json!("x"),
        json!(true),
        Value::Null,
    ] {
        let req = json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "tools/call",
            "params": {
                "name": "functions.search",
                "arguments": {"query": "sum", "k": bad_k}
            }
        })
        .to_string();
        let resp = call_raw(&mut server, &req);
        assert_eq!(error_code(&resp), -32602, "bad k={bad_k}: {resp}");
    }

    // Omitted `k` (default 5) and valid `k=1` continue to succeed.
    for good_args in [json!({"query": "sum"}), json!({"query": "sum", "k": 1})] {
        let req = json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": {"name": "functions.search", "arguments": good_args}
        })
        .to_string();
        let resp = call_raw(&mut server, &req);
        assert_eq!(
            resp["result"]["isError"], false,
            "good args={good_args}: {resp}"
        );
    }
}
