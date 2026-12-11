//! rul-mcp host library.
//!
//! Owns everything that must live OUTSIDE the WASM sandbox:
//!
//! - the WASM runtime (wasmtime, JIT) and the instantiated rul guest,
//! - the function registry: `fn_id: u32` -> metadata (name, description,
//!   tags, `.rls` source, expected frame length),
//! - **SEARCH**: a deterministic two-signal lexical ranker over name +
//!   description + tags + source tokens — exact token match first,
//!   lexical-hashing embedding cosine as tiebreak, exact nearest-k.
//!   No external embedding model, no dependencies.
//! - **EXECUTE**: writes the flat f64 frame into guest memory, calls
//!   the guest by `fn_id`, reads the scalar result back.
//!
//! Admission control is verify-once: a function enters the registry
//! only after the guest has assembled it, passed the CAP_NONE gate and
//! verified it (see the guest crate). The host assigns `fn_id`s
//! (monotonic, never reused) and bumps `registry_version` on every
//! successful mutation — registration and unregistration (issue #5);
//! execute results carry that version so callers can detect registry
//! changes.
//!
//! # Persistence (issue #6, ADR-005)
//!
//! The registry is in-memory by default. When the operator points
//! the host at a snapshot file (`Host::set_snapshot_path`, wired to
//! `--registry-file` in the server binary), every successful
//! mutation rewrites the snapshot atomically — write to a temp file
//! in the same directory, fsync, rename over the old snapshot, fsync
//! the directory — so a `kill -9` mid-write leaves either the old or
//! the new snapshot, never a torn one. On startup the binary loads
//! the snapshot and restores it: every program goes back through the
//! guest's assemble + CAP_NONE + verify-once admission gate (disk
//! bytes are never trusted), and `fn_id`s, `next_id` and
//! `registry_version` are restored exactly, so handles survive
//! restarts. A snapshot that fails to parse, fails validation, or
//! contains a program the guest now rejects aborts the restore (and
//! the server's startup) instead of silently serving a partial or
//! empty registry.
//!
//! # Precompile cache (issue #7, ADR-006)
//!
//! Cranelift-compiling the guest costs ~1–2.25 s per process on the
//! bench VM (Slice 3). `Host::load_guest_file` therefore caches the
//! compiled module (`Engine::precompile_module`) in a cache
//! directory, keyed by an FNV-1a hash of the guest `.wasm` bytes +
//! the wasmtime version + the target — a rebuilt guest hashes
//! differently, so a stale artifact is never even opened. A cache
//! hit deserializes the artifact instead of compiling; a miss (or a
//! corrupt/incompatible artifact — deserialize validates it) falls
//! back to compiling from the `.wasm` and repopulates the cache
//! atomically. The cache is an optimization only: populating it is
//! best-effort and can never fail a load. It is ON by default and
//! opt-out via `RUL_MCP_PRECOMPILE_CACHE_DIR=off` (any other value
//! names the cache directory; unset uses a per-user temp dir).
//! `Host::load_guest` (in-memory bytes) never touches the cache.

use std::collections::HashMap;
use std::fmt;

use wasmtime::{Config, Engine, Memory, Module, ResourceLimiter, Store, TypedFunc};

/// Embedding dimension for the lexical-hashing SEARCH index.
pub const EMBED_DIM: usize = 128;
/// Fuel granted to one guest register call. Fuel is set (not topped
/// up) before every register/execute call — the same refill policy as
/// the wasmi build. Fuel UNITS are runtime-defined and not comparable
/// across runtimes (wasmtime ≈ 1 unit per executed instruction);
/// 500M was re-validated against the wasmtime build by the test suite
/// and the 1,000-function bench registration (ADR-003).
pub const REGISTER_FUEL: u64 = 500_000_000;
/// Fuel granted to one guest execute call.
pub const EXECUTE_FUEL: u64 = 500_000_000;
/// Hard cap on guest linear memory (256 MiB).
pub const MAX_GUEST_MEMORY: usize = 256 * 1024 * 1024;

/// Map a wasmtime error to `HostError::Runtime`, naming the trap when
/// the error is one. `Error::to_string` on a trap that carries a
/// backtrace can render as only the backtrace preamble, hiding the
/// actual cause (e.g. "all fuel consumed by WebAssembly") from
/// callers — the limit tests (issue #3) assert on that cause.
fn runtime_error(e: wasmtime::Error) -> HostError {
    match e.downcast_ref::<wasmtime::Trap>() {
        Some(trap) => HostError::Runtime(format!("wasm trap: {trap}")),
        None => HostError::Runtime(e.to_string()),
    }
}

/// Offset the guest returns from `guest_alloc` when the host memory
/// cap refused the scratch growth (the guest's `ALLOC_REFUSED`).
const ALLOC_REFUSED: u32 = u32::MAX;

