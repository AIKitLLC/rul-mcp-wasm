//! Binary turbo lane for EXECUTE (issue #8, ADR-007).
//!
//! A second, execute-only channel next to the JSON-RPC lane: a TCP
//! loopback socket speaking length-prefixed binary frames — no JSON
//! anywhere in the hot path. SEARCH stays on the JSON lane (it is a
//! text query with a text answer; it gains nothing from a binary
//! frame and the issue scopes this lane to EXECUTE).
//!
//! # Wire format (format version 1)
//!
//! Every frame, both directions:
//!
//! ```text
//! offset  size  field
//! 0       4     magic: "RULB"
//! 4       1     format version: 1
//! 5       1     kind: 1 = execute request, 2 = execute result,
//!                     3 = error
//! 6       4     payload length, u32 little-endian (<= MAX)
//! 10      N     payload
//! ```
//!
//! - **Execute request payload:** `fn_id: u32 LE`,
//!   `frame_len: u32 LE`, then `frame_len` f64 values, little-endian
//!   (the exact flat frame `functions.execute` takes on the JSON
//!   lane). The payload must be exactly `8 + 8 * frame_len` bytes.
//! - **Execute result payload:** `result: f64 LE` (raw IEEE-754
//!   bytes — bit-exact against the JSON lane, which round-trips the
//!   same double through JSON), then `registry_version: u64 LE`.
//! - **Error payload:** `code: u32 LE`, then a UTF-8 message. Error
//!   codes: 1 malformed, 2 unsupported format version, 3 unknown
//!   fn_id, 4 frame length mismatch, 5 execute failed (guest error
//!   or a non-finite result — the JSON lane refuses to ship inf/NaN
//!   as a value since issue #2, and this lane does the same),
//!   6 unknown frame kind.
//!
//! # Malformed frames
//!
//! The header layout is fixed-size, so a frame with a bad magic, an
//! unknown version/kind, or an internally inconsistent payload is
//! rejected with an error frame and the CHANNEL STAYS OPEN — the
//! payload length in the header still tells the server exactly how
//! many bytes to consume before the next frame. The one
//! unrecoverable case is a payload length above
//! `MAX_BINARY_PAYLOAD_BYTES`: the peer's framing can no longer be
//! trusted (and buffering it would be a memory DoS), so the server
//! closes THAT connection and keeps serving new ones. The server
//! itself never dies on client bytes.
//!
//! # Concurrency / Big O
//!
//! Connections are served sequentially, one frame at a time
//! (concurrent EXECUTE is issue #16's pool, not this lane's scope).
//! Per frame the work is O(frame length) to decode + the guest
//! execute itself; header handling is O(1). The registry served is
//! the one the binary-lane process loaded at startup (samples, or a
//! `--registry-file` snapshot restored at startup): runtime
//! registration over the JSON lane of ANOTHER process does not
//! propagate here — see ADR-007 §2 for the deployment shape.

use std::fmt;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};

use rul_mcp_host::{Host, HostError};

/// Frame magic: "RULB" (Rul Binary).
pub const MAGIC: [u8; 4] = *b"RULB";
/// Frame format version 1: flat anonymous f64 frame in, one scalar out.
pub const FORMAT_VERSION: u8 = 1;
/// Frame format version 2 (issue #12, ADR-010): named arenas in,
/// typed results out. A v2 frame carries format version 2 in the
/// same header byte; v1 frames keep working unchanged, including
/// interleaved on the same connection.
///
/// # Wire format (format version 2)
///
/// Same 10-byte header. Kinds: 4 = execute-v2 request,
/// 5 = execute-v2 result, 3 = error (an error answering a v2
/// request is itself a v2 frame).
///
/// - **Execute-v2 request payload:** `result_tag: u8` (1 = scalar,
///   2 = column), `fn_count: u32 LE` (exactly 1 for scalar, 1..=64
///   for column), `fn_count` × `fn_id: u32 LE`, `arena_count: u32
///   LE`, then per arena: `name_len: u16 LE`, the UTF-8 arena name,
///   `col_len: u32 LE`, `col_len` × f64 LE. Arenas may arrive in
///   ANY order — the name, not the position, selects the arena —
///   and the set of names must match the function's arena schema
///   exactly (the schema SEARCH advertises). For a column result
///   every program must share the identical arena layout; the
///   guest runs one program per output column, all against the
///   registry snapshot captured before the first program runs.
/// - **Execute-v2 result payload:** `result_tag: u8`,
///   `value_count: u32 LE` (1 for scalar, `fn_count` for column),
///   `value_count` × f64 LE, `registry_version: u64 LE` (the
///   snapshot all programs in this request ran against).
pub const FORMAT_VERSION_V2: u8 = 2;
/// Fixed frame header size: magic(4) + version(1) + kind(1) + len(4).
pub const HEADER_BYTES: usize = 10;

