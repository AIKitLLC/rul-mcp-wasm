//! Issue #20 gate-as-tool: `docs/PROTOCOL.md` stays in lockstep
//! with the implementation.
//!
//! The doc is the protocol's single shape reference, so it is
//! checked like code:
//!
//! - every tool name constant of the crate appears in the doc;
//! - every method name of the JSON-RPC surface appears in the doc;
//! - every JSON-RPC error code used anywhere in `mcp/src` appears
//!   in the doc — the codes are EXTRACTED from the source, so
//!   adding a code to the code without documenting it fails here;
//! - and the reverse: every `-32xxx` code the doc mentions is one
//!   the code actually uses, so the doc cannot invent codes either.
//!
//! If this test fails because you intentionally changed the
//! surface, update docs/PROTOCOL.md in the same commit — that is
//! the point of the gate.

use std::collections::BTreeSet;
use std::path::PathBuf;

use rul_mcp_wasm::{
    TOOL_EXECUTE, TOOL_EXECUTE_BATCH, TOOL_REGISTER, TOOL_SEARCH, TOOL_STATS, TOOL_UNREGISTER,
};

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .canonicalize()
        .expect("repo root resolves")
}

fn read(path: PathBuf) -> String {
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

/// Extract every `-32xxx` JSON-RPC-style error code from a text.
fn extract_error_codes(text: &str) -> BTreeSet<String> {
    let bytes = text.as_bytes();
    let mut codes = BTreeSet::new();
    for i in 0..bytes.len().saturating_sub(5) {
        if bytes[i] == b'-'
            && bytes[i + 1] == b'3'
            && bytes[i + 2] == b'2'
            && bytes[i + 3].is_ascii_digit()
            && bytes[i + 4].is_ascii_digit()
            && bytes[i + 5].is_ascii_digit()
        {
            codes.insert(text[i..i + 6].to_string());
        }
    }
    codes
}

fn collect_rs_files(dir: &PathBuf, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("read mcp/src") {
        let path = entry.expect("dir entry").path();
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

#[test]
fn protocol_doc_covers_every_tool_method_and_error_code() {
    let root = repo_root();
    let doc = read(root.join("docs/PROTOCOL.md"));

    for tool in [
        TOOL_SEARCH,
        TOOL_EXECUTE,
        TOOL_EXECUTE_BATCH,
        TOOL_REGISTER,
        TOOL_UNREGISTER,
        TOOL_STATS,
    ] {
        assert!(
            doc.contains(tool),
            "docs/PROTOCOL.md must document tool {tool}"
        );
    }

    for method in [
        "initialize",
        "server/discover",
        "tools/list",
        "tools/call",
        "ping",
        "notifications/initialized",
    ] {
        assert!(
            doc.contains(method),
            "docs/PROTOCOL.md must document method {method}"
        );
    }

    // Every error code the code uses must be documented.
    let mut files = Vec::new();
    collect_rs_files(&root.join("mcp/src"), &mut files);
    assert!(!files.is_empty(), "source scan found no files");
    let mut code_set = BTreeSet::new();
    for file in &files {
        code_set.extend(extract_error_codes(&read(file.clone())));
    }
    // The known floor: the five codes the server has always used.
    // (If one of these ever disappears from the code, this floor is
    // the reminder to update the doc's story deliberately.)
    for known in ["-32700", "-32600", "-32601", "-32602", "-32022"] {
        assert!(
            code_set.contains(known),
            "expected error code {known} in mcp/src, found {code_set:?}"
        );
    }
    for code in &code_set {
        assert!(
            doc.contains(code.as_str()),
            "error code {code} is used in mcp/src but missing from docs/PROTOCOL.md"
        );
    }

    // And the doc must not invent codes the code does not use.
    for code in extract_error_codes(&doc) {
        assert!(
            code_set.contains(&code),
            "docs/PROTOCOL.md mentions error code {code} that mcp/src never uses"
        );
    }
}