#[derive(Debug)]
pub enum HostError {
    Runtime(String),
    /// Guest registration rejection; `code` is the guest's code.
    RegisterRejected {
        code: i32,
        reason: &'static str,
    },
    UnknownFunction(u32),
    FrameLength {
        fn_id: u32,
        expected: usize,
        got: usize,
    },
    /// Guest execution failure; `code` is the guest's last-error code.
    ExecuteFailed {
        code: i32,
    },
    /// Snapshot save/load/restore failure (issue #6). Restore
    /// failures abort startup: the server must never silently serve
    /// a partial or empty registry in place of the persisted one.
    Persistence(String),
}

impl fmt::Display for HostError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HostError::Runtime(m) => write!(f, "wasm runtime error: {m}"),
            HostError::RegisterRejected { code, reason } => {
                write!(f, "guest rejected registration (code {code}): {reason}")
            }
            HostError::UnknownFunction(id) => write!(f, "unknown fn_id {id}"),
            HostError::FrameLength {
                fn_id,
                expected,
                got,
            } => {
                write!(f, "fn_id {fn_id} expects {expected} f64 inputs, got {got}")
            }
            HostError::ExecuteFailed { code } => write!(f, "guest execute failed (code {code})"),
            HostError::Persistence(m) => write!(f, "registry persistence error: {m}"),
        }
    }
}

impl std::error::Error for HostError {}

/// One named input arena of a program (issue #12, ADR-010). Arena
/// names are derived from the program's arena declarations in
/// order — `arena0`, `arena1`, ... — because the `.rls` arena syntax
/// (`arena <idx> len=<n> lane=...`) carries an index, not a name.
/// Frame v2 clients address columns by these names; the flat v1
/// frame is the concatenation of the arenas in this order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArenaMeta {
    pub name: String,
    /// f64 elements in this arena's column.
    pub len: usize,
}

/// Parse the arena layout out of a `.rls` source: one `ArenaMeta`
/// per `arena <idx> len=<n>` declaration, ordered by arena index.
/// A source with no parseable arena lines yields an empty layout
/// (the guest's verifier is the authority on program validity; this
/// is metadata extraction only). Big O: O(source lines).
fn parse_arenas(source: &str) -> Vec<ArenaMeta> {
    let mut found: Vec<(usize, usize)> = Vec::new();
    for line in source.lines() {
        let mut parts = line.split_whitespace();
        if parts.next() != Some("arena") {
            continue;
        }
        let Some(Ok(index)) = parts.next().map(str::parse::<usize>) else {
            continue;
        };
        let len = parts.find_map(|p| p.strip_prefix("len=")?.parse::<usize>().ok());
        if let Some(len) = len {
            found.push((index, len));
        }
    }
    found.sort_unstable();
    found.dedup();
    found
        .into_iter()
        .map(|(index, len)| ArenaMeta {
            name: format!("arena{index}"),
            len,
        })
        .collect()
}

#[derive(Clone, Debug)]
pub struct FunctionMeta {
    pub fn_id: u32,
    pub name: String,
    pub description: String,
    pub tags: Vec<String>,
    pub source: String,
    /// Total f64 elements the program's arenas expect.
    pub frame_len: usize,
    /// The program's named arena layout (issue #12): the flat frame
    /// is these arenas concatenated, in this order. Every program's
    /// result type is `scalar` — the rul kernel returns exactly one
    /// scalar per program; column results are a frame-layer
    /// composition of several programs (ADR-010).
    pub arenas: Vec<ArenaMeta>,
}

/// One function's persisted state (issue #6): everything needed to
/// re-admit the program through the guest on restore. `frame_len`
/// is deliberately NOT persisted — it is recomputed by the guest's
/// admission path on restore, so a tampered snapshot cannot smuggle
/// in a frame shape the verifier never saw.
#[derive(Clone, Debug, PartialEq)]
pub struct SnapshotEntry {
    pub fn_id: u32,
    pub name: String,
    pub description: String,
    pub tags: Vec<String>,
    pub source: String,
}

/// A whole-registry snapshot (issue #6, ADR-005): the entries plus
/// the two counters that make handles meaningful across restarts —
/// `next_id` (so a post-restore registration can never reuse a
/// retired id) and `registry_version` (so clients comparing versions
/// across a restart see continuity, not a reset).
#[derive(Clone, Debug, PartialEq)]
pub struct RegistrySnapshot {
    pub registry_version: u64,
    pub next_id: u32,
    pub functions: Vec<SnapshotEntry>,
}

/// Snapshot file format version written by `Host::save_snapshot`.
/// A file carrying any other version is rejected at load.
pub const SNAPSHOT_FORMAT: u64 = 1;

#[derive(Clone, Debug)]
pub struct SearchHit {
    pub fn_id: u32,
    pub name: String,
    pub description: String,
    pub score: f32,
    /// Arena/result schema for this function (issue #12): the named
    /// arenas a frame-v2 client must supply, in flat-frame order.
    pub arenas: Vec<ArenaMeta>,
}

#[derive(Clone, Copy, Debug)]
pub struct ExecuteOutcome {
    pub fn_id: u32,
    pub result: f64,
    pub registry_version: u64,
}