/// Frame kind: execute request (client -> server).
pub const KIND_EXECUTE: u8 = 1;
/// Frame kind: execute result (server -> client).
pub const KIND_EXECUTE_RESULT: u8 = 2;
/// Frame kind: error (server -> client).
pub const KIND_ERROR: u8 = 3;
/// Frame kind: execute-v2 request (client -> server, version 2 only).
pub const KIND_EXECUTE_V2: u8 = 4;
/// Frame kind: execute-v2 result (server -> client, version 2 only).
pub const KIND_EXECUTE_RESULT_V2: u8 = 5;

/// V2 result tag: one program, one scalar out.
pub const RESULT_SCALAR: u8 = 1;
/// V2 result tag: one output column value per program, in order.
pub const RESULT_COLUMN: u8 = 2;
/// Hard cap on programs in one v2 request (a column's width).
pub const MAX_V2_PROGRAMS: usize = 64;
/// Hard cap on named arenas in one v2 request.
pub const MAX_V2_ARENAS: usize = 64;

/// Error code: the frame is malformed (bad magic, inconsistent
/// lengths, truncated payload).
pub const ERR_MALFORMED: u32 = 1;
/// Error code: format version other than `FORMAT_VERSION`.
pub const ERR_UNSUPPORTED_VERSION: u32 = 2;
/// Error code: no function with this `fn_id`.
pub const ERR_UNKNOWN_FUNCTION: u32 = 3;
/// Error code: frame length does not match the function's arenas.
pub const ERR_FRAME_LENGTH: u32 = 4;
/// Error code: the guest failed the execute, or produced a
/// non-finite result.
pub const ERR_EXECUTE_FAILED: u32 = 5;
/// Error code: frame kind this lane does not define.
pub const ERR_UNKNOWN_KIND: u32 = 6;
/// Error code (v2): the named arenas do not match the function's
/// arena schema (unknown, missing or duplicate arena name, or —
/// for a column request — programs whose arena layouts differ).
pub const ERR_ARENA_SCHEMA: u32 = 7;

/// Hard cap on one frame's payload, in bytes (16 MiB — the same cap
/// the JSON lane puts on a request line, issue #2, and for the same
/// reason: a peer must not be able to force unbounded buffering).
/// 16 MiB of payload is ~2M f64 frame elements, far beyond any
/// registered function's frame. A header announcing more than this
/// is unrecoverable framing: the connection is closed (ADR-007 §3).
pub const MAX_BINARY_PAYLOAD_BYTES: usize = 16 * 1024 * 1024;

/// Assemble a complete frame (header + payload).
pub fn encode_frame(kind: u8, payload: &[u8]) -> Vec<u8> {
    encode_frame_version(FORMAT_VERSION, kind, payload)
}

/// Assemble a complete frame at an explicit format version.
pub fn encode_frame_version(version: u8, kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(HEADER_BYTES + payload.len());
    frame.extend_from_slice(&MAGIC);
    frame.push(version);
    frame.push(kind);
    frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    frame.extend_from_slice(payload);
    frame
}

fn error_frame(code: u32, message: &str) -> Vec<u8> {
    error_frame_version(FORMAT_VERSION, code, message)
}

