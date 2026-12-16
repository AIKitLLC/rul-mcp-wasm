#!/usr/bin/env python3
"""release_check.py — gate-as-tool for release engineering (issues #17/#18).

A gate only counts when it is a runnable tool (Tony, 2026-12-10). This
script is the Phase-1 probe AND the permanent gate for the release
surface of rul-mcp-wasm. It checks, from the repo root:

  1. CHANGELOG.md exists and carries a `## [<version>]` section for the
     current crate version.
  2. Version consistency: mcp/src/lib.rs SERVER_VERSION ==
     mcp/Cargo.toml version == server.json version == CHANGELOG heading.
  3. server.json (MCP Registry manifest, issue #17) is valid JSON with
     the 2025-12-11 registry schema URL, the GitHub-namespace name
     io.github.AIKitLLC/rul-mcp-wasm, a <=100-char description, and the
     canonical repository URL. Since the v0.1.0 release is published, a
     packages entry is required; an mcpb entry must carry its real
     fileSha256 (never a placeholder), its version must equal the crate
     version, and its identifier must be that version's release-asset URL.
  4. .github/workflows/release.yml exists, triggers on v* tags, and
     packages via tools/package_release.sh with SHA-256 checksums.
  5. tools/package_release.sh exists and is executable.

Exit 0 = PASS, 1 = FAIL. Every check prints its own PASS/FAIL line.
Big O: O(repo files touched) — a handful of small text reads.
"""

import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
FAILURES = []


def check(name, ok, detail=""):
    print(f"{'PASS' if ok else 'FAIL'}  {name}" + (f" — {detail}" if detail else ""))
    if not ok:
        FAILURES.append(name)


def read(rel):
    p = ROOT / rel
    return p.read_text(encoding="utf-8") if p.is_file() else None


# --- crate / server version -------------------------------------------------
mcp_toml = read("mcp/Cargo.toml") or ""
m = re.search(r'^version\s*=\s*"([^"]+)"', mcp_toml, re.M)
crate_version = m.group(1) if m else None
check("mcp/Cargo.toml version readable", crate_version is not None, str(crate_version))

lib_rs = read("mcp/src/lib.rs") or ""
m = re.search(r'SERVER_VERSION:\s*&str\s*=\s*"([^"]+)"', lib_rs)
server_version = m.group(1) if m else None
check(
    "SERVER_VERSION == crate version",
    server_version is not None and server_version == crate_version,
    f"SERVER_VERSION={server_version} crate={crate_version}",
)

# --- CHANGELOG ---------------------------------------------------------------
changelog = read("CHANGELOG.md")
check("CHANGELOG.md exists", changelog is not None)
if changelog is not None and crate_version:
    check(
        f"CHANGELOG has a [{crate_version}] section",
        re.search(rf"^## \[{re.escape(crate_version)}\]", changelog, re.M) is not None,
    )

# --- server.json (issue #17) --------------------------------------------------
raw = read("server.json")
check("server.json exists", raw is not None)
manifest = None
if raw is not None:
    try:
        manifest = json.loads(raw)
        check("server.json is valid JSON", True)
    except json.JSONDecodeError as e:
        check("server.json is valid JSON", False, str(e))
if manifest is not None:
    check(
        "server.json $schema is the 2025-12-11 registry schema",
        manifest.get("$schema")
        == "https://static.modelcontextprotocol.io/schemas/2025-12-11/server.schema.json",
        str(manifest.get("$schema")),
    )
    check(
        "server.json name is the GitHub namespace",
        manifest.get("name") == "io.github.AIKitLLC/rul-mcp-wasm",
        str(manifest.get("name")),
    )
    desc = manifest.get("description") or ""
    check("server.json description is 1..100 chars", 1 <= len(desc) <= 100, f"{len(desc)} chars")
    check(
        "server.json version == crate version",
        manifest.get("version") == crate_version,
        f"manifest={manifest.get('version')} crate={crate_version}",
    )
    repo = (manifest.get("repository") or {}).get("url")
    check(
        "server.json repository.url is canonical",
        repo == "https://github.com/AIKitLLC/rul-mcp-wasm",
        str(repo),
    )
    packages = manifest.get("packages") or []
    check(
        "server.json has a packages entry (v0.1.0 release is published, issue #17)",
        len(packages) >= 1,
        f"{len(packages)} entries",
    )
    for pkg in packages:
        ok = all(k in pkg for k in ("registryType", "identifier", "transport"))
        sha = pkg.get("fileSha256")
        if sha is not None:
            ok = ok and re.fullmatch(r"[a-f0-9]{64}", sha) is not None and set(sha) != {"0"}
        check("server.json package entry well-formed, no placeholder sha", ok, str(pkg.get("identifier")))
        if pkg.get("registryType") == "mcpb":
            # MCPB packages: fileSha256 is required by the registry schema,
            # and the identifier must be the release-asset URL of the
            # version this manifest declares (issue #17, finalized once the
            # v0.1.0 GitHub Release existed — sha from the release API).
            check(
                "mcpb package carries a fileSha256",
                sha is not None and re.fullmatch(r"[a-f0-9]{64}", sha) is not None,
            )
            check(
                "mcpb package version == crate version",
                pkg.get("version") == crate_version,
                f"package={pkg.get('version')} crate={crate_version}",
            )
            check(
                "mcpb identifier is the v<version> release asset URL",
                pkg.get("identifier")
                == "https://github.com/AIKitLLC/rul-mcp-wasm/releases/download/"
                f"v{crate_version}/rul-mcp-wasm.mcpb",
                str(pkg.get("identifier")),
            )
            check(
                "mcpb transport is stdio",
                (pkg.get("transport") or {}).get("type") == "stdio",
                str(pkg.get("transport")),
            )

# --- release workflow + packaging tool ---------------------------------------
wf = read(".github/workflows/release.yml")
check(".github/workflows/release.yml exists", wf is not None)
if wf is not None:
    check("release workflow triggers on v* tags", "v*" in wf)
    check("release workflow uses tools/package_release.sh", "package_release.sh" in wf)
    check("release workflow handles SHA-256 checksums", "SHA256SUMS" in wf or "sha256" in wf.lower())

pkg = ROOT / "tools" / "package_release.sh"
check("tools/package_release.sh exists", pkg.is_file())
if pkg.is_file():
    import os

    check("tools/package_release.sh is executable", os.access(pkg, os.X_OK))

print()
if FAILURES:
    print(f"RELEASE CHECK: FAIL ({len(FAILURES)} failing: {', '.join(FAILURES)})")
    sys.exit(1)
print("RELEASE CHECK: PASS")
