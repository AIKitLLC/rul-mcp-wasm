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
/// The only frame format version this build speaks.
pub const FORMAT_VERSION: u8 = 1;
/// Fixed frame header size: magic(4) + version(1) + kind(1) + len(4).
pub const HEADER_BYTES: usize = 10;

/// Frame kind: execute request (client -> server).
pub const KIND_EXECUTE: u8 = 1;
/// Frame kind: execute result (server -> client).
pub const KIND_EXECUTE_RESULT: u8 = 2;
/// Frame kind: error (server -> client).
pub const KIND_ERROR: u8 = 3;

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

/// Hard cap on one frame's payload, in bytes (16 MiB — the same cap
/// the JSON lane puts on a request line, issue #2, and for the same
/// reason: a peer must not be able to force unbounded buffering).
/// 16 MiB of payload is ~2M f64 frame elements, far beyond any
/// registered function's frame. A header announcing more than this
/// is unrecoverable framing: the connection is closed (ADR-007 §3).
pub const MAX_BINARY_PAYLOAD_BYTES: usize = 16 * 1024 * 1024;

/// Assemble a complete frame (header + payload).
pub fn encode_frame(kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(HEADER_BYTES + payload.len());
    frame.extend_from_slice(&MAGIC);
    frame.push(FORMAT_VERSION);
    frame.push(kind);
    frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    frame.extend_from_slice(payload);
    frame
}

fn error_frame(code: u32, message: &str) -> Vec<u8> {
    let mut payload = Vec::with_capacity(4 + message.len());
    payload.extend_from_slice(&code.to_le_bytes());
    payload.extend_from_slice(message.as_bytes());
    encode_frame(KIND_ERROR, &payload)
}

/// Handle ONE complete frame against the host and produce the
/// complete response frame. Never panics and never errors out: every
/// failure is an error frame, so the caller can always answer and
/// keep the channel open (the oversized-length case is intercepted
/// by the stream layer before this is called — see `serve`).
pub fn handle_frame(host: &mut Host, frame: &[u8]) -> Vec<u8> {
    if frame.len() < HEADER_BYTES {
        return error_frame(ERR_MALFORMED, "frame is shorter than the 10-byte header");
    }
    if frame[0..4] != MAGIC {
        return error_frame(ERR_MALFORMED, "bad frame magic (expected RULB)");
    }
    let version = frame[4];
    if version != FORMAT_VERSION {
        return error_frame(
            ERR_UNSUPPORTED_VERSION,
            &format!(
                "unsupported binary format version {version} (this build speaks {FORMAT_VERSION})"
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
    if kind != KIND_EXECUTE {
        return error_frame(ERR_UNKNOWN_KIND, &format!("unknown frame kind {kind}"));
    }
    let payload = &frame[HEADER_BYTES..];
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

/// Serve the binary lane on `listener` until the listener fails:
/// accept connections one at a time and serve each connection's
/// frames in order. Per-connection failures (EOF, reset, an
/// oversized length announcement) end only that connection.
pub fn serve(mut host: Host, listener: TcpListener) -> std::io::Result<()> {
    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let _ = serve_connection(&mut host, stream);
            }
            Err(_) => continue,
        }
    }
    Ok(())
}

fn serve_connection(host: &mut Host, mut stream: TcpStream) -> std::io::Result<()> {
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