fn error_frame_version(version: u8, code: u32, message: &str) -> Vec<u8> {
    let mut payload = Vec::with_capacity(4 + message.len());
    payload.extend_from_slice(&code.to_le_bytes());
    payload.extend_from_slice(message.as_bytes());
    encode_frame_version(version, KIND_ERROR, &payload)
}

/// Handle ONE complete frame against the host and produce the
/// complete response frame. Never panics and never errors out: every
/// failure is an error frame, so the caller can always answer and
/// keep the channel open (the oversized-length case is intercepted
/// by the stream layer before this is called — see `serve`).
pub fn handle_frame(host: &Host, frame: &[u8]) -> Vec<u8> {
    if frame.len() < HEADER_BYTES {
        return error_frame(ERR_MALFORMED, "frame is shorter than the 10-byte header");
    }
    if frame[0..4] != MAGIC {
        return error_frame(ERR_MALFORMED, "bad frame magic (expected RULB)");
    }
    let version = frame[4];
    if version != FORMAT_VERSION && version != FORMAT_VERSION_V2 {
        return error_frame(
            ERR_UNSUPPORTED_VERSION,
            &format!(
                "unsupported binary format version {version} (this build speaks {FORMAT_VERSION} and {FORMAT_VERSION_V2})"
            ),
        );
    }
    let kind = frame[5];
    let payload_len = u32::from_le_bytes(frame[6..10].try_into().unwrap()) as usize;
    if payload_len > MAX_BINARY_PAYLOAD_BYTES {
        return error_frame(ERR_MALFORMED, "payload length exceeds the 16 MiB cap");
    }
    if frame.len() - HEADER_BYTES != payload_len {
        return error_frame(
            ERR_MALFORMED,
            "payload length in header does not match the frame size",
        );
    }
    let payload = &frame[HEADER_BYTES..];
    match (version, kind) {
        (FORMAT_VERSION, KIND_EXECUTE) => {}
        (FORMAT_VERSION_V2, KIND_EXECUTE_V2) => return handle_frame_v2(host, payload),
        (FORMAT_VERSION, KIND_EXECUTE_V2) | (FORMAT_VERSION_V2, KIND_EXECUTE) => {
            return error_frame_version(
                version,
                ERR_MALFORMED,
                &format!("frame kind {kind} does not belong to format version {version}"),
            );
        }
        _ => {
            return error_frame_version(
                version,
                ERR_UNKNOWN_KIND,
                &format!("unknown frame kind {kind}"),
            );
        }
    }
    if payload.len() < 8 {
        return error_frame(ERR_MALFORMED, "execute payload is shorter than 8 bytes");
    }
    let fn_id = u32::from_le_bytes(payload[0..4].try_into().unwrap());
    let frame_len = u32::from_le_bytes(payload[4..8].try_into().unwrap()) as usize;
    let expected = 8usize.checked_add(frame_len.saturating_mul(8));
    if expected != Some(payload.len()) {
        return error_frame(
            ERR_MALFORMED,
            "execute payload length does not match its frame_len field",
        );
    }
    let mut frame_values = Vec::with_capacity(frame_len);
    for chunk in payload[8..].as_chunks::<8>().0 {
        frame_values.push(f64::from_le_bytes(*chunk));
    }
    match host.execute(fn_id, &frame_values) {
        Ok(outcome) if !outcome.result.is_finite() => error_frame(
            ERR_EXECUTE_FAILED,
            "execute failed: program produced a non-finite result (inf or NaN)",
        ),
        Ok(outcome) => {
            let mut payload = Vec::with_capacity(16);
            payload.extend_from_slice(&outcome.result.to_le_bytes());
            payload.extend_from_slice(&outcome.registry_version.to_le_bytes());
            encode_frame(KIND_EXECUTE_RESULT, &payload)
        }
        Err(HostError::UnknownFunction(id)) => {
            error_frame(ERR_UNKNOWN_FUNCTION, &format!("unknown fn_id {id}"))
        }
        Err(HostError::FrameLength {
            fn_id,
            expected,
            got,
        }) => error_frame(
            ERR_FRAME_LENGTH,
            &format!("fn_id {fn_id} expects {expected} f64 inputs, got {got}"),
        ),
        Err(e) => error_frame(ERR_EXECUTE_FAILED, &format!("execute failed: {e}")),
    }
}

