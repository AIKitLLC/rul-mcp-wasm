# Vendored dependency provenance

## `vendor/rul` — the `rul` library crate

| Field | Value |
|---|---|
| Upstream project | Rul — The Rul Programming Language For AI/SI Agents |
| Upstream repo | https://github.com/rul-lang/rul |
| Source used | Official upstream `rul-lang/rul` `main` |
| Branch | `main` |
| **Pinned commit** | **`8cbb4f446a695b0d4310beebbb5e6b20b84698a2`** |
| Vendored on | 2027-01-01 |
| Crate version | `rul 1.3.4` |
| License | MIT OR Apache-2.0 (`vendor/rul/LICENSE-MIT`, `vendor/rul/LICENSE-APACHE`, `vendor/rul/NOTICE` retained) |

Why this commit: the official `v1.3.4` release. It adds bit-identical conditional sums with and without a zone map (PR #154), fused `>=`/`<=`/`<` predicates in Tier 2 (PR #132) and faster `stdlib/json_tape.rul` hot paths (PR #146) on top of v1.3.3. Includes upstream `wasm32-unknown-unknown` support (PR #74), `.rul` + `.rl` standardization (PRs #94–#96), O(N) SSA peephole optimizer (PR #90), CAP_NONE codecs (`hex`, `base64`, `sha256`, PR #88), the immutable `VerifiedProgram` verify-once handle (PR #93/#97) enabling zero per-call re-verification inside `guest_execute`, multi-column NaN-aware `ArenaZoneMap` pruning (PR #99), segmented group-by over sorted keys with `-0.0`/NaN polish (`stdlib/group_by.rul`, PR #101/#105), pair-emitting hash join & constant-set membership (PR #107/#113), opt-in per-tile Bloom filters for `CmpEq` pruning (PR #108), transpiler import/export name preservation (PR #110), and OpenSSL TLS error-queue draining (`bf422e18`).

### What was copied (and what was not)

Copied from upstream rul at the pinned commit:

- `src/` — the full library source tree, **except** `src/bin/`
  (the `rul` / `rul-bench` / `rul-mcp` binaries are not vendored;
  the vendored `Cargo.toml` drops the `[[bin]]` targets and
  `default-run`, and adds an empty `[workspace]` table so the crate
  builds purely as a path dependency).
- `stdlib/` — all 17 `.rul` modules; the library embeds them at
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

1. Check out the desired commit in an upstream rul clone; record the full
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
