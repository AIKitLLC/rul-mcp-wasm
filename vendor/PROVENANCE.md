# Vendored dependency provenance

## `vendor/rul` — the `rul` library crate

| Field | Value |
|---|---|
| Upstream project | Rul — The Rul Programming Language For AI/SI Agents |
| Upstream repo | https://github.com/rul-lang/rul |
| Source used | AIKitLLC fork (`AIKitLLC/rul`), local checkout `rul-upstream/rul-fork` |
| Branch | `ci/wasm-verify` |
| **Pinned commit** | **`b5a7353cf93a54f58b8c9de93813b78d03fe97ce`** |
| Vendored on | 2026-12-10 |
| Crate version | `rul 1.2.0` |
| License | MIT OR Apache-2.0 (`vendor/rul/LICENSE-MIT`, `vendor/rul/LICENSE-APACHE`, `vendor/rul/NOTICE` retained) |

Why this commit: it includes PR #74 (commit `9e8b92a`) making the rul
library compile for `wasm32-unknown-unknown` (clock abstraction + cfg
fallbacks). Pristine upstream rul does NOT compile for wasm32 (Tier-0
OS surface in `engine.rs`), so the guest cannot be built from an
unpatched upstream release.

### What was copied (and what was not)

Copied from the fork checkout at the pinned commit:

- `src/` — the full library source tree, **except** `src/bin/`
  (the `rul` / `rul-bench` / `rul-mcp` binaries are not vendored;
  the vendored `Cargo.toml` drops the `[[bin]]` targets and
  `default-run`, and adds an empty `[workspace]` table so the crate
  builds purely as a path dependency).
- `stdlib/` — all 11 `.rls` modules; the library embeds them at
  compile time via `include_str!` (see `src/mcp_catalog.rs`).
- `docs/rul_isa_card_v1.md` — also embedded via `include_str!`.
- `LICENSE-APACHE`, `LICENSE-MIT`, `NOTICE`, `README.md`.

Not copied: `target/`, `.git/`, `tests/`, `bench/`, `examples/`,
`perf/`, `assets/`, CI/installer files. (The `*_tests.rs` files
inside `src/` ARE part of the library source tree — they are
`#[cfg(test)]` modules of the lib — and are copied with it; they are
not compiled into release builds.)

Nothing in the vendored tree was modified: the library sources are
byte-identical to the pinned commit. The only authored files are
the trimmed `vendor/rul/Cargo.toml` (described above) and this
provenance file, which lives OUTSIDE the crate directory.

### Refresh procedure (moving to a newer rul rev)

1. Check out the desired commit in a rul fork clone; record the full
   hash (`git rev-parse HEAD`) and branch.
2. Delete `vendor/rul/` and re-copy exactly the set listed above
   from the new checkout; restore the trimmed `Cargo.toml` (keep the
   empty `[workspace]` table and the no-bins trimming; bump the
   version field if upstream changed it).
3. Update the pinned-commit row and the date in this file.
4. Re-run the full gates: `scripts/build-guest.sh`,
   `cargo test`, `cargo fmt --check`, and the bench
   (`cargo run --release -p rul-mcp-wasm --bin bench`); the
   guest-vs-native exact-equality tests are the tripwire — if they
   move, the refresh changed engine behaviour and must be reviewed
   before committing.
5. Commit the refresh as its own commit naming the old and new
   pinned hashes.