/// A bounds-checked cursor over a v2 payload. Every short read is a
/// malformed-frame error, never a panic.
struct V2Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> V2Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        let end = self
            .pos
            .checked_add(n)
            .filter(|&e| e <= self.bytes.len())
            .ok_or("v2 payload is truncated")?;
        let out = &self.bytes[self.pos..end];
        self.pos = end;
        Ok(out)
    }
    fn u8(&mut self) -> Result<u8, String> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16, String> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap()))
    }
    fn u32(&mut self) -> Result<u32, String> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn f64s(&mut self, n: usize) -> Result<Vec<f64>, String> {
        let bytes = self.take(n.checked_mul(8).ok_or("v2 column is too large")?)?;
        Ok(bytes
            .as_chunks::<8>()
            .0
            .iter()
            .map(|c| f64::from_le_bytes(*c))
            .collect())
    }
}

/// A parsed v2 execute request: (result tag, fn_ids, named arenas).
type ParsedV2 = (u8, Vec<u32>, Vec<(String, Vec<f64>)>);

/// Handle ONE v2 execute payload (issue #12). Same contract as v1:
/// every failure is an error frame (at version 2) and the channel
/// stays open. Big O: O(total input elements) to assemble the flat
/// frame + O(programs × per-program execute cost) to run a column;
/// arena-name resolution is O(arenas) hash lookups.
fn handle_frame_v2(host: &Host, payload: &[u8]) -> Vec<u8> {
    let err = |code: u32, message: &str| error_frame_version(FORMAT_VERSION_V2, code, message);
    let mut r = V2Reader {
        bytes: payload,
        pos: 0,
    };
    let parsed = (|| -> Result<ParsedV2, (u32, String)> {
        let malformed = |m: &str| (ERR_MALFORMED, m.to_string());
        let tag = r.u8().map_err(|m| malformed(&m))?;
        if tag != RESULT_SCALAR && tag != RESULT_COLUMN {
            return Err(malformed("v2 result tag must be 1 (scalar) or 2 (column)"));
        }
        let fn_count = r.u32().map_err(|m| malformed(&m))? as usize;
        if fn_count == 0 || fn_count > MAX_V2_PROGRAMS {
            return Err(malformed("v2 fn_count must be in 1..=64"));
        }
        if tag == RESULT_SCALAR && fn_count != 1 {
            return Err(malformed("a scalar v2 request names exactly one fn_id"));
        }
        let mut fn_ids = Vec::with_capacity(fn_count);
        for _ in 0..fn_count {
            fn_ids.push(r.u32().map_err(|m| malformed(&m))?);
        }
        let arena_count = r.u32().map_err(|m| malformed(&m))? as usize;
        if arena_count > MAX_V2_ARENAS {
            return Err(malformed("v2 arena_count exceeds the cap of 64"));
        }
        let mut arenas: Vec<(String, Vec<f64>)> = Vec::with_capacity(arena_count);
        for _ in 0..arena_count {
            let name_len = r.u16().map_err(|m| malformed(&m))? as usize;
            let name_bytes = r.take(name_len).map_err(|m| malformed(&m))?;
            let name = String::from_utf8(name_bytes.to_vec())
                .map_err(|_| malformed("v2 arena name is not valid UTF-8"))?;
            let col_len = r.u32().map_err(|m| malformed(&m))? as usize;
            let col = r.f64s(col_len).map_err(|m| malformed(&m))?;
            arenas.push((name, col));
        }
        if r.pos != payload.len() {
            return Err(malformed("v2 payload has trailing bytes"));
        }
        Ok((tag, fn_ids, arenas))
    })();
    let (tag, fn_ids, named) = match parsed {
        Ok(v) => v,
        Err((code, message)) => return err(code, &message),
    };

    // Resolve every program first: all must exist and — for a
    // column — share the first program's arena layout exactly.
    let mut layouts = Vec::with_capacity(fn_ids.len());
    for &fn_id in &fn_ids {
        let Some(meta) = host.meta(fn_id) else {
            return err(ERR_UNKNOWN_FUNCTION, &format!("unknown fn_id {fn_id}"));
        };
        layouts.push(meta.arenas.clone());
    }
    let layout = layouts[0].clone();
    if layouts.iter().any(|l| *l != layout) {
        return err(
            ERR_ARENA_SCHEMA,
            "all programs in a v2 column request must share the same arena layout",
        );
    }

    // Assemble the flat v1 frame in schema order, selecting columns
    // BY NAME: request order is irrelevant, the name set must match
    // the schema exactly (no missing, unknown or duplicate names).
    let by_name: std::collections::HashMap<&str, &[f64]> = named
        .iter()
        .map(|(n, c)| (n.as_str(), c.as_slice()))
        .collect();
    if by_name.len() != named.len() {
        return err(ERR_ARENA_SCHEMA, "v2 request repeats an arena name");
    }
    let mut frame: Vec<f64> = Vec::with_capacity(layout.iter().map(|a| a.len).sum());
    for arena in &layout {
        let Some(col) = by_name.get(arena.name.as_str()) else {
            return err(
                ERR_ARENA_SCHEMA,
                &format!("v2 request is missing arena `{}`", arena.name),
            );
        };
        if col.len() != arena.len {
            return err(
                ERR_FRAME_LENGTH,
                &format!(
                    "arena `{}` expects {} f64 inputs, got {}",
                    arena.name,
                    arena.len,
                    col.len()
                ),
            );
        }
        frame.extend_from_slice(col);
    }
    if by_name.len() != layout.len() {
        return err(
            ERR_ARENA_SCHEMA,
            "v2 request names an arena the function does not have",
        );
    }

    // Snapshot semantics: capture the registry version BEFORE the
    // first program runs; every output column runs against it.
    let registry_version = host.registry_version();
    let mut values = Vec::with_capacity(fn_ids.len());
    for &fn_id in &fn_ids {
        match host.execute(fn_id, &frame) {
            Ok(outcome) if !outcome.result.is_finite() => {
                return err(
                    ERR_EXECUTE_FAILED,
                    "execute failed: program produced a non-finite result (inf or NaN)",
                );
            }
            Ok(outcome) => values.push(outcome.result),
            Err(HostError::UnknownFunction(id)) => {
                return err(ERR_UNKNOWN_FUNCTION, &format!("unknown fn_id {id}"));
            }
            Err(HostError::FrameLength { expected, got, .. }) => {
                return err(
                    ERR_FRAME_LENGTH,
                    &format!("fn_id {fn_id} expects {expected} f64 inputs, got {got}"),
                );
            }
            Err(e) => return err(ERR_EXECUTE_FAILED, &format!("execute failed: {e}")),
        }
    }
    let mut out = Vec::with_capacity(1 + 4 + values.len() * 8 + 8);
    out.push(tag);
    out.extend_from_slice(&(values.len() as u32).to_le_bytes());
    for v in &values {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out.extend_from_slice(&registry_version.to_le_bytes());
    encode_frame_version(FORMAT_VERSION_V2, KIND_EXECUTE_RESULT_V2, &out)
}

/// Serve the binary lane on `listener` until the listener fails:
/// one thread per connection (issue #16) over the shared pooled
/// host, each connection's frames served in order. Per-connection
/// failures (EOF, reset, an oversized length announcement) end
/// only that connection.
pub fn serve(host: Host, listener: TcpListener) -> std::io::Result<()> {
    let host = std::sync::Arc::new(host);
    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let host = std::sync::Arc::clone(&host);
                std::thread::spawn(move || {
                    let _ = serve_connection(&host, stream);
                });
            }
            Err(_) => continue,
        }
    }
    Ok(())
}

