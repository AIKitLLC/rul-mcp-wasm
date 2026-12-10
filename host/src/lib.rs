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
        }
    }
}

impl std::error::Error for HostError {}

#[derive(Clone, Debug)]
pub struct FunctionMeta {
    pub fn_id: u32,
    pub name: String,
    pub description: String,
    pub tags: Vec<String>,
    pub source: String,
    /// Total f64 elements the program's arenas expect.
    pub frame_len: usize,
}

#[derive(Clone, Debug)]
pub struct SearchHit {
    pub fn_id: u32,
    pub name: String,
    pub description: String,
    pub score: f32,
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
}

impl Host {
    /// Load a guest `.wasm` module and instantiate it under wasmtime
    /// (Cranelift JIT) with fuel metering on and a hard memory cap.
    /// The guest imports nothing, so instantiation needs no linker.
    pub fn load_guest(wasm: &[u8]) -> Result<Host, HostError> {
        let mut config = Config::new();
        config.consume_fuel(true);
        let engine = Engine::new(&config).map_err(runtime_error)?;
        let module = Module::new(&engine, wasm).map_err(runtime_error)?;
        let mut store = Store::new(
            &engine,
            HostState {
                limits: GuestLimits,
            },
        );
        store.limiter(|state| &mut state.limits);
        let instance = wasmtime::Instance::new(&mut store, &module, &[]).map_err(runtime_error)?;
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
        })
    }

    /// Convenience loader reading the guest module from a file path.
    pub fn load_guest_file(path: &std::path::Path) -> Result<Host, HostError> {
        let bytes = std::fs::read(path)
            .map_err(|e| HostError::Runtime(format!("read guest {}: {e}", path.display())))?;
        Host::load_guest(&bytes)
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
            source: source.to_string(),
            frame_len: frame_len as usize,
        });
        self.embeddings.push(embedding);
        self.token_hashes.push(hashes);
        self.by_id.insert(fn_id, self.registry.len() - 1);
        self.next_id += 1;
        self.registry_version += 1;
        Ok(fn_id)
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
