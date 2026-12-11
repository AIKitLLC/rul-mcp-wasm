# PROTOCOL — rul-mcp-wasm wire reference

The complete protocol surface of the rul-mcp-wasm server, written
against the implementation (`mcp/src/lib.rs`, `mcp/src/http.rs`,
`host/src/lib.rs`). The gate test `mcp/tests/protocol_doc.rs`
asserts that every tool name and every JSON-RPC error code used in
`mcp/src` appears in this document — if you change the surface,
this file must change in the same commit or the gate goes red.

Background and rationale live in the ADRs (ADR-002 dual era,
ADR-004 registration gate, ADR-007/010 binary lane, ADR-008 HTTP,
ADR-011 host pool). This file is the *shape* reference, not the
*why*.

## Transports

- **stdio** (the server binary): one JSON-RPC message per line,
  both protocol eras. A line is capped at 16 MiB
  (`MAX_REQUEST_LINE_BYTES`); invalid UTF-8 lines are answered, not
  fatal (see Error codes).
- **Streamable HTTP** (`mcp/src/http.rs`, ADR-008): POST-only,
  modern era only, stateless. Transport checks (protocol-version
  header, routing headers, Origin, auth) run first; the body is
  then delegated verbatim to the same `handle_line` as stdio, so
  the JSON-RPC surface below is identical.
- **Binary lane** (`mcp/src/binary.rs`, ADR-007/010): a separate
  TCP-loopback channel for EXECUTE with length-prefixed frames and
  no JSON in the hot path. It is not JSON-RPC and has its own frame
  error space; see the module docs and ADR-007/ADR-010. SEARCH and
  everything else stay on the JSON lane.

## Protocol eras (ADR-002)

Two eras are spoken by the same server:

| Era | Version | How it starts |
| --- | --- | --- |
| Modern | `2026-07-28` | Stateless: no handshake. Any request may carry `params._meta` with `io.modelcontextprotocol/protocolVersion` and `io.modelcontextprotocol/clientCapabilities` (both required when either is present; `io.modelcontextprotocol/clientInfo` is SHOULD-send and never validated). |
| Legacy | `2025-06-18` | The `initialize` handshake. After a successful `initialize`, requests without modern `_meta` are legacy. |

Era selection per request: modern `_meta` always wins; otherwise
legacy only after a successful `initialize` on that connection;
otherwise modern (stateless is the default — a request carrying
neither `_meta` nor a prior `initialize` is answered in the modern
shape).

Result shaping is era-aware:

- **Modern** results carry `resultType: "complete"` and
  `_meta: {"io.modelcontextprotocol/serverInfo": {"name":
  "rul-mcp-wasm", "version": "0.1.0"}}`.
- **Legacy** results keep the exact pre-2026 shape: no `_meta`, no
  `resultType`. (`ttlMs`/`cacheScope` cache hints survive in both
  eras; legacy clients ignore unknown fields.)
- `initialize` results are always the legacy shape (below).

## Methods

Every method is a JSON-RPC 2.0 request object
`{"jsonrpc": "2.0", "id": <any>, "method": <name>, "params": {...}}`.
Notifications (any method starting `notifications/`, plus the bare
`initialized`) are never answered.

### `initialize` — legacy handshake

Request params: `{"protocolVersion": "2025-06-18", ...}` (client
fields other than `protocolVersion` are ignored; a missing
`protocolVersion` defaults to `2025-06-18`).

Success result (exact shape, no `_meta`):

```json
{"protocolVersion": "2025-06-18",
 "capabilities": {"tools": {}},
 "serverInfo": {"name": "rul-mcp-wasm", "version": "0.1.0"}}
```

An unsupported requested version is rejected with `-32602` and
`data: {"supported": ["2026-07-28", "2025-06-18"], "requested":
<version>}`. On success the connection is marked legacy-initialized
(the only per-connection protocol state; it gates legacy `ping`).

Cost: O(1).

### `server/discover` — modern discovery

No required params. Result (modern shape):

