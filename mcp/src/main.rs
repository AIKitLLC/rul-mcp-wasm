//! Stdio shell for the rul-mcp-wasm MCP server.
//!
//! Usage: `rul-mcp-wasm [--guest <path-to-rul_mcp_guest.wasm>]`
//! The guest path falls back to $RUL_MCP_GUEST_WASM, then to the
//! workspace build output `target/wasm32-unknown-unknown/release/
//! rul_mcp_guest.wasm` relative to the current directory.

use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use rul_mcp_host::Host;
use rul_mcp_wasm::{register_samples, Server};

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

fn run() -> Result<(), String> {
    let path = guest_path();
    let mut host = Host::load_guest_file(&path).map_err(|e| e.to_string())?;
    register_samples(&mut host);
    let mut server = Server::new(host);

    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    for line in stdin.lock().lines() {
        let line = line.map_err(|e| e.to_string())?;
        if line.trim().is_empty() {
            continue;
        }
        if let Some(response) = server.handle_line(&line) {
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