/// Resource limits enforced on the guest store (wasmtime
/// `ResourceLimiter`; replaces the wasmi `StoreLimits` of Slice 1 —
/// same envelope, see ADR-003): linear memory may never grow past
/// `MAX_GUEST_MEMORY`, and the store holds at most one instance with
/// one memory. Table bounds are generous-but-finite: the guest's
/// single indirect-function table is all that ever exists.
struct GuestLimits;

impl ResourceLimiter for GuestLimits {
    fn memory_growing(
        &mut self,
        _current: usize,
        desired: usize,
        _maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        Ok(desired <= MAX_GUEST_MEMORY)
    }

    fn table_growing(
        &mut self,
        _current: usize,
        desired: usize,
        _maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        Ok(desired <= MAX_TABLE_ELEMENTS)
    }

    fn instances(&self) -> usize {
        1
    }

    fn tables(&self) -> usize {
        10
    }

    fn memories(&self) -> usize {
        1
    }
}

/// Hard cap on elements in any single guest table.
pub const MAX_TABLE_ELEMENTS: usize = 1_000_000;

struct HostState {
    limits: GuestLimits,
}

/// The host: one instantiated guest + the registry + the search index.
pub struct Host {
    store: Store<HostState>,
    memory: Memory,
    alloc: TypedFunc<u32, u32>,
    register_fn: TypedFunc<(u32, u32), i32>,
    unregister_fn: TypedFunc<u32, i32>,
    execute_fn: TypedFunc<(u32, u32), f64>,
    last_error_fn: TypedFunc<(), i32>,
    frame_len_fn: TypedFunc<u32, i32>,
    registry: Vec<FunctionMeta>,
    embeddings: Vec<[f32; EMBED_DIM]>,
    /// Sorted, deduped FNV-1a hashes of each function's search-text
    /// tokens — the exact-match signal for SEARCH ranking.
    token_hashes: Vec<Vec<u64>>,
    by_id: HashMap<u32, usize>,
    next_id: u32,
    registry_version: u64,
    /// Snapshot file for registry persistence (issue #6). `None`
    /// (the default) keeps the registry purely in-memory, exactly
    /// the pre-#6 behavior; `Some` makes every successful mutation
    /// rewrite the snapshot atomically.
    snapshot_path: Option<std::path::PathBuf>,
}

impl Host {
    /// Load a guest `.wasm` module and instantiate it under wasmtime
    /// (Cranelift JIT) with fuel metering on and a hard memory cap.
    /// The guest imports nothing, so instantiation needs no linker.
    /// This in-memory path always compiles and never touches the
    /// precompile cache (issue #7).
    pub fn load_guest(wasm: &[u8]) -> Result<Host, HostError> {
        let engine = Self::new_engine()?;
        let module = Module::new(&engine, wasm).map_err(runtime_error)?;
        Self::instantiate(&engine, &module)
    }

    /// The one engine configuration every load path shares. The
    /// precompile cache's artifacts are only valid for THIS config —
    /// wasmtime's deserialize checks compatibility and errors out on
    /// a mismatch, which the cache loader treats as a miss.
    fn new_engine() -> Result<Engine, HostError> {
        let mut config = Config::new();
        config.consume_fuel(true);
        Engine::new(&config).map_err(runtime_error)
    }

    /// Instantiate a compiled module and wire up the guest exports.
    fn instantiate(engine: &Engine, module: &Module) -> Result<Host, HostError> {
        let mut store = Store::new(
            engine,
            HostState {
                limits: GuestLimits,
            },
        );
        store.limiter(|state| &mut state.limits);
        let instance = wasmtime::Instance::new(&mut store, module, &[]).map_err(runtime_error)?;
        let memory = instance
            .get_memory(&mut store, "memory")
            .ok_or_else(|| HostError::Runtime("guest exports no memory".into()))?;
        let lookup = |e: wasmtime::Error| HostError::Runtime(format!("guest export lookup: {e}"));
        let alloc: TypedFunc<u32, u32> = instance
            .get_typed_func(&mut store, "guest_alloc")
            .map_err(lookup)?;
        let register_fn: TypedFunc<(u32, u32), i32> = instance
            .get_typed_func(&mut store, "guest_register")
            .map_err(lookup)?;
        let unregister_fn: TypedFunc<u32, i32> = instance
            .get_typed_func(&mut store, "guest_unregister")
            .map_err(lookup)?;
        let execute_fn: TypedFunc<(u32, u32), f64> = instance
            .get_typed_func(&mut store, "guest_execute")
            .map_err(lookup)?;
        let last_error_fn: TypedFunc<(), i32> = instance
            .get_typed_func(&mut store, "guest_last_error")
            .map_err(lookup)?;
        let frame_len_fn: TypedFunc<u32, i32> = instance
            .get_typed_func(&mut store, "guest_frame_len")
            .map_err(lookup)?;
        Ok(Host {
            alloc,
            register_fn,
            unregister_fn,
            execute_fn,
            last_error_fn,
            frame_len_fn,
            store,
            memory,
            registry: Vec::new(),
            embeddings: Vec::new(),
            token_hashes: Vec::new(),
            by_id: HashMap::new(),
            next_id: 0,
            registry_version: 0,
            snapshot_path: None,
        })
    }

