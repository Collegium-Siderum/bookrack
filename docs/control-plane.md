# bookrack control plane

The bookrack daemon exposes a local-only JSON-RPC 2.0 control plane
alongside its MCP HTTP listener. Operator tooling — one-shot CLI
subcommands and `bookrack rpc` for ad-hoc RPCs —
reaches the running daemon through this surface; the MCP listener
stays tool-scoped — agent clients see a fixed tool set rather than the
full method registry, and the bulk, queue-bound, and library-lifecycle
operations are reachable only over the control plane. The tool set is
not read-only: see *MCP tool surface* below.

## Transport

- Unix-likes: Unix domain socket bound at `<runtime_dir>/control.sock`.
- Windows: named pipe bound at `\\.\pipe\bookrack-control`.
- Discovery: clients read `<runtime_dir>/bookrack.tty.lock` and pick
  up the `control_sock=<path>` line. The daemon records the path as
  absolute, with no `.` or `..`, whatever spelling its runtime
  directory was given in. A client accepts the line only when it names
  the socket a daemon owning that lock binds: `control.sock`, in the
  lock's own directory, an existing socket and not a symbolic link.
  Any other endpoint is refused without being dialed, the refusal
  saying the lock `records an invalid control socket`; a path of the
  right shape with nothing behind it reads as no daemon running. The
  lock file's `pid=` and `mcp=` lines are unchanged. The lock records
  no library identity at
  all: a daemon serves any number of libraries, none included, so any
  single name or root it carried would name one mount among several.
  Which libraries a daemon serves — and which it skipped, with the
  reason — is answered over RPC (`status`, `library.list`,
  `library.info`).

## Locks

Three advisory `flock`s divide the daemon's exclusivity: two over the
session and the data it serves, held long; one over the shared library
registry, held only for a write.

| Lock | File | Guarantee | Held for |
| --- | --- | --- | --- |
| Session | `<runtime_dir>/bookrack.tty.lock` | one daemon per runtime directory, plus the `pid=` / `mcp=` / `control_sock=` discovery lines above | the daemon's lifetime |
| Data root | `<data_root>/.bookrack.lock` | one writer per data root, whether a daemon or an offline destructive command | the daemon's lifetime; briefly for an offline writer |
| Registry | `<registry>.lock` | one writer at a time through a registry file's read-modify-write window | a single write; milliseconds |

The daemon takes one data-root lock per mounted library during
bring-up, after resolving its configuration and before opening
anything under a root, and holds them until shutdown: mounting a root
means owning it. The daemon mounts — and so locks — the root of every
registered library it brings up. A library bring-up skipped — its root
missing, its lock held elsewhere, its stores unreadable, its backend
unusable — holds no lock: its root can be purged, repaired, or served
by another daemon, and `bookrack libraries mount <name>` brings it in
once it is whole. A second daemon — even from a different runtime
directory — does not take a root another process holds: it skips that
library and reports it among `unmounted`, the reason's detail naming
the holder's recorded `pid=` and `role=`, and serves the libraries it
could lock — or none, when it could lock none. `bookrack libraries
remove --purge` takes
the same lock before its detect gate, so purging a root a daemon is
serving is refused (exit 2) rather than silently destroying live data.
Every served library holds its root's lock, so a purge of a served
root always meets a held lock; `bookrack libraries unmount <name>`
gives that one root back without stopping the daemon. An offline
`doctor` repair still
requires that no daemon answers on the session lock's control socket,
whether or not the daemon serves the library in question.

The registry lock is different in kind: short, not long. The library
registry has two kinds of writer — the offline CLI verbs and the daemon
(`library.fork`) — so bare atomic replacement is
not enough, since two writers' read-modify-write cycles would swallow
each other. Every registry write verb takes the lock around its read,
modify, and atomic write, then releases it; readers take no lock and the
atomic rename hands them the old file or the new one. The registry lives
in the platform config directory, not under a data root, so this lock is
independent of which roots any daemon serves.

Each lock is held on a file of its own that no atomic rewrite ever
replaces: `flock` follows the inode, and a `rename` would strand the
lock on an unlinked file. The OS drops the lock with the file handle,
so a crash leaves no stale lock — only stale content, which the next
acquirer truncates (the registry lock file carries no content at all).
That content is display-only: the flock is the truth, and no reader may
decide anything from a snapshot of the file.

Read-only surfaces stay lock-free. Offline read-only commands
(`distill`, `runs`, `retrieval`, `doctor` diagnostics) never take the
data-root lock, so they keep working alongside a serving daemon;
concurrent reads rest on SQLite's WAL and LanceDB's read semantics. A
data root on read-only media cannot host a lock file at all; the daemon
warns and serves it unlocked, since such a root has no writers to
exclude.

Both locks carry the usual advisory-lock caveat on network file
systems. bookrack is a local-first system and does not probe for it.

## Protocol

- JSON-RPC 2.0 over newline-delimited JSON. Each TCP-style frame is
  one valid JSON value terminated by a single `\n`.
- Requests carry `{"jsonrpc":"2.0","id":<value>,"method":<name>,"params":<value>}`.
- Responses carry `{"jsonrpc":"2.0","id":<value>,"result":<value>}`
  on success and `{"jsonrpc":"2.0","id":<value>,"error":{...}}` on
  failure.
- Server-initiated notifications carry
  `{"jsonrpc":"2.0","method":"event","params":{"channel":<name>,"value":<payload>}}`
  with an optional `lag: true` marker the client uses to resync via
  `events.snapshot`.

### Error codes

- `-32700` parse error
- `-32600` invalid request
- `-32601` method not found
- `-32602` invalid params
- `-32603` internal error
- `-32001` busy (bookrack-specific; a write command is already in flight,
  or a paper job holds the lock `papers.metadata.reaudit` needs;
  `data.retryable` is `true`)
- `-32002` not ready (bookrack-specific; the runtime has not finished
  initialising the resource the method needs)
- `-32010` invalid library (bookrack-specific; a `library` param does
  not exist in the registry or names a library the daemon does not
  serve). A call that names no library at all is `-32602` instead — see
  *Library-level calls name their library* below. Raised by every
  handler that resolves that parameter — the write class, the
  `library.*` read proxies, and `library.info` against its own `name`
  key — so a client branches on the code alone, without knowing which
  class it called. The message
  names the library it could not resolve and the names it could.
  `queue.retry` raises it too, for a `job_id` whose row is against a
  library that is not mounted.
- `-32011` job not found (bookrack-specific; `ingest.cancel` or
  `queue.retry` named a job id, or a part of one, that matches no row,
  or more than one)
- `-32012` confirmation required (bookrack-specific; a destructive
  method that exposes a `yes` parameter was called without
  `yes = true`. The control plane never prompts on the caller's
  behalf — clients must confirm locally and resend with
  `yes = true`. `dry_run` and `resume` paths are exempt where the
  method documents them.)
- `-32013` plan not found (bookrack-specific; the `plan_id` on a
  destructive execute leg names no live entry in the server-held plan
  registry — it expired, was already consumed, or was never minted)
- `-32014` plan kind mismatch (bookrack-specific; the `plan_id`
  resolves to a plan minted for a different destructive method)
- `-32015` plan library mismatch (bookrack-specific; the `plan_id`
  resolves to a plan minted against a different library)
- `-32016` plan target drifted (bookrack-specific; the `plan_id`
  resolved and was consumed, but the target it was minted against
  moved before the execute leg presented it — the intake is gone, or
  its state no longer matches the fingerprint the plan pinned).
  Distinct from `-32013`, which says the daemon does not hold the id
  at all: here the id was good and the library moved underneath it.
  Both are cleared the same way, by re-running the dry-run leg and
  confirming the fresh plan.
- `-32017` backend unavailable (bookrack-specific; an external backend
  the call depends on could not be used — the Ollama daemon or the
  reranker did not answer, or answered that it is overloaded). Distinct from `-32001`,
  which says *this* daemon is busy: here the daemon is free and
  something it depends on is not. Retryable, so it maps to exit `4`;
  at bring-up the same condition skips the library it concerns.
  A model that is simply not pulled is `-32602` instead: no amount of
  waiting fixes it, and the repair is `ollama pull`.
- `-32018` state unusable (bookrack-specific; a store the call depends
  on is in a state this build cannot serve — a catalog or corpus
  written by a newer schema or demanding a newer reader, an index whose
  build stamps are missing or disagree with this build, a vector
  sidecar naming an ANN kind this build does not know or a dimension
  the store was not built at, a vector table missing from under a
  corpus that records its dimension). Distinct from `-32602`, which
  says the
  request was wrong: here the request was fine and the library is not
  in a state to take it. Distinct from `-32603`, which says there is
  nothing for the caller to do but report: here there is a step, and
  it is the operator's — run a newer build, rebuild the layer, reset
  the vectors — named in `error.data.hint`. Not retryable as sent;
  exit `2`.

#### Error data

Every error the control plane raises through its typed mapping layer
fills the JSON-RPC `error.data` slot with a three-part diagnostic,
modelled on PostgreSQL's primary / detail / hint split:

```json
{ "code": -32603,
  "message": "cannot embed: the model \"…\" is not available on the Ollama daemon",
  "data": { "detail": "Ollama answered HTTP 404: …",
            "hint": "Pull it first: ollama pull ….",
            "retryable": false } }
```

- **`message`** is the diagnostic's summary line: one line stating what
  failed, with no module, function, or variant name in it. Present
  tense (`cannot`) marks a permanent failure, past tense (`could not`)
  one that may clear on its own.
- **`data.detail`** carries the implementation-level evidence — HTTP
  status and body, a path, a syscall. Optional; omitted when there is
  none.
- **`data.hint`** says what to do next. Optional, and *allowed to be
  wrong*: being its own field is what lets it hold a likely cause
  without weakening the summary's factual claim.
- **`data.retryable`** is always present. It means: **the same call,
  resent unchanged, may succeed without anyone intervening.**

`retryable` exists so a client never has to infer intent from wording.
Note that it is deliberately *not* the same question as
`EmbedError::is_transient()`, which asks whether the client should
transparently resend the identical batch: an overloaded server is
`retryable: true` here (its state is momentary) and `is_transient()`
`false` there (resending the same batch is what overloaded it). The
two are expected to disagree.

`message` is guaranteed self-sufficient: a client that reads only that
field learns what failed. An error type that has not written its own
wording falls back to a flattened cause chain as the summary and sends
`data` with `retryable` alone. `data` is additive — a client that
ignores it sees exactly what it saw before the slot was filled.

#### Error mapping

Write-class RPCs — `metadata.*`, `corpus.rebuild`, `vectors.*`,
`remove`, `stamps.reconcile`, `library.fork`, and their `papers.*`
counterparts — the `library.*` read proxies, and the dry runs `dryrun`
and `papers.dryrun` route their failure through one mapping layer, which walks the error's cause chain
looking for a **typed** error it recognises. That is where the split is
drawn, and it is drawn by the type the failing layer raised, not by the
method that was called or the class it belongs to: a step that folds
its refusal into an untyped error is reported as a handler-side fault
even when the refusal is plainly caller input, and the same typed error
takes the same code whether a write handler or a read proxy raised it.
The read proxies keep one rule of their own, below: an id that resolves
to nothing is a `null` body, not an error, and never reaches this
layer. The MCP tools hand their typed ops errors to the same layer, so
a condition takes one code whether an agent reaches it over MCP or an
operator over the socket; see *MCP tool surface*.

Each item below names a scenario and, in parentheses, the code it maps
onto.

- **Unknown intake id, unknown metadata field, unknown contributor
  role or contributor row, unknown node id, or a node addressed with
  the wrong read shape**, when the ops layer raised them (`-32602`):
  `OpsError::{IntakeNotFound, UnknownMetadataField,
  UnknownContributorRole, ContributorNotFound, NodeNotFound, NotALeaf,
  NotOrganizing, SourceNotArchived}`.
- **An unknown intake id reached through the ingest or glean
  pipelines** (`-32602`): `IngestError::UnknownIntake`,
  `GleanError::UnknownIntake`.
- **A validation refusal from the ingest or glean pipelines**
  (`-32602`): `EmptyExtraction`, `NeedsOcr`, `MissingEnvelope`,
  `EnvelopeMismatch`, `IntakeNotEmbedded`, `IntakeNotRebuildable`.
- **A search query that is empty or only whitespace** (`-32602`):
  `SearchError::EmptyQuery`, raised by `library.search`,
  `library.search_in_book`, `library.search_in_paper`, and their MCP
  tools before any library, intake, or store is read — so a side with
  no vector store, or an intake id no catalog registers, refuses it the
  same way. The hint asks for a non-empty phrase.
- **A `library` parameter naming a library the registry does not
  hold** (`-32010`): `RegistryError::LibraryUnknown`, raised by any
  handler that resolves that parameter. The message names the name
  that did not resolve; the names that would are in `error.data.hint`.