fn serve_connection(host: &Host, mut stream: TcpStream) -> std::io::Result<()> {
    loop {
        let mut header = [0u8; HEADER_BYTES];
        match stream.read_exact(&mut header) {
            Ok(()) => {}
            // Clean EOF between frames and a mid-header EOF both end
            // the connection; neither is a server error.
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(e) => return Err(e),
        }
        let payload_len = u32::from_le_bytes(header[6..10].try_into().unwrap()) as usize;
        if payload_len > MAX_BINARY_PAYLOAD_BYTES {
            // Unrecoverable framing (ADR-007 §3): close THIS
            // connection without answering; the server keeps serving.
            return Ok(());
        }
        let mut payload = vec![0u8; payload_len];
        match stream.read_exact(&mut payload) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(e) => return Err(e),
        }
        let mut frame = Vec::with_capacity(HEADER_BYTES + payload_len);
        frame.extend_from_slice(&header);
        frame.extend_from_slice(&payload);
        let response = handle_frame(host, &frame);
        stream.write_all(&response)?;
        stream.flush()?;
    }
}

/// A successful binary-lane execute, as decoded by `BinaryClient`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BinaryOutcome {
    pub result: f64,
    pub registry_version: u64,
}

/// A successful frame-v2 execute (issue #12): the result tag that
/// was requested, the values (1 for scalar, one per program for
/// column) and the registry snapshot version they all ran against.
#[derive(Clone, Debug, PartialEq)]
pub struct BinaryV2Outcome {
    pub result_tag: u8,
    pub values: Vec<f64>,
    pub registry_version: u64,
}