    /// Convenience loader reading the guest module from a file path.
    /// Uses the precompile cache (issue #7): the cache directory is
    /// `$RUL_MCP_PRECOMPILE_CACHE_DIR` when set (`off` or empty
    /// disables the cache), otherwise a per-user temp directory.
    pub fn load_guest_file(path: &std::path::Path) -> Result<Host, HostError> {
        Self::load_guest_file_with_cache(path, precompile_cache_dir().as_deref())
    }

    /// `load_guest_file` with an explicit cache directory (`None` =
    /// cache disabled, always compile). On a cache hit the compiled
    /// artifact is deserialized; on a miss, a corrupt artifact, or a
    /// deserialize error the guest is compiled from its `.wasm`
    /// bytes and the cache is repopulated. Cache population is
    /// best-effort: it can never fail the load.
    pub fn load_guest_file_with_cache(
        path: &std::path::Path,
        cache_dir: Option<&std::path::Path>,
    ) -> Result<Host, HostError> {
        let bytes = std::fs::read(path)
            .map_err(|e| HostError::Runtime(format!("read guest {}: {e}", path.display())))?;
        let engine = Self::new_engine()?;
        let artifact_path = cache_dir.map(|dir| dir.join(precompile_cache_key(&bytes)));
        if let Some(artifact) = &artifact_path {
            if let Ok(compiled) = std::fs::read(artifact) {
                // SAFETY: `compiled` comes from our own cache dir and
                // was produced by `Engine::precompile_module` under a
                // file name keyed by the hash of THESE guest bytes +
                // wasmtime version + target. `Module::deserialize`
                // validates the artifact's compatibility with this
                // engine (version + config) and errors on anything
                // malformed; every error path falls back to compiling
                // the trusted `.wasm`. The cache dir is operator-
                // controlled — the same trust domain as the guest
                // file itself (ADR-006).
                if let Ok(module) = unsafe { Module::deserialize(&engine, &compiled) } {
                    return Self::instantiate(&engine, &module);
                }
            }
        }
        let module = Module::new(&engine, &bytes).map_err(runtime_error)?;
        if let Some(artifact) = &artifact_path {
            if let Ok(compiled) = engine.precompile_module(&bytes) {
                let _ = write_cache_artifact(artifact, &compiled);
            }
        }
        Self::instantiate(&engine, &module)
    }

    pub fn registry_version(&self) -> u64 {
        self.registry_version
    }

    pub fn function_count(&self) -> usize {
        self.registry.len()
    }

    pub fn meta(&self, fn_id: u32) -> Option<&FunctionMeta> {
        self.by_id.get(&fn_id).map(|&i| &self.registry[i])
    }

    /// Write bytes into the guest scratch buffer, returning its offset.
    fn write_scratch(&mut self, bytes: &[u8]) -> Result<u32, HostError> {
        let ptr = self
            .alloc
            .call(&mut self.store, bytes.len() as u32)
            .map_err(runtime_error)?;
        if ptr == ALLOC_REFUSED {
            // The guest refused the growth without trapping (by
            // design): the requested buffer would push guest memory
            // past MAX_GUEST_MEMORY and the limiter said no.
            return Err(HostError::Runtime(format!(
                "guest refused a {}-byte scratch allocation: \
                 memory cap of {} bytes would be exceeded",
                bytes.len(),
                MAX_GUEST_MEMORY
            )));
        }
        self.memory
            .write(&mut self.store, ptr as usize, bytes)
            .map_err(|e| HostError::Runtime(format!("guest memory write: {e}")))?;
        Ok(ptr)
    }

    /// Register a function: the guest assembles + capability-gates +
    /// verifies the `.rls` source (verify-once). Only on guest success
    /// does the host assign the `fn_id`, index the metadata for SEARCH
    /// and bump the registry version.
    pub fn register_function(
        &mut self,
        name: &str,
        description: &str,
        tags: &[&str],
        source: &str,
    ) -> Result<u32, HostError> {
        let fn_id = self.next_id;
        self.register_admitted(fn_id, name, description, tags, source)?;
        self.next_id += 1;
        self.registry_version += 1;
        self.persist_snapshot()?;
        Ok(fn_id)
    }