```json
{"resultType": "complete",
 "supportedVersions": ["2026-07-28", "2025-06-18"],
 "capabilities": {"tools": {}},
 "serverInfo": {"name": "rul-mcp-wasm", "version": "0.1.0"},
 "ttlMs": 3600000, "cacheScope": "public",
 "_meta": {"io.modelcontextprotocol/serverInfo": { "...": "..." }}}
```

Cost: O(1) — a constant document.

### `tools/list`

No required params. Result: `{"resultType": "complete", "tools":
[...], "ttlMs": 3600000, "cacheScope": "public"}` (legacy era:
same minus `resultType`/`_meta`). The list is constant for a given
server configuration: the four always-on meta-tools
(`functions.search`, `functions.execute`, `functions.execute_batch`,
`functions.stats`), plus `functions.register` /
`functions.unregister` when the operator started the server with
`--enable-register`. Each entry is `{"name", "description",
"inputSchema"}`.

Cost: O(1) — 4 or 6 constant entries.

### `tools/call`

Params: `{"name": <tool>, "arguments": {...}}`, plus optional
`_meta` (era keys, and `logLevel` — see Logging). The result of a
tool call is always:

```json
{"resultType": "complete",                       // modern era only
 "content": [{"type": "text", "text": "<payload>"}],
 "isError": false,
 "_meta": {"io.modelcontextprotocol/serverInfo": { "...": "..." }}}  // modern only
```

The payload is a JSON document carried as text (except plain-text
failure payloads, see Tool errors). A missing `params` is `-32602`;
an unknown `name` — including `functions.register` /
`functions.unregister` while registration is disabled — is `-32602`
(`unknown tool: <name>`).

Cost: the dispatch is O(1); the cost is the tool's own (below),
plus O(1) stats recording (see `functions.stats`).

### `ping`

Removed in the modern era: a modern `ping` is `-32601`. A legacy
`ping` after a successful `initialize` returns `{}`. A legacy
`ping` before `initialize` is `-32601`. Cost: O(1).

### Notifications

`notifications/initialized` and every other `notifications/*`
method are no-ops: no response is produced, in either era.

### Unknown methods

Any other method name is `-32601` (`method not found: <name>`).

## Tools

Agents never get one tool per function. They discover registered
rul functions through `functions.search` and invoke them by numeric
`fn_id` over a flat f64 frame.

### `functions.search`

Arguments: `{"query": string (required), "k": integer >= 1
(default 5)}`. A missing/non-string `query` is `-32602`.

Payload: `{"results": [{"fn_id", "name", "description", "score",
"arenas": [{"name", "len"}], "result": {"type": "scalar"}}]}` —
hits in rank order (exact token match first, cosine over the
lexical-hashing embeddings as tiebreak, `fn_id` ascending last).

Cost: O(R log R + R·D) for registry size R and embedding dimension
D = 128: every function is scored (its token-hash set is binary-
searched per query token, and a 128-dim cosine computed), then the
scored list is sorted and truncated to k. The constant factor is
the cosine: SEARCH is the one deliberately linear-scan operation,
chosen for exact deterministic ranking.

### `functions.execute`

Arguments: `{"fn_id": integer (required, must fit u32), "inputs":
[number] (required)}`. Validation failures are `-32602`: missing
or mistyped `fn_id`/`inputs`, a `fn_id` above u32 range (never
wrapped), non-number frame elements.

Success payload: `{"fn_id", "result": <f64>, "registry_version"}`.

Failures are tool errors (`isError: true`, payload text
`execute failed: <reason>`): unknown `fn_id`, wrong frame length,
a guest trap (fuel exhaustion, memory refusal inside the engine),
or a non-finite result (inf/NaN is reported, never serialized as
`null`).