/// Client-side binary-lane failure: local transport/protocol
/// problems vs a structured error frame from the server.
#[derive(Debug)]
pub enum BinaryError {
    Io(std::io::Error),
    Protocol(String),
    Server { code: u32, message: String },
}

impl fmt::Display for BinaryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BinaryError::Io(e) => write!(f, "binary lane I/O error: {e}"),
            BinaryError::Protocol(m) => write!(f, "binary lane protocol error: {m}"),
            BinaryError::Server { code, message } => {
                write!(f, "binary lane server error (code {code}): {message}")
            }
        }
    }
}

impl std::error::Error for BinaryError {}

impl From<std::io::Error> for BinaryError {
    fn from(e: std::io::Error) -> Self {
        BinaryError::Io(e)
    }
}

/// A synchronous binary-lane client over one TCP connection. Used
/// by the bench and the integration tests; it is the checked-in
/// client the protocol is verified against (no mock).
pub struct BinaryClient {
    stream: TcpStream,
}

impl BinaryClient {
    pub fn connect(addr: std::net::SocketAddr) -> Result<BinaryClient, BinaryError> {
        Ok(BinaryClient {
            stream: TcpStream::connect(addr)?,
        })
    }

    /// Execute `fn_id` over `frame` and decode the result.
    pub fn execute(&mut self, fn_id: u32, frame: &[f64]) -> Result<BinaryOutcome, BinaryError> {
        let mut payload = Vec::with_capacity(8 + frame.len() * 8);
        payload.extend_from_slice(&fn_id.to_le_bytes());
        payload.extend_from_slice(&(frame.len() as u32).to_le_bytes());
        for v in frame {
            payload.extend_from_slice(&v.to_le_bytes());
        }
        let (kind, payload) = self.raw_exchange(&encode_frame(KIND_EXECUTE, &payload))?;
        match kind {
            KIND_EXECUTE_RESULT => {
                if payload.len() != 16 {
                    return Err(BinaryError::Protocol(format!(
                        "result payload is {} bytes, expected 16",
                        payload.len()
                    )));
                }
                Ok(BinaryOutcome {
                    result: f64::from_le_bytes(payload[0..8].try_into().unwrap()),
                    registry_version: u64::from_le_bytes(payload[8..16].try_into().unwrap()),
                })
            }
            KIND_ERROR => Err(parse_error_payload(&payload)),
            other => Err(BinaryError::Protocol(format!(
                "unexpected response frame kind {other}"
            ))),
        }
    }