    /// The admission half of registration, shared by
    /// `register_function` (fresh id from `next_id`) and snapshot
    /// restore (issue #6: the id comes from the snapshot and must be
    /// preserved exactly). Runs the guest's verify-once path and, on
    /// success, indexes the metadata for SEARCH. Does NOT touch
    /// `next_id` / `registry_version` and does NOT persist — the
    /// caller owns the bookkeeping.
    fn register_admitted(
        &mut self,
        fn_id: u32,
        name: &str,
        description: &str,
        tags: &[&str],
        source: &str,
    ) -> Result<(), HostError> {
        // Fuel must be topped up BEFORE any guest call (a fresh store
        // has zero fuel, and even guest_alloc does real work).
        self.store.set_fuel(REGISTER_FUEL).map_err(runtime_error)?;
        self.write_scratch(source.as_bytes())?;
        let code = self
            .register_fn
            .call(&mut self.store, (fn_id, source.len() as u32))
            .map_err(runtime_error)?;
        if code != 0 {
            let reason = match code {
                1 => "assemble error (invalid .rls source)",
                2 => "capability rejected (program is not CAP_NONE / carries FFI)",
                3 => "verifier rejected the program",
                4 => "fn_id already registered in guest",
                _ => "unknown guest rejection",
            };
            return Err(HostError::RegisterRejected { code, reason });
        }
        let frame_len = self
            .frame_len_fn
            .call(&mut self.store, fn_id)
            .map_err(runtime_error)?;
        if frame_len < 0 {
            return Err(HostError::Runtime(
                "guest lost the program it just registered".into(),
            ));
        }
        let tags: Vec<String> = tags.iter().map(|t| t.to_string()).collect();
        let text = search_text(name, description, &tags, source);
        let embedding = embed(&text);
        let mut hashes: Vec<u64> = tokens(&text).map(fnv1a).collect();
        hashes.sort_unstable();
        hashes.dedup();
        self.registry.push(FunctionMeta {
            fn_id,
            name: name.to_string(),
            description: description.to_string(),
            tags,
            arenas: parse_arenas(source),
            source: source.to_string(),
            frame_len: frame_len as usize,
        });
        self.embeddings.push(embedding);
        self.token_hashes.push(hashes);
        self.by_id.insert(fn_id, self.registry.len() - 1);
        Ok(())
    }

    /// Unregister a function (issue #5): drop the program from the
    /// guest cache and from the host registry + SEARCH index, and
    /// bump the registry version. The `fn_id` is retired forever —
    /// `next_id` never goes backwards, so a later registration can
    /// never reuse it within this registry epoch and a stale handle
    /// fails with `UnknownFunction` instead of landing on a different
    /// program. Big O: O(N) in registry size (vector removal plus the
    /// `by_id` rebuild); unregistration is a rare administrative
    /// operation, so no attempt is made to make it sublinear.
    pub fn unregister_function(&mut self, fn_id: u32) -> Result<(), HostError> {
        let index = *self
            .by_id
            .get(&fn_id)
            .ok_or(HostError::UnknownFunction(fn_id))?;
        // Guest first: if the guest refuses, host state stays untouched.
        self.store.set_fuel(REGISTER_FUEL).map_err(runtime_error)?;
        let code = self
            .unregister_fn
            .call(&mut self.store, fn_id)
            .map_err(runtime_error)?;
        if code != 0 {
            return Err(HostError::Runtime(format!(
                "guest lost fn_id {fn_id} the host registry still holds"
            )));
        }
        self.registry.remove(index);
        self.embeddings.remove(index);
        self.token_hashes.remove(index);
        self.by_id = self
            .registry
            .iter()
            .enumerate()
            .map(|(i, m)| (m.fn_id, i))
            .collect();
        self.registry_version += 1;
        self.persist_snapshot()?;
        Ok(())
    }

    // ---- Registry persistence (issue #6, ADR-005) ----

    /// Point this host at a snapshot file. From now on every
    /// successful register/unregister rewrites the snapshot
    /// atomically. Setting the path does not itself write anything —
    /// the server binary calls `save_snapshot` once at startup when
    /// it seeds a fresh registry (the startup samples), so the file
    /// exists before the first client mutation.
    pub fn set_snapshot_path(&mut self, path: std::path::PathBuf) {
        self.snapshot_path = Some(path);
    }

    pub fn snapshot_path(&self) -> Option<&std::path::Path> {
        self.snapshot_path.as_deref()
    }

    /// The registry's current state as a snapshot value: entries in
    /// registry order (ascending registration order; `fn_id`s are
    /// monotonic so this is also ascending id order, with gaps where
    /// functions were unregistered).
    pub fn snapshot(&self) -> RegistrySnapshot {
        RegistrySnapshot {
            registry_version: self.registry_version,
            next_id: self.next_id,
            functions: self
                .registry
                .iter()
                .map(|m| SnapshotEntry {
                    fn_id: m.fn_id,
                    name: m.name.clone(),
                    description: m.description.clone(),
                    tags: m.tags.clone(),
                    source: m.source.clone(),
                })
                .collect(),
        }
    }

    /// Rewrite the snapshot file atomically, if a path is set.
    /// No-op (Ok) when persistence is off. Big O: O(snapshot size)
    /// per mutation — mutations are rare administrative operations;
    /// EXECUTE/SEARCH never touch the disk.
    fn persist_snapshot(&self) -> Result<(), HostError> {
        let Some(path) = self.snapshot_path.clone() else {
            return Ok(());
        };
        write_snapshot_atomic(&path, &self.snapshot())
    }