Cost: O(F) to encode the frame (F = frame length) plus the guest
run itself — program-dependent, bounded by the per-call fuel
budget (`EXECUTE_FUEL` = 500M) and the 256 MiB guest memory cap.
Registry lookup is a O(1) hash-map hit; the guest is picked from
the pool round-robin in O(1); the guest clones the program out of
its cache per call, O(program size), so a trap can never poison
the store (issue #3).

### `functions.execute_batch`

Arguments: `{"calls": [{"fn_id", "inputs"}] (required, at most 64
items — `MAX_BATCH_CALLS`)}`. A missing/non-array `calls` or an
over-cap batch is a whole-request `-32602`; malformed ITEMS are
never whole-batch failures.

Payload: `{"results": [...], "registry_version"}` — one entry per
call, in request order, each either `{"fn_id", "result"}` or
`{"fn_id", "error"}` (the `fn_id` is echoed when the item carried
one, `null` when it had no usable `fn_id` field). All items run
against the registry snapshot at batch start; `registry_version`
is that snapshot, captured once and reported once. Per-item error
wording mirrors `functions.execute`, including the non-finite
rule.

Cost: O(sum of item costs) — each item costs exactly what a single
`functions.execute` costs; the 64-item cap bounds the worst case.

### `functions.register` / `functions.unregister` (gated)

Present ONLY when the operator enabled registration
(`--enable-register`); otherwise absent from `tools/list` and
answered `-32602` like any unknown tool (ADR-004).

`functions.register` arguments: `{"name": string (required,
non-empty), "description": string (default ""), "tags": [string]
(default []), "source": string (required)}` — validation failures
are `-32602`. The program passes the guest's same verify-once +
CAP_NONE admission gate as startup functions. Success payload:
`{"fn_id", "registry_version"}`; admission failures are tool
errors (`register failed: <reason>`). `fn_id`s are monotonic and
never reused.

`functions.unregister` arguments: `{"fn_id": integer (required,
must fit u32)}`. Success payload: `{"fn_id", "registry_version"}`.
Unknown ids are tool errors (`unregister failed: unknown fn_id
<N>`); the id is retired forever.

Both bump `registry_version` on success and on nothing else.

Cost: register is O(P·A + S) — the admission (parse + verify,
A) is replicated to all P pool guests, and the search text is
embedded in O(S) for source length S. Unregister is O(P + R):
removal is replicated to all P guests, and the registry vectors
shift in O(R) with the id index rebuilt in O(R).

### `functions.stats` (issue #20)

Host-side observability for the running server. **Decision
(recorded here): `functions.stats` is an always-on meta-tool** —
same availability as `functions.search` / `functions.execute`, NOT
gated by `--enable-register`. Rationale: observing a server must
not require enabling the mutation surface; stats are read-only
counters with no registry effect.

Arguments: none (any arguments are ignored).

Payload:

```json
{"latency_bucket_bounds_us": [100, 1000, 10000, 100000],
 "tools": [
   {"name": "functions.execute", "era": "modern",
    "count": 4, "error_count": 3, "trap_count": 1,
    "latency_buckets": [0, 3, 0, 0, 1]}]}
```

Counting rules (all pinned by `mcp/tests/stats.rs`):

- One entry per (tool, era) that has seen at least one call since
  process start; entries are sorted by (name, era). A fresh server
  returns `"tools": []`. Only `tools/call` dispatches are counted —
  `initialize`, `tools/list`, `server/discover`, `ping` are not
  tools and are not counted. Calls that never reach a known tool
  (missing params, unknown tool name) have no entry and are not
  counted.
- `count` is +1 per dispatched call. `error_count` is +1 per
  failed call: a `-32602` answer, or a tool result with
  `isError: true`. `trap_count` is the subset of errors where the
  guest itself trapped (`HostError::Runtime` from a wasmtime trap:
  fuel exhaustion, `unreachable`, memory growth refusal inside the
  engine) — host-side rejections (unknown fn_id, frame length,
  non-finite result) are errors, not traps.
- `functions.execute_batch` counts as ONE request (`count` +1),
  but its `error_count` grows by the number of FAILED ITEMS and
  its `trap_count` by the number of TRAPPED ITEMS: per-item
  outcomes are the batch's real error surface. A malformed batch
  (`-32602`) counts as one error, like any other tool.
- **A stats snapshot never includes the stats call that produced
  it**: the snapshot is taken during dispatch, the call is recorded
  after. The NEXT snapshot shows it.
- `latency_buckets` holds 5 counts split by
  `latency_bucket_bounds_us` (<=100us, <=1ms, <=10ms, <=100ms,
  >100ms), measured around the dispatch with one `Instant` pair;
  the buckets always sum to `count`. The buckets are wide and
  log-spaced on purpose — they spot order-of-magnitude regressions
  (a fuel trap lands in the last bucket), they are not performance
  accounting.
- State is per server PROCESS and shared across its connections
  (`fresh_connection` clones the same `Arc`, like the shared host):
  a second connection sees the first connection's counts and adds
  its own under its era. Nothing is persisted; a restart zeroes
  the counters.

Cost: recording is O(1) per request — one mutex lock, one lookup
in a map bounded by 6 tools x 2 eras = 12 entries, a few integer
increments, one histogram increment, one `Instant` read pair. The
per-request constant (lock + increments) is the bottleneck by
design and is negligible next to any guest run; the snapshot
itself is O(entries), entries <= 12.

## Tool errors vs protocol errors

Two distinct failure channels:

- **Protocol errors** are JSON-RPC error objects
  (`{"error": {"code", "message", "data"?}}`): the request itself
  was unusable (unparseable, malformed, unknown method/tool, bad
  arguments, wrong era/version).
- **Tool errors** are successful JSON-RPC responses whose tool
  result carries `isError: true` and a plain-text payload naming
  the failure (`execute failed: ...`, `register failed: ...`):
  the request was well-formed, the operation failed. Batch items
  use a third, per-item form: `{"fn_id", "error"}` entries inside
  a successful batch payload.

## Error codes

Every JSON-RPC error code used by this server (the protocol-doc
gate scans `mcp/src` for these; the set is exact):

| Code | Meaning | Where it occurs |
| --- | --- | --- |
| `-32700` | Parse error | A stdio line that is not valid UTF-8, or a line that is not valid JSON. The server keeps serving after answering. |
| `-32600` | Invalid request | A parsed top-level value that is not a request object; a request line over the 16 MiB cap; HTTP transport-level rejections (bad/missing routing or version headers, non-object bodies) in `mcp/src/http.rs`. |
| `-32601` | Method not found | Unknown method names; `ping` in the modern era, or legacy `ping` before `initialize`; `initialize` over the HTTP transport (legacy is out of scope there). |
| `-32602` | Invalid params | Missing/mistyped tool arguments (every tool validates its own); unknown tool name in `tools/call`; missing `params`; malformed modern `_meta` (missing/mistyped `protocolVersion` or `clientCapabilities`); `initialize` with an unsupported version (with `data: {supported, requested}`); over-cap `functions.execute_batch`; HTTP routing-header mismatches in `mcp/src/http.rs`. |
| `-32022` | `UnsupportedProtocolVersionError` | A modern `_meta` (or the HTTP protocol-version header) naming a version this server does not speak. Carries `data: {"supported": ["2026-07-28", "2025-06-18"], "requested": <version>}`. |

There is deliberately no generic internal-error code: guest and
host failures are surfaced as tool errors with the reason in the
payload text, not as protocol errors.

HTTP status codes on the HTTP transport (400/401/404/405/406/415
family) are transport-level and accompany the JSON-RPC error body;
see `mcp/src/http.rs` module docs.

## Logging (`_meta.logLevel`)

The 2026-07-28 revision removed server-side log-level state, so
this server keeps none: a request may carry
`params._meta.logLevel` (one of `debug`, `info`, `notice`,
`warning`, `error`, `critical`, `alert`, `emergency`) and it
applies to that request only.

The server's only log output is one stderr line per failed tool
call (severity `error`):

```
rul-mcp-wasm: tool call failed: tool=<name> era=<modern|legacy> errors=<n> traps=<n>
```

It is emitted only when the event severity is at or above the
request's `logLevel`. An absent or invalid `logLevel` falls back
to the `error` threshold: failures still surface, and nothing
chattier than `error` exists to suppress. No logging framework is
involved; the predicate is a pure function (`should_log` in
`mcp/src/lib.rs`) with unit tests.

## Versioning notes

- `registry_version` starts at 0, bumps by 1 on every successful
  register/unregister (including startup registrations), and is
  reported by execute/register/unregister results so clients can
  detect registry changes.
- The server identity is `{"name": "rul-mcp-wasm", "version":
  "0.1.0"}`; the version must match `server.json` and
  `CHANGELOG.md` (gate: `tools/release_check.py`).