    /// Execute a frame-v2 request (issue #12): named arenas in,
    /// a scalar or a column of results out. `tag` is
    /// `RESULT_SCALAR` (exactly one `fn_id`) or `RESULT_COLUMN`
    /// (one output value per `fn_id`, in order).
    pub fn execute_v2(
        &mut self,
        tag: u8,
        fn_ids: &[u32],
        arenas: &[(&str, &[f64])],
    ) -> Result<BinaryV2Outcome, BinaryError> {
        let mut payload = Vec::new();
        payload.push(tag);
        payload.extend_from_slice(&(fn_ids.len() as u32).to_le_bytes());
        for id in fn_ids {
            payload.extend_from_slice(&id.to_le_bytes());
        }
        payload.extend_from_slice(&(arenas.len() as u32).to_le_bytes());
        for (name, col) in arenas {
            payload.extend_from_slice(&(name.len() as u16).to_le_bytes());
            payload.extend_from_slice(name.as_bytes());
            payload.extend_from_slice(&(col.len() as u32).to_le_bytes());
            for v in *col {
                payload.extend_from_slice(&v.to_le_bytes());
            }
        }
        let frame = encode_frame_version(FORMAT_VERSION_V2, KIND_EXECUTE_V2, &payload);
        let (kind, payload) = self.raw_exchange(&frame)?;
        match kind {
            KIND_EXECUTE_RESULT_V2 => {
                if payload.len() < 13 {
                    return Err(BinaryError::Protocol(format!(
                        "v2 result payload is {} bytes, expected at least 13",
                        payload.len()
                    )));
                }
                let count = u32::from_le_bytes(payload[1..5].try_into().unwrap()) as usize;
                if payload.len() != 5 + count * 8 + 8 {
                    return Err(BinaryError::Protocol(
                        "v2 result payload length does not match its value count".into(),
                    ));
                }
                let values = payload[5..5 + count * 8]
                    .as_chunks::<8>()
                    .0
                    .iter()
                    .map(|c| f64::from_le_bytes(*c))
                    .collect();
                Ok(BinaryV2Outcome {
                    result_tag: payload[0],
                    values,
                    registry_version: u64::from_le_bytes(
                        payload[5 + count * 8..].try_into().unwrap(),
                    ),
                })
            }
            KIND_ERROR => Err(parse_error_payload(&payload)),
            other => Err(BinaryError::Protocol(format!(
                "unexpected response frame kind {other}"
            ))),
        }
    }

    /// Send one raw frame exactly as given and read one raw response
    /// frame, returning `(kind, payload)`. Tests use this to put
    /// deliberately malformed frames on the wire.
    pub fn raw_exchange(&mut self, frame: &[u8]) -> Result<(u8, Vec<u8>), BinaryError> {
        self.stream.write_all(frame)?;
        self.stream.flush()?;
        let mut header = [0u8; HEADER_BYTES];
        self.stream.read_exact(&mut header)?;
        if header[0..4] != MAGIC {
            return Err(BinaryError::Protocol("response frame has bad magic".into()));
        }
        let payload_len = u32::from_le_bytes(header[6..10].try_into().unwrap()) as usize;
        if payload_len > MAX_BINARY_PAYLOAD_BYTES {
            return Err(BinaryError::Protocol(
                "response payload exceeds the cap".into(),
            ));
        }
        let mut payload = vec![0u8; payload_len];
        self.stream.read_exact(&mut payload)?;
        Ok((header[5], payload))
    }
}

fn parse_error_payload(payload: &[u8]) -> BinaryError {
    if payload.len() < 4 {
        return BinaryError::Protocol("error payload is shorter than 4 bytes".into());
    }
    let code = u32::from_le_bytes(payload[0..4].try_into().unwrap());
    let message = String::from_utf8_lossy(&payload[4..]).into_owned();
    BinaryError::Server { code, message }
}