    /// Explicitly write the current snapshot to the configured path
    /// (startup seeding; see `set_snapshot_path`).
    pub fn save_snapshot(&self) -> Result<(), HostError> {
        if self.snapshot_path.is_none() {
            return Err(HostError::Persistence(
                "save_snapshot called with no snapshot path set".into(),
            ));
        }
        self.persist_snapshot()
    }

    /// Load and validate a snapshot file. Validation is structural
    /// only (format version, field types, unique `fn_id`s, every
    /// `fn_id < next_id`); the programs themselves are re-verified
    /// by the guest in `restore_snapshot`, never trusted from disk.
    pub fn load_snapshot(path: &std::path::Path) -> Result<RegistrySnapshot, HostError> {
        let bytes = std::fs::read(path).map_err(|e| {
            HostError::Persistence(format!("read snapshot {}: {e}", path.display()))
        })?;
        parse_snapshot(&bytes)
            .map_err(|m| HostError::Persistence(format!("snapshot {}: {m}", path.display())))
    }

    /// Restore a snapshot into an EMPTY registry, re-verifying
    /// every program through the guest admission gate. Callers set
    /// the snapshot path only AFTER a successful restore (so a
    /// rollback can never overwrite the good file with partial
    /// state). On any
    /// failure the partially restored entries are rolled back (the
    /// guest copies are unregistered, host state reset), so a failed
    /// restore leaves the host exactly as empty as it started —
    /// callers must treat the error as fatal for startup rather than
    /// serve a half-restored registry. On success `fn_id`s,
    /// `next_id` and `registry_version` match the snapshot exactly.
    /// Big O: O(total source size) for the guest admission paths.
    pub fn restore_snapshot(&mut self, snap: &RegistrySnapshot) -> Result<(), HostError> {
        if !self.registry.is_empty() {
            return Err(HostError::Persistence(
                "restore requires an empty registry".into(),
            ));
        }
        let mut restored: Vec<u32> = Vec::with_capacity(snap.functions.len());
        let outcome = (|| {
            for entry in &snap.functions {
                if self.by_id.contains_key(&entry.fn_id) {
                    return Err(HostError::Persistence(format!(
                        "snapshot has duplicate fn_id {}",
                        entry.fn_id
                    )));
                }
                let tag_refs: Vec<&str> = entry.tags.iter().map(String::as_str).collect();
                self.register_admitted(
                    entry.fn_id,
                    &entry.name,
                    &entry.description,
                    &tag_refs,
                    &entry.source,
                )?;
                restored.push(entry.fn_id);
            }
            Ok(())
        })();
        if let Err(e) = outcome {
            // Roll back: drop every partially restored entry from
            // host + guest and reset the counters. Rollback failures
            // are secondary — the original error is the one callers
            // must see, and startup aborts either way.
            for fn_id in restored {
                let _ = self.unregister_function(fn_id);
            }
            self.next_id = 0;
            self.registry_version = 0;
            return Err(e);
        }
        self.next_id = snap.next_id;
        self.registry_version = snap.registry_version;
        Ok(())
    }

    /// SEARCH: exact nearest-k with a two-signal lexical ranker.
    /// Primary signal: the number of distinct query tokens present
    /// EXACTLY in the function's token set. Tiebreak: cosine over the
    /// lexical-hashing embeddings. (A pure hashed-embedding ranker was
    /// measured to misrank at 1,000 functions — bucket collisions let
    /// non-owners of a rare token outscore its owner; exact token
    /// match is the correct primary signal for function discovery, the
    /// embedding only orders the ties.) Deterministic: final ties
    /// break by ascending fn_id. Functions matching no query token and
    /// scoring 0 are not hits. The reported `score` is the cosine.
    pub fn search(&self, query: &str, k: usize) -> Vec<SearchHit> {
        let q = embed(query);
        let mut q_hashes: Vec<u64> = tokens(query).map(fnv1a).collect();
        q_hashes.sort_unstable();
        q_hashes.dedup();
        let mut scored: Vec<(usize, f32, u32)> = self
            .registry
            .iter()
            .zip(self.embeddings.iter())
            .zip(self.token_hashes.iter())
            .map(|((meta, emb), hashes)| {
                let matched = q_hashes
                    .iter()
                    .filter(|h| hashes.binary_search(h).is_ok())
                    .count();
                (matched, cosine(&q, emb), meta.fn_id)
            })
            .filter(|(matched, score, _)| *matched > 0 || *score > 0.0)
            .collect();
        scored.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.total_cmp(&a.1)).then(a.2.cmp(&b.2)));
        scored.truncate(k);
        scored
            .into_iter()
            .map(|(_, score, fn_id)| {
                let meta = self.meta(fn_id).expect("registry/index in sync");
                SearchHit {
                    fn_id,
                    name: meta.name.clone(),
                    description: meta.description.clone(),
                    score,
                    arenas: meta.arenas.clone(),
                }
            })
            .collect()
    }

    /// EXECUTE: run the function `fn_id` inside the WASM guest over the
    /// flat f64 frame. The frame is split across the program's arenas
    /// in arena order (lengths are baked into the program).
    pub fn execute(&mut self, fn_id: u32, frame: &[f64]) -> Result<ExecuteOutcome, HostError> {
        let meta = self.meta(fn_id).ok_or(HostError::UnknownFunction(fn_id))?;
        if frame.len() != meta.frame_len {
            return Err(HostError::FrameLength {
                fn_id,
                expected: meta.frame_len,
                got: frame.len(),
            });
        }
        let mut bytes = Vec::with_capacity(frame.len() * 8);
        for v in frame {
            bytes.extend_from_slice(&v.to_le_bytes());
        }
        self.store.set_fuel(EXECUTE_FUEL).map_err(runtime_error)?;
        self.write_scratch(&bytes)?;
        let result = self
            .execute_fn
            .call(&mut self.store, (fn_id, bytes.len() as u32))
            .map_err(runtime_error)?;
        let code = self
            .last_error_fn
            .call(&mut self.store, ())
            .map_err(runtime_error)?;
        if code != 0 {
            return Err(HostError::ExecuteFailed { code });
        }
        Ok(ExecuteOutcome {
            fn_id,
            result,
            registry_version: self.registry_version,
        })
    }
}