- **A `library` parameter naming a registered library the daemon does
  not serve** (`-32010`): `RegistryError::LibraryUnmounted`, raised by
  any handler that resolves that parameter. The daemon records a reason
  when bring-up skips a library, when `library.unmount` takes one out
  (`unmounted by the operator`), and when `library.mount` refuses one,
  the last replacing whatever was recorded before. The message names
  the library and the fact; `error.data.detail` carries the recorded
  reason and `error.data.hint` the hint recorded with it, unchanged:
  that reason's next step, closed with `bookrack libraries mount
  <name>`. A reason recorded without a hint gets the mount command
  alone. A name the registry file no longer carries is dropped from the
  record when the record is read, and is then an unknown library; a
  registry file that is missing or cannot be read drops nothing. One
  reason has no mount to close with: a catalog holding rows of the
  removed OCR intake path is not repaired in place, so its hint is the
  removal of the library and stands as it is — on the record, on
  `library.mount`, and on the queued jobs bring-up fails against it.
- **A library-level call naming no library** (`-32602`):
  `ParamsError::LibraryRequired`, raised before any handler runs when
  the method's library key is absent, `null`, or an empty string. The
  message is `this call names no library`; `error.data.detail` names
  the method and the key it reads, and the hint lists the mounted
  libraries, or says how to mount one when none is. A key that is
  present but not a string is the method's own malformed-params
  refusal, the same code.
- **An embedding model the Ollama daemon does not hold** (`-32602`):
  `EmbedError::ModelNotFound`, whether raised bare or wrapped in
  `IngestError::Embed`, `GleanError::Embed`,
  `OpsError::Query(QueryError::Embed)`, or
  `OpsError::Query(QueryError::Search(SearchError::Embed))` — the last
  is the shape a search's own query embed fails in.
- **An embedding backend that did not answer, or answered that it is
  overloaded** (`-32017`): `EmbedError::{Unreachable, Overloaded}`,
  through the same five shapes.
- **A reranker that did not answer, or answered that it is overloaded
  or still loading its model** (`-32017`):
  `RerankError::{Unreachable, Overloaded}`, raised in
  `OpsError::Rerank` by a search's rerank stage. A request the
  reranker refused and a reply it could not parse stay `-32603`.
- **A refusal the write command makes on its own, before it reaches
  ops, ingest, or glean** (`-32602`): `CmdInputError`. The command
  layer otherwise returns an untyped error, which is what the mapping
  layer has nothing to recognise in; this is the type a command raises
  in place of a bare refusal. Its scenarios:
  - a `remove` / `papers.remove` selector — an `intake_id` or a
    `sha` — that the catalog does not hold;
  - a layer the command reads that the library has not been built up
    to yet: no catalog database under `remove` / `papers.remove`, no
    ingested chunks under `vectors.*` / `papers.vectors_*`;
  - a value outside a closed set, answered with the accepted set in
    `error.data.detail`: `kind` outside the ANN set, `audit_profile`
    outside the built-in set for the pipeline being addressed, an
    `index_profile` reference naming no defined profile;
  - a `dryrun` / `papers.dryrun` path holding no supported file;
  - the `library.fork` input checks — a name that breaks the
    library-name rule, a relative `data_dir`, a parent directory that
    does not exist, a target that resolves onto the source library, a
    name the registry already holds, a non-empty target directory.

  The `audit_profile` check also guards `ingest.submit`, in both its
  forms. It queues its work rather than running it inline, so it
  renders the refusal straight onto the envelope instead of routing it
  through this layer — same code, same wording.
- **A library `library.create` cannot create as asked** (`-32602`):
  `CreateRefusal` — the root, the name, or the index profile, judged
  before anything is written; the scenarios are listed under
  `library.create`.
- **A `remove` / `papers.remove` job whose target moved since the dry
  run** (`-32016`): `CmdInputError::TargetDrifted` — the intake is
  gone, or its state no longer matches the fingerprint the plan
  pinned. The job fails with it, and its row carries the code in
  `error_code`. It is the one `CmdInputError` variant with its own
  code, because a client recovers from it differently: by minting a
  fresh plan rather than by correcting a parameter.
- **A store refusing what the caller passed** (`-32602`): five
  vector-store refusals — an ANN build asked of the brute-force kind,
  an IvfPq build missing a required parameter, an IvfPq quantization
  too coarse for the embedding dimension, an ANN configuration no
  build accepts (`VectorsError::InvalidAnnConfig`: zero partitions,
  probes, or refine factor; a PQ code width other than 4 or 8; a
  sub-vector count that does not divide the dimension, or an odd one
  with 4-bit codes), and a store holding too few vectors to train the
  requested index (`VectorsError::TooFewVectors`: fewer rows than
  partitions, or fewer than `2^num_bits` for a PQ codebook) — plus a
  non-positive intake id (`CorpusError::InvalidIntakeId`) and an
  attempt to re-point a derived text at a different source
  (`CatalogError::DerivedFromConflict`). A rebuild refused by one of
  the vector-store checks leaves the existing index and its
  `vectors_meta.json` as they were; clearing them does not guarantee
  training succeeds, and a rebuild that fails after that point may
  already have dropped the old index.
  Each carries the next step in `error.data.hint`. The mapping is
  recursive, so the code is the same whether the command raised the
  store error bare or a pipeline wrapper carried it
  (`OpsError::Query(QueryError::Vectors(..))` and a search's
  `OpsError::Query(QueryError::Search(SearchError::Vectors(..)))`
  included).
- **A store this build cannot serve** (`-32018`): a catalog or corpus
  from a newer schema or demanding a newer reader, a catalog behind
  this build's schema met by a read, which never migrates
  (`CatalogError::{SchemaTooNew, SchemaTooOld, ReaderTooOld}`,
  `CorpusError::{SchemaMismatch, ReaderTooOld}`), a reference store in
  any of those three states
  (`RefsError::{SchemaTooNew, SchemaTooOld, ReaderTooOld}`; found at
  mount, it keeps the library from mounting, as a catalog does), an
  index without
  build stamps or with stamps that disagree with this build
  (`CorpusError::{IndexNotStamped, IndexStampMismatch}`), and a vector
  store whose sidecar names an unknown ANN kind, whose dimension does
  not match, or whose reader stamp is too new
  (`VectorsError::{UnknownAnnKind, DimensionMismatch, ReaderTooOld}`),
  an ANN rebuild or drop on a library whose corpus records a
  vector dimension while the vector table is not on disk
  (`CmdStateError::VectorTableMissing`; the hint names the reset), and
  a mount of a library whose manifest and registry entry name no index
  profile while its vectors were built with another model or width
  than a library with none embeds at
  (`CmdStateError::ProfileReferenceLost`; it stands in for the stamp
  mismatch, and its hint names `libraries reissue --index-profile`).
  Each carries the operator's next step in `error.data.hint`, through
  the same wrappers as the `-32602` leaves above.
- **Everything else** (`-32603`): the handler tried and a downstream
  subsystem — catalog DB, vector store, file IO — failed. A request
  the embed client itself malformed (`EmbedError::{BadRequest,
  MalformedResponse}`) belongs here too: the operator did not write it.

Clients distinguish "fix the request and retry" (`-32602` / `-32010` /
`-32016`), "the library needs an operator" (`-32018`), and "report or
escalate" (`-32603`) by the code, not by parsing the human-readable
`error.message`.

The residual bucket is not a promise that nothing caller-shaped can
land in it. The split is drawn by the type the failing step raised, so
a step that has not yet been given one still reports its refusal as
`-32603`; the scenarios above are the ones that have. Two known
holdouts: a library whose `index_profile` reference names a profile
that exists and fails to load or parse, and the `library.fork` legs
that find the *source* library missing its catalog or corpus.

#### Reads and writes disagree about an unknown id

The same id, unknown on both sides, is not reported the same way. A
client that branches on the write-class codes above needs the read
side's rule too, because it is the opposite one.

- On the `library.*` read proxies an id that resolves to nothing is a
  **soft miss**: the call succeeds and the result body is `null`.
  `library.show_book`, `show_toc`, `show_metadata_audit`,
  `show_metadata_report`, `show_audit_trail`, `show_pipeline_trail`,
  `show_paper`, `show_paper_toc`, `papers_export_csl`, and
  `papers_fetch_source` do this for an unknown `intake_id`;
  `read_context` and `read_span` do it for an unknown `node_id`.
  Those two read corpus nodes, which only books and papers have:
  `kind: "reference"` is refused with `-32602`, and the hint names
  `reference.lookup`.
- On every write-class method an id that resolves to nothing is an
  **error**: `-32602`, naming the id it could not resolve.

The split is deliberate. A read asking "what is under this id" has a
truthful answer when there is nothing there, and an agent walking a
result set should not have to catch an exception per miss. A write has
no such answer: the caller asked for a change to something that does
not exist, and reporting success would say the change happened.

The consequence for a client is that "does this id exist" is not one
code path: a read answers in the body, a write in the error code. A
client that treats a `null` body as a failure will report misses that
are not failures, and one that treats a write's `-32602` as an empty
result will silently drop a refused change.

#### CLI exit codes

The `bookrack` binary classifies failures by mapping JSON-RPC error
codes onto a small, stable exit-code table so scripts can branch on
the kind of failure without parsing stderr.

| exit | meaning | sources |
| --- | --- | --- |
| `0` | success | — |
| `1` | internal / unexpected error | color-eyre fallback for unclassified errors; `-32700 parse error`, `-32600 invalid request`, `-32603 internal error`, and unknown JSON-RPC codes; `SessionLockUnreadable` (`bookrack run` on a lock it cannot interpret; an offline `doctor` repair on a lock it cannot read, or a held one naming no control socket, since neither shows the library unserved); `doctor` reported a FAIL row; `verify` judged a finding as damage (see `verify.run` below for the table); `libraries detect` returned a not-a-library or unreadable-manifest verdict |
| `2` | user / preflight error | daemon not running or unreachable; `show` or `papers show` given an id the library does not hold (a `null` body for a book or paper, no hits for a reference entry); `--library` on a command that reports on the daemon or every library rather than one; `-32601 method not found`, `-32602 invalid params`, `-32010 invalid library`, `-32011 job not found`, `-32012 confirmation required`, `-32013..-32016` plan-id mismatches and plan-target drift, `-32018 state unusable` (a store from another build or with drifted stamps; the hint names the rebuild or the build to run); an offline `doctor` repair (`--close-abandoned-runs`) asked for while a daemon answers on the session lock's control socket; a command that acts on one library named none (`this command names no library`, judged before it connects, asks for a confirmation, or reads anything; the offline ones — `runs`, `retrieval`, `distill build` / `verify` / `list`, `index-profile current` / `apply`, the `doctor` repairs — included); a locally-resolved command rejected operator input (a global `--audit-profile` on a subcommand that does not consume it, judged before any dispatch so the four subcommands that run ahead of the shared resolver — `doctor`, `init`, `run`, `rpc` — refuse it too; the retired `libraries default`, `libraries detect` given a missing or non-directory path, `libraries add`/`register` given a bad target, a name that breaks the library-name rule, a name the registry gives to another root, a root it already records under another name, or a uuid clash it cannot resolve non-interactively, `libraries add --repoint` naming an entry the root's manifest does not match — no such entry, no cached uuid, no manifest, another uuid — or a library a running daemon serves, `libraries reissue` naming a library a running daemon serves, a root holding no library data or one it cannot write, a root that carries its manifest, or an index profile the stored vectors do not match or do not settle, `libraries remove`/`remove --purge` naming an unknown library or a `--purge` target that fails the detect gate, `config effective` given a data root that does not resolve — the report is still printed, with the failure at its head, because a configuration report that fails when the configuration is broken is useless exactly when it is needed); a command that writes to a library from the CLI process — `distill build` (dry run included), `index-profile apply` (dry run included), `libraries config` with an edit, a `doctor` repair, `libraries remove --purge` — found the library's registered data root carrying neither an identity manifest nor library data, holding library data whose manifest is gone, or carrying a manifest recording another uuid, judged before anything there is read or written; a wait on queue jobs was refused — `bookrack queue wait`, or `bookrack ingest` and `bookrack glean` once they have submitted and wait — because a `--job` fragment matches no job or more than one, a selected job is pending on a paused queue, the daemon has no queue worker, or the daemon disconnected before every selected job ended (its event stream closed, or a queue read found the connection gone); the queue is read and judged when the wait attaches and again whenever the event stream goes quiet, drops events, or carries `daemon.state = degraded`, and the report of what the wait had seen still goes to stdout (the jobs that had ended as records, the rest by id under `unfinished`); a destructive command needed a confirmation and stdin could not carry one (the stream ended before any byte arrived) — distinct from a typed-in decline, which exits `0`; `bookrack run` refused to start because its registry file cannot be read, or because `--library` names a library the registry does not carry — either is judged before any library is opened, so nothing was half-started. No library stops a start: one that fails — its embed backend unusable (the model is not pulled, or the Ollama endpoint does not answer), its root missing or carrying another library's identity, its reranker backend not to be had — is skipped with its reason and reached again through `libraries mount` once repaired, and a start whose every library failed comes up serving none. The same judgement on a live write or search RPC splits: an unpulled model stays `-32602` and exit `2`, while an unreachable or overloaded backend is `-32017` and exit `4`, because a call that failed mid-session may succeed on the next attempt; `bookrack rpc call` was handed params that are not valid JSON (`RpcParamsInvalid`) or a method name carrying no namespace (`RpcMethodNotNamespaced`), both judged locally before the call is sent; `bookrack init` refused on its input or the host (no registry location, `--non-interactive` without `--data-dir`, a data root inside the application bundle, a path that is not a directory, a root that already holds a library — an identity manifest or either side's catalog — or that a registry entry already names, a library name that breaks the name rule or that the registry already gives to another root, Ollama unreachable or the embed model not pulled, and, with a daemon running, the same refusals of its `library.create`) — each decided before anything is written |
| `3` | needs operator cleanup | a held session lock whose recorded daemon does not answer (`bookrack run`, `bookrack status`, and the offline `doctor` repairs all judge it the same way); the operator finds and stops the process holding it, which releases it; the file is never removed by hand |
| `4` | busy / not ready (retryable) | `-32001 busy`, `-32002 not ready` and `queue worker disabled`; `-32017 backend unavailable` (the Ollama daemon or the reranker did not answer, or reported itself overloaded); a scripted caller can sleep and retry |
| `5` | async job batch had failures | `bookrack ingest`, `bookrack glean`, and `bookrack queue wait` return this when the wait saw every job end and at least one ended in `Failed` or `Cancelled` — for `queue wait`, a job named with `--job` that had already ended counts too. A wait refused before every job ended exits `2` instead, with the failures it had seen in the report on stdout. `Done`, `SkippedDuplicate`, and `NeedsOcr` are terminal successes and do not trigger it — a batch of scan sources that all end in `needs_ocr` returns `0`; `bookrack find --scope book --awaiting-text` lists them. The per-job summary on stdout names the offenders; `--no-wait` returns `0` because the batch is not awaited |

`-32601 method not found` is grouped with the user-input bucket so
the common case — `bookrack rpc call <typo>` — exits with the same code
as any other CLI usage mistake. The same code is also raised when a
CLI version targets a daemon that has not yet shipped the method;
the exit-code bucket does not distinguish the two. The hint does: when
a routed command is refused with `-32601` or `-32602`, the CLI asks
the daemon its version on the same connection, and if that differs
from its own, appends a sentence naming both to the refusal's hint —
after the daemon's hint when there is one, in the human rendering and
under `--json` alike. No other failure asks, and the exit code is
unchanged.

### Library-level calls name their library

A method `daemon.methods` lists as `routed` acts on one library and
requires it, on this socket and over MCP alike: under `library`, or
under `name` for this socket's `library.info`. A call whose params lack
the key, carry `null`, or carry an empty string is refused with
`-32602` before the method runs, whatever the daemon mounts; one
library mounted is no exception. The message is `this call names no
library`, the detail names the method and the key, and the hint lists
the mounted libraries, or says how to mount one when none is. No call
is routed to a library it did not name, and a registry's `default` key
selects nothing.
`doctor.gather` is the one method whose library is optional; see its
entry.

## Methods (Phase 1)

<!-- control-methods:start -->
<!-- Every top-level entry between the control-methods anchors names
     control-plane methods, and every method the daemon serves has one;
     crates/mcp/tests/table_parity.rs holds the two sets equal. -->

- `daemon.version` — the daemon's identity, `{ instance_id, version,
  pid, runtime_dir, control_sock, started_at }`. `instance_id` is a
  UUIDv7 drawn at start, so two starts never share one, a restart on
  the same pid and runtime directory included; `version` is the
  workspace version the daemon was built from; `runtime_dir` and
  `control_sock` are the absolute paths of the directory holding the
  session lock and of the endpoint answering this call; `started_at`
  is RFC 3339. The `daemon.version` snapshot of `events.subscribe` and
  `events.snapshot` is this same object. A daemon older than 0.15
  answers with `version` and `started_at` alone.
- `daemon.shutdown` — fires the shared shutdown broadcast; the
  response is `null` and is written before the listener stops.
- `daemon.config` — the configuration the daemon is running under,
  as it resolved it: `{ identity, dotenv_path, rows,
  retired_variables, unclaimed_variables, libraries, mounted_at_start,
  queue_paused }`. Read-only and `unrouted`.
  - `identity` is the six fields of `daemon.version`.
  - `rows` are the process- and machine-scoped knobs, one object per
    knob in the shape `config effective --json` gives its rows: `key`,
    `value`, `layer`, `site`, `shadowed`, `chain`, `reach`, `read_at`.
    They are taken once, when the daemon starts, from the environment
    and flags it was started with, and do not change while it runs.
  - `libraries` holds one `{ name, data_dir, rows, config_notices }`
    per mounted library. Its `rows` are the library-scoped knobs —
    `data_dir`, `backup_dir`, `embed.model`, `search.top_k`,
    `search.weak_threshold` — as they resolved when the library was
    mounted: an edit to its `config.toml` shows only after the library
    is unmounted and mounted again, and an unmounted library is absent.
    `config_notices` are the keys of that file the daemon ignores, each
    `{ kind, key, help }`.
  - `retired_variables` lists the retired variables the daemon's
    environment carried, each `{ key, source, help }` with `source` one
    of `environment` and `dotenv`.
  - `unclaimed_variables` lists the prefixed variables no knob reads,
    each `{ key, source }`. It is `null` when the host that started the
    daemon supplied no knob inventory to compare against, which is not
    the same as an empty list; `bookrack run` supplies one.
  - `dotenv_path` is the `.env` the daemon loaded, or `null`.
  - `mounted_at_start` names the libraries mounted when the daemon
    entered service; compare it with `libraries` for what changed
    since. `queue_paused` is the worker's pause flag.
  The `confirm.timeout_secs` knob is absent: it belongs to the calling
  process, not to the daemon.
- `daemon.status` — `{ state, queue_pending, queue_running,
  queue_worker_enabled, served, unmounted, fds }`, plus the six
  identity fields of `daemon.version` at the top level, with the same
  values. The canonical name; `status` is its alias.
  `state` is one of
  `idle`, `writing`, `working`, `degraded`, `stopping`; see the
  `daemon.state` event for the semantics of each value.
  `queue_worker_enabled` is `false` on a headless entry point without
  a queue worker. The reply names no library of its own: a daemon is
  not identified by any library it serves, and which daemon is
  answering is the identity fields.

  `served` is one row per mounted library, sorted by name, each
  `{ name, data_dir }`. `served` is `[]` for a daemon serving no library, a legal
  state: a start whose every library failed comes up so, and the last
  mounted library can be unmounted. It is `null` when the registry
  could not be read.

  `unmounted` lists the registered libraries the daemon does not
  serve — skipped at bring-up, unmounted, or refused by a mount —
  sorted by name, each `{ name, data_dir, reason }` with `reason` in
  the four flat fields a three-part diagnostic serializes to —
  `summary`, `detail`, `hint`, `retryable`. It is `[]` when there is
  none, and `null` with `served` when the registry could not be read.
  Both lists come from one read, so no name is in both; a successful
  `library.mount` moves a name from `unmounted` to `served`, and
  `library.unmount` moves it back. A library removed from the registry
  file while the daemon runs is not listed; a registry file that is
  missing or cannot be read leaves the list as it was.

  `fds` is the daemon's own file descriptors, `{ open, soft_limit,
  pressure }`, read when the call is answered. `open` is the count of
  descriptors the process holds, `null` when it could not be counted;
  `soft_limit` is its soft `RLIMIT_NOFILE`, `null` meaning unlimited.
  `pressure` is `high` once `open` reaches 75% of `soft_limit`
  (`daemon.fd_pressure_percent` in `config fixed`), `normal` below that
  or with no limit, and `unknown` when `open` is `null`. Descriptors
  can accumulate across a long session of ingests into a library with a
  vector index, and a restart releases them; `high` is the cue for one.
- `status` — the compatibility alias of `daemon.status`, answered by
  the same handler with the same body.
- `doctor.gather` — `{ library? }` → JSON serialisation of the same
  report the `bookrack doctor` subcommand prints, the one method whose
  library is optional. With `library`, the library-level rows — data
  root, store files and their stamps, derived data whose intake is
  gone, open pipeline runs, backup directory, free disk — are about the
  library it names; a name the
  registry does not hold, or holds and does not serve, is `-32010`.
  With `library` absent, `null`, or empty, the report covers the process
  alone: no library-level rows and no embed-model row. The daemon-level
  rows are the session's whichever library was named: gathered inside the daemon,
  the `MCP endpoint` row probes the address this session bound and not
  the one the caller's environment names, and is `fail` when a service
  that is not bookrack answers there, or when nothing answers at an
  address the daemon reports serving. The `fd limit` row likewise
  counts the daemon's own open descriptors against its soft limit
  (`412 of 8192 open`) and is `warn` when `daemon.status` would report
  `fds.pressure` as `high`.
- `daemon.methods` — the live method table: every name this daemon
  dispatches, with its read/write class, whether a daemon without a
  queue worker refuses it, how a library selection reaches it, and the
  host paths it takes. Authoritative at runtime where this document is
  authoritative at review time.

  `kind` says what the method does to the library's stores — its
  databases and vector tables — and to the daemon's persistent state:

  - `read` — the method opens no write session and opens the stores
    read-only, so it runs beside a write in flight and does not pause
    MCP. It is not free of side effects: the book and paper reads
    record each call in the catalog's `mcp_tool_calls`, a search adds a
    `retrieval_calls` row with its hits, and `diagnose.run` writes its
    bundle. Whether a method reads or writes the host's files is what
    `locations` says, not `kind`.
  - `write` — the method writes the stores through a write session,
    submits or changes queued work, changes the set of served
    libraries, or ends the daemon.
  - `stream` — the method holds the connection open and pushes
    notifications: `events.subscribe` alone.

  `locations` lists the params keys through which the caller names a
  path on the daemon's host, each as `{ key, access }`: `access` is
  `read` when the method reads the file or walks the directory there,
  `write` when it creates or writes one. A key carries one path string,
  or an array of them. The array is present on every row and empty for
  a method that takes no path. Seven methods take one:

  | Method | Keys |
  |---|---|
  | `library.create` | `root` (write) |
  | `library.fork` | `data_dir` (write) |
  | `ingest.submit` | `paths`, `rule`, `source` (read) |
  | `glean.submit` | `paths` (read) |
  | `dryrun` | `path` (read), `out` (write) |
  | `papers.dryrun` | `path` (read), `out` (write) |
  | `diagnose.run` | `out` (write) |

  No MCP tool takes a host path.

  The selection field is one of four values, and `library_key` names
  the parameter that carries it:

  - `routed` — the method acts on one library, named by
    `library_key`, and a call naming none is refused with `-32602`
    before the method runs. That key is `library` for every method but
    `library.info`, whose own `name` parameter predates the shared
    spelling.
  - `optional` — the method reports on the library `library_key` names
    when the call names one, and on the process when it names none:
    `doctor.gather` alone.
  - `process` — the method reports on the process rather than on a
    library: `daemon.*`, the queue verbs (whose job ids address one
    daemon-wide queue), `logs.tail`. A selection is meaningless here,
    and clients pass it through unchanged rather than treating
    meaningless as wrong. The test is what the method gathers, not how
    much of it is process-wide: `diagnose.run` carries one library's
    data among the process-level rest, so it is `routed`.
  - `unrouted` — the method answers about the daemon itself, or about
    every library at once: `status`, `daemon.status`, `daemon.config`,
    `events.snapshot`, `library.list`, `library.create`,
    `library.mount`, `library.unmount`. It has
    no key to carry a selection, so a client holding an explicit one
    must refuse the call rather than send it and let the selection
    evaporate. The daemon cannot make that refusal for the client: a
    key it never reads looks the same whether a flag put it there or
    the caller typed it.

  `library_key` is present exactly when the selection is `routed` or
  `optional`.
- `daemon.mcp_tools` — the MCP tool names the daemon's listener exposes.
- `queue.list` — `{ schema_version, binary_schema_version, paused,
  summary, jobs }`. `summary` counts the whole queue by state.
  `params.limit` optionally caps the jobs slice. Each `jobs` entry is
  the persisted row: `{ id, library, kind, priority, op,
  state, queued_at, started_at, finished_at, error, problem,
  error_code?, merged_into, result? }`. The persistent queue schema is
  `v10`.
  `op` says what the job does and holds everything only that operation
  reads — `{ type: "ingest", path, force, audit_profile, input }` for
  an ingest — so a client reads the source
  path at `op.path`. Every other `type` is a maintenance job on the
  derived layers of the row's `kind`, and reads no file:
  `vectors_rebuild` (`{ index_kind, num_partitions, num_sub_vectors,
  num_bits, nprobes, refine_factor }`, each `null` for the configured
  value), `vectors_drop`, `vectors_reembed` (`{ pinned_ids }`),
  `vectors_reset` (`{ resume }`), `corpus_rebuild` (`{ pinned_ids,
  include_vectors }`), `stamps_reconcile`, and `remove` (`{ intake_id,
  expected_fingerprint }`). A `done` maintenance job carries `result`,
  the reply the same operation gives outside the queue; the key is
  absent on every other row. `input` says what that path is: `{ type: "file" }`
  for a source the pipeline extracts directly, or `{ type: "rule",
  source_pdf, allow_partial }` for a rule file describing how plain-text
  members make up one book, where `source_pdf` is the scan the text
  derives from or `null`. A rule builds a book: a job of another `kind`
  naming one fails without running. A row a
  document before schema 8 wrote is converted to this shape as the
  document loads. A `failed` row carries `error`, the flattened cause
  chain, and `problem` — `{ summary, detail?, hint?, retryable }`, the
  diagnostic the error envelope's `message` and `data` make for the same
  error on a write RPC — when the daemon recognised the failure's type,
  with `error_code` beside it, the JSON-RPC code of that envelope;
  `problem` is `null` and `error_code` absent otherwise, and `problem`
  is `null` on every row a document before schema 7 wrote. A
  maintenance job's `error` is the summary its write answered with for
  a failure of a type the daemon does not know,
  `<method> failed: <chain>`. A vector reset that stopped part way
  carries the rerun its stage calls for in `problem.hint` whatever the
  failure: one of an unknown type then has that summary as its
  `problem` and `-32603` as its `error_code`, as the write's envelope
  had. A row the daemon left `running` when it stopped is
  settled when the queue worker starts: an ingest goes back to
  `pending` and runs again, while a maintenance job is marked `failed`
  and is not run again on its own, since it may have stopped halfway
  through dropping or rewriting a store. Its `problem` names the
  library and the operation, and its hint the step that finishes the
  work: a fresh `vectors reset` on that side for a reset, a fresh
  `remove` of the same item for a removal, whose confirmed fingerprint
  the interrupted run has already changed, and `queue retry --job` for
  the rest. `schema_version` is what
  the document on disk records; `binary_schema_version` is what the
  serving daemon reads. The first is at or below the second — a document
  above it is refused at start-up, so a daemon serving this call never
  holds one — and they differ until the daemon next writes the document,
  which relabels it at the serving binary's version; with a queue worker
  that first write is the worker's start-up save.
- `queue.pause` — `{ ok: true, paused: true }`. Stops the worker
  picking up new jobs; a running job finishes. The pause is persisted in
  the queue document, so it survives a restart.
- `queue.resume` — `{ ok: true, paused: false }`.
- `queue.clear` — `{ ok: true, paused, cleared }`. Drops every
  not-yet-running job; a running job is untouched. `paused` reports the
  pause flag as it stands after the trim.
- `queue.retry` — `{ state?, job_id? }` → `{ ok: true, retried,
  held, paused }`. Exactly one of the two selects the rows: `state` is one of
  `failed`, `needs_ocr`, `cancelled` and selects every row in that
  state; `job_id` is an id or a part of one, matched anywhere in the
  id as `ingest.cancel` matches it, that must resolve to one row, which
  must be in one of those three states. A `state` selection leaves a
  maintenance job as it was and holds it, since retrying one reruns a
  confirmed and often destructive operation; a `job_id` retries one
  like any other row, without the confirmation the operation took when
  it was queued. Each other selected row whose library
  is mounted is flipped back
  to `pending` in place — same id, same position, same submit-time
  flags — with `started_at`, `finished_at`, `error`, `problem`, and
  `merged_into` cleared, so the worker's next tick picks it up as a fresh
  submission. A selected row whose library is not mounted — skipped at
  bring-up or unmounted since — is held: left exactly as it was, error
  and problem included, since a rerun could only fail on the library.
  `retried` lists the full ids flipped and `held` one `{ id, library,
  reason }` per row held, each in queue order, where `reason` is
  `maintenance` or `library_not_mounted`; a maintenance job is held as
  `maintenance` whatever its library. A `state` that matches no row
  returns two empty lists. `paused` mirrors
  the queue flag: a paused queue holds the rows until `queue.resume`.
  The queue spans libraries, so the reply carries no top-level `library`.
  Which libraries are mounted is read under the queue lock that
  `library.unmount` counts queued work and removes a library under, so
  a row flipped here is counted by an unmount that follows.
  Refusals: `-32602` for a selection that is not exactly one of the
  two, a `state` outside the three, or a `job_id` that resolves to a
  row in another state (the message names that state); `-32011` for a
  `job_id` that matches no row or more than one; `-32010` for a `job_id`
  that resolves to a retryable row whose library is not mounted, with
  the job and the library in the message, the recorded reason in
  `data.detail` when the daemon recorded one for the library, and the
  mount and the retry to run in `data.hint`, each named once: after the
  record's own hint, which already closes with the mount, only the
  retry follows.
  The state check comes first. Emits one `queue.tick`.
- `library.list` — array of `{ name, dimension }` entries,
  one per mounted library: the daemon's served set.
- `library.info` — full status card for one library;
  `params.name` selects which.
- `library.create` — `{ name, root, index_profile? }` →
  `{ name, data_dir, uuid, registry, mounted, reason?, library }`.
  Create a library at the data root `root`, an absolute path, register
  it under `name` in the registry this daemon reads, and mount it, on
  one call. Only a root that holds no library is created at: everything
  is judged before anything is written, in this order — the root
  (relative, inside a macOS application bundle, not a directory,
  carrying an identity manifest, readable or not, or either side's
  catalog, or the root of a registry entry under any name), the name
  (one that breaks the library-name rule, or that the registry already
  gives to another root), and `index_profile` (one that does not
  resolve on this host or does not pass validation). Each refusal is
  `-32602` with its next step in `data.hint`; a root that holds a
  library is brought in with `bookrack libraries register <root>`,
  which keeps what is there. Then the skeleton directories are created,
  the identity manifest is written with a new uuid and the profile
  reference, and the entry is registered caching both, its
  `mount_at_start` left unset. A write that fails takes back the
  manifest and the directories the call created, and the call answers
  with the failure's cause. `registry` is the registry file the entry
  went to; `uuid` the identity the manifest and the entry carry. A
  mount that fails does **not** undo the creation: the reply carries
  `mounted: false` and `reason`, the three-part reason the same
  `library.mount` would answer with, closed with `bookrack libraries
  mount <name>`, and the library is recorded as not served with that
  reason, as a skipped one is. `library` names the new library. Being
  a write, it takes the write mutex, and it fires `library.changed`
  for the library once it is served. `bookrack init` sends it when a
  daemon answers on the session lock's control socket, and creates the
  library in its own process with the same judgement when none does.
  MCP gains no creation tool: creating a library is an operator action.
- `library.fork` — `{ new_name, data_dir, library }` →
  `{ new_name, data_dir, mounted, mount_error, library }`. `library`
  names the *source*, in the params and in the reply — the one method
  that holds two libraries at once, so it is written out rather than
  inherited.
  Clones
  the served library into a sibling registry entry: the envelope store is
  hardlinked where the filesystem allows, the catalog and corpus are
  copied, and the vector store is deliberately not carried over, so the
  clone starts unstamped and awaits its own `vectors reset`. Writes the
  registry, then mounts the clone, so it is served on the same call and
  no restart is involved. A mount that fails does **not** roll the fork
  back — the library is built and registered by then, and undoing it
  would delete data to report a serving problem. Such a fork still
  succeeds, with `mounted: false` and `mount_error` naming the reason;
  the repair is `library.mount` against the name the fork registered.
  Fires `library.changed` for the source, and for the clone as well
  when it is mounted.
- `library.mount` — `{ name }` → `{ ok: true, name, library }`. Open the
  registered library `name` and add it to the served set, without a
  restart. `name` is a registry name, never a path: registering a root
  stays a separate act, with its own failure modes. The mount runs the
  same checks bring-up runs, in bring-up's order — a root that is not
  the library the entry registers (one carrying neither a manifest nor
  library data, which is an empty mount point; one holding library data
  whose manifest is gone; or another library's root), a root another
  mounted library already claims, an embed backend that cannot serve, and a
  reranker backend that cannot be had — its model or `llama-server` not
  installed, the supervised server serving another model, or the
  backend not answering — are each refused, so a library that starts
  cleanly also mounts cleanly. Returns `-32010` when the registry does
  not carry the name, `-32602` for a refused consistency check, `-32017` when
  another process holds the root's lock, and `-32018` when the entry's
  data root is not there or the library's stores cannot be served by
  this build; a failure opening the library takes the code the error
  mapping assigns its cause. Each of these carries the reason and hint
  bring-up records when it skips the same library, word for word: the
  hint names the repair and closes with `bookrack libraries mount
  <name>`, said once. A
  library bring-up skipped is mounted the same way once repaired, and a
  success clears its record, so a call naming it resolves from then on.
  A refusal of a library the registry carries is recorded as the reason
  it is not served, in place of the one recorded before, so a call
  naming it afterwards carries this refusal's reason and hint.
  Being a write, it takes the
  write mutex — a concurrent write sees `-32001 busy` for the second or
  so a mount takes — and fires `library.changed` on success.
- `library.unmount` — `{ name }` → `{ ok: true, name, library }`. Stop serving
  `name` and give its data root back. Any library unmounts, the last
  one included, which leaves the daemon serving none. One is refused: a
  library with pending or running queue jobs (each would fail on its
  next pull), as `-32602` naming the next step. The root lock is
  released when the last caller still using the library is done, which
  may be after this call returns: a read in flight when the unmount
  landed keeps the root held until it finishes, so a client that must
  see the root free polls for it rather than assuming the return. The
  library's hold on its reranker backend is given back before the
  reply: a supervised backend no other mounted library holds is stopped
  first — TERM, then KILL after the grace. The library is recorded as
  not served, with the reason `unmounted by the operator` and the mount
  command as its hint, so a call naming it is refused with that reason
  rather than as an unknown name.
  Fires `library.changed`.
- `events.subscribe` — `{ subscribed: true }` followed by an
  immediate snapshot bundle of `daemon.state`, `queue.list`,
  `queue.tick`, `library.list`, `mcp.availability`, `daemon.version`.
  The mounted set arrives as `library.list`; `library.changed` is an
  increment on it and has no snapshot. The subscription is in place
  before the reply is written, so every event published after the
  reply reaches the connection, behind the snapshot bundle.
- `events.snapshot` — explicit re-fetch of named channels;
  `params.channels` is the list to refresh.
- `logs.tail` — `{ n? }` → `{ events, returned }`. Snapshot the most
  recent `n` events from the daemon's in-memory log ring buffer,
  oldest first. `n` defaults to 100 and is capped server-side at
  1024. Peer of the `session.logs_tail` MCP tool; same backing
  buffer.
- `verify.run` — `{ library }`; the cross-store verify report. Read-only:
  each store is opened through its own read-only door, which takes no
  write lock, so the report answers alongside a write in flight rather
  than queueing behind the write mutex. Each store reports for itself:
  one that cannot be read carries its reason in its own `*_error` field
  and leaves the others untouched. The book pipeline's findings
  (`catalog.db`, `corpus.db`, `lancedb/`, intake files under `books/`)
  sit at the top level; the paper pipeline's (`papers_catalog.db`,
  `papers_corpus.db`, `lancedb_papers/`, intake files under `papers/`)
  sit under `papers` with the same field names. `reference_missing`,
  `reference_schema_ok`, and `reference_schema_error` report whether
  `reference.db` opens read-only at the schema version this build
  reads — a version check only: unlike the catalog and corpus doors,
  this one does not verify table shapes. A root with none of the five
  databases (`not_initialised`), a pipeline with neither store on disk,
  an absent `reference.db`, and an absent vector sidecar are how a fresh
  or single-pipeline library looks and are not errors —
  `vectors_meta_error` is populated only when the sidecar is there and
  unreadable. Three lists on each pipeline name derived data whose
  intake row is gone, by intake id, ascending:
  `orphan_corpus_partitions` (corpus partitions),
  `orphan_item_states` (pipeline-state rows in the catalog), and
  `orphan_envelopes` (envelopes directly under the pipeline's intake
  directory, named as that pipeline's or in the unprefixed legacy
  form). Each is present once the catalog opens and the store or
  directory it is compared with is read; an absent corpus or directory
  holds nothing and gives an empty list. A list that could not be built
  is absent, with the reason in `orphan_scan_error` (the first failure
  is kept) unless its store did not open, whose own `*_error` field
  says why. The method returns findings, not a verdict; `bookrack
  verify` judges them on the client side and exits `1` when any of
  these holds on either pipeline: `catalog_schema_error`,
  `corpus_schema_error`, `intake_scan_error`, `vectors_meta_error`, or
  `orphan_scan_error` is set; exactly one of `catalog_missing` /
  `corpus_missing` is true (half a pipeline is a damaged one, not an
  unused one); or `missing_intake_files` or one of the three orphan
  lists is non-empty. It also exits `1` when
  `reference_schema_error` is set, a version behind this build's
  included, since the read path refuses that store the same way.
  `not_initialised`, an unused pipeline, an absent `reference.db`, an
  absent vector sidecar, and any `vectors_churn` value exit `0` — not
  built is not broken, and a rebuild is `bookrack vectors rebuild`'s to
  decide.
  The report is printed as text, or as the raw result under `--json`,
  before the exit code is set, so a script has both.
- `diagnose.run` — `{ library, out?, days?, no_scrub? }` →
  `{ library, out_path, files, scrubbed, scrub_gaps }`. Bundles crash
  reports, recent logs, and a catalog snapshot for a bug attachment.
  `library` selects the library whose catalog, stores, and audit
  overlay are snapshotted and under whose root the bundle lands when
  `out` is absent, and the result echoes it. The logs and crash reports are
  the process's, read from the daemon state directory first, and the
  bundle's `manifest.json` records the library under `library`.
  Scrubbed of local paths and titles unless `no_scrub` is set: the
  named library's root, the roots of every other library the daemon
  serves, and the daemon state directory each fold to a placeholder,
  since a shared log line about one library carries that library's
  root into another's bundle. `scrub_gaps` names the redactions
  that had no input to work from, or had one worth doubting:
  `["home_dir"]` when the host exposed no home directory at all, and
  `["home_dir_unverified"]` when `HOME` named a directory that does not
  exist, which leaves rule 3 folding a prefix nothing in the bundle
  begins with. Either way a caller can warn before the bundle leaves
  the machine; the list is empty on full coverage and empty when
  `scrubbed` is `false`.

## Methods (Phase 2)

- `ingest.submit` — `{ paths, library, priority?, force?,
  recursive?, hold_for_metadata?, audit_profile? }`, or in its rule
  form `{ rule, source?, allow_partial?, library, priority?, force?,
  audit_profile? }` → `{ job_ids: [<uuid v7>] }`.
  Appends jobs to the persistent queue document; the worker picks
  them up on the next 200 ms tick. The file form is described first.
  When `recursive` is `true`,
  every directory in `paths` is walked depth-first and expanded to
  its supported-format files before enqueueing; files passed
  directly are enqueued verbatim. With `recursive` omitted or
  `false`, directory paths reach the worker as-is and fail there.
  `hold_for_metadata` is retired and kept only so earlier clients are
  served: `true` is refused with `-32602` in either form, before a
  job is queued, and `false`, which every earlier client sends, is
  accepted and ignored. A book is embedded as it is ingested.
  `audit_profile` resolves in three ways: absent, the daemon's startup
  profile applies; set to a built-in (`default` / `trust-source` /
  `strict`), that name rides on every enqueued job and the worker
  reloads it before running the ingest; set to anything else, the call
  is refused with `-32602 invalid params` before a job is queued, and
  the error's `detail` lists the accepted names.

  The rule form queues one job that ingests the book a rule file
  describes. `rule` is the rule file and `source` the scan PDF its text
  was produced from; both are absolute paths, since the daemon does not
  share the caller's working directory. `allow_partial` accepts text
  that leaves pages of `source` uncovered and is only meaningful with
  it. The submission is checked before anything is queued: the rule
  file parses, describes a book, and names at least one member file;
  and with `source`, the rule can number its units, `source` is a
  file, and the library holds it as a book waiting for OCR. Each
  failed check is `-32602` with the three parts of the refusal, and no
  job is written; what can only be judged by reading the members — a
  unit that cannot be cut, pages `source` has and the text does not —
  fails the job instead. The two forms do not mix: `rule` beside a
  non-empty `paths` or `recursive`, and `source` or `allow_partial`
  without `rule`, are each `-32602`. The reply
  carries the one job's id in `job_ids`.
- `ingest.cancel` — `{ job_id }` → `{ ok: true, job_id }`. Marks the
  one pending or running job whose id contains `job_id` as cancelled:
  the full id or any part of it, matched anywhere. A pending job then
  never runs. A running job, ingest or maintenance, is not
  interrupted: it runs to its end, and the row then records how it
  ended, overwriting `cancelled`. A UUIDv7 leads with
  its millisecond timestamp, so jobs queued within the same minute
  share their leading characters and a part of the random tail is what
  tells them apart. A `job_id` that matches no pending or running job,
  or more than one, is `-32011`. The reply's `job_id` is the full id
  the fragment resolved to. The queue spans libraries, so the reply carries no `library`;
  `queue.list` reports it per row.
- `glean.submit` — `{ paths, library, priority?, force? }` →
  `{ job_ids: [<uuid v7>] }`. The paper-pipeline peer of
  `ingest.submit`: appends one glean job per path to the same
  persistent queue, and the worker runs the paper ingest (identify →
  structure → audit → embed). Directory paths are not expanded here.
- `metadata.set` / `metadata.clear` / `metadata.void` /
  `metadata.reaudit` / `metadata.ack` / `metadata.approve` /
  `metadata.reject` / `metadata.reopen` — same params as the
  `bookrack metadata` subcommands, plus `library`; `metadata.reopen`,
  which has no subcommand, takes `approve`'s `{ book, reason?,
  library }`. Each returns `ok: true`, `library`, and `book` with what
  the write recorded, in the field names the MCP write tools use:
  - `set` / `clear` / `void` → `{ field, audit_id, actor_kind,
    actor_detail, changed }`; `ack` / `approve` / `reject` / `reopen`
    / `contributor_remove` → the same without `field`;
    `contributor_add` adds `contributor_id`. `audit_id` names the
    `metadata_audit` row the edit wrote; `changed` is false for an
    edit that changed nothing, which is still audited.
  - `reaudit` → `{ verdict, previous_verdict, confidence,
    previous_confidence }`, the previous pair `null` when nothing was
    stored. A re-audit writes no audit row.

  `metadata.reaudit` additionally accepts `audit_profile?`, which
  routes through the same built-in set as `ingest.submit` for the
  re-audit it triggers, and is refused with `-32602` when it names
  nothing in that set. The other writes in this family do not call
  the audit and reject the field at the CLI white-list; the
  daemon-side helper passes `None` for them. `metadata.approve`
  records the review and nothing else: a book parked at the metadata
  gate stays there until it is ingested again. `metadata.reopen`
  returns the review row to `pending` after an ack, approve, or
  reject, so the book is on the review queue again; the reason, when
  given, lands on the audit row. `metadata.void`
  (added post-Phase 5) writes a NULL override that suppresses a
  field's extracted value until a correct one is set;
  `metadata.clear` removes it. `metadata.reaudit` (same vintage)
  re-runs the plausibility audit from the book's cached extraction
  envelope, refreshing the stored verdict / confidence; the review
  status is untouched.
- `metadata.contributor_add` / `metadata.contributor_remove` — curate
  the contributor rows: `contributor_add` writes an
  `origin = "user"` attribution that re-ingest preserves and
  `find_books` matches; `contributor_remove` deletes one row by the
  `contributor_id` that `show_book` lists, whatever its origin.
- `vectors.rebuild` / `vectors.reembed` / `vectors.reset` /
  `vectors.drop` — mirror the matching `bookrack vectors` actions.
  `vectors.drop` takes `{ yes? }`; the daemon rejects the call
  without `yes = true`. All four take `library`. None of them runs the
  write on the call: the execute call queues it as a maintenance job
  on the library's book side, at normal priority, and answers
  `{ job_ids: [id], library }`. The queue worker runs the job in turn
  with every ingest and glean, one job at a time, so a write never runs
  beside a job on the same store; it holds the side's intake lock, as
  an ingest does, and leaves the write mutex free. The job's `result`
  is the report below; a job that fails records on its row the error
  envelope the call would carry for the same failure: `error_code`,
  and `problem` for its `message` and `data` (see `queue.list`). While the queue is paused the
  call is refused with `-32018` before anything is queued, and a
  `plan_id` it presents stays registered for the call that follows a
  `queue.resume`. A `vectors.rebuild` naming a `kind` outside the ANN
  set is refused with `-32602` when it arrives. When the job ends, the
  daemon's warm vector store rebinds to the store the job left, so a
  search reads it with no restart, unless the store's build stamps name
  a model other than the one the daemon embeds queries with: a reset to
  a new model is searched once the daemon restarts. Reports, the job's
  `result`, beside `library`:
  - `vectors.rebuild` → `{ ok: true, kind, num_partitions,
    num_sub_vectors?, num_bits?, nprobes, refine_factor? }`, the
    configuration the index was built with.
  - `vectors.drop` → `{ ok: true, kind: "brute-force" }`, the kind the
    store is left at.
  - `vectors.rebuild` and `vectors.drop` create nothing on a library
    they cannot act on: with no `vector_dim` stamp on the corpus they
    answer `-32602` (nothing ingested yet), and with the stamp present
    and the vector table missing they answer `-32018`, whose hint names
    `vectors reset`. The paper-side methods answer alike.
  - A `vectors.reembed` execute leg whose plan selected no intake — an
    empty library, or `stale_only` with nothing stale — replies with
    zero counts and touches nothing: it opens no store, so creates
    none, and registers no `pipeline_runs` row. `papers.vectors_reembed`
    answers alike.
  - `vectors.reset` → `{ ok: true, resumed, intakes_reembedded,
    chunks_written, skipped_empty }`, the counts of this pass alone:
    a resume reports what it picked up, not the library's totals, and
    a resume with nothing waiting at `Extracted` reports zeros. A
    failure while the reset re-embeds appends to the failure's hint the
    step to rerun with `resume = true`. A failure while it clears the
    library — the stamps, the vector table and its sidecar, the items
    it puts back to `Extracted` — leaves no item for a resume to pick
    up, and appends the step to run the whole reset again instead. A
    failure while the reset is being set up — before anything changed
    — appends neither. When the
    library's index profile declares `embed.dim`, the reset checks it
    against the backend's output dimension before it changes anything,
    confirming a mismatch with a request the dimension cache cannot
    answer, and refuses a mismatch with `-32602` and no resume step.
    The code alone does not say whether a reset changed anything — a
    model that goes missing mid-pass is `-32602` too — only the rerun
    step in the hint does.
- `corpus.rebuild` — `{ include_vectors?, book?, stale_only?, dry_run?,
  yes?, library }`. The execute leg queues the rebuild as a
  maintenance job on the book side and answers as `vectors.*` do, with
  the same refusal while the queue is paused. The job's `result`,
  beside `library`, is `{ rebuilt, missing_envelope, mismatched,
  failed }`, the intakes of the plan by what became of them (`failed`
  as `{ intake_id, error }`), then the step that followed: without
  `include_vectors`, `stamped_from_existing_chunks`, whether the corpus
  was stamped from the chunks the vector store holds; with it,
  `reembedded_intakes` and `reembedded_chunks`.
- `stamps.reconcile` — `{ library }`, queued as a maintenance job on
  the book side like `vectors.*`; the job's `result` is `{ ok: true,
  embed_model, vector_dim, chunk_version, normalize_version, library }`.
  It stamps a corpus that carries no index stamps with this build's
  values, or confirms the ones it carries, and reports them. A corpus
  stamped with other values fails the job with the `-32018` of the
  mismatch, whose hint names the book side's repair, and is left as
  it was: the stamps are not rewritten.
- `papers.corpus_rebuild` —
  `{ include_vectors?, paper?, stale_only?, dry_run?, yes? }`. Peer of
  `corpus.rebuild` for the paper pipeline; reconstructs
  `papers_corpus.db` from envelopes in `papers_dir` and reseats each
  abstract leaf from `node_publication_attrs`. Its execute leg queues
  a maintenance job on the paper side and reports in the shape of its
  peer.
- `papers.vectors_rebuild` / `papers.vectors_reembed` /
  `papers.vectors_reset` / `papers.vectors_drop` — peers of
  `vectors.*` against `lancedb_papers`. Same param shapes; the
  reembed variant takes `paper?` instead of `book?`, and
  `papers.vectors_drop` takes `{ yes? }` with the same
  `-32012` gate as `vectors.drop`. Each queues its write as a
  maintenance job on the paper side, answers as its book-side peer
  does, and reports in the shape of its peer.
- `papers.stamps_reconcile` — `{ library }`; peer of
  `stamps.reconcile` against `papers_corpus.db`, queued on the paper
  side, with the same refusal of a corpus stamped with other values,
  whose hint names the paper side's repair, and reporting in the shape
  of `stamps.reconcile`.
- `papers.dryrun` — `{ path, out?, no_chunk?, library }`. Peer of `dryrun` for
  the paper pipeline; writes a paper-shaped JSONL plus a summary
  sidecar under `<data_root>/dryruns/dryrun-paper-...`. Reports
  IDENTIFY hit rates (DOI / arXiv / ISSN / venue / title / year /
  abstract) and the predicted STRUCTURE node shape per file. Extracts
  with the library's audit profile and heading patterns, overlays
  included, as a glean does. A read, as `dryrun` is.
- `papers.metadata.reaudit` — `{ intake_id, audit_profile?,
  library }`. Re-runs the paper-side metadata audit against the
  intake's cached extraction envelope and writes back everything the
  judgement produced: the `confidence` / `audit_verdict` rollup on
  `node_publication_attrs`, the whole audit projection row
  `library.show_paper` reports from, and the report JSON in the review
  row's notes. The base attrs, the contributors, and the review
  *status* stay as they are. The projection row is attributed to no
  pipeline run — a per-item re-audit does not open one. The named
  profile (`default` /
  `trust-source` / `strict`) takes precedence; absent it, the
  `<data_root>/audit-rules/paper_audit_profile.local.toml` overlay
  applies on top of the shipped default. A name outside the set is
  refused with `-32602`. The paper side keeps its own built-in set:
  it holds the same three names as the book side today, but the two
  are checked separately and are free to diverge.
- `papers.metadata.set` — `{ intake_id, field, value, reason?,
  confirmed?, library }`. Writes an override on one paper field. `field` must
  belong to the editable set
  (`title`, `subtitle`, `publisher`, `year`, `language`, `series`,
  `doi`, `arxiv_id`, `issn`, `container_title`, `abstract_text`,
  `csl_type`). `confirmed` marks the override as having been checked
  against the source.
- `papers.metadata.clear` — `{ intake_id, field, reason?, library }`.
  Removes the override row on one field, reverting to the extracted
  value. Returns `{ removed: bool }`.
- `papers.metadata.void` — `{ intake_id, field, reason?, library }`.
  Writes a value-less override row so the field reads as
  deliberately empty rather than extracted.
- `papers.metadata.ack` / `.approve` / `.reject` / `.reopen` —
  `{ intake_id, reason, library }` for `ack` and `reject`,
  `{ intake_id, reason?, library }` for `approve` and `reopen`. Move
  the review row through the four states; the row is attributed to the
  surface that called, the way every other curation write is.
  `reopen` returns the row to `pending` after an approve / reject.
  `reason` lands on the audit row and nowhere else: the report JSON
  glean wrote into the review row's notes is left alone. The two
  verbs that demand one are the two that overrule a judgement — a
  missing `reason` on either is refused with `-32602` at parse time,
  matching the book side.
- `papers.metadata.contributor_add` — `{ intake_id, role, name,
  family?, given?, orcid?, reason?, library }`. Appends a
  curator-authored contributor row after every extracted one.
- `papers.metadata.contributor_remove` — `{ intake_id,
  contributor_id, reason?, library }`. Removes a contributor row by id from
  the named paper; returns `{ removed: bool }`. The row must belong to
  that paper — the surrogate id alone addresses a row anywhere in the
  catalog, so a mismatched pair is refused with `-32602` rather than
  deleting a bystander's attribution.

  Every `papers.metadata.*` method above that takes an `intake_id`
  checks that it names a real paper intake before writing, and answers
  `-32602 invalid params` naming the id when it does not. The check
  bounds new rows only: the paper override, review, and contributor
  tables carry no foreign key onto `intakes`, so rows written against
  a phantom id before the check existed are still present, and
  `papers.remove` does not cascade them away.

  Every `papers.metadata.*` method rejects a parameter it does not
  know with `-32602`, so a name that has been retired or mistyped is
  answered rather than dropped on the way to a success envelope. Each
  one also appends a `metadata_audit` row carrying the actor, the
  field, the value it replaced, and the `reason` when one was given.

  Every `papers.metadata.*` method runs through the same write path as
  its book-side peer: the daemon's write mutex makes it exclusive with
  every other control-plane write, MCP is paused for the duration, and
  a successful call broadcasts `library.changed` naming the library it
  wrote. The queue worker does not take that mutex, so a curation write
  runs alongside a queue job on the same library; the two are
  serialized only by SQLite's write lock on the catalog they share.
  `papers.metadata.reaudit` is the exception: it also needs the
  library's paper intake lock, which a glean job and a paper vector job
  hold while they run. It takes that lock after the write mutex
  without waiting for either, so while either runs on the library the
  re-audit answers `-32001`
  with `retryable: true` at once: it holds no mutex, pauses no MCP
  write tool, and writes nothing. It runs once the job has ended
  (`bookrack queue wait`).
  None of them enqueue work, so all of them serve on a daemon without a
  queue worker.

- `remove` / `papers.remove` — `{ intake_id?, sha?, dry_run?, yes?,
  plan_id?, library }`.
  Exactly
  one of `intake_id` or `sha` must be set on the dry-run leg; the
  execute leg presents the `plan_id` returned by dry-run and the
  daemon rejects the call without `yes = true`. A selector that
  resolves to no intake, and a data root that holds no catalog at all,
  are both `-32602`. The execute leg queues the removal as a
  maintenance job on its side and answers as `vectors.*` do, with the
  same refusal while the queue is paused. The job's `result`, beside
  `library`, is `{ intake_id, source_sha256, intake_row_existed,
  catalog_deleted }`: `intake_row_existed` is `false` when an earlier
  removal that stopped part way had already deleted the `intake` row,
  and `catalog_deleted` counts the catalog rows deleted, by table, with
  their `total`. The job fails with `-32016 plan target drifted` when
  the plan's target moved since the dry run — the intake is gone, or
  its state no longer matches the fingerprint the plan pinned — and
  deletes nothing; the plan id is consumed either way, so recovery is
  a fresh dry-run leg. While the job runs it holds the write mutex, as
  a control-plane write does: the curation writes sent meanwhile are
  refused busy and MCP is paused, so none lands on the item while it
  is part way removed. `papers.remove` is the paper-side peer, with
  the same three refusals.
- `dryrun` — `{ path, out?, stdout?, no_chunk?, audit_profile?,
  library }`.
  Writes the JSONL plus a summary sidecar under `<data_root>/dryruns/`.
  `audit_profile`, when set to a built-in, resolves through the shared
  set for this dryrun only; absent means the daemon's overlay-resolved
  default profile; any other name is refused with `-32602` before any
  source is read.
  `dryrun` and `papers.dryrun` are reads (`kind` `read`, not
  queue-bound): they take no write session, so they answer while a
  write is in flight, pause no MCP write tool, and are served on a host
  without a queue worker. They write their report and nothing to the
  library's stores, and register no `pipeline_runs` row, so `bookrack
  runs list` does not list them. The reply is the outcome alone, with
  no `library` key: `jsonl_path`, `summary_path`, `summary`, and
  `file_count`.

Every write method requires `library`: the registry name of the
library it acts on (*Library-level calls name their library*). The
queue-submitting methods — `ingest.submit` and `glean.submit` —
resolve the name before the job is written, so the row carries the
library it will run under, and a submit naming no library writes no
row. The resolved library is
confirmed mounted again in the same step that writes the row, and
`library.unmount` counts queued work and removes the library in one
step of its own, so a submit racing an unmount of its library ends one
of two ways: the unmount lands first, and the submit is refused with
`-32010` and writes no row; or the row lands first, and the unmount is
refused for queued work (`-32602`) and the library stays mounted. A name the
registry does not know is
refused with `-32010 invalid library` before any store is opened, and
a plan id minted against one library is not redeemable against
another (`-32015`). `papers.remove` and the `remove` / `corpus.rebuild`
/ `vectors.reembed` execute legs scope their plan ids the same way.

Every method that goes through the write mutex names the library it
acted on in its success reply: `library` is the registry name the call
named. A method that already returns
an object keeps
every field it had; `library` is added beside them. The dry-run leg of
a two-step write names the library it planned against the same way,
though it takes no mutex. `library.fork`
reports the source library there, next to `new_name`;
`library.mount` and `library.unmount` report the same name in `name`
and `library`.

Every call over the control socket is attributed to the control plane:
the audit rows a write leaves carry `actor_kind = human` and
`actor_detail = control_plane`, as does the `actor_detail` a write
reply reports, and each call's row in the tool-call log carries
`source = control_plane`. An earlier build recorded the same calls as
`cli`; those rows are not rewritten, and the audit-trail reads report
each row with the attribution it was written under.

`diagnose.run` and `doctor.gather` take `library` too, although
neither is a write: half of what each gathers belongs to one library —
the catalog snapshot, the audit overlay, and the bundle's landing
place; the store rows, open runs, and free disk — and that half follows
the selection. The other half is the process's — the log stream and
crash reports, the daemon's listening address and state directory —
and is the same whichever library is named. `diagnose.run` requires
the library; `doctor.gather` reports the process alone without one.

Every write command that runs on the call takes the runtime-wide
write mutex on entry; a second concurrent write returns `-32001 busy`.
The maintenance writes — `vectors.*` and `papers.vectors_*`, the
corpus rebuilds, the stamps reconciles, and the removals — are queue
jobs instead: their execute calls take no mutex and answer once the
job is queued, and the queue worker runs them one at a time with the
ingests and gleans. A job leaves the mutex alone, so a write command
runs alongside it (see `working` under the `daemon.state` event),
except a removal, which waits for the mutex when its turn comes and
holds it while it runs: a write sent meanwhile answers `-32001 busy`
until the item is gone. The dry-run legs — the
`dry_run` legs of `remove`, `papers.remove`, `corpus.rebuild`,
`papers.corpus_rebuild`, `vectors.reembed` and
`papers.vectors_reembed` — are reads and take no mutex: each answers
while a write is in flight, pauses no MCP write tool, changes no
library, and publishes no `library.changed`. Nothing holds a plan's
target still between the two legs, nor while the job waits its turn.
The job checks it again before it writes, and refuses one that moved:

- A removal (`remove`, `papers.remove`) derives the plan again and
  compares its fingerprint: the intake's status and source hash, its
  corpus nodes and vector rows, its envelope and whether it is on disk
  (a paper's source PDF too), and the count of every catalog row the
  removal deletes. An intake that is gone, or a fingerprint that moved,
  fails the job with `-32016`, and nothing is deleted.
- A rebuild (`corpus.rebuild`, `papers.corpus_rebuild`) requires every
  pinned intake to be in the catalog still, at `extracted`,
  `dedup_hold`, or `embedded`, when its job runs. One that is not fails
  the job with `-32602`, and nothing is rebuilt. An intake whose
  envelope went missing or no longer matches its source hash is
  reported in `missing_envelope` or `mismatched` instead.
- A re-embed (`vectors.reembed`, `papers.vectors_reembed`) requires
  every pinned intake to be at `embedded` still when its job runs. One
  that is not fails the job with `-32602`, and no vector is written.

An intake registered after the dry run is not in the plan, and the
job leaves it alone. The dry runs `dryrun` and `papers.dryrun`
are reads too and take no mutex.

Destructive methods that take a `yes` parameter — `corpus.rebuild`,
`papers.corpus_rebuild`, `vectors.reembed`, `vectors.reset`,
`vectors.drop`, `papers.vectors_reembed`, `papers.vectors_reset`,
`papers.vectors_drop`, `remove`, `papers.remove` — require
`yes = true` and reject `yes = false` with `-32012 confirmation
required` before any work runs. The control plane never prompts on
the caller's behalf, so clients must surface the confirmation
locally and only then resend with the flag set. `dry_run` paths
(rebuild / reembed / remove) and `resume` paths (reset) are exempt
because they do not destroy data on this call; the `remove` execute
leg, identified by the presence of `plan_id`, is not exempt and
must carry `yes = true`.

## Methods (library read proxies)

Operator-facing read pathway: each method below is a row of the one
method table in `bookrack-ops` that the MCP tools are served from too —
the `library.*` reads, `reference.lookup` and `reference.overlay_set`,
and the book-side `metadata.*` writes but `metadata.reopen`. The dry
runs `dryrun` and `papers.dryrun`, `metadata.reopen`, and the
paper-side `papers.metadata.*` writes are rows of the same table,
described under *Methods (Phase 2)*; MCP does not carry them. A row declares its params once
and runs one body whichever transport the call arrived on, so `bookrack
rpc call <method> '<json>'` over the control socket reaches the same
code path agents exercise over MCP HTTP, and a read returns the body
the MCP tool of the same name returns. None of the reads take the write
mutex; they read straight from the catalog and corpus handles the
daemon already holds.

All of them require a `library` param naming a mounted library; a call
naming none is `-32602` (*Library-level calls name their library*). A
name the registry does not carry, or carries and does not serve, is
reported as `-32010 invalid library`, the same code the write-class
handlers raise for the same parameter. Every other failure
takes the code the shared
mapping layer assigns (see *Error mapping* above): a node addressed
with the wrong read shape, an `index_profile` reference naming no
defined profile, an embedding model the backend does not hold, or an
empty search query is `-32602` with its detail and hint; an embedding
backend or a reranker that did not answer, or answered that it is
overloaded, is `-32017`, retryable; a store this build cannot serve is
`-32018`; a fault is `-32603`.

- `library.stats` — aggregate counts over the library. Its
  `intake_counts_by_status.needs_ocr` counts every scan source the
  library holds, those whose text has since been ingested through a
  rule file included; the scans still without text are the page
  `library.find_books` returns under `awaiting_text: true`.
- `library.categories` — `{ library }` → `{ categories: [{ category,
  books }], uncategorised, total }`; the library-wide category
  distribution, most-used first and by name within a count, plus the
  books no category reaches. A book carrying several categories is
  counted under each, so the category counts do not sum to `total`;
  `uncategorised` and the categorised books together do. This is the
  browse entry to the `categories` filter below: a tag it lists is one
  `find_books` can match, and a library nobody has tagged reports every
  book under `uncategorised` rather than promising a filter that
  matches nothing.
- `library.list_books` / `library.find_books` — paginated registry
  browse and filter. `library.find_books` accepts a `categories`
  list that matches books tagged with at least one of the listed
  category strings in `node_categories`, and a `statuses` list naming
  lifecycle states in the form a row reports them (`pending`,
  `extracted`, `dedup_hold`, `embedded`, `aborted`, `needs_ocr`) — a
  name outside that set is refused with `-32602` rather than dropped.
  `aborted` is accepted and matches the rows an earlier version left
  in it; nothing writes it now.
  Its `title_substring` matches the title the row reports — the
  extracted value with the curator's corrections applied — so a book
  answers the title it is shown under. To filter on what the pipeline
  extracted, which is the question a review pass asks, use
  `library.list_metadata`. A `language` list matches the reported
  language, hitting on any one of the values named; the tag is
  compared as text and is not normalised, so match what the row
  reports. `awaiting_text: true` matches only the scan sources the
  library holds no text for: a `needs_ocr` row with no book derived
  from it in `embedded`, `extracted`, or `dedup_hold`. `statuses:
  ["needs_ocr"]` alone also returns the scans whose text is already in
  the library. On such a page, and on no other, each row carries an
  `awaiting_text` object: `{ source_path, stored_path, original_path,
  sha256, pages, reason }`, where `source_path` is the stored copy when
  there is one and the original path otherwise, and `reason` is the
  message of the latest audit row that rejected the text layer. The
  CLI peer is `bookrack find --scope book --awaiting-text`. The CLI's
  `bookrack list` and `bookrack find` reach these
  and their paper-side peers, but their `--json` is a shape the CLI
  assembles from one or both sides — it is not this method's response
  verbatim.
- `library.show_book` / `library.show_toc` — per-book bibliographic
  record and paginated TOC; `null` when the intake id is unknown.
- `library.read_context` / `library.read_span` — passage windows by
  anchor leaf or organizing node.
- `library.show_metadata_audit` / `library.show_metadata_report` —
  stored audit verdict and the recomputed per-field plausibility
  report. The report grades under the library's audit profile and audit
  data overlays under `<data_root>/audit-rules/`, read when the call
  arrives — the rules `metadata.reaudit` stores under — so a report and
  the re-audit it recommends agree. Nothing is written back.
- `library.list_metadata` / `library.list_pending_reviews` —
  paginated review-queue browse. `library.list_metadata` accepts
  `title_substring`, `confidence_in` (`low` / `medium` / `high`) and
  `review_status_in` (`pending` / `approved` / `acknowledged` /
  `rejected`); a value outside either set is refused with `-32602`.
  Its title filter matches the metadata **as extracted**, before
  curation — the opposite layer from `library.find_books` — and each
  row carries both, `title_raw` as extracted and `title` as reported.
  `library.list_pending_reviews` is the preset for low / medium
  confidence still pending or acknowledged.
- `library.show_audit_trail` / `library.show_pipeline_trail` —
  per-book metadata-edit and pipeline-step audit trails.
- `library.list_papers` / `library.find_papers` — paginated
  paper-registry browse and filter, peers of the `*_books` pair. The
  `title_substring`, `year`, `venue_substring` and `doi` filters read
  the reported values, on the same rule as `library.find_books`.
  `library.find_papers` also takes a `contributor_role` qualifier,
  which narrows `contributor_name` and is ignored on its own, and a
  `statuses` list. The accepted lifecycle states are `pending`,
  `extracted` and `embedded` — three fewer than the book side, because
  `needs_ocr` is written only for a book-side scan, and `aborted` and
  `dedup_hold` have no writer at all. Naming one of those, or any
  unrecognised state, is refused with `-32602` rather than answered
  with the empty page it could only ever match. It takes the same
  `language` list as `library.find_books`, on the same rule.
- `library.show_paper` / `library.show_paper_toc` — per-paper
  bibliographic record and paginated section outline; `null` when the
  intake id is unknown.
- `library.show_paper_metadata_report` — the paper plausibility audit
  recomputed from the cached extraction against the current effective
  metadata: per-field origin, grade, flags and hint, the cross-field
  flags, and the CSL type the required-field matrix was selected by.
  Each response also carries the judgement stored on the paper's audit
  row (`stored_verdict`, `stored_confidence`, `stored_audited_at`,
  `stored_profile_name`). The two disagreeing means the paper has been
  edited since that judgement was made; `papers.metadata.reaudit` is
  the write path that brings the row back in line. Takes an optional
  `audit_profile`, resolved the same way `papers.metadata.reaudit`
  resolves it — the overlay under the target library's data root,
  with a name outside the paper built-in set refused as `-32602`. So a
  report and the re-audit it recommends are judged under one set of
  rules. Nothing is written back.
- `library.show_paper_audit_trail` — per-paper metadata-edit audit
  trail, peer of `library.show_audit_trail`. The two catalogs number
  independently, so each verb answers only for its own side.
- `library.list_paper_metadata` / `library.list_paper_pending_reviews`
  — paginated paper review-queue browse, peers of the `*_metadata`
  pair. Same filters, same refusal on an unrecognised confidence or
  review state, and the same base-layer title predicate. The preset is
  the book side's — low or medium confidence, still pending or
  acknowledged — because the confidence and review vocabularies are one
  set across both pipelines.
- `papers.export_csl` / `papers.fetch_source` — a paper's metadata as a
  CSL-JSON item, and a reference to its archived source PDF bytes.
  These two are `papers.*`-namespaced but read-class and take no write
  mutex.
- `library.search` / `library.search_in_book` / `library.search_in_paper`
  — cited passage search across the library, a single book, or a
  single paper. `library.search` takes two exclusion lists,
  `exclude_book_intake_ids` and `exclude_paper_intake_ids`, that drop
  the named items' passages from recall. The two id name spaces are
  unrelated, so each list applies only to its own side: the book list
  needs `kind` `"book"` (the default) or `"all"`, the paper list needs
  `"paper"` or `"all"`, and naming the side the call does not search is
  rejected with `INVALID_PARAMS` rather than ignored. Omitting a list —
  or passing it empty — filters nothing, and ids that name no stored
  item simply exclude nothing. Two constraints run against the obvious
  expectation: `library.search_in_book` and `library.search_in_paper`
  take **no** exclusion fields, since recall there is already confined
  to one item; and `reference.lookup`'s `exclude_books` (a list of book
  slugs, not intake ids) applies only with `book="*"`, the scope that
  spans more than one reference book. `kind` defaults to `"book"` when
  the field is absent; the CLI's `bookrack search` therefore always
  sends it, because that verb defaults to `"all"`. Its `--json` wraps
  the hits this method returns as a bare array, so that payload is not
  this method's response verbatim either.

  All three take the per-call ANN overrides: `bypass_index` (default
  `false`) scans every row instead of probing the index; `nprobes`
  sets the number of IVF partitions probed; `refine_factor` sets the
  IVF-PQ refinement multiplier. They apply to the call alone. An
  omitted `nprobes` or `refine_factor` falls back to the value the
  index was built with (`vectors_meta.json`), and with no ANN index
  present the search is exhaustive whatever they say. The overrides
  a call set are recorded under `overrides` in the arguments of its
  `mcp_tool_calls` row — for a `kind` `"all"` search, as one set
  under `books` and one under `papers`; an unset one is left out. A
  misspelt name is not refused: it is ignored, as every field these
  methods do not know is, and so is absent from the row.
- `library.vectors_status` — vector-store snapshot for the library.
- `reference.lookup` — `{ library, book, entry_key, fields?,
  min_severity?, exclude_books? }` → one keyed read over the library's
  reference store, the same call as the MCP tool of the same name.
  `book` is a reference-book slug or `*` for every book, ranked by
  `authority_rank`; `entry_key` is tried as given and then in its latin
  form (lower case, letters and digits only), and a single hit that
  redirects is followed one hop. `fields` keeps only the named payload
  keys on each hit; `min_severity` (`ok` | `info` | `warn` | `error`)
  drops hits whose quality flags carry no concern at or above it;
  `exclude_books` names slugs to leave out and is admissible only with
  `book = "*"`. The body is the store's `LookupResult`: `entry_key`
  echoes the query, `hits` are the resolved entries (`book_slug`,
  `entry_key`, `headword`, `aliases`, `payload`, `source`,
  `quality_flags`, `edit_reason`, `edited_at`, `has_overlay`),
  `primary_by_authority` indexes the highest-ranked hit or is `null`,
  and `redirect_followed` names the key a redirect left from. A library
  with no reference store answers no hits rather than an error: the
  request is validated first, so a bad argument is `-32602` whatever
  the store's state; a store at a schema this build does not read, or
  stamped for a newer reader, is `-32018`, with the direction of the
  mismatch in the hint; a store that exists but cannot be inspected or
  opened is `-32603`. `reference.overlay_set` answers the same three
  states with the same code, judges its arguments before it opens the
  store, and snapshots a store that is behind before migrating it.
- `reference.overlay_set` — `{ library, book_slug, entry_key, overlay,
  reason }` → `{ book_slug, entry_key, edited_at }`; layers a user edit
  on one reference entry, the same call as the MCP tool of the same
  name. Every key of `overlay` must be a
  property-catalog key; a key outside it, or an `overlay` that is not a
  JSON object, is `-32602`, judged before the write mutex is asked for.
  The edit is a write like the `metadata.*` methods: while another write
  holds the mutex it answers `-32001` with `retryable: true` and writes
  nothing, it pauses MCP for its duration, and once the overlay is on
  disk it announces `library.changed`. `reason` is recorded on the
  overlay row, and `edited_at` is the daemon's UTC time.

<!-- control-methods:end -->

## MCP tool surface

The MCP listener publishes a fixed tool set, enumerated at daemon
start-up by `bookrack_mcp::list_tools()` and answered over the control
plane by `daemon.mcp_tools`. The full name list is pinned by
`crates/mcp/tests/tool_surface.rs`, split into the read and write
buckets below; adding, renaming, or removing a tool fails that test
until the list is updated, which is the point at which the version
discipline (a tool-surface change is a minor bump) applies.

The tools are registered from three tables rather than written one
by one. Thirty-nine are the rows of the ops method table that MCP carries
— every method under *Methods (library read proxies)* except
`papers.export_csl` — and take their name, description, and parameter
schema from the row; their bodies are the dispatcher the control plane
runs. The other four are the session tools, `session.info`,
`session.logs_tail`, `session.queue_status`, and `session.shutdown`,
whose table and bodies live in the daemon's runtime. The remaining
ten are the `translate.*` tools, whose table and bodies live in the MCP
server itself; the control plane does not serve them. A tool and the
control-plane method of the same row therefore read their params from
one type: the book-side metadata writes are the exception, whose two
wire contracts stay apart — `book` and an optional `reason` on the
control plane, `intake_id` and a required `reason` over MCP. Every
library tool requires `library`, as its control-plane method does, and
its published input schema lists it as required.

Every successful answer is one text content block holding the JSON
body, fields in the order the result type declares them. The shape of
the answer decides what else a tool publishes:

- A tool whose answer is always a JSON object — 27 of them, the four
  session tools included — publishes an `outputSchema` in `tools/list`
  and carries the same value as `structuredContent` beside the text.
- A tool whose answer is an object, or `null` when the addressed item
  does not exist — `library.show_book`, `library.show_toc`,
  `library.read_context`, `library.read_span`,
  `library.show_metadata_audit`, `library.show_metadata_report`,
  `library.show_paper`, `library.show_paper_toc`,
  `library.show_paper_metadata_report`, `papers.fetch_source` —
  publishes no output schema, and carries `structuredContent` only
  when the answer is an object.
- A tool whose answer is an array, or an array or `null` — the three
  searches and the three trails, `library.show_audit_trail`,
  `library.show_paper_audit_trail`, `library.show_pipeline_trail` —
  publishes no output schema and answers with the text alone.
- A `translate.*` tool publishes no output schema and answers with the
  text alone, whatever the shape of its answer.

A client on a protocol version before 2026-07-28 is sent the same, less
anything the MCP SDK withholds from such a client: it strips an output
schema or structured content whose root is not an object.

<!-- mcp-tools:start -->
<!-- Every top-level entry between the mcp-tools anchors names
     published tools, and every published tool has one;
     crates/mcp/tests/table_parity.rs holds the two sets equal. -->

Thirty-five of the tools read:

<!-- mcp-tools-read:start -->
<!-- The read tools: the published tools a table declares read;
     crates/mcp/tests/table_parity.rs holds the two sets equal. -->

- `library.info` / `library.stats` / `library.categories` /
  `library.vectors_status` — the library's status card, counts, tag
  vocabulary, and vector-store snapshot.
- `library.list_books` / `library.find_books` / `library.show_book` /
  `library.show_toc` — the book registry and one book's record and
  outline.
- `library.list_papers` / `library.find_papers` / `library.show_paper` /
  `library.show_paper_toc` / `papers.fetch_source` — the paper peers,
  and the archived source PDF of one paper.
- `library.search` / `library.search_in_book` /
  `library.search_in_paper` / `library.read_context` /
  `library.read_span` — cited passage search and passage windows.
- `library.show_metadata_audit` / `library.show_metadata_report` /
  `library.list_metadata` / `library.list_pending_reviews` /
  `library.show_audit_trail` / `library.show_pipeline_trail` — book
  metadata review.
- `library.show_paper_metadata_report` /
  `library.list_paper_metadata` /
  `library.list_paper_pending_reviews` /
  `library.show_paper_audit_trail` — paper metadata review.
- `reference.lookup` — one keyed read over the reference store.
- `translate.list_pending` / `translate.fetch_segment` /
  `translate.tm_search` — the read face of the translation store.
  `list_pending` names the units of one book and target language that
  still carry draft or proposed segments, with their pending segment
  ids and totals over the whole book; an empty list is the loop's
  exit. `fetch_segment` assembles the package a translation prompt
  for one segment needs: the source text read from the corpus and
  checked against the segment's recorded fingerprint, the neighbouring
  segments, the texts already recorded, witness pointers, the sealed
  history of the unit, the glossary hits under the effective injection
  profile with the reference entries they cite, and whether to use the
  glossary or the clean prompt, plus the nearest sealed segments of
  the same language pair from the translation memory and a
  `tm_status` saying whether the memory was consulted, is absent, or
  was unavailable. The segment is addressed by `segment_id`, or by
  the `node_id` of a corpus leaf — the id the read tools report —
  together with the `target_lang` it was planned into; exactly one
  address is given (`-32602` otherwise). By node, the package is the
  first segment covering the leaf in document order, and
  `matching_segments` lists every segment covering it with its span
  and status, so a leaf cut into several segments, or one inside a
  segment spanning several leaves, is visible and fetched one by one;
  by segment id the list is empty. Coverage is decided by document
  position, not by node id. A node that is not a translatable leaf —
  unknown, an organizing node, a figure or other leaf a plan excludes,
  a code block or other leaf a plan skips, an empty leaf — is
  `-32602` with the reason; a leaf whose section has no unit in that
  language, a library with no translation store included, is
  `-32602` with the `translate.plan` call that would cover it; a leaf
  whose unit is planned but that no segment touches is `-32602`
  pointing at planning the section again. `fetch_segment` never
  plans. `tm_search` queries the memory directly: hits are
  sealed segments whose source resembles the text, scored by cosine
  similarity weighted by `source_kind`, confinable to one book. The
  memory is derived from the sealed segments and stamped with the
  embedding model that wrote it; one written by another model is
  refused (`-32018`) by `tm_search` and reported as unavailable by
  `fetch_segment` until `translate.tm_rebuild` runs. None of the
  three creates a store: a library that has never been translated
  into answers `null` from `fetch_segment` by segment id and an empty
  list from `list_pending`, a library nobody has sealed into answers no memory
  hits, and reference citations resolve to nothing when there is no
  `reference.db`. The stores are opened read-only per call; a
  translation store this build cannot read is `-32018`.
- `session.info` / `session.logs_tail` / `session.queue_status` — the
  daemon's libraries, recent log events, and queue.

<!-- mcp-tools-read:end -->

Eighteen of the tools write:

<!-- mcp-tools-write:start -->
<!-- The write tools: the published tools a table declares write;
     crates/mcp/tests/table_parity.rs holds the two sets equal. -->

- `library.metadata.set` / `library.metadata.clear` — add or remove an
  override on one bibliographic field.
- `library.metadata.void` — suppress an extracted field value.
- `library.metadata.contributor_add` /
  `library.metadata.contributor_remove` — edit the contributor list.
- `library.metadata.reaudit` — recompute and store the audit verdict.
- `library.metadata.ack` / `library.metadata.approve` /
  `library.metadata.reject` — move the review row.
- `reference.overlay_set` — layer a user edit on a reference entry.
- `translate.plan` / `translate.resegment` — plan one book's units and
  segments for a target language, and replace the virgin segments of one
  unit with new spans. Each call is one transaction and one
  `translate_audit` row. `plan` is the one path that creates
  `translate.db`; the translate read tools keep probing for it.
- `translate.propose` / `translate.seal` / `translate.import` — record
  one stage of a translation on a segment, lock a proposed segment's
  final text, and fill a unit's empty segments with an existing
  translation. The two segment writes take the `current_version` the
  caller fetched and refuse a segment that has moved on; `seal` derives
  `source_kind` from the segment's history unless told, and
  `actor_kind_override: "human"` attributes the audit row to a person.
  A seal also embeds the segment's source text and writes the sealed
  pair to the translation memory, so the embed backend must be
  reachable, and a source text that no longer matches the segment's
  fingerprint is refused; the receipt's `tm_indexed` says whether the
  memory took the row. An import is all or nothing.
- `translate.tm_rebuild` — recompute the translation memory from the
  sealed segments, of the whole library or of one book. A whole
  rebuild drops the rows and the stamps, embeds every sealed segment
  with the library's model, and stamps the memory last; one cut short
  leaves rows without stamps, which every read refuses until a whole
  rebuild runs again. A rebuild of one book requires a memory already
  stamped by this build, checked before any row is deleted. Segments
  whose source text has drifted from its fingerprint are counted and
  left out. One `translate_audit` row.
- `translate.glossary_propose` — record a new source term with its
  first rendering, add a candidate rendering to a term, or change a
  term's primary rendering. A term already on the same key or an
  identical rendering already recorded is named in the reply rather
  than refused; the audit row is written either way.
- `session.shutdown` — stop the daemon.

<!-- mcp-tools-write:end -->

<!-- mcp-tools:end -->

`session.info` reports the same served and unmounted sets as
`daemon.status`: `libraries` and `unmounted` are read from the registry
in one instant, with each unserved library's root and three-part reason.
It also carries the six identity fields of `daemon.version` —
`instance_id`, `version`, `pid`, `runtime_dir`, `control_sock`,
`started_at` — with the daemon's own values, so an agent client and a
control-plane client can tell they are talking to the same daemon.
`session.queue_status` counts the whole queue by state, as `queue.list`
does in its `summary`, and lists the ten most recently enqueued jobs,
optionally only those in one `state`. Each listed job names its
operation in `op` — `ingest`, or a maintenance operation such as
`vectors_reset`, the `op.type` of its `queue.list` row — and carries
`path` only for an ingest; the control plane does not serve
the name, and a call to it there is answered `-32601` naming
`queue.list`.

Every write tool runs attributed to `Caller::mcp()`, so its audit rows
carry `actor_kind=llm` / `actor_detail=mcp` regardless of the surface
that launched the daemon. The metadata write tools all require a
`reason`, which lands on the audit row.

A tool that fails answers with the error codes listed under *Error
codes* above, in the MCP error envelope: the summary in `message`, the
detail / hint / retryable triple in `data`. A tool's failure is judged
where the control-plane method's is, and mapped by the same code, so
every code means on this surface exactly what it means there: `-32602`
for the caller's input, params that do not fit the tool's schema
included, and a call naming no library, with the mounted libraries in
the hint; `-32010` for a `library` the registry does not carry or a
library the daemon does not serve, with the names that would resolve,
or the recorded reason's own repair, in the hint; `-32001` for a write refused while
another holds the write mutex;
`-32017` for a backend that did not answer; `-32018` for a store this
build cannot serve. A residual `-32603` is a fault to report rather
than a state to repair. The tools keep the read proxies' own rule: an
intake or node id that resolves to nothing is a `null` body (or an
empty list, where the tool description says so), not an error.

The read set includes `library.show_paper_metadata_report`,
`library.show_paper_audit_trail`, `library.list_paper_metadata` and
`library.list_paper_pending_reviews` — the paper peers of
`library.show_metadata_report`, `library.show_audit_trail`,
`library.list_metadata` and `library.list_pending_reviews`. The two
report tools grade under the library's audit data and audit profile
overlays, read when the call arrives, as the control-plane methods of
the same names and the re-audit tools do.
`library.show_paper_metadata_report` also takes an optional
`audit_profile` naming a built-in paper profile to grade under instead.
The two pending-review tools take a page and a `library`, and no
filters.

The read tools are not side-effect free: each book and paper read tool
records its call in the catalog's `mcp_tool_calls`, and the search
tools also append a `retrieval_calls` row and its hits.

Every write tool — the `library.metadata.*` tools,
`reference.overlay_set`, and the seven `translate.*` write tools —
takes the runtime write mutex the control-plane writes take. While
another write holds the mutex the tool answers `-32001` with
`retryable: true` and writes nothing.
`reference.overlay_set` judges its arguments
before it asks for the mutex, so a malformed overlay is `-32602` either
way; a metadata write tool judges them once it holds the mutex, as the
control-plane methods do. A write that lands pauses MCP for its
duration and announces `library.changed`, as a control-plane write
does. A translate write pauses MCP the same way and announces no
library: nothing a `library.changed` subscriber reads has moved.
`translate.seal` and `translate.tm_rebuild` hold the mutex while the
embed backend answers, so every other write is refused for as long as
that takes. A translate tool naming a library the registry does not
serve answers `-32010`, as every other tool does.

A metadata or overlay write tool's call is logged in `mcp_tool_calls`
only once it holds the mutex. A call refused before that — params that
do not fit the tool, an overlay `reference.overlay_set` refuses, a busy
mutex — leaves no row; one refused or failed once it holds the mutex
leaves an `error` row. So an unknown field given to a metadata write tool is logged and
an unknown overlay key is not.

A client built on version 1 of the MCP TypeScript SDK sees `-32001` for
two different things: the daemon's busy refusal, and the SDK's own
request timeout (`ErrorCode.RequestTimeout`), which it raises locally
when no reply arrives in time. Only the daemon's refusal carries
`data.retryable`; such a client reads that, not the code, to decide
whether the write was refused or its answer was lost.

## Events (Phase 2)

- `daemon.state` — `idle` / `writing` / `working` / `degraded` /
  `stopping`. The value is derived from independent activity sources
  rather than assigned directly, folded by precedence
  `stopping > writing > working > degraded > idle`:
  - `writing` — an RPC write command, or a removal job, holds the
    runtime-wide write mutex; concurrent writers see `-32001 busy`
    and `mcp.availability` is paused for the duration.
  - `working` — the queue worker is executing a job. Only a removal
    holds the write mutex, and MCP reads stay available; queue-driven
    work can span hours.
  - `degraded` — a persistent condition needs operator attention.
    Activity outranks it, so it surfaces once the daemon quiesces.
    Two causes exist, each cleared independently: the queue worker
    paused itself after a process-level job failure (`queue resume`
    is the acknowledgement that clears it; an operator-initiated
    pause never sets it), and the supervised reranker backend is
    crash-looping (three consecutive respawn attempts within one
    outage; reaching ready clears it). A daemon restart does not
    restore the queue cause — the persisted pause flag records no
    reason — so after a restart a failure-paused queue is visible
    through `queue.list`, not `daemon.state`.
  - `stopping` — shutdown has been signalled; terminal. Published
    before the daemon starts tearing connections down, and by whichever
    path signalled it — `daemon.shutdown`, the MCP `session.shutdown`
    tool, or a platform signal — so an
    attached subscriber is told why its connection is about to close
    rather than just losing it.
- `queue.tick` — `{ current, pending, running, last_finished? }`
  published immediately after every persisted change to the queue
  snapshot (`queue.json` in the daemon state directory), so a
  subscriber's view always coincides with what a crash recovery
  would replay. `last_finished` is
  `{ job_id, kind, state, error?, problem?, finished_at }` for the job
  the tick closed out, `error` and `problem` as on the row `queue.list`
  returns.
- `worker.progress` — `{ job_id, kind, stage, stage_progress?, message? }`
  where `kind` is the job's pipeline (`book` / `paper` / `reference`,
  as on `queue.list`). `stage` names only a position the worker can
  observe: `processing`, published once when the worker pulls the
  job, and `embed`, whose `stage_progress` is the fraction of the
  item's chunks in place in the vector store, published always for the
  first and the last batch and throttled in between. A chunk that
  keeps the vector already stored for its text counts like one that was
  embedded, so a job whose chunks are all unchanged reports `embed`
  once, at `1.0`. A book job, a
  rule job included, and a paper job report `embed` alike, and only
  when the job has chunks to embed: a paper in which no abstract was
  found, and a job that ends as a no-op, report `processing` only.
  The event does
  not name pipeline stages the worker cannot see, and it does not
  report the job's terminal state — that arrives on the `queue.tick`
  whose `last_finished` carries the job.
- `library.changed` — `{ library }` published after every successful
  write command finishes; it is an increment, not part of the snapshot
  bundle, which carries the mounted set as `library.list`. That includes
  a `library.mount` or `library.unmount` naming the library that joined
  or left the served set, a `library.fork` naming its source and the
  clone it mounted, and the MCP write tools — `reference.overlay_set`
  and the `library.metadata.*` tools. The payload does not say *what*
  happened, because every subscriber's response is the same one: refresh
  what it believes the library set to be. A dry-run leg publishes none:
  it takes no write session and leaves every library as it found it.

  The queue worker publishes it as well, once for every job it settles
  that names a library, whatever the outcome — `done`,
  `skipped_duplicate`, `needs_ocr`, or `failed`, and a job marked
  cancelled while it ran — once the job's run returns and before the
  `queue.tick` that closes the job. It does not depend on that tick: a
  job whose closing state could not be saved to the queue document
  still announces its library. A queue job takes no write session, so
  no `mcp.availability` accompanies it. A job cancelled while it is
  still pending never reaches the worker and announces nothing.
- `mcp.availability` — `{ paused }` published `true` at the start of
  every write session — every control-plane write command and every
  MCP write tool, though not a dry-run leg, which takes none — and
  `false` after it ends,
  so subscribers can advertise the MCP write surface as temporarily
  paused. It reports the state of the runtime write mutex: a client
  that ignores it and issues a write tool mid-session is refused with
  `-32001` and `retryable: true`.

## Phase log

- **Phase 1** — minimal read-only methods plus `daemon.shutdown`,
  `daemon.state` events, and the snapshot bundle. The MCP tool set,
  the CLI command surface, the REPL behaviour, the queue snapshot
  schema, and the session lock path are unchanged; the session lock
  gains a non-breaking `control_sock=<path>` line.
- **Phase 2** — write methods + queue / worker event flow +
  `bookrack exec call` over the control channel. New methods:
  `ingest.submit` / `ingest.cancel`, `metadata.{set,clear,ack,approve,reject}`,
  `vectors.{rebuild,reembed,reset,drop}`, `corpus.rebuild`,
  `stamps.reconcile`, `remove`, `dryrun`. New events: `queue.tick`,
  `worker.progress`, `library.changed`, `mcp.availability`. New error
  codes: `-32010 invalid_library`, `-32011 job_not_found`. At this
  phase the MCP tool set was still read-only and unchanged; the metadata
  and reference write tools (see *MCP tool surface*) landed later. The
  REPL still runs in-process; the on-disk queue document keeps its v1
  schema.
- **Phase 3 (superseded)** — split the REPL into a standalone
  client and stood up the `bookrack-control-client` transport.
  The REPL surface was later removed entirely in 0.7.0; see
  `CHANGELOG.md`. `bookrack-control-client` survives as the
  shared transport for the one-shot CLI clients,
  and `bookrack-cli-grammar` (renamed from `bookrack-repl-grammar`)
  holds the leaf `clap::Subcommand` definitions the top-level
  CLI consumes.
- **Phase 4** — one-shot CLI subcommands rewired as control-plane
  clients. New top-level subcommands `bookrack ingest`,
  `bookrack metadata {set,clear,ack,approve,reject}`,
  `bookrack vectors {rebuild,reembed,reset,drop}`,
  `bookrack corpus rebuild`, `bookrack stamps reconcile`,
  `bookrack remove`, `bookrack dryrun`, and `bookrack quit`, each
  dispatched as the matching RPC over the control plane. The
  existing `bookrack verify`, `bookrack libraries`, and
  `bookrack diagnose` subcommands move to the same path; the
  daemon now answers them via the new `verify.run`,
  `library.fork`, and `diagnose.run` methods. Two reflection
  endpoints land alongside: `daemon.methods` returns the
  registry of every control-plane method (used by
  `bookrack exec tools` to enumerate the live surface), and
  `daemon.mcp_tools` returns the MCP tool list as published by
  the live `BookrackServer`. `bookrack exec` no longer holds an
  rmcp client; its `info` / `tools` / `logs` subcommands route
  through the control plane only, the `BOOKRACK_EXEC_CHANNEL`
  selector is gone, and the `rmcp` / `reqwest` crates are
  dropped from `bookrack-cli`'s dependency manifest. A follow-on
  to this phase reopens an operator read pathway: every MCP
  `library.*` read tool gains a control-plane proxy of the same
  name (see *Methods (library read proxies)* above), and
  `bookrack exec` accepts any control-plane method name
  containing a `.` as a sub-command, forwarding the JSON params
  through the control socket — so `bookrack exec
  library.show_book '{"intake_id":N}'` reaches the same code
  path as the MCP tool of the same name. A new `log`
  event channel forwards every tracing event captured by
  `bookrack_obs::stream::LogStreamHandle` through the control-plane
  broadcast so `events.subscribe` consumers can multiplex log
  output instead of opening a separate MCP SSE channel. The
  `bookrack doctor` subcommand keeps its local fallback: when no
  daemon is running it gathers checks directly via
  `bookrack_runtime::doctor::run`; when a daemon is running it
  calls `doctor.gather` and renders the same report.
  Daemon-not-running exits with code 2 from every one-shot
  client that routes through the control plane, matching the REPL
  client's contract. The exceptions are the clients that can answer
  without a daemon: `bookrack doctor` falls back to the local probe,
  `bookrack status` and `bookrack exec info` report the absence and
  exit 0, and `bookrack quit` has nothing to stop. The MCP
  tool set, the session-lock schema, the on-disk queue schema,
  and the REPL client are unchanged.
- **Phase 5** — second-launch semantics and control-plane parity
  across entry points. `LockInfo` and `peek_lock` move from the
  `bookrack-cli` `exec` module into `bookrack-session`; the new
  `bookrack_runtime::control::probe` resolves a recorded session
  into one of `Healthy` (with the recorded pid and socket and the
  version the daemon reported) / `Stale` / `Unprobeable` /
  `InvalidEndpoint` with a 2 s timeout on the connect and another on the
  `daemon.version` call against the recorded socket. A second
  `bookrack run` invocation against a healthy
  lock prints `bookrack daemon already running: pid=… control_sock=…`
  and exits zero. When the running daemon reports another version than
  the binary just started, a second stdout line follows, `note:
  running daemon is version <running>; this CLI is version <cli> (run
  'bookrack quit' before 'bookrack run' to switch)`, and the exit code
  is still zero. A held lock whose recorded daemon does not answer
  exits with status 3, and the message points at the process holding
  it; an
  unprobeable lock (no `control_sock=` recorded) falls back to
  surfacing the original acquire error. New `RuntimeOpts.launch_mode`
  (`LaunchMode::Cli` / `LaunchMode::Gui`) routes a future GUI
  entry through the new `tray.focus` control-plane method instead
  of competing for the lock; with no GUI attached the method is a
  no-op and still returns `{ ok: true }` so the contract stays
  stable between CLI-only and GUI builds; both were removed in 0.13
  together with the desktop shell. The headless `bookrack-mcp`
  binary gained a `--with-queue-worker` flag: without it, queue-bound
  write methods (`ingest.submit`, `ingest.cancel`, `glean.submit`,
  `vectors.*`, `corpus.rebuild`, `stamps.reconcile`, `remove`,
  `dryrun`, `papers.corpus_rebuild`, `papers.vectors_*`,
  `papers.stamps_reconcile`, `papers.dryrun`, `papers.remove`)
  short-circuited at dispatch with JSON-RPC error
  `-32002 queue worker disabled in headless mode` rather than
  enqueueing work no one would run; with it, the headless entry
  exposed the same full method set as `bookrack run`. That binary
  was removed in 0.13 and `bookrack run` always spawns the worker;
  the short-circuit still applies to any host that embeds the
  runtime without one. The MCP
  tool set, the session-lock schema (still
  `pid=… / mcp=… / control_sock=…`, with unknown keys ignored
  per Phase 1's append-only rule), and the on-disk queue schema
  are unchanged.
- **PR-1** — queue lifecycle. `queue.pause`, `queue.resume`, and
  `queue.clear` are added to the control plane; the standalone
  REPL gains `queue pause`, `queue resume`, and `queue clear`
  routed through the same dispatch, and the shared grammar
  exposes a matching `ReplCommand::Queue { action }` variant. The
  worker loop honours an `Arc<AtomicBool>` pause flag that is
  mirrored onto `QueueState::paused`, so the on-disk snapshot and
  the in-memory behaviour agree across a process restart; a
  `pause` blocks new pickups but lets the running job finish on
  its own. Every mutation emits one `Event::QueueTick`; the
  payload schema matches the worker-side tick, so subscribers
  cannot tell handler-emitted ticks apart from worker-emitted
  ones. The MCP tool set, the on-disk queue schema, and the
  session-lock schema are unchanged.
- **PR-2** — TypeScript binding generation. The `Event` enum and
  every control-plane Params / Response struct derive `ts_rs::TS`
  under `#[cfg(test)]`; `cargo test --workspace` writes one `.ts`
  file per type into `crates/app/web/src/generated/`, where the
  future webview imports them. Routing is set by
  `.cargo/config.toml`'s `TS_RS_EXPORT_DIR` entry; the runtime
  crate's release build does not link `ts-rs`, and the wire
  schema, serde derives, and method registry are unchanged.