/// Serialize a snapshot to its on-disk JSON form.
fn snapshot_to_json(snap: &RegistrySnapshot) -> String {
    let functions: Vec<serde_json::Value> = snap
        .functions
        .iter()
        .map(|e| {
            serde_json::json!({
                "fn_id": e.fn_id,
                "name": e.name,
                "description": e.description,
                "tags": e.tags,
                "source": e.source,
            })
        })
        .collect();
    serde_json::json!({
        "format": SNAPSHOT_FORMAT,
        "registry_version": snap.registry_version,
        "next_id": snap.next_id,
        "functions": functions,
    })
    .to_string()
}

/// Parse + structurally validate snapshot bytes (see
/// `Host::load_snapshot`). Every check names what is wrong: a
/// corrupt snapshot is an operator-visible startup error, never a
/// silent empty registry.
fn parse_snapshot(bytes: &[u8]) -> Result<RegistrySnapshot, String> {
    let text = std::str::from_utf8(bytes).map_err(|_| "file is not valid UTF-8".to_string())?;
    let value: serde_json::Value =
        serde_json::from_str(text).map_err(|e| format!("file is not valid JSON: {e}"))?;
    let format = value
        .get("format")
        .and_then(serde_json::Value::as_u64)
        .ok_or("missing or non-integer `format`")?;
    if format != SNAPSHOT_FORMAT {
        return Err(format!(
            "unsupported snapshot format {format} (this build writes format {SNAPSHOT_FORMAT})"
        ));
    }
    let registry_version = value
        .get("registry_version")
        .and_then(serde_json::Value::as_u64)
        .ok_or("missing or non-integer `registry_version`")?;
    let next_id_raw = value
        .get("next_id")
        .and_then(serde_json::Value::as_u64)
        .ok_or("missing or non-integer `next_id`")?;
    let next_id =
        u32::try_from(next_id_raw).map_err(|_| "`next_id` is out of range".to_string())?;
    let items = value
        .get("functions")
        .and_then(serde_json::Value::as_array)
        .ok_or("missing or non-array `functions`")?;
    let mut functions = Vec::with_capacity(items.len());
    let mut seen = std::collections::HashSet::new();
    for (i, item) in items.iter().enumerate() {
        let at = |field: &str| format!("functions[{i}]: missing or mistyped `{field}`");
        let fn_id_raw = item
            .get("fn_id")
            .and_then(serde_json::Value::as_u64)
            .ok_or_else(|| at("fn_id"))?;
        let fn_id = u32::try_from(fn_id_raw).map_err(|_| at("fn_id"))?;
        if fn_id >= next_id {
            return Err(format!(
                "functions[{i}]: fn_id {fn_id} is not below next_id {next_id}"
            ));
        }
        if !seen.insert(fn_id) {
            return Err(format!("functions[{i}]: duplicate fn_id {fn_id}"));
        }
        let name = item
            .get("name")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| at("name"))?
            .to_string();
        let description = item
            .get("description")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| at("description"))?
            .to_string();
        let tags: Vec<String> = match item.get("tags") {
            None => Vec::new(),
            Some(serde_json::Value::Array(items)) => {
                let mut tags = Vec::with_capacity(items.len());
                for t in items {
                    tags.push(t.as_str().ok_or_else(|| at("tags"))?.to_string());
                }
                tags
            }
            Some(_) => return Err(at("tags")),
        };
        let source = item
            .get("source")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| at("source"))?
            .to_string();
        functions.push(SnapshotEntry {
            fn_id,
            name,
            description,
            tags,
            source,
        });
    }
    Ok(RegistrySnapshot {
        registry_version,
        next_id,
        functions,
    })
}