- **PR-3** — `WizardDriver` trait.
  `bookrack_runtime::wizard::{Wizard, WizardDriver, WizardOpts}`
  carries the first-run flow; `CliWizardDriver` is the only
  implementation today. Five steps in a fixed order: data root,
  PDFium file check, Ollama probe, smoke ingest+search, finalize.
  The trait's `Result` is the only abort path — the runner does
  not auto-retry. Finalize is three writes: skeleton directories,
  the library's identity manifest, and a merge into the
  platform-default registry. `bookrack init` keeps its exact
  flag set and terminal transcript; `crates/cli/src/init.rs` is a
  thin shim that pairs `CliWizardDriver` with the runner.
- **GUI shell (first slice)** — `crates/app` ships a Tauri 2 shell
  (`bookrack-app`) that hosts the daemon in-process: it builds a
  `DaemonRuntime` with `LaunchMode::Gui`, so the control socket,
  the MCP listener, and the queue worker run inside the GUI
  process and terminal `bookrack` subcommands attach as usual.
  The window is a logo panel; closing it hides it, the tray menu
  (open / quit) stays resident, and tray quit routes
  `daemon.shutdown` through `control::methods::dispatch` so
  shutdown semantics match socket clients. A second GUI launch is
  caught by the single-instance plugin in-process, or — when the
  lock is held by a CLI daemon — by probe + `tray.focus` RPC
  followed by exit 0. No webview RPC surface exists yet; no
  control-plane methods were added or changed. Removed in 0.13
  together with `tray.focus`; the CLI and MCP front ends are the
  complete surface.
- **Runtime mounting** — the set of libraries a daemon serves stops
  being fixed at bring-up. New methods: `library.mount` and
  `library.unmount`, both `unrouted` writes taking their own `name`
  key. `library.fork` mounts the clone it creates and reports whether
  it succeeded (`mounted`, `mount_error`); `library.set_default`
  mounted a registered library it was not serving rather than refusing
  it (the method was removed in 0.15, with the registry default). No
  new event types and no new error codes: mount and unmount publish
  `library.changed`, and their refusals reuse `-32010`, `-32602`, and
  `-32017`. Each served root's lock moves onto that library's handle,
  so a root is released when the last caller using the library
  finishes rather than when the name leaves the registry. MCP gains no
  mount tool — mounting is an operator action, and an agent naming an
  unserved library should be told so rather than mount it.