/// Environment variable controlling the precompile cache (issue #7).
pub const PRECOMPILE_CACHE_ENV: &str = "RUL_MCP_PRECOMPILE_CACHE_DIR";

/// Resolve the precompile cache directory from the environment:
/// unset → a per-user temp dir (cache ON); `off` or empty → `None`
/// (cache OFF, the opt-out); any other value → that directory.
fn precompile_cache_dir() -> Option<std::path::PathBuf> {
    match std::env::var(PRECOMPILE_CACHE_ENV) {
        Err(_) => Some(std::env::temp_dir().join("rul-mcp-wasm-precompile")),
        Ok(v) if v.is_empty() || v == "off" => None,
        Ok(v) => Some(std::path::PathBuf::from(v)),
    }
}

/// FNV-1a over raw bytes (the cache-key sibling of `fnv1a`, which
/// lowercases text tokens for SEARCH).
fn fnv1a_bytes(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Cache artifact file name for a guest module: a hash of the guest
/// `.wasm` bytes + the wasmtime version + the target, so a rebuilt
/// guest, a runtime upgrade, or a different target all key to a
/// DIFFERENT artifact — a stale one is never opened (issue #7 gate).
/// Keying is O(guest size), paid once per process, and replaces an
/// O(guest size) Cranelift compile that is ~100× more expensive.
fn precompile_cache_key(wasm: &[u8]) -> String {
    let mut h = fnv1a_bytes(wasm);
    for part in [
        wasmtime_environ::VERSION.as_bytes(),
        std::env::consts::ARCH.as_bytes(),
        std::env::consts::OS.as_bytes(),
    ] {
        for &b in part {
            h ^= b as u64;
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    format!("rul-guest-{}-{h:016x}.cwasm", wasm.len())
}

/// Write a precompile cache artifact atomically (temp file in the
/// same directory + rename, the #6 snapshot pattern), creating the
/// cache directory if needed. Concurrent writers can only ever
/// replace the artifact with an identical-keyed one; readers that
/// race a rename get either the old or the new bytes, both valid
/// for the same key, and any deserialize failure falls back to
/// compiling — so no locking is needed.
fn write_cache_artifact(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    let write = (|| -> std::io::Result<()> {
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, path)?;
        Ok(())
    })();
    if write.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    write
}

/// Write a snapshot so a crash mid-write can never tear the file
/// (issue #6 gate): serialize to a temp file in the SAME directory
/// (same filesystem, so the rename is atomic), fsync the temp file,
/// rename over the destination, then fsync the directory so the
/// rename itself is durable. A `kill -9` at any point leaves the
/// old snapshot, the new snapshot, or an orphaned temp file (which
/// the next write reuses and nothing ever reads) — never a torn
/// destination.
fn write_snapshot_atomic(path: &std::path::Path, snap: &RegistrySnapshot) -> Result<(), HostError> {
    use std::io::Write;
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    let bytes = snapshot_to_json(snap);
    let write = (|| -> std::io::Result<()> {
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(bytes.as_bytes())?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, path)?;
        // Fsync the directory so the rename survives a power loss,
        // not just a process kill.
        if let Some(dir) = path.parent() {
            if !dir.as_os_str().is_empty() {
                std::fs::File::open(dir)?.sync_all()?;
            }
        }
        Ok(())
    })();
    if let Err(e) = write {
        let _ = std::fs::remove_file(&tmp);
        return Err(HostError::Persistence(format!(
            "write snapshot {}: {e}",
            path.display()
        )));
    }
    Ok(())
}

fn search_text(name: &str, description: &str, tags: &[String], source: &str) -> String {
    let mut s = String::with_capacity(name.len() + description.len() + source.len() + 64);
    s.push_str(name);
    s.push(' ');
    s.push_str(description);
    for t in tags {
        s.push(' ');
        s.push_str(t);
    }
    s.push(' ');
    s.push_str(source);
    s
}

/// Tokenize into lowercase alphanumeric tokens.
fn tokens(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
}

/// FNV-1a over a token's lowercase bytes.
fn fnv1a(token: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in token.bytes() {
        h ^= b.to_ascii_lowercase() as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Deterministic lexical-hashing embedding: each token votes +/-1 in
/// one of EMBED_DIM buckets (bucket and sign from disjoint hash bits),
/// then the vector is L2-normalized. Same construction family as the
/// rulite code-graph index: no model, no deps, fully reproducible.
pub fn embed(text: &str) -> [f32; EMBED_DIM] {
    let mut v = [0f32; EMBED_DIM];
    for token in tokens(text) {
        let h = fnv1a(token);
        let bucket = (h % EMBED_DIM as u64) as usize;
        let sign = if (h >> 32) & 1 == 0 { 1.0 } else { -1.0 };
        v[bucket] += sign;
    }
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > 0.0 {
        for x in v.iter_mut() {
            *x /= norm;
        }
    }
    v
}

fn cosine(a: &[f32; EMBED_DIM], b: &[f32; EMBED_DIM]) -> f32 {
    a.iter().zip(b.iter()).map(|(x, y)| x * y).sum()
}
